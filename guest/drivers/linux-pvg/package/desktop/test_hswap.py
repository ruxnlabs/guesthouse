# SPDX-License-Identifier: GPL-2.0-or-later
"""Mock-tool harness for `guesthouse-hswap.sh` (zram0 teardown ordering and recovery).

Runs on any Unix with Python 3:

    PYTHONDONTWRITEBYTECODE=1 python3 -m unittest discover -s guest/drivers/linux-pvg/package/desktop -p 'test_*.py' -v
"""

import json
import os
import pathlib
import shutil
import stat
import subprocess
import sys
import tempfile
import threading
import time
import unittest

HERE = pathlib.Path(__file__).resolve().parent
SCRIPT = HERE / "guesthouse-hswap.sh"

MOCK_MKSWAP = """#!PYTHON
import os, sys
with open(os.environ["HSWAP_LOG"], "a") as f:
    f.write("mkswap " + " ".join(sys.argv[1:]) + "\\n")
if os.environ.get("MKSWAP_FAIL"):
    sys.exit(1)
"""

MOCK_SWAPON = """#!PYTHON
import os, sys
with open(os.environ["HSWAP_LOG"], "a") as f:
    f.write("swapon " + " ".join(sys.argv[1:]) + "\\n")
if os.environ.get("SWAPON_FAIL"):
    sys.exit(1)
dev = os.path.realpath(sys.argv[-1])
with open(os.environ["HSWAP_SWAPS"], "a") as f:
    f.write(f"{dev} partition 2097148 0 100\\n")
"""

MOCK_SWAPOFF = """#!PYTHON
import os, sys
with open(os.environ["HSWAP_LOG"], "a") as f:
    f.write("swapoff " + " ".join(sys.argv[1:]) + "\\n")
if os.environ.get("SWAPOFF_KEEP"):
    sys.exit(int(os.environ.get("SWAPOFF_EXIT", "0")))
target = sys.argv[-1]
swaps_path = os.environ["HSWAP_SWAPS"]
if os.path.exists(swaps_path):
    lines = open(swaps_path).readlines()
    kept = [l for l in lines if not l.startswith(target + " ") and not l.startswith(target + "\\t")]
    open(swaps_path, "w").writelines(kept)
"""

MOCK_UDEVADM = """#!PYTHON
import os, sys
with open(os.environ["HSWAP_LOG"], "a") as f:
    f.write("udevadm " + " ".join(sys.argv[1:]) + "\\n")
"""

MOCK_SYSCTL = """#!PYTHON
import os, sys
with open(os.environ["HSWAP_LOG"], "a") as f:
    f.write("sysctl " + " ".join(sys.argv[1:]) + "\\n")
"""

MOCK_SYSTEMCTL = """#!PYTHON
import json, os, sys

log_path = os.environ["HSWAP_LOG"]
state_path = os.environ["HSWAP_SYSTEMCTL_STATE"]
swaps_path = os.environ["HSWAP_SWAPS"]
args = sys.argv[1:]

with open(log_path, "a") as f:
    f.write("systemctl " + " ".join(args) + "\\n")

state = json.load(open(state_path))

def zram_in_swaps():
    if not os.path.exists(swaps_path):
        return False
    return any(
        l.startswith("/dev/zram0 ") or l.startswith("/dev/zram0\\t")
        for l in open(swaps_path)
    )

def save():
    json.dump(state, open(state_path, "w"))

if not args:
    sys.exit(1)

cmd = args[0]
rest = args[1:]

if cmd == "stop":
    rc = 0
    for unit in rest:
        if unit in state["unknown"]:
            rc = 5
            continue
        if unit in state["stop_fail_once"]:
            state["stop_fail_once"].remove(unit)
            save()
            sys.exit(1)
        if unit == "systemd-zram-setup@zram0.service":
            if zram_in_swaps():
                # Reproduces LAB-147: zram-generator --reset fails with EBUSY while zram0 is active.
                state["failed"].append(unit)
                state["active"] = [u for u in state["active"] if u != unit]
                save()
                sys.exit(1)
            if state.get("stop_sets_failed"):
                state["stop_sets_failed"] = False
                if unit not in state["failed"]:
                    state["failed"].append(unit)
                state["active"] = [u for u in state["active"] if u != unit]
                save()
                sys.exit(0)
        state["active"] = [u for u in state["active"] if u != unit]
    save()
    sys.exit(rc)

if cmd == "mask":
    flags = [a for a in rest if a.startswith("-")]
    units = [a for a in rest if not a.startswith("-")]
    for unit in units:
        if unit not in state["masked"]:
            state["masked"].append(unit)
        if "--now" in flags:
            if unit == "dev-zram0.swap" and zram_in_swaps():
                if "systemd-zram-setup@zram0.service" not in state["failed"]:
                    state["failed"].append("systemd-zram-setup@zram0.service")
            state["active"] = [u for u in state["active"] if u != unit]
    save()
    sys.exit(0)

if cmd == "cat":
    units = [a for a in rest if not a.startswith("-")]
    for unit in units:
        if unit in state["unknown"]:
            sys.exit(1)
    sys.exit(0)

if cmd == "is-failed":
    units = [a for a in rest if not a.startswith("-")]
    sys.exit(0 if any(u in state["failed"] for u in units) else 1)

if cmd == "reset-failed":
    units = [a for a in rest if not a.startswith("-")]
    state["failed"] = [u for u in state["failed"] if u not in units]
    save()
    sys.exit(0)

sys.exit(1)
"""


def write_tool(directory: pathlib.Path, name: str, body: str) -> None:
    path = directory / name
    path.write_text(body.replace("#!PYTHON", f"#!{sys.executable}"))
    path.chmod(path.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)


class HswapHarness:
    def __init__(
        self,
        tmp: pathlib.Path,
        *,
        has_host_swap: bool,
        swaps: str,
        mounts: str = "",
        zram_node: bool = False,
    ):
        self.tmp = tmp
        self.bin_dir = tmp / "bin"
        self.bin_dir.mkdir()
        self.dev_path = tmp / "dev/disk/by-id/virtio-guesthouse-swap"
        self.zram_node = tmp / "dev/zram0"
        self.sys_block = tmp / "sys/block"
        self.sys_block.mkdir(parents=True)
        self.swaps_path = tmp / "proc/swaps"
        self.swaps_path.parent.mkdir(parents=True)
        self.swaps_path.write_text(swaps)
        self.mounts_path = tmp / "proc/mounts"
        self.mounts_path.write_text(mounts)
        self.log_path = tmp / "calls.log"
        self.state_path = tmp / "systemctl.json"
        if has_host_swap:
            self.dev_path.parent.mkdir(parents=True, exist_ok=True)
            self.dev_path.write_text("")
        if zram_node:
            self.zram_node.parent.mkdir(parents=True, exist_ok=True)
            self.zram_node.write_text("")

        for name, body in (
            ("mkswap", MOCK_MKSWAP),
            ("swapon", MOCK_SWAPON),
            ("swapoff", MOCK_SWAPOFF),
            ("udevadm", MOCK_UDEVADM),
            ("sysctl", MOCK_SYSCTL),
            ("systemctl", MOCK_SYSTEMCTL),
        ):
            write_tool(self.bin_dir, name, body)

        self.set_systemctl_state()
        self.script_path = tmp / "guesthouse-hswap.sh"
        raw = SCRIPT.read_text()
        patched = (
            raw.replace("dev=/dev/disk/by-id/virtio-guesthouse-swap", f"dev={self.dev_path}")
            .replace("swaps=/proc/swaps", f"swaps={self.swaps_path}")
            .replace("mounts=/proc/mounts", f"mounts={self.mounts_path}")
            .replace("/sys/block", str(self.sys_block))
            .replace('[ ! -b "$dev" ]', '[ ! -f "$dev" ]')
        )
        assert f"dev={self.dev_path}" in patched
        assert f"swaps={self.swaps_path}" in patched
        assert f"mounts={self.mounts_path}" in patched
        assert str(self.sys_block) in patched
        assert '[ ! -f "$dev" ]' in patched
        self.script_path.write_text(patched)
        self.script_path.chmod(0o755)

    def set_systemctl_state(
        self,
        *,
        active=None,
        failed=None,
        masked=None,
        unknown=None,
        stop_fail_once=None,
        stop_sets_failed=False,
    ) -> None:
        self.state_path.write_text(
            json.dumps(
                {
                    "active": list(active or []),
                    "failed": list(failed or []),
                    "masked": list(masked or []),
                    "unknown": list(unknown or []),
                    "stop_fail_once": list(stop_fail_once or []),
                    "stop_sets_failed": stop_sets_failed,
                }
            )
        )

    def systemctl_state(self) -> dict:
        return json.loads(self.state_path.read_text())

    def calls(self) -> list[str]:
        if not self.log_path.exists():
            return []
        return self.log_path.read_text().splitlines()

    def run(self, extra_env=None, path_override=None) -> subprocess.CompletedProcess:
        env = os.environ.copy()
        env["PATH"] = path_override if path_override is not None else f"{self.bin_dir}:/usr/bin:/bin"
        env["HSWAP_LOG"] = str(self.log_path)
        env["HSWAP_SWAPS"] = str(self.swaps_path)
        env["HSWAP_SYSTEMCTL_STATE"] = str(self.state_path)
        if extra_env:
            env.update(extra_env)
        return subprocess.run(
            ["/bin/sh", str(self.script_path)],
            env=env,
            capture_output=True,
            text=True,
            check=False,
        )


SWAPS_HEADER = "Filename\t\t\t\tType\t\tSize\t\tUsed\t\tPriority\n"
SWAPS_WITH_ZRAM = SWAPS_HEADER + "/dev/zram0                              partition\t4194300\t\t0\t\t100\n"


class HswapTests(unittest.TestCase):
    def test_posix_syntax(self):
        res = subprocess.run(["/bin/sh", "-n", str(SCRIPT)], capture_output=True, text=True, check=False)
        self.assertEqual(res.returncode, 0, res.stderr)

    def test_zram0_active_tears_down_before_systemctl_with_zero_failed_units(self):
        with tempfile.TemporaryDirectory() as td:
            h = HswapHarness(pathlib.Path(td), has_host_swap=True, swaps=SWAPS_WITH_ZRAM, zram_node=True)
            h.set_systemctl_state(active=["dev-zram0.swap", "systemd-zram-setup@zram0.service"])

            res = h.run()
            self.assertEqual(res.returncode, 0, res.stderr)

            calls = h.calls()
            idx_mkswap = next(i for i, c in enumerate(calls) if c.startswith("mkswap "))
            idx_swapon = next(i for i, c in enumerate(calls) if c.startswith("swapon "))
            idx_swapoff = calls.index("swapoff /dev/zram0")
            idx_settle = calls.index("udevadm settle --timeout=2")
            idx_stop_swap = calls.index("systemctl stop dev-zram0.swap")
            idx_stop_setup = calls.index("systemctl stop systemd-zram-setup@zram0.service")
            idx_mask = calls.index(
                "systemctl mask --runtime dev-zram0.swap systemd-zram-setup@zram0.service"
            )
            idx_sysctl = calls.index("sysctl -w vm.page-cluster=2")

            self.assertLess(idx_mkswap, idx_swapon)
            self.assertLess(idx_swapon, idx_swapoff)
            self.assertLess(idx_swapoff, idx_settle)
            self.assertLess(idx_settle, idx_stop_swap)
            self.assertLess(idx_stop_swap, idx_stop_setup)
            self.assertLess(idx_stop_setup, idx_mask)
            self.assertLess(idx_mask, idx_sysctl)
            self.assertFalse(any("--now" in c for c in calls), calls)
            self.assertFalse(any("reset-failed" in c for c in calls), calls)

            state = h.systemctl_state()
            self.assertEqual(state["active"], [])
            self.assertEqual(state["failed"], [])
            self.assertEqual(
                set(state["masked"]),
                {"dev-zram0.swap", "systemd-zram-setup@zram0.service"},
            )

    def test_waits_for_delayed_zram0_disappearance_and_retries_transient_stop_failure(self):
        with tempfile.TemporaryDirectory() as td:
            h = HswapHarness(pathlib.Path(td), has_host_swap=True, swaps=SWAPS_WITH_ZRAM, zram_node=True)
            h.set_systemctl_state(
                active=["dev-zram0.swap", "systemd-zram-setup@zram0.service"],
                stop_fail_once=["systemd-zram-setup@zram0.service"],
            )

            # Remove /dev/zram0 from /proc/swaps shortly after swapoff starts, simulating lag.
            def clear_zram_after_swapoff():
                deadline = time.monotonic() + 5.0
                while time.monotonic() < deadline:
                    if "swapoff /dev/zram0" in h.calls():
                        time.sleep(0.25)
                        lines = h.swaps_path.read_text().splitlines(keepends=True)
                        h.swaps_path.write_text("".join(l for l in lines if not l.startswith("/dev/zram0")))
                        return
                    time.sleep(0.02)

            t = threading.Thread(target=clear_zram_after_swapoff, daemon=True)
            t.start()
            res = h.run(extra_env={"SWAPOFF_KEEP": "1"})
            t.join(timeout=5.0)
            self.assertEqual(res.returncode, 0, res.stderr)

            calls = h.calls()
            self.assertEqual(calls.count("systemctl stop systemd-zram-setup@zram0.service"), 2, calls)
            state = h.systemctl_state()
            self.assertEqual(state["active"], [])
            self.assertEqual(state["failed"], [])
            self.assertEqual(
                set(state["masked"]),
                {"dev-zram0.swap", "systemd-zram-setup@zram0.service"},
            )

    def test_clears_failed_zram_unit_when_zram0_is_confirmed_inactive(self):
        with tempfile.TemporaryDirectory() as td:
            h = HswapHarness(pathlib.Path(td), has_host_swap=True, swaps=SWAPS_WITH_ZRAM, zram_node=True)
            reset_file = h.sys_block / "zram0" / "reset"
            reset_file.parent.mkdir(parents=True)
            reset_file.write_text("")
            h.set_systemctl_state(
                active=["dev-zram0.swap", "systemd-zram-setup@zram0.service"],
                stop_sets_failed=True,
            )

            res = h.run()
            self.assertEqual(res.returncode, 0, res.stderr)
            self.assertEqual(reset_file.read_text().strip(), "1")
            self.assertIn(
                "systemctl reset-failed systemd-zram-setup@zram0.service dev-zram0.swap",
                h.calls(),
            )
            self.assertEqual(h.systemctl_state()["failed"], [])

    def test_does_not_reset_failed_when_zram0_remains_active(self):
        with tempfile.TemporaryDirectory() as td:
            h = HswapHarness(pathlib.Path(td), has_host_swap=True, swaps=SWAPS_WITH_ZRAM, zram_node=True)
            reset_file = h.sys_block / "zram0" / "reset"
            reset_file.parent.mkdir(parents=True)
            reset_file.write_text("")
            h.set_systemctl_state(active=["dev-zram0.swap", "systemd-zram-setup@zram0.service"])

            # Stub sleep so the 30-iteration bounded wait finishes immediately in this test.
            write_tool(h.bin_dir, "sleep", "#!PYTHON\nimport sys\nsys.exit(0)\n")

            res = h.run(extra_env={"SWAPOFF_KEEP": "1", "SWAPOFF_EXIT": "1"})
            self.assertEqual(res.returncode, 0, res.stderr)
            self.assertEqual(reset_file.read_text(), "")
            self.assertFalse(any("stop systemd-zram-setup@zram0.service" in c for c in h.calls()), h.calls())
            self.assertFalse(any("reset-failed" in c for c in h.calls()), h.calls())
            self.assertEqual(h.systemctl_state()["failed"], [])

    def test_does_not_touch_non_swap_zram0_filesystem(self):
        with tempfile.TemporaryDirectory() as td:
            mounts = "/dev/zram0 /tmp ext4 rw,relatime 0 0\n"
            h = HswapHarness(
                pathlib.Path(td),
                has_host_swap=True,
                swaps=SWAPS_HEADER,
                mounts=mounts,
                zram_node=True,
            )
            reset_file = h.sys_block / "zram0" / "reset"
            reset_file.parent.mkdir(parents=True)
            reset_file.write_text("")
            (h.sys_block / "zram0" / "disksize").write_text("1073741824\n")
            h.set_systemctl_state(
                active=["systemd-zram-setup@zram0.service"],
                unknown=["dev-zram0.swap"],
            )

            res = h.run()
            self.assertEqual(res.returncode, 0, res.stderr)
            calls = h.calls()
            self.assertTrue(any(c.startswith("swapon --discard=pages --priority=100 ") for c in calls))
            self.assertFalse(any("zram" in c for c in calls), calls)
            self.assertEqual(reset_file.read_text(), "")
            self.assertEqual(h.systemctl_state()["active"], ["systemd-zram-setup@zram0.service"])
            self.assertEqual(h.systemctl_state()["masked"], [])

    def test_does_not_clear_failed_when_proc_swaps_unreadable(self):
        with tempfile.TemporaryDirectory() as td:
            h = HswapHarness(pathlib.Path(td), has_host_swap=True, swaps=SWAPS_HEADER, zram_node=True)
            h.set_systemctl_state(failed=["systemd-zram-setup@zram0.service"])
            # Make swaps disappear after swapon succeeds so zram lookup fails.
            write_tool(
                h.bin_dir,
                "swapon",
                MOCK_SWAPON + '\nos.remove(os.environ["HSWAP_SWAPS"])\n',
            )

            res = h.run()
            self.assertEqual(res.returncode, 0, res.stderr)
            self.assertFalse(any("reset-failed" in c for c in h.calls()), h.calls())
            self.assertIn("systemd-zram-setup@zram0.service", h.systemctl_state()["failed"])

    def test_does_not_clear_failed_when_zram0_reactivates_before_recovery(self):
        with tempfile.TemporaryDirectory() as td:
            h = HswapHarness(pathlib.Path(td), has_host_swap=True, swaps=SWAPS_WITH_ZRAM, zram_node=True)
            reset_file = h.sys_block / "zram0" / "reset"
            reset_file.parent.mkdir(parents=True)
            reset_file.write_text("")
            (h.sys_block / "zram0" / "disksize").write_text("4194300\n")
            h.set_systemctl_state(
                active=["dev-zram0.swap", "systemd-zram-setup@zram0.service"],
                stop_sets_failed=True,
            )
            # Re-add /dev/zram0 to /proc/swaps during the final recovery sleep.
            write_tool(
                h.bin_dir,
                "sleep",
                "#!PYTHON\nimport os, sys\n"
                'with open(os.environ["HSWAP_SWAPS"], "a") as f:\n'
                '    f.write("/dev/zram0 partition 4194300 0 100\\n")\n'
                "sys.exit(0)\n",
            )

            res = h.run()
            self.assertEqual(res.returncode, 0, res.stderr)
            self.assertEqual(reset_file.read_text(), "")
            self.assertFalse(any("reset-failed" in c for c in h.calls()), h.calls())
            self.assertIn("systemd-zram-setup@zram0.service", h.systemctl_state()["failed"])

    def test_does_not_clear_failed_when_sysfs_reset_fails(self):
        with tempfile.TemporaryDirectory() as td:
            h = HswapHarness(pathlib.Path(td), has_host_swap=True, swaps=SWAPS_WITH_ZRAM, zram_node=True)
            reset_file = h.sys_block / "zram0" / "reset"
            reset_file.parent.mkdir(parents=True)
            reset_file.write_text("")
            reset_file.chmod(0o444)
            (h.sys_block / "zram0" / "disksize").write_text("4194300\n")
            h.set_systemctl_state(
                active=["dev-zram0.swap", "systemd-zram-setup@zram0.service"],
                stop_sets_failed=True,
            )

            try:
                res = h.run()
            finally:
                reset_file.chmod(0o644)
            self.assertEqual(res.returncode, 0, res.stderr)
            self.assertFalse(any("reset-failed" in c for c in h.calls()), h.calls())
            self.assertIn("systemd-zram-setup@zram0.service", h.systemctl_state()["failed"])

    def test_host_swap_failure_is_not_masked(self):
        with tempfile.TemporaryDirectory() as td:
            h = HswapHarness(pathlib.Path(td), has_host_swap=True, swaps=SWAPS_WITH_ZRAM, zram_node=True)
            h.set_systemctl_state(active=["dev-zram0.swap", "systemd-zram-setup@zram0.service"])

            res = h.run(extra_env={"SWAPON_FAIL": "1"})
            self.assertNotEqual(res.returncode, 0)
            calls = h.calls()
            self.assertFalse(any(c.startswith("swapoff") for c in calls), calls)
            self.assertFalse(any(c.startswith("systemctl") for c in calls), calls)
            self.assertFalse(any(c.startswith("sysctl") for c in calls), calls)

    def test_no_host_swap_device_exits_cleanly_without_touching_zram0(self):
        with tempfile.TemporaryDirectory() as td:
            h = HswapHarness(pathlib.Path(td), has_host_swap=False, swaps=SWAPS_WITH_ZRAM, zram_node=True)
            (h.sys_block / "vda").mkdir()
            h.set_systemctl_state(active=["dev-zram0.swap", "systemd-zram-setup@zram0.service"])

            res = h.run()
            self.assertEqual(res.returncode, 0, res.stderr)
            self.assertEqual(h.calls(), ["udevadm settle --timeout=5"])
            self.assertEqual(
                h.systemctl_state()["active"],
                ["dev-zram0.swap", "systemd-zram-setup@zram0.service"],
            )

    def test_zram0_absent_activates_host_swap_and_masks_cleanly(self):
        with tempfile.TemporaryDirectory() as td:
            h = HswapHarness(pathlib.Path(td), has_host_swap=True, swaps=SWAPS_HEADER, zram_node=False)
            h.set_systemctl_state(unknown=["dev-zram0.swap", "systemd-zram-setup@zram0.service"])

            res = h.run()
            self.assertEqual(res.returncode, 0, res.stderr)
            calls = h.calls()
            self.assertTrue(any(c.startswith("swapon --discard=pages --priority=100 ") for c in calls))
            self.assertFalse(any(c.startswith("swapoff") for c in calls), calls)
            self.assertFalse(any("stop systemd-zram-setup@zram0.service" in c for c in calls), calls)
            self.assertIn("systemctl mask --runtime dev-zram0.swap", calls)
            self.assertIn("sysctl -w vm.page-cluster=2", calls)
            self.assertEqual(h.systemctl_state()["failed"], [])

    def test_non_systemd_machine_without_systemctl_or_udevadm(self):
        with tempfile.TemporaryDirectory() as td:
            tmp = pathlib.Path(td)
            h = HswapHarness(tmp, has_host_swap=True, swaps=SWAPS_WITH_ZRAM, zram_node=True)
            minimal_bin = tmp / "minimal-bin"
            minimal_bin.mkdir()
            for tool in ("mkswap", "swapon", "swapoff", "sysctl"):
                os.symlink(h.bin_dir / tool, minimal_bin / tool)
            for utility in ("grep", "find", "readlink", "sleep"):
                located = shutil.which(utility)
                if located:
                    os.symlink(located, minimal_bin / utility)

            res = h.run(path_override=str(minimal_bin))
            self.assertEqual(res.returncode, 0, res.stderr)
            calls = h.calls()
            self.assertIn("swapoff /dev/zram0", calls)
            self.assertIn("sysctl -w vm.page-cluster=2", calls)
            self.assertFalse(any(c.startswith("systemctl") for c in calls), calls)
            self.assertFalse(any(c.startswith("udevadm") for c in calls), calls)


if __name__ == "__main__":
    unittest.main()
