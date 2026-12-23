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


def headers(ffmpeg, stream):
    result = subprocess.run([ffmpeg, "-nostdin", "-hide_banner", "-nostats", "-threads", "1",
                             "-f", "hevc", "-i", "-", "-c:v", "copy", "-bsf:v", "trace_headers",
                             "-f", "null", "-"], input=b"".join(map(bytes, stream)), capture_output=True, check=True)
    records = []
    for line in result.stderr.decode().splitlines():
        if "Slice Segment Header" in line:
            records.append({})
        elif records and " = " in line and "trace_headers" in line:
            _, _, _, at, field, *rest = line.split()
            records[-1].setdefault(field, (int(at), int(rest[-1])))
    assert len(records) == len(stream)
    return records


def use_sps(nal, fields, refs):
    # Express the same short-term reference set by index instead of in
    # the slice. The driver's only source for it is now the DXVA list.
    if "short_term_ref_pic_set_sps_flag" not in fields:
        return nal
    start, flag = fields["short_term_ref_pic_set_sps_flag"]
    assert not flag
    end = fields["slice_temporal_mvp_enabled_flag"][0]
    alignment = fields["alignment_bit_equal_to_one"][0]
    i = 0
    for side, label in enumerate(("negative", "positive")):
        distance = 0
        for j in range(fields[f"num_{label}_pics"][1]):
            distance += fields[f"delta_poc_s{side}_minus1[{j}]"][1] + 1
            assert i < 15
            refs[i] = distance if side else -distance
            refs[i+15] = fields[f"used_by_curr_pic_s{side}_flag[{j}]"][1]
            i += 1
    plain = nal.replace(b"\x00\x00\x03", b"\x00\x00")
    header = "".join(f"{n:08b}" for n in plain[:alignment//8+1])
    header = header[:start] + "1" + header[end:alignment+1]
    header += "0" * (-len(header) % 8)
    data = int(header, 2).to_bytes(len(header)//8, "big") + plain[alignment//8+1:]
    out = bytearray()
    for b in data:
        if b <= 3 and out[-2:] == b"\x00\x00":
            out.append(3)
        out.append(b)
    return bytes(out)


def check(lib, fd, name, ffmpeg=None):
    width, height = 320, 192
    stream = list(packets(name, width, height))
    fields = headers(ffmpeg, stream) if ffmpeg else None
    ref = av.CodecContext.create(name, "r")
    ref.thread_count = 1
    original = [f for p in stream for f in ref.decode(p)] + ref.decode(None)
    assert len(original) == len(stream) == 60
    assert lib.begin(fd, 1 if name == "h264" else 2, width, height)
    frame = c.create_string_buffer(width * height * 3 // 2)
    params = c.create_string_buffer(4096)
    lib.reference_hash.restype = c.c_uint64
    stream_bytes = bytearray()
    index = bytearray(struct.pack("<4sIII", b"DXN1", width, height, 1 if name == "h264" else 2))
    hashes = []
    for i, packet in enumerate(stream):
        data = bytearray()
        ctrl = bytearray()
        units = re.split(b"\x00\x00\x00?\x01", bytes(packet))
        refs = (c.c_int32 * 30)() if fields else None
        last = 0
        for nal in units:
            if not nal or ((nal[0] & 31) not in (1, 5) if name == "h264" else (nal[0] >> 1) > 31):
                continue
            if fields:
                nal = use_sps(nal, fields[i], refs)
            at = len(data)
            data.extend(b"\x00\x00\x01" + nal)
            last = len(data) - at
            ctrl.extend(struct.pack("<IIH", at, last, 0))
        assert ctrl
        extra = -len(data) % 128
        struct.pack_into("<I", ctrl, len(ctrl)-6, last + extra)
        data.extend(bytes(extra))
        args = bytes(ctrl), len(ctrl)//10, bytes(data), len(data), frame, params
        pp_size = lib.h264(*args) if name == "h264" else lib.hevc(*args, refs)
        assert 0 < pp_size <= len(params), i
        ref_frame = original[packet.pts].to_ndarray(format="nv12").tobytes()
        assert frame.raw == ref_frame, (i, packet.pts)
        hashes.append(f"{lib.reference_hash(ref_frame, len(ref_frame)):016x}\n")
        index.extend(struct.pack("<IIII", len(stream_bytes), len(data), pp_size, len(ctrl)))
        index.extend(params.raw[:pp_size])
        index.extend(ctrl)
        stream_bytes.extend(data)
    assert lib.finish()
    base = name + ("-sps" if fields else "") + ".nal"
    (root / base).write_bytes(stream_bytes)
    (root / (base + ".dxva")).write_bytes(index)
    (root / (base + ".hashes")).write_text("".join(hashes))
    print(name, "with SPS reference sets" if fields else "short slices", len(stream), "pictures identical to", ref.name)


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
                if sys.argv[2] == "hevc" and len(sys.argv) > 3:
                    check(lib, port.fileno(), sys.argv[2], sys.argv[3])
        finally:
            helper.terminate()
            helper.wait(timeout=5)
