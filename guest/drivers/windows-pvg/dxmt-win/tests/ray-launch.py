# SPDX-License-Identifier: MIT
"""Choose the kernels of random command lists on the CPU, with the driver's own
code and its helpers. usage: ray-launch.py TOOLS OUT [DXMT], after airconv-build.sh
llvm_mac; with DXMT, its patched source, the code there is run as well"""
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
import os
import subprocess
import sys

tools, out = map(Path, sys.argv[1:3])
here = Path(__file__).resolve().parent
out.mkdir(parents=True, exist_ok=True)
cxx = [os.environ.get('HOST_CXX', '/usr/bin/clang++'), '-O1', '-Wall', '-Wextra', '-Werror', '-Wno-override-module',
       '-fsanitize=address,undefined']


def helper(name, buffers, run):
    """A helper kernel as a function of the host."""
    path = here.parent / 'helpers' / (name + '.ll')
    subprocess.run([tools / 'llvm15-mac/bin/llvm-as', path, '-o', out / (name + '.bc')], check=True)
    text = path.read_text()
    args = ', '.join(f'{t}* %b{i}' for i, t in enumerate(buffers))
    return text[text.index('define void'):text.index('\n!11 =')].replace(' addrspace(1)', '') + f"""
define void @{run}({args}, i32 %i) {{
  %v = insertelement <3 x i32> zeroinitializer, i32 %i, i32 0
  call void @{name}({args}, <3 x i32> %v)
  ret void
}}
"""


def cut(text, start, end, more=''):
    i = text.index(start)
    return text[i:text.index(end, i)] + more


tests = {}  # their compiler calls
(out / 'ray-ask.ll').write_text(helper('dxmt_ray_ask', ('i64', 'i32'), 'run_ray_ask'))
tests['ray-launch'] = cxx + ['-std=c++17', here / 'ray_launch_test.cpp', '-x', 'ir', out / 'ray-ask.ll']
if len(sys.argv) > 3:
    dxmt = Path(sys.argv[3]) / 'src'
    source = {n: (dxmt / 'd3d12' / n).read_text() for n in
              ('d3d12_command_list.cpp', 'd3d12_command_queue.cpp', 'd3d12_command_encoder.hpp', 'd3d12_device.hpp', 'd3d12_dxr.hpp')}
    code = source['d3d12_command_encoder.hpp']
    (out / 'ray-types.inc').write_text(
        cut(code, 'enum class EncoderType {', 'struct ClearEncoderData') + cut(code, 'struct RayVariant;', 'struct ResolveEncoderData') +
        cut(source['d3d12_device.hpp'], 'struct RayPipeline {', 'class MTLD3D12ComputePipelineState') +
        cut(source['d3d12_dxr.hpp'], 'using RayKernel', 'bool BuildDXRKernel'))
    code = source['d3d12_command_list.cpp']
    (out / 'ray-list.inc').write_text(
        cut(code, '  uint64_t\n  EncodeRootArgument(', '  bool\n  PreBlit()') +
        cut(code, '  ComputeEncoderData *\n  ExpansionPass(', "  // Once the draws' render pass") +
        cut(code, '  void\n  ExecuteIndirectExpanded(', '    WMTPrimitiveType primitive_type;', '  }\n'))
    (out / 'ray-queue.inc').write_text(cut(source['d3d12_command_queue.cpp'], '  struct CommittingScope {', '#include "d3d12_command_queue_rays.inc"'))
    code = cut(source['d3d12_command_queue.cpp'], '  void STDMETHODCALLTYPE\n  ExecuteCommandLists(', '  void STDMETHODCALLTYPE SetMarker(')
    for first, after in (('Clear', 'Render'), ('Render', 'Blit'), ('Resolve', 'OcclusionQueryResolve')):
        code = code.replace(cut(code, '        case EncoderType::%s: {' % first, '        case EncoderType::%s: {' % after), '')
    code = code.replace(cut(code, '        case EncoderType::OcclusionQueryResolve: {', '        }\n        current = current->next;'), '        default: abort();\n')
    (out / 'ray-execute.inc').write_text(code)
    (out / 'ray-list.ll').write_text(helper('dxmt_ray_ask', ('i64', 'i32'), 'run_ray_ask') +
                                     helper('dxmt_indirect_expand', ('i32',) * 5, 'run_expand'))
    tests['ray-list'] = cxx + ['-std=c++20', '-Wno-unused-parameter', '-Wno-unused-variable', '-Wno-extern-c-compat',
                               '-I', out, '-I', dxmt / 'd3d12', '-I', dxmt / 'winemetal', '-I', dxmt / 'airconv',
                               here / 'ray_list_test.cpp', '-x', 'ir', out / 'ray-list.ll']
    (out / 'queue-thread.inc').write_text(cut(source['d3d12_command_queue.cpp'], '  void\n  CommandBufferWaitingThread()', '  struct CommittingScope {'))
    for san in ('address,undefined', 'thread'):
        tests['queue-slots-' + san.split(',')[0]] = cxx[:-1] + [
            '-fsanitize=' + san, '-std=c++20', '-Wno-unused-value', '-I', out, here / 'queue_slots_test.cpp']


def build(name):
    return subprocess.run(tests[name] + ['-o', out / name]).returncode


with ThreadPoolExecutor(4) as pool:
    if any(pool.map(build, tests)):
        sys.exit('ray-launch: a test was not built')
bad = [t for t in tests if subprocess.run([(out / t).resolve()], timeout=60).returncode]
sys.exit(bool(bad))
