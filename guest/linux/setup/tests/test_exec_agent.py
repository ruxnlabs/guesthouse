#!/usr/bin/env python3
"""The agent for guesthouse-vm exec and cp in a guest: its unit and rule, exec-agent.sh in a scratch root with
fake commands, and that every way a guest is set up or refreshed gets to it."""
import os
import re
import select
import signal
import subprocess
import sys
import tempfile
import unittest

from test_gpu_up import write
from test_guest_files import GUEST, unit
from test_own_install import OwnGuest
from test_refresh import Root

NAME = "guesthouse-exec-agent"
PORT = "com.ruxn.guesthouse.agent.v2"
REPO = os.path.abspath(os.path.join(GUEST, "../../../.."))
PASSWD = """root:x:0:0::/root:/bin/bash
nobody:x:65534:65534::/:/usr/bin/nologin
sddm:x:963:963::/var/lib/sddm:/usr/bin/nologin
"""
ANA = "ana:x:1000:1000:Ana:/home/ana:/usr/bin/fish\n"
BEN = "ben:x:1001:1001::/home/ben:/bin/bash\n"
GUEST_ONLY = "backup:x:1002:1002::/home/backup:/usr/sbin/nologin\n"


def rule():
    with open(os.path.join(GUEST, f"files/71-{NAME}.rules")) as f:
        [line] = [line.strip() for line in f if line.strip() and not line.startswith("#")]
    return line


class Files(unittest.TestCase):
    def test_the_service_runs_the_program_the_scripts_install_as_root_on_the_port(self):
        service = unit(f"{NAME}.service")["Service"]
        self.assertEqual(service["ExecStart"],
                         f"/usr/lib/nvfwd/{NAME} --protocol v2 --port /dev/virtio-ports/{PORT}")
        for other_user in ("User", "DynamicUser", "NoNewPrivileges", "CapabilityBoundingSet"):
            self.assertNotIn(other_user, service)

    def test_it_may_divide_its_cgroup_and_ends_with_all_in_it(self):
        service = unit(f"{NAME}.service")["Service"]
        self.assertEqual(service["Delegate"], "yes")
        self.assertEqual(service["KillMode"], "mixed", "process or none would leave commands behind")
        self.assertNotIn("Slice", service)

    def test_it_starts_again_after_a_failure_but_not_for_ever(self):
        parts = unit(f"{NAME}.service")
        self.assertEqual(parts["Service"]["Restart"], "on-failure")
        within, burst = int(parts["Unit"]["StartLimitIntervalSec"]), int(parts["Unit"]["StartLimitBurst"])
        pause = int(parts["Service"]["RestartSec"].removesuffix("ms")) / 1000
        self.assertLess(burst * pause, within, "the limit is never reached")
        self.assertLess(pause, 1, "a client waits on for a command that is gone")

    def test_it_starts_again_when_it_gave_way_which_is_no_failure(self):
        service = unit(f"{NAME}.service")["Service"]
        with open(os.path.join(REPO, "guest/linux/exec-agent/src/main.rs")) as f:
            [status] = re.findall(r"const GAVE_WAY: u8 = (\d+);", f.read())
        self.assertEqual((service["RestartForceExitStatus"], service["SuccessExitStatus"]), (status, status))

    def test_only_the_port_starts_it(self):
        parts = unit(f"{NAME}.service")
        self.assertNotIn("Install", parts, "enabled, it would start without the port")
        device = "dev-virtio\\x2dports-" + PORT + ".device"
        self.assertEqual((parts["Unit"]["BindsTo"], parts["Unit"]["After"]), (device, device))
        self.assertEqual(parts["Unit"]["ConditionFileIsExecutable"], f"/usr/lib/nvfwd/{NAME}")
        self.assertEqual(rule(), f'SUBSYSTEM=="virtio-ports", ATTR{{name}}=="{PORT}", TAG+="systemd", '
                                 f'ENV{{SYSTEMD_WANTS}}+="{NAME}.service"')

    def test_the_port_is_the_one_the_host_makes(self):
        with open(os.path.join(REPO, "linux/app-core/src/vm_args/agent_controller.rs")) as f:
            self.assertIn(f'AGENT_V2_PORT_NAME: &str = "{PORT}"', f.read())


class Setup(unittest.TestCase):
    """exec-agent.sh by itself."""

    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.guest = Root(folder.name)
        self.guest.fake("udevadm", "exit 0")
        write(os.path.join(self.guest.installed, NAME), "#!/bin/sh\n", True)

    def run_it(self, passwd=PASSWD + ANA, **variables):
        write(self.guest.path("etc/passwd"), passwd)
        environment = {name: value for name, value in os.environ.items() if not name.startswith("SUDO_")}
        environment.update(NVFWD_ROOT=self.guest.root, CALLS=self.guest.calls,
                           PATH=f"{self.guest.bin}:/usr/bin:/bin", **variables)
        result = subprocess.run(["bash", os.path.join(self.guest.installed, "exec-agent.sh")], env=environment,
                                capture_output=True, text=True)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        return result.stdout

    def account(self):
        path = self.guest.path("etc/nvfwd/account.conf")
        return self.guest.read("etc/nvfwd/account.conf") if os.path.exists(path) else None

    def test_the_unit_and_the_rule_are_installed_and_nothing_starts_without_the_port(self):
        self.run_it()
        for name in (f"etc/systemd/system/{NAME}.service", f"etc/udev/rules.d/71-{NAME}.rules"):
            self.assertEqual(os.stat(self.guest.path(name)).st_mode & 0o777, 0o644, name)
        self.assertEqual(self.guest.lines("systemctl"), ["systemctl daemon-reload"])
        self.assertEqual(self.guest.lines("udevadm"), ["udevadm control --reload"])

    def test_the_port_is_looked_at_again_when_it_is_there_already(self):
        write(self.guest.path(f"dev/virtio-ports/{PORT}"), "")
        self.run_it()
        self.assertIn(f"--attr-match=name={PORT}", self.guest.lines("udevadm trigger")[0])

    def agent(self, *signals):
        """A program that runs as the service's, and has something to do at these signals: it says so and goes on."""
        code = ("import signal, time\n"
                f"for number in {[int(number) for number in signals]}:\n"
                "    signal.signal(number, lambda number, _: print(number, flush=True))\n"
                "print('up', flush=True)\n"
                "while True: time.sleep(9)")
        agent = subprocess.Popen([sys.executable, "-c", code], stdout=subprocess.PIPE, text=True)
        self.addCleanup(agent.stdout.close)
        self.addCleanup(agent.wait)
        self.addCleanup(agent.kill)
        self.assertEqual(agent.stdout.readline(), "up\n")
        self.guest.fake("systemctl", f'[ "$1" != show ] || echo {agent.pid}')
        write(self.guest.path(f"dev/virtio-ports/{PORT}"), "")
        return agent

    def assert_untouched(self, agent):
        self.assertIsNone(agent.poll())
        for verb in ("restart", "stop", "kill"):
            self.assertFalse([line for line in self.guest.lines("systemctl") if verb in line])

    def test_a_program_that_runs_is_told_to_give_way_and_not_ended(self):
        agent = self.agent(signal.SIGUSR1)
        self.assertNotIn("next boot", self.run_it())
        self.assertTrue(select.select([agent.stdout], [], [], 5)[0], "it was told nothing")
        self.assertEqual(agent.stdout.readline(), f"{int(signal.SIGUSR1)}\n")
        self.assert_untouched(agent)

    def test_one_that_would_end_at_that_with_its_commands_stays_until_the_next_boot(self):
        agent = self.agent(signal.SIGTERM)
        self.assertIn("next boot", self.run_it())
        self.assertRaises(subprocess.TimeoutExpired, agent.wait, 0.2)
        self.assert_untouched(agent)

    def test_the_program_that_is_there_already_isnt_replaced_by_itself(self):
        agent = self.agent(signal.SIGUSR2)
        os.remove(os.path.join(self.guest.installed, NAME))
        os.symlink(os.path.realpath(f"/proc/{agent.pid}/exe"), os.path.join(self.guest.installed, NAME))
        self.assertNotIn("next boot", self.run_it())
        self.assert_untouched(agent)

    def test_a_service_that_doesnt_run_or_ends_meanwhile_is_no_failure(self):
        write(self.guest.path(f"dev/virtio-ports/{PORT}"), "")
        for pid in ("0", "", "999999999"):
            with self.subTest(pid):
                self.guest.fake("systemctl", f'[ "$1" != show ] || echo {pid}')
                self.assertNotIn("next boot", self.run_it())

    def test_scripts_without_the_program_install_nothing(self):
        os.remove(os.path.join(self.guest.installed, NAME))
        self.assertIn("came without", self.run_it())
        self.assertEqual(self.guest.lines("systemctl") + self.guest.lines("udevadm"), [])
        self.assertFalse(os.path.exists(self.guest.path(f"etc/systemd/system/{NAME}.service")))
        self.assertIsNone(self.account())

    def test_scripts_without_the_program_retire_an_earlier_service(self):
        os.remove(os.path.join(self.guest.installed, NAME))
        unit_file = self.guest.path(f"etc/systemd/system/{NAME}.service")
        rule_file = self.guest.path(f"etc/udev/rules.d/71-{NAME}.rules")
        write(unit_file, "[Unit]\n")
        write(rule_file, "SUBSYSTEM==\"virtio-ports\"\n")
        write(self.guest.path(f"dev/virtio-ports/{PORT}"), "")
        self.assertIn("came without", self.run_it())
        self.assertFalse(os.path.exists(unit_file))
        self.assertFalse(os.path.exists(rule_file))
        self.assertIn(f"systemctl stop --no-block {NAME}.service", self.guest.lines("systemctl"))
        self.assertIn("systemctl daemon-reload", self.guest.lines("systemctl"))
        self.assertNotIn(f"systemctl try-restart --no-block {NAME}.service", self.guest.lines("systemctl"))
        self.assertIn("udevadm control --reload", self.guest.lines("udevadm"))
        self.assertIn(f"--attr-match=name={PORT}", self.guest.lines("udevadm trigger")[0])

    def test_whoever_ran_the_setup_with_sudo_is_whom_commands_run_as(self):
        self.assertIn("run as ben", self.run_it(PASSWD + ANA + BEN, SUDO_USER="ben"))
        self.assertEqual(self.account(), "user=ben\n")

    def test_the_only_person_is_found_without_sudo(self):
        for variables in ({}, {"SUDO_USER": "root"}):
            with self.subTest(variables):
                self.run_it(PASSWD + ANA + GUEST_ONLY, **variables)
                self.assertEqual(self.account(), "user=ana\n")
                os.remove(self.guest.path("etc/nvfwd/account.conf"))

    def test_nobody_is_guessed(self):
        for people in ("", ANA + BEN, ANA.replace("ana", "a na"), ANA.replace("ana", "zoë")):
            with self.subTest(people):
                self.assertIn("only run with --admin", self.run_it(PASSWD + people))
                self.assertIsNone(self.account())

    def test_a_name_that_is_there_stays(self):
        write(self.guest.path("etc/nvfwd/account.conf"), "user=ben\n")
        self.run_it(SUDO_USER="ana")
        self.assertEqual(self.account(), "user=ben\n")
        write(self.guest.path("etc/nvfwd/account.conf"), "# mine\nuser=\n")
        self.run_it(SUDO_USER="ana")
        self.assertEqual(self.account(), "# mine\nuser=ana\n")


class EveryRoute(unittest.TestCase):
    def folder(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        return folder.name

    def assert_installed(self, root):
        self.assertTrue(os.access(os.path.join(root, f"usr/lib/nvfwd/{NAME}"), os.X_OK))
        for name in (f"etc/systemd/system/{NAME}.service", f"etc/udev/rules.d/71-{NAME}.rules"):
            self.assertTrue(os.path.exists(os.path.join(root, name)), name)

    def test_a_linux_set_up_by_hand_has_it_after_its_labels(self):
        for release in ("fedora", "debian", "cachyos", "tumbleweed"):
            with self.subTest(release):
                guest = OwnGuest(self.folder(), release)
                guest.fake("udevadm", "exit 0")
                write(os.path.join(guest.root, "sys/fs/selinux/enforce"), "1\n")
                write(os.path.join(guest.image, "setup", NAME), "#!/bin/sh\n", True)
                write(os.path.join(guest.root, "etc/passwd"), PASSWD + ANA)
                result = guest.run()
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assert_installed(guest.root)
                calls = [line.split()[0] for line in guest.lines("")]
                self.assertLess(calls.index("restorecon"), calls.index("udevadm"))

    def test_a_setup_goes_on_when_it_fails(self):
        guest = OwnGuest(self.folder())
        guest.fake("udevadm", "exit 1")
        write(os.path.join(guest.image, "setup", NAME), "#!/bin/sh\n", True)
        write(os.path.join(guest.root, "etc/passwd"), PASSWD + ANA)
        result = guest.run()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("won't reach this guest", result.stdout)
        self.assertTrue(guest.exists("var/lib/nvfwd/own-setup-done"))

    def refreshed(self, prepare):
        guest = Root(self.folder())
        guest.fake("udevadm", "exit 0")
        write(os.path.join(guest.image, "setup", NAME), "#!/bin/sh\necho new\n", True)
        write(guest.path("etc/passwd"), PASSWD + ANA)
        prepare(guest)
        result = guest.run("--if-changed")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assert_installed(guest.root)
        self.assertIn("echo new", guest.read(f"usr/lib/nvfwd/{NAME}"))
        return guest

    def test_an_image_brings_it_to_a_guest_without_it_and_replaces_an_older_one(self):
        def own(guest):
            write(guest.path("etc/nvfwd/own-install.conf"), "family=arch\nlibraries=/usr/lib\n")

        def amd(guest):
            own(guest)
            write(guest.path("etc/systemd/system/nvfwd-amd.service"), "old\n")

        def older(guest):
            own(guest)
            write(os.path.join(guest.installed, NAME), "#!/bin/sh\necho old\n", True)

        for prepare in (lambda guest: None, own, amd, older):
            self.refreshed(prepare)

    def test_only_a_new_program_is_an_image_to_refresh_from_too(self):
        guest = self.refreshed(lambda guest: None)
        self.assertEqual(guest.run("--if-changed").returncode, 3)
        write(os.path.join(guest.image, "setup", NAME), "#!/bin/sh\necho newer\n", True)
        self.assertEqual(guest.run("--if-changed").returncode, 0)
        self.assertIn("echo newer", guest.read(f"usr/lib/nvfwd/{NAME}"))

    def test_the_first_boot_of_ubuntus_install_sets_it_up(self):
        with open(os.path.join(GUEST, "first-boot.sh")) as f:
            steps = f.read().split("\ninstall_packages\n")[1].splitlines()
        self.assertLess(steps.index("enable_services"), steps.index("install_exec_agent"))
        self.assertLess(steps.index("install_exec_agent"), steps.index('touch "$done_marker"'))

    def test_refreshing_from_an_image_without_the_program_removes_the_old_one_and_retires_the_service(self):
        def own(guest):
            write(guest.path("etc/nvfwd/own-install.conf"), "family=arch\nlibraries=/usr/lib\n")

        def ubuntu_matching_scripts(guest):
            with open(os.path.join(GUEST, "check.sh")) as src:
                write(os.path.join(guest.installed, "check.sh"), src.read(), True)

        for label, prepare in (
            ("ubuntu", lambda guest: None),
            ("ubuntu-matching-scripts", ubuntu_matching_scripts),
            ("own", own),
        ):
            with self.subTest(label):
                guest = Root(self.folder())
                guest.fake("udevadm", "exit 0")
                write(os.path.join(guest.installed, NAME), "#!/bin/sh\necho old\n", True)
                unit_file = guest.path(f"etc/systemd/system/{NAME}.service")
                rule_file = guest.path(f"etc/udev/rules.d/71-{NAME}.rules")
                write(unit_file, "[Unit]\n")
                write(rule_file, "SUBSYSTEM==\"virtio-ports\"\n")
                write(guest.path(f"dev/virtio-ports/{PORT}"), "")
                write(guest.path("etc/passwd"), PASSWD + ANA)
                prepare(guest)

                result = guest.run("--if-changed")
                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                self.assertFalse(os.path.exists(os.path.join(guest.installed, NAME)))
                self.assertFalse(os.path.exists(unit_file))
                self.assertFalse(os.path.exists(rule_file))
                self.assertIn(f"systemctl stop --no-block {NAME}.service", guest.lines("systemctl"))
                self.assertNotIn(f"systemctl try-restart --no-block {NAME}.service", guest.lines("systemctl"))
                self.assertIn("udevadm control --reload", guest.lines("udevadm"))


if __name__ == "__main__":
    unittest.main()
