# SPDX-License-Identifier: MIT
"""Compare the decoder escape's NV12 with a software decode, one frame at a time."""
import ctypes as c
import io
from pathlib import Path
import runpy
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


def av1_grid(lib, fd, path, ffmpeg):
    width, height = 7680, 4320
    subprocess.run([ffmpeg, "-nostdin", "-loglevel", "error", "-f", "lavfi", "-i",
                    f"testsrc2=s={width}x{height}:r=1", "-frames:v", "1", "-c:v", "libaom-av1",
                    "-threads", "2", "-cpu-used", "8", "-tiles", "2x2", "-crf", "38", "-aom-params",
                    "enable-restoration=0:enable-cdef=0:enable-intrabc=0:enable-palette=0",
                    "-f", "obu", path], check=True)
    data = path.read_bytes()
    Path(str(path) + ".idx").write_text(f"0 {len(data)} 0\n")
    index = runpy.run_path(str(Path(__file__).with_name("av1-index.py")))
    seq = {}
    for _, end, offset, frame in index["trace"](ffmpeg, path, width, height):
        if frame["obu_type"] == 1:
            seq = frame
        if frame["obu_type"] == 6:
            break
    else:
        raise ValueError("Expected an AV1 frame OBU")
    assert frame["frame_type"] == 0 and not frame["tile_start_and_end_present_flag"]
    pp = index["picture"](seq, frame, 0, [255] * 8, width, height, grid=True)
    tiles = bytearray()
    for i in range(4):
        size = end - offset
        if i < 3:
            n = frame["tile_size_bytes_minus1"] + 1
            size = 1 + int.from_bytes(data[offset:offset+n], "little")
            offset += n
        assert 0 < size <= end - offset
        tiles.extend(struct.pack("<IIHHHBB", offset, size, i // 2, i % 2, 0, 255, 0))
        offset += size

    output = c.create_string_buffer(width * height * 3 // 2)
    assert lib.begin(fd, 4, width, height)
    assert lib.av1(bytes(pp), bytes(tiles), 4, data, len(data), output)
    assert lib.finish()
    reference = av.CodecContext.create("libdav1d", "r")
    reference.thread_count = 1
    (expected,) = reference.decode(av.Packet(data)) + reference.decode(None)
    assert output.raw == expected.to_ndarray(format="nv12").tobytes()
    print("AV1 7680x4320, four uniform tiles, identical to libdav1d")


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
                if sys.argv[2] == "--av1-grid":
                    av1_grid(lib, port.fileno(), Path(tmp) / "grid.av1", sys.argv[3])
                    sys.exit(0)
                args = lib, port.fileno(), source, int(sys.argv[3]), int(sys.argv[4]), hashes
                if len(sys.argv) > 5:
                    av1(*args, Path(sys.argv[5]))
                else:
                    vp9(*args)
                (root / (source.name + ".hashes")).write_text(hashes.getvalue())
        finally:
            helper.terminate()
            helper.wait(timeout=5)
