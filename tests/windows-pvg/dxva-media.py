# SPDX-License-Identifier: MIT
"""Make a 4K VP9 test and local WebM and MP4 files from the same indexed clips as d3d11vdec."""
from pathlib import Path
import struct
import subprocess
import sys


def make_vp9(ffmpeg, root):
    ivf = subprocess.check_output([
        ffmpeg, "-v", "error", "-f", "lavfi", "-i", "testsrc2=size=3840x2160:rate=60",
        "-frames:v", "120", "-c:v", "libvpx-vp9", "-threads", "3", "-tile-columns", "2",
        "-row-mt", "1", "-deadline", "realtime", "-cpu-used", "8", "-lag-in-frames", "0",
        "-b:v", "12M", "-g", "60", "-f", "ivf", "-",
    ])
    data = bytearray()
    lines = []
    pos = 32
    assert ivf[:4] == b"DKIF" and ivf[8:12] == b"VP90"
    while pos < len(ivf):
        size, pts = struct.unpack_from("<IQ", ivf, pos)
        pos += 12
        lines.append(f"{len(data)} {size} {pts}\n")
        data.extend(ivf[pos:pos + size])
        pos += size
    assert pos == len(ivf) and len(lines) == 120
    (root / "vp9_4k60.vp9").write_bytes(data)
    (root / "vp9_4k60.vp9.idx").write_text("".join(lines))


def remux(ffmpeg, root, source, fourcc, width, height):
    data = source.read_bytes()
    lines = Path(str(source) + ".idx").read_text().splitlines()
    ivf = bytearray(struct.pack("<4sHH4sHHIIII", b"DKIF", 0, 32, fourcc, width, height, 60, 1, len(lines), 0))
    for line in lines:
        at, size, pts = map(int, line.split())
        assert at >= 0 and size > 0 and at + size <= len(data)
        ivf.extend(struct.pack("<IQ", size, pts))
        ivf.extend(data[at:at + size])
    name = source.suffix[1:]
    subprocess.run([
        ffmpeg, "-v", "error", "-y", "-threads", "1", "-f", "ivf", "-i", "-",
        "-c:v", "copy", "-movflags", "+faststart", root / (name + ".mp4"),
        "-c:v", "copy", root / (name + ".webm"),
    ], input=ivf, check=True)
    (root / (name + ".html")).write_text(f'''<!doctype html>
<meta charset=utf-8><title>DXVA-{name}</title>
<video id="clip" src="{name}.webm" muted autoplay playsinline width=960 controls></video>
<script>
const video = document.getElementById("clip");
setInterval(() => {{
  const q = video.getVideoPlaybackQuality();
  document.title = "DXVA-{name} " + (video.error ? video.error.message :
    video.currentTime.toFixed(2) + "s " + q.totalVideoFrames + " frames " + q.droppedVideoFrames + " dropped");
}}, 250);
</script>
''')


if __name__ == "__main__":
    ffmpeg, samples, root = sys.argv[1], Path(sys.argv[2]), Path(sys.argv[3])
    make_vp9(ffmpeg, root)
    remux(ffmpeg, root, samples / "vp9_720p60.vp9", b"VP90", 1280, 720)
    remux(ffmpeg, root, samples / "av1_4k60.av1", b"AV01", 3840, 2160)
