# SPDX-License-Identifier: GPL-2.0-or-later
"""Optional integration test using a local QEMU built with the virtual models."""
import contextlib
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import pad
import relay


@unittest.skipUnless(os.getenv("USB_TEST_QEMU") and os.getenv("USB_TEST_BIOS"), "No test QEMU configured")
class Hotplug(unittest.TestCase):
    def test_plug_and_unplug_twice(self):
        with tempfile.TemporaryDirectory() as folder:
            path = Path(folder) / "qmp"
            args = [os.environ["USB_TEST_QEMU"], "-L", os.environ["USB_TEST_BIOS"],
                    "-nodefaults", "-display", "none", "-nic", "none", "-audio", "none",
                    "-accel", "qtest", "-machine", "pc,pit=off", "-device",
                    "qemu-xhci,id=xhci,p2=7,p3=7", "-qmp", f"unix:{path},server=on,wait=off"]
            with subprocess.Popen(args) as process:
                try:
                    for _ in range(100):
                        if path.exists():
                            break
                        time.sleep(.02)
                    monitor = relay.Monitor(dict(pid=process.pid, socket=str(path)))
                    monitor.check([])
                    for _ in range(2):
                        with contextlib.ExitStack() as stack:
                            streams = {k: stack.enter_context(monitor.plug(k))
                                       for k in ("camera", "mic", "pad", "extended")}
                            for kind in ("camera", "mic"):
                                self.assertFalse(relay.demand(streams[kind]))
                            a, b = pad.encode({304, 704}, {0: (123, 0, 255)}, pad.button_map({304, 704}))
                            streams["pad"].sendall(a)
                            streams["extended"].sendall(b)
                        devices = monitor.ask("qom-list", path="/machine/peripheral")
                        self.assertFalse(any(d["name"].startswith("gh-") for d in devices))
                        self.assertFalse(any(d["label"].startswith("gh-") for d in monitor.ask("query-chardev")))
                finally:
                    process.terminate()
                    process.wait(timeout=4)
