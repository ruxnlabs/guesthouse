# SPDX-License-Identifier: MIT
"""Compare the decoder escape's NV12 with a software decode, one frame at a time."""
import ctypes as c
from pathlib import Path
import socket
import subprocess
import sys
import tempfile

import av


def compare(lib, fd, path, width, height):
    reference = av.CodecContext.create("libvpx-vp9", "r")
    reference.thread_count = 1
    assert lib.begin(fd, 3, width, height)
    frame = c.create_string_buffer(width * height * 3 // 2)
    stream = path.read_bytes()
    count = 0
    for line in Path(str(path) + ".idx").read_text().splitlines():
        pos, size, _ = map(int, line.split())
        unit = stream[pos:pos + size]
        (expected,) = reference.decode(av.Packet(unit))
        # Count padding in the same way as a short-slice submission.
        padded = unit + bytes(-size % 128)
        assert lib.vp9(padded, len(padded), frame), count
        assert frame.raw == expected.to_ndarray(format="nv12").tobytes(), count
        count += 1
    assert lib.finish()
    print(path.name, count, "pictures identical to", reference.name)


if __name__ == "__main__":
    root, source = map(Path, sys.argv[1:3])
    lib = c.CDLL(str(root / "dxva-host.dylib"))
    with tempfile.TemporaryDirectory(dir="/tmp") as tmp, socket.socket(socket.AF_UNIX) as server:
        endpoint = str(Path(tmp) / "video")
        server.bind(endpoint)
        server.listen(1)
        server.settimeout(5)
        helper = subprocess.Popen([root / "guesthouse-vdec", "--socket", endpoint])
        try:
            with server.accept()[0] as port:
                compare(lib, port.fileno(), source, int(sys.argv[3]), int(sys.argv[4]))
        finally:
            helper.terminate()
            helper.wait(timeout=5)
