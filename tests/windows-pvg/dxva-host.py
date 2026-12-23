# SPDX-License-Identifier: MIT
"""Compare the decoder escape's NV12 with a software decode, one frame at a time."""
import ctypes as c
import io
from pathlib import Path
import socket
import struct
import subprocess
import sys
import tempfile

import av


def compare(lib, hashes, frame, expected, count):
    nv12 = expected.to_ndarray(format="nv12").tobytes()
    assert frame.raw == nv12, count
    print(f"{lib.reference_hash(nv12, len(nv12)):016x}", file=hashes)


def vp9(lib, fd, path, width, height, hashes):
    reference = av.CodecContext.create("libvpx-vp9", "r")
    reference.thread_count = 1
    frame = c.create_string_buffer(width * height * 3 // 2)
    stream = path.read_bytes()
    count = 0
    for line in Path(str(path) + ".idx").read_text().splitlines():
        pos, size, _ = map(int, line.split())
        unit = stream[pos:pos + size]
        (expected,) = reference.decode(av.Packet(unit))
        if count == 0:
            if len(unit) <= 60 * 1024:
                assert lib.owners(fd, width, height, unit, len(unit), frame)
                assert frame.raw == expected.to_ndarray(format="nv12").tobytes()
                print("16 sessions, a rejected picture, partial upload and unread replies passed")
            assert lib.begin(fd, 3, width, height)
        # Count padding in the same way as a short-slice submission.
        padded = unit + bytes(-size % 128)
        assert lib.vp9(padded, len(padded), frame), count
        compare(lib, hashes, frame, expected, count)
        count += 1
    assert lib.finish()
    print(path.name, count, "pictures identical to", reference.name)


def av1(lib, fd, path, width, height, hashes, index):
    reference = av.CodecContext.create("libdav1d", "r")
    reference.thread_count = 1
    stream = path.read_bytes()
    assert lib.begin(fd, 4, width, height)
    records = index.read_bytes()
    assert records[:12] == b"DXA1" + struct.pack("<II", width, height)
    frames = [c.create_string_buffer(width * height * 3 // 2) for _ in range(16)]

    def decoded():
        for at in range(12, len(records), 920):
            offset, size = struct.unpack_from("<II", records, at)
            params = records[at+8:at+920]
            index = params[16]
            if size:
                tile = struct.pack("<IIHHHBB", 0, size, 0, 0, 0, 255, 0)
                data = stream[offset:offset+size]
                assert len(params) == 912 and len(data) == size
                assert lib.av1(params, tile, 1, data, size, frames[index]), (at-12)//920
                if not params[284] & 4:
                    continue
            yield frames[index]

    def original():
        for line in Path(str(path) + ".idx").read_text().splitlines():
            pos, size, _ = map(int, line.split())
            yield from reference.decode(av.Packet(stream[pos:pos + size]))
        yield from reference.decode(None)

    count = 0
    for actual, expected in zip(decoded(), original(), strict=True):
        compare(lib, hashes, actual, expected, count)
        count += 1
    assert lib.finish()
    print(path.name, count, "pictures identical to", reference.name)


if __name__ == "__main__":
    root, source = map(Path, sys.argv[1:3])
    lib = c.CDLL(str(root / "dxva-host.dylib"))
    lib.reference_hash.restype = c.c_uint64
    with tempfile.TemporaryDirectory(dir="/tmp") as tmp, socket.socket(socket.AF_UNIX) as server:
        endpoint = str(Path(tmp) / "video")
        server.bind(endpoint)
        server.listen(1)
        server.settimeout(5)
        helper = subprocess.Popen([root / "guesthouse-vdec", "--socket", endpoint])
        try:
            with server.accept()[0] as port, io.StringIO() as hashes:
                args = lib, port.fileno(), source, int(sys.argv[3]), int(sys.argv[4]), hashes
                if len(sys.argv) > 5:
                    av1(*args, Path(sys.argv[5]))
                else:
                    vp9(*args)
                (root / (source.name + ".hashes")).write_text(hashes.getvalue())
        finally:
            helper.terminate()
            helper.wait(timeout=5)
