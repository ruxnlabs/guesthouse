# SPDX-License-Identifier: MIT
"""Execute the converted query control flow with host callbacks and no GPU."""
from pathlib import Path
import os
import re
import struct
import subprocess
import sys

tools, out = map(Path, sys.argv[1:])
MOCKED = """
declare i32 @mock_get_global_id(i32)
declare %struct._intersection_query_t* @mock_allocate()
declare void @mock_deallocate(%struct._intersection_query_t*)
declare void @mock_reset(%struct._intersection_query_t*, %struct._instance_acceleration_structure_t*)
declare i1 @mock_next(%struct._intersection_query_t*)
declare i32 @mock_get_committed_intersection_type(%struct._intersection_query_t*)
declare i32 @mock_get_candidate_intersection_type(%struct._intersection_query_t*)
declare i32 @mock_get_candidate_instance_id(%struct._intersection_query_t*)
declare float @mock_get_committed_distance(%struct._intersection_query_t*)
declare void @mock_other(%struct._intersection_query_t*)
"""
known = set(re.findall(r'@(mock_\w+)', MOCKED))
failed = False
cases = [(shader, 'distance.c', ('root', 'table')) for shader in ('distance', 'reads')]
cases += [('loop-query', 'distance.c', ('root',))]
cases += [(shader, 'rays.c', ('root',)) for shader in ('rays', 'rays-pipeline')]
for shader, program, kinds in cases:
    for kind in kinds:
        name = shader + '-' + kind
        source = out / (shader + ('.rt' if shader == 'rays-pipeline' else '.dxil'))
        lib = out / (name + '.metallib')
        subprocess.run([tools / 'airconv-mac/bin/airconvtest', source, lib,
                        'cs_main', out / (kind + '.rts')], check=True)
        data = lib.read_bytes()
        start = data.index(b'BC\xc0\xde')
        length = struct.unpack_from('<I', data, start - 8)[0]
        ir = subprocess.run([tools / 'llvm15-mac/bin/llvm-dis', '-o', '-', '-'],
                            input=data[start:start+length], stdout=subprocess.PIPE, check=True).stdout.decode()
        # Host pointers and calling convention. The mock needs only the TLAS ID
        # from reset. Keep the actual loads, branches, phi nodes and UAV stores.
        ir = ir[re.search(r'^%', ir, re.M).start():ir.index('declare ')]
        ir = re.sub(r' addrspace\(\d+\)| #\d+', '', ir)
        ir = ir.replace('@air.get_global_id.i32', '@mock_get_global_id')
        ir = re.sub(r'@air\.(\w+)_intersection_query\.instancing\.triangle_data', r'@mock_\1', ir)
        ir = re.sub(r'@mock_reset\((.*?), <3 x float> .*?(%struct\._instance_acceleration_structure_t\* %[\w.]+), .*?\)\n',
                    r'@mock_reset(\1, \2)\n', ir)
        # A path LLVM proved undefined would run off the end of the kernel.
        if 'unreachable' in ir:
            print(name + ': FAIL, the converted kernel has an end that is unreachable', flush=True)
            failed = True
        scene = '%struct._instance_acceleration_structure_t = type opaque\n'
        ir = ir if scene in ir else scene + ir
        # The other methods only count as a touch. Their values stay unused.
        helpers = {}
        def other(match):
            result, method, args = match.groups()
            if method in known:
                return match.group(0)
            types = re.sub(r' (%[\w.]+|[-\d.e+]+)(?=, |$)', '', args)
            zero = '' if result == 'void' else ' zeroinitializer'
            params = ', '.join(f'{t} %p{i}' for i, t in enumerate(types.split(', ')))
            helpers[method] = (f'\ndefine internal {result} @{method}({params}) {{\n'
                               f'  call void @mock_other({types.split(", ")[0]} %p0)\n  ret {result}{zero}\n}}\n')
            return match.group(0)
        re.sub(r'call (.+?) @(mock_\w+)\((.*?)\)', other, ir)
        host = out / (name + '.ll')
        host.write_text(ir + ''.join(helpers.values()) + MOCKED)
        exe = out / name
        subprocess.run([os.environ.get('HOST_CC', '/usr/bin/clang'), '-Wno-override-module',
                        '-Wall', '-Wextra', '-Werror', '-DTABLE=%d' % (kind == 'table'),
                        '-DREADS=%d' % (shader == 'reads'), '-DLOOP=%d' % (shader == 'loop-query'),
                        '-DPIPELINE=%d' % (shader == 'rays-pipeline'),
                        host, Path(__file__).with_name(program), '-o', exe], check=True)
        print(name, flush=True)
        failed |= subprocess.run([exe.resolve()], timeout=5).returncode != 0
sys.exit(failed)
