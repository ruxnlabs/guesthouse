# SPDX-License-Identifier: MIT
"""Run which kind of pipeline a program gets, with and without RUXN_LEAVE_OUT_GEO_TESS, on the CPU.

python3 left-out.py DXMT OUT: the patched DXMT source. Its own choice of the pipeline is compiled with stand-ins for the
kinds of pipelines, and its own lines of PreDraw say what a draw with the left out one does."""
from pathlib import Path
import os
import subprocess
import sys

dxmt, out = map(Path, sys.argv[1:3])
out.mkdir(parents=True, exist_ok=True)
here = Path(__file__).resolve().parent

def cut(source, begin, end):
    text = (dxmt / 'src/d3d12' / source).read_text()
    start = text.index(begin)
    return text[start:text.index(end, start + len(begin))]

graphics = 'd3d12_pipeline_graphics.cpp'
(out / 'choice.inc').write_text(cut(graphics, '// For the laboratory, with RUXN_LEAVE_OUT_GEO_TESS=1', '\n#endif\n') + '\n'
                                + cut(graphics, 'HRESULT\nCreateGraphicsPipelineState(', '\n} // namespace').rstrip())
(out / 'pass.inc').write_text(cut(graphics, '  WMT::RenderPipelineState\n  ForPass(', '\npublic:'))
(out / 'predraw.inc').write_text(cut('d3d12_command_list.cpp', '    if (dirty_state_.test(DirtyState::GraphicsPipelineState)) {\n      auto &pass',
                                     '      auto &cmd_setpso'))
subprocess.run([os.environ.get('HOST_CXX', 'clang++'), '-std=c++20', '-Wall', '-Wextra', '-Werror', '-DDXMT_PVG',
                '-fsanitize=address,undefined', '-I', out, here / 'left_out_test.cpp', '-o', out / 'left_out'], check=True)
bad = 0
for value in (None, '0', '1', '11'):
    env = {k: v for k, v in os.environ.items() if k != 'RUXN_LEAVE_OUT_GEO_TESS'}
    if value is not None:
        env['RUXN_LEAVE_OUT_GEO_TESS'] = value
    bad |= subprocess.run([(out / 'left_out').resolve(), 'on' if value == '1' else 'off'], env=env, timeout=30).returncode
print('left_out_test:', 'FAIL' if bad else 'PASS')
sys.exit(bad)
