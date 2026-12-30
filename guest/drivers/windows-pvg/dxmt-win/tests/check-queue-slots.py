#!/usr/bin/env python3
# SPDX-License-Identifier: MIT
"""Check D3D12 command-queue slot locking against patched DXMT sources under ASan+UBSan and TSan.

Usage: python3 check-queue-slots.py DXMT_SRC OUT
"""
import os
import subprocess
import sys
from pathlib import Path

dxmt = Path(sys.argv[1]).resolve()
out = Path(sys.argv[2]).resolve()
here = Path(__file__).resolve().parent
out.mkdir(parents=True, exist_ok=True)

queue_cpp = (dxmt / 'src/d3d12/d3d12_command_queue.cpp').read_text()


def cut(text, start, end):
    i = text.index(start)
    j = text.index(end, i)
    return text[i:j]


(out / 'queue-thread.inc').write_text(
    cut(queue_cpp, '  void\n  CommandBufferWaitingThread()', '  struct CommittingScope {')
)
(out / 'ray-queue.inc').write_text(
    cut(queue_cpp, '  struct CommittingScope {', '#include "d3d12_command_queue_rays.inc"')
)

cxx = os.environ.get('HOST_CXX', '/usr/bin/clang++')
bad = 0
for san in ('address,undefined', 'thread'):
    exe = out / ('queue-slots-' + san.split(',')[0])
    subprocess.run(
        [cxx, '-std=c++20', '-O1', '-g', '-Wall', '-Wextra', '-Werror', '-Wno-unused-value',
         '-fsanitize=' + san, '-I', out, here / 'queue_slots_test.cpp', '-o', exe],
        check=True,
    )
    if subprocess.run([exe], timeout=60).returncode:
        bad = 1
sys.exit(bad)
