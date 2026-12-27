# SPDX-License-Identifier: MIT
"""Run the two kernels that bound GPU-written dispatch sizes on the CPU.

python3 dispatch-guard.py ROOT OUT [SHADER.dxbc NUMBER], after airconv-build.sh ROOT llvm_mac
and dxmt-win/build.sh ROOT, whose patched DXMT holds the list code that is run as well.
With a dumped shader it also checks the number the log gives it."""
from pathlib import Path
import os
import re
import subprocess
import sys

root, out = map(Path, sys.argv[1:3])
here = Path(__file__).resolve().parent
out.mkdir(parents=True, exist_ok=True)
ir = ''
for name, buffers in (('dxmt_dispatch_guard', 1), ('dxmt_indirect_expand', 5)):
    path = here.parent / 'helpers' / (name + '.ll')
    subprocess.run([root / '.tools/llvm15-mac/bin/llvm-as', path, '-o', out / (name + '.bc')], check=True)
    text = path.read_text()
    body = text[text.index('define void'):text.index('\n!11 =')].replace(' addrspace(1)', '')
    args = ', '.join(f'i32* %b{i}' for i in range(buffers))
    ir += body + f"""
define void @run_{name}({args}, i32 %i) {{
  %v = insertelement <3 x i32> zeroinitializer, i32 %i, i32 0
  call void @{name}({args}, <3 x i32> %v)
  ret void
}}
"""
(out / 'guard.ll').write_text(ir)
for name, extra in (('guard', sys.argv[3:]), ('list', [])):
    subprocess.run([os.environ.get('HOST_CXX', '/usr/bin/clang++'), '-std=c++20', '-Wall', '-Wextra', '-Werror',
                    '-Wno-override-module', '-fsanitize=address,undefined', '-I', root / 'build/dxmt-win/src/src/d3d12',
                    here / f'dispatch_{name}_test.cpp', '-x', 'ir', out / 'guard.ll', '-o', out / name], check=True)
    subprocess.run([(out / name).resolve(), *extra], check=True, timeout=60)
