# SPDX-License-Identifier: MIT
"""Check that only constant sampling coordinates in query shaders are protected."""
from pathlib import Path
import struct
import subprocess
import sys

tools, out = map(Path, sys.argv[1:])
for name in ['fixed', 'mixed', 'varying']:
    lib = out / (name + '.metallib')
    subprocess.run([tools / 'airconv-mac/bin/airconvtest', out / (name + '.dxil'), lib,
                    'cs_main', out / 'sample.rts'], check=True)
    data = lib.read_bytes()
    start = data.index(b'BC\xc0\xde')
    length = struct.unpack_from('<I', data, start - 8)[0]
    ir = out / (name + '.ll')
    subprocess.run([tools / 'llvm15-mac/bin/llvm-dis', '-o', ir, '-'],
                   input=data[start:start+length], check=True)
    text = ir.read_text()
    assert 'air.sample_texture_2d' in text and 'allocate_intersection_query' in text
    assert ('load volatile <2 x float>' in text) == (name != 'varying'), name
    assert ('store volatile <2 x float>' in text) == (name != 'varying'), name
