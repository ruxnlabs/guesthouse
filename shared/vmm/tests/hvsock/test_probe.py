# SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
"""Exercise the host probe without a guest or a VMM."""

import hashlib
import socket
import tempfile
import unittest
from concurrent.futures import ThreadPoolExecutor

import probe


class ProbeTest(unittest.TestCase):
    def test_sender_waits_for_the_whole_echo_and_digest_before_fin(self):
        with tempfile.TemporaryDirectory() as directory, socket.socket(socket.AF_UNIX) as server:
            path = directory + "/echo.sock"
            server.bind(path)
            server.listen()
            server.settimeout(2)
            with ThreadPoolExecutor(1) as pool:
                client = pool.submit(probe.probe, path, 79)
                with server.accept()[0] as peer:
                    peer.settimeout(2)
                    size = int.from_bytes(peer.recv(4, socket.MSG_WAITALL), "little")
                    self.assertEqual(size, 79)
                    data = peer.recv(size, socket.MSG_WAITALL)
                    self.assertEqual(len(data), size)
                    peer.sendall(data + hashlib.sha256(data).digest()[:-1])
                    peer.settimeout(0.1)
                    with self.assertRaises(TimeoutError):
                        peer.recv(1)
                    peer.sendall(hashlib.sha256(data).digest()[-1:])
                    peer.settimeout(2)
                    self.assertEqual(peer.recv(1), b"")
                client.result()
