# SPDX-License-Identifier: MIT
"""Compile tiny DXIL pixel shaders and inspect the resulting AIR on the CPU."""
from pathlib import Path
import os
import struct
import subprocess
import sys

tools = Path(sys.argv[1]) / '.tools'
out = Path(sys.argv[2])
out.mkdir(parents=True, exist_ok=True)

def words(*v):
    return struct.pack('<%dI' % len(v), *v)

def chunk(tag, data):
    return b'DXBC' + bytes(16) + words(1, 44 + len(data), 1, 36) + tag + words(len(data)) + data

# Root UAV at u0. A used atomic result exercises the value phi on the
# non-writing samples and the second store exercises block splitting.
root = out / 'root.rts'
root.write_bytes(chunk(b'RTS0', words(1, 1, 24, 0, 44, 0, 4, 0, 36, 0, 0)))
module = '''target triple = "dxil-ms-dx"
%dx.types.Handle = type { i8* }
declare %dx.types.Handle @dx.op.createHandle(i32, i8, i32, i32, i1)
declare i32 @dx.op.atomicBinOp.i32(i32, %dx.types.Handle, i32, i32, i32, i32, i32)
declare void @dx.op.rawBufferStore.i32(i32, %dx.types.Handle, i32, i32, i32, i32, i32, i32, i8, i32)
declare i32 @dx.op.sampleIndex.i32(i32)
declare i32 @dx.op.coverage.i32(i32)
define void @main() {
  %u = call %dx.types.Handle @dx.op.createHandle(i32 57, i8 1, i32 0, i32 0, i1 false)
  %n = add i32 0, 1
  %v = call i32 @dx.op.atomicBinOp.i32(i32 78, %dx.types.Handle %u, i32 0, i32 0, i32 undef, i32 undef, i32 %n)
  call void @dx.op.rawBufferStore.i32(i32 140, %dx.types.Handle %u, i32 4, i32 undef, i32 %v, i32 undef, i32 undef, i32 undef, i8 1, i32 4)
  ret void
}
!dx.shaderModel = !{!0}
!dx.entryPoints = !{!1}
!dx.resources = !{!2}
!0 = !{!"ps", i32 6, i32 5}
!1 = !{void ()* @main, !"main", !6, !2, !5}
!2 = !{null, !3, null, null}
!3 = !{!4}
!4 = !{i32 0, i8* undef, !"counts", i32 0, i32 0, i32 1, i32 11, i1 false, i1 false, i1 false, null}
!5 = !{i32 0, i64 0}
!6 = !{null, null, null}
'''

def compile_shader(name, source, multisample):
    bc = out / (name + '.bc')
    llvm = tools / 'llvm15-mac/bin'
    subprocess.run([llvm / 'llvm-as', '-o', bc, '-'], input=source.encode(), check=True)
    data = bc.read_bytes()
    blob = words(0x65, 6 + len(data) // 4) + b'DXIL' + words(0x105, 16, len(data)) + data
    shader = out / (name + '.dxil')
    shader.write_bytes(chunk(b'DXIL', blob))
    lib = out / (name + '.metallib')
    subprocess.run([tools / 'airconv-mac/bin/airconvtest', shader, lib, 'ps_main', root],
                   env=dict(os.environ, AIRCONVTEST_MSAA=str(int(multisample))), check=True)
    data = lib.read_bytes()
    start = data.index(b'BC\xc0\xde')
    length = struct.unpack_from('<I', data, start - 8)[0]
    ir = out / (name + '.ll')
    subprocess.run([llvm / 'llvm-dis', '-o', ir, '-'], input=data[start:start+length], check=True)
    return ir.read_text()

for name in ['single', 'pixel', 'sample', 'early', 'coverage', 'no-write']:
    source = module
    if name == 'early':
        source = source.replace('!{i32 0, i64 0}', '!{i32 0, i64 8}')
    if name == 'sample':
        source = source.replace('add i32 0, 1', 'call i32 @dx.op.sampleIndex.i32(i32 90)')
        source = source.replace('!{null, null, null}', '!{!7, null, null}')
        source += '''!7 = !{!8}
!8 = !{i32 0, !"SV_SampleIndex", i8 5, i8 12, !9, i8 1, i32 1, i8 1, i32 -1, i8 -1, null}
!9 = !{i32 0}
'''
    if name == 'coverage':
        source = source.replace('add i32 0, 1', 'call i32 @dx.op.coverage.i32(i32 91)')
    if name == 'no-write':
        source = source[:source.index('  %u =')] + source[source.index('  ret void'):]
    ir = compile_shader(name, source, name != 'single')
    guarded = name in ('pixel', 'early', 'coverage')
    assert ('"air.sample_id"' in ir) == (guarded or name == 'sample'), name
    assert ir.count('"air.sample_mask_in"') == int(guarded), name
    assert ('"air.post_depth_coverage"' in ir) == (name == 'early'), name
    assert ('br i1' in ir) == guarded, name
    assert ('air.atomic.global.' in ir) == (name != 'no-write'), name
