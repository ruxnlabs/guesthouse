# SPDX-License-Identifier: MIT
"""Construct short-slice buffers from the NAL units of a reproducible test stream."""
import ctypes as c
from fractions import Fraction
from pathlib import Path
import re
import socket
import struct
import subprocess
import sys
import tempfile

import av
import numpy as np


def packets(name, width, height):
    enc = av.CodecContext.create("libx264" if name == "h264" else "libx265", "w")
    enc.width, enc.height = width, height
    enc.time_base, enc.pix_fmt, enc.thread_count = Fraction(1, 30), "yuv420p", 1
    settings = ({"x264-params": "ref=4:bframes=3:slices=2:scenecut=0:keyint=45"} if name == "h264" else
                {"x265-params": "pools=none:frame-threads=1:log-level=error:scenecut=0:keyint=45"})
    enc.options = {"preset": "medium", **settings}
    yy, xx = np.indices((height * 3 // 2, width))
    for i in range(60):
        buf = ((xx//9 + yy//17 + i*2 + ((xx-i*3)**2 + yy**2 < 3600)*75) % 225 + 16).astype(np.uint8)
        pic = av.VideoFrame.from_ndarray(buf, format=enc.pix_fmt)
        pic.pts = i
        yield from enc.encode(pic)
    yield from enc.encode(None)


def check(lib, fd, name):
    width, height = 320, 192
    stream = list(packets(name, width, height))
    ref = av.CodecContext.create(name, "r")
    ref.thread_count = 1
    original = [f for p in stream for f in ref.decode(p)] + ref.decode(None)
    assert len(original) == len(stream) == 60
    assert lib.begin(fd, 1 if name == "h264" else 2, width, height)
    frame = c.create_string_buffer(width * height * 3 // 2)
    for i, packet in enumerate(stream):
        data = bytearray()
        ctrl = bytearray()
        units = re.split(b"\x00\x00\x00?\x01", bytes(packet))
        last = 0
        for nal in units:
            if not nal or ((nal[0] & 31) not in (1, 5) if name == "h264" else (nal[0] >> 1) > 31):
                continue
            at = len(data)
            data.extend(b"\x00\x00\x01" + nal)
            last = len(data) - at
            ctrl.extend(struct.pack("<IIH", at, last, 0))
        assert ctrl
        extra = -len(data) % 128
        struct.pack_into("<I", ctrl, len(ctrl)-6, last + extra)
        data.extend(bytes(extra))
        assert getattr(lib, name)(bytes(ctrl), len(ctrl)//10, bytes(data), len(data), frame), i
        assert frame.raw == original[packet.pts].to_ndarray(format="nv12").tobytes(), (i, packet.pts)
    assert lib.finish()
    print(name, len(stream), "pictures identical to", ref.name)


if __name__ == "__main__":
    root = Path(sys.argv[1])
    lib = c.CDLL(str(root / "dxva-host.dylib"))
    with tempfile.TemporaryDirectory(dir="/tmp") as tmp, socket.socket(socket.AF_UNIX) as server:
        endpoint = str(Path(tmp) / "video")
        server.bind(endpoint)
        server.listen(1)
        server.settimeout(5)
        helper = subprocess.Popen([root / "guesthouse-vdec", "--socket", endpoint])
        try:
            with server.accept()[0] as port:
                check(lib, port.fileno(), sys.argv[2])
        finally:
            helper.terminate()
            helper.wait(timeout=5)
