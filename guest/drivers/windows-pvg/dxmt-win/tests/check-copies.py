# SPDX-License-Identifier: MIT
"""Run the command list's texture copies on the CPU.

python3 check-copies.py DXMT HEADERS OUT: the patched DXMT source, and the folder
with d3d12.h that airconv-build.sh ROOT airconv_mac makes (.tools/airconv-mac/directx)."""
from pathlib import Path
import os
import subprocess
import sys

dxmt, headers, out = map(Path, sys.argv[1:4])
out.mkdir(parents=True, exist_ok=True)

def cut(source, begin, end):
    text = (dxmt / 'src/d3d12' / source).read_text()
    start = text.index(begin)
    return text[start:text.index(end, start)]

(out / 'copies.inc').write_text(cut('d3d12_command_list.cpp', '  // While CopyResource copies part by part:',
                                    '  void STDMETHODCALLTYPE CopyTiles('))
(out / 'extents.inc').write_text(cut('d3d12_resource_helper.cpp', 'D3D12_BOX\nGetResourceExtent(',
                                     'bool\nIsD3D12BoxInBounds('))
src = dxmt / 'src'
subprocess.run([os.environ.get('HOST_CXX', '/usr/bin/clang++'), '-std=c++20', '-w', '-DDXMT_PAGE_SIZE=4096',
                '-fsanitize=address,undefined', '-fno-sanitize-recover=all', '-Wl,-dead_strip',
                *('-I%s' % d for d in (src / 'dxmt', src / 'winemetal', src / 'util', src, dxmt / 'include',
                                       dxmt / 'include/native/windows', headers, dxmt / 'libs', out)),
                Path(__file__).with_name('copy_test.cpp'), '-o', out / 'copy-test'], check=True)
sys.exit(subprocess.run([(out / 'copy-test').resolve()], timeout=60).returncode)
