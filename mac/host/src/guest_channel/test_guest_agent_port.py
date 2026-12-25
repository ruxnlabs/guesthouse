#!/usr/bin/env python3
# SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
"""Run with python3 -m unittest discover -s mac/host/src/guest_channel -p 'test_*.py'.

Guests may expose a virtio-serial name, a native bus port or both."""
from pathlib import Path
import runpy
import unittest
from unittest.mock import patch

HELPER = runpy.run_path(str(Path(__file__).with_name("guesthouse-guest-agent.py")))


class PortTests(unittest.TestCase):
    def test_agent_prefers_virtio_then_the_current_bus_then_the_legacy_bus(self):
        port_path = HELPER["port_path"]
        virtio = "/dev/virtio-ports/com.ruxn.guesthouse.agent"
        bus, legacy = "/dev/guesthouse/agent", "/dev/kosm/agent"
        present = set()
        with patch("os.path.exists", side_effect=present.__contains__):
            self.assertEqual(port_path(), virtio)
            present.add(legacy)
            self.assertEqual(port_path(), legacy)
            present.add(bus)
            self.assertEqual(port_path(), bus)
            present.add(virtio)
            self.assertEqual(port_path(), virtio)

    def test_a_client_that_left_before_its_answer_does_not_close_the_port(self):
        class Port:
            def __init__(self):
                self.reads = [b'{"op":"hello"}\n{"op":"hello"}\n', b"", b'{"op":"hello"}\n', b""]
                self.said = []
                self.gone = True

            def read(self, _size):
                return self.reads.pop(0)

            def write(self, data):
                if self.gone:
                    self.gone = False
                    raise BrokenPipeError
                self.said.append(data)

        serve = HELPER["serve"]
        port = Port()
        here = iter([True, False])
        with patch.dict(serve.__globals__, {"port_path": lambda: "/" if next(here) else "/absent/port"}):
            serve(port, HELPER["Drops"]())
        self.assertEqual(len(port.said), 1, "the next client is answered, once")


if __name__ == "__main__":
    unittest.main()
