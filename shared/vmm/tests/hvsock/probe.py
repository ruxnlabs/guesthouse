# SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
"""The Linux end of the Windows AF_HYPERV echo test."""

import argparse
import hashlib
import os
import socket
import time
from concurrent.futures import ThreadPoolExecutor

MIB = 1 << 20


def probe(path, size):
    data = os.urandom(size)
    expected = hashlib.sha256(data).digest()
    echo = hashlib.sha256()
    guest = bytearray()
    remaining = size
    # The guest echoes as it reads. A single thread could fill both rings.
    with ThreadPoolExecutor(max_workers=1) as writer, socket.socket(socket.AF_UNIX) as peer:
        peer.settimeout(30)
        peer.connect(path)
        print(f"Connected to {path}", flush=True)
        start = time.monotonic()
        peer.sendall(size.to_bytes(4, "little"))
        sent = writer.submit(peer.sendall, data)
        while remaining or len(guest) < len(expected):
            chunk = peer.recv(128 * 1024)
            if not chunk:
                raise ValueError("incomplete echo or missing guest digest")
            n = min(len(chunk), remaining)
            echo.update(chunk[:n])
            remaining -= n
            guest.extend(chunk[n:])
            if len(guest) > len(expected):
                raise ValueError("extra data after the guest digest")
        sent.result()
        if echo.digest() != expected or guest != expected:
            raise ValueError("SHA-256 mismatch")
        # A Windows close can discard queued sends if the peer has already
        # half-closed. Acknowledge only after checking the whole reply.
        peer.shutdown(socket.SHUT_WR)
        if peer.recv(1):
            raise ValueError("extra data after the guest digest")
        elapsed = time.monotonic() - start
    print(f"{size} bytes each way, {size / MIB / elapsed:.2f} MiB/s each way, SHA-256 {expected.hex()}")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("socket")
    parser.add_argument("--bytes", type=int, default=100 * MIB)
    parser.add_argument("--count", type=int, default=1)
    args = parser.parse_args()
    if not 1 <= args.bytes <= 100 * MIB or not 1 <= args.count <= 128:
        parser.error("use 1 to 104857600 bytes and 1 to 128 connections")
    for _ in range(args.count):
        probe(args.socket, args.bytes)
