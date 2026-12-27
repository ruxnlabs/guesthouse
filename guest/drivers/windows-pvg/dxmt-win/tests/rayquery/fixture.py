# SPDX-License-Identifier: MIT
"""Wrap a unit test LLVM module for airconv and make D3D12 root signatures."""
from pathlib import Path
import struct
import sys
import subprocess

def words(*v):
    return struct.pack('<%dI' % len(v), *v)

def chunk(tag, data):
    return b'DXBC' + bytes(16) + words(1, 44 + len(data), 1, 36) + tag + words(len(data)) + data

out = Path(sys.argv[1])
def shader(name, version, source):
    bc = out / (name + '.bc')
    subprocess.run([sys.argv[2], '-o', str(bc), '-'], input=source.encode(), check=True)
    code = bc.read_bytes()
    program = words(version, 6 + len(code) // 4) + b'DXIL' + words(0x105, 16, len(code)) + code
    (out / (name + '.dxil')).write_bytes(chunk(b'DXIL', program))

cs = Path(__file__).with_name('query.ll').read_text()
shader('query', 0x50065, cs)
# Read distance before status, including on misses. Reuse the same query
# with a different extent to distinguish the two initial distances.
trace = next(line for line in cs.splitlines() if 'call void @dx.op.rayQuery_TraceRayInline' in line)
body = []
for i, limit in enumerate(('4.0', '9.0')):
    body.append(trace.replace('float 4.0)', f'float {limit})'))
    body.append(f"""  %next{i} = call i1 @dx.op.rayQuery_Proceed.i1(i32 180, i32 %q)
  %t{i} = call float @dx.op.rayQuery_StateScalar.f32(i32 200, i32 %q)
  %d{i} = bitcast float %t{i} to i32
  %s{i} = call i32 @dx.op.rayQuery_StateScalar.i32(i32 184, i32 %q)""")
body.append("""  call void @dx.op.rawBufferStore.i32(i32 140, %dx.types.Handle %out, i32 0, i32 undef, i32 %d0, i32 %s0, i32 %d1, i32 %s1, i8 15, i32 4)
  ret void
}
""")
shader('distance', 0x50065, cs[:cs.index(trace)] + '\n'.join(body) + cs[cs.index('\n!dx.shaderModel'):])

# A ray from the buffer, so that nothing about it is known when converting:
# origin, TMin, direction, TMax. The answer goes behind it.
loads = """  %ray{0} = call %dx.types.ResRet.i32 @dx.op.rawBufferLoad.i32(i32 139, %dx.types.Handle %out, i32 {1}, i32 undef, i8 15, i32 4)
"""
def ray(call):
    text = loads.format(0, 0) + loads.format(1, 16)
    for i in range(8):
        text += f"""  %w{i} = extractvalue %dx.types.ResRet.i32 %ray{i // 4}, {i % 4}
  %f{i} = bitcast i32 %w{i} to float
"""
    head, tail = call.split('float ', 1)[0], call[call.rindex('float ') + 9:]
    return text + head + ', '.join(f'float %f{i}' for i in range(8)) + tail
load_type = """%dx.types.ResRet.i32 = type { i32, i32, i32, i32, i32 }
declare %dx.types.ResRet.i32 @dx.op.rawBufferLoad.i32(i32, %dx.types.Handle, i32, i32, i8, i32)
define void @"""
shader('rays', 0x50065, cs[:cs.index(trace)].replace('define void @', load_type) + ray(trace) + """
  %next = call i1 @dx.op.rayQuery_Proceed.i1(i32 180, i32 %q)
  %t = call float @dx.op.rayQuery_StateScalar.f32(i32 200, i32 %q)
  %d = bitcast float %t to i32
  %s = call i32 @dx.op.rayQuery_StateScalar.i32(i32 184, i32 %q)
  call void @dx.op.rawBufferStore.i32(i32 140, %dx.types.Handle %out, i32 32, i32 undef, i32 %d, i32 %s, i32 1, i32 0, i8 15, i32 4)
  ret void
}
""" + cs[cs.index('\n!dx.shaderModel'):])

# Every other read and both commits, before the first trace and after it. DXR
# gives them no value there, but none may reach a Metal query without a scene.
F32, I32, I1 = ('float', 'f32'), ('i32', 'i32'), ('i1', 'i1')
calls, declares, sums = [], set(), 0
def read(kind, t, op, extra=''):
    global sums
    name = f'@dx.op.rayQuery_{kind}.{t[1]}'
    types = ''.join(', ' + a.split()[0] for a in extra.split(', ') if a)
    declares.add(f'declare {t[0]} {name}(i32, i32{types})')
    calls.append(f'  %r{sums} = call {t[0]} {name}(i32 {op}, i32 %q{", " + extra if extra else ""})')
    cast = {'float': 'bitcast float', 'i1': 'zext i1', 'i32': 'add i32'}[t[0]]
    calls.append(f'  %v{sums} = {cast} %r{sums}' + (', 0' if t is I32 else ' to i32'))
    calls.append(f'  %a{sums} = add i32 %v{sums}, ' + (f'%a{sums - 1}' if sums else '0'))
    sums += 1
def everything():
    for op in (185, 201, 202, 203, 204, 207, 208, 209, 210, 214, 215):
        read('StateScalar', I32, op)
    for op in (190, 191, 192):
        read('StateScalar', I1, op)
    read('StateScalar', F32, 199)
    for op in (193, 194, 205, 206, 211, 212):
        read('StateVector', F32, op, 'i8 1')
    for op in (186, 187, 188, 189):
        read('StateMatrix', F32, op, 'i32 1, i8 2')
    calls.append('  call void @dx.op.rayQuery_CommitNonOpaqueTriangleHit(i32 182, i32 %q)')
    calls.append('  call void @dx.op.rayQuery_CommitProceduralPrimitiveHit(i32 183, i32 %q, float 1.0)')
    calls.append('  call void @dx.op.rayQuery_Abort(i32 181, i32 %q)')
everything()
calls.append(trace)
everything()
declares |= {'declare void @dx.op.rayQuery_CommitNonOpaqueTriangleHit(i32, i32)',
             'declare void @dx.op.rayQuery_CommitProceduralPrimitiveHit(i32, i32, float)',
             'declare void @dx.op.rayQuery_Abort(i32, i32)'}
known = {line for line in cs.splitlines() if line.startswith('declare')}
source = cs[:cs.index(trace)] + '\n'.join(calls) + f"""
  call void @dx.op.rawBufferStore.i32(i32 140, %dx.types.Handle %out, i32 0, i32 undef, i32 %a{sums - 1}, i32 0, i32 0, i32 0, i8 15, i32 4)
  ret void
}}
""" + '\n'.join(sorted(declares - known)) + cs[cs.index('\n!dx.shaderModel'):]
shader('reads', 0x50065, source)

# A query declared inside a loop is a new one each time round. The second
# round reads it without a trace.
source = cs[:cs.index('  %x =')] + """  br label %loop
loop:
  %i = phi i32 [ 0, %0 ], [ %next, %read ]
  %q = call i32 @dx.op.allocateRayQuery(i32 178, i32 512)
  %first = icmp eq i32 %i, 0
  br i1 %first, label %trace, label %read
trace:
""" + trace.replace('float %ox, float %oy', 'float 1.0, float 1.0') + """
  %run = call i1 @dx.op.rayQuery_Proceed.i1(i32 180, i32 %q)
  br label %read
read:
  %more = call i1 @dx.op.rayQuery_Proceed.i1(i32 180, i32 %q)
  %t = call float @dx.op.rayQuery_StateScalar.f32(i32 200, i32 %q)
  %d = bitcast float %t to i32
  %s = call i32 @dx.op.rayQuery_StateScalar.i32(i32 184, i32 %q)
  %f = call i32 @dx.op.rayQuery_StateScalar.i32(i32 195, i32 %q)
  %at = mul i32 %i, 16
  call void @dx.op.rawBufferStore.i32(i32 140, %dx.types.Handle %out, i32 %at, i32 undef, i32 %d, i32 %s, i32 %f, i32 1, i8 15, i32 4)
  %next = add i32 %i, 1
  %again = icmp ult i32 %next, 2
  br i1 %again, label %loop, label %end
end:
  ret void
}
""" + cs[cs.index('\n!dx.shaderModel'):]
shader('loop-query', 0x50065, source)

# Use the same query and UAV in a pixel shader. SV_Position includes the half-pixel offset.
ps = cs.replace('declare i32 @dx.op.threadId.i32(i32, i32)',
                'declare float @dx.op.loadInput.f32(i32, i32, i32, i8, i32)')
ps = ps[:ps.index('  %x =')] + '''  %ox = call float @dx.op.loadInput.f32(i32 4, i32 0, i32 0, i8 0, i32 undef)
  %oy = call float @dx.op.loadInput.f32(i32 4, i32 0, i32 0, i8 1, i32 undef)
  %x = fptoui float %ox to i32
  %y = fptoui float %oy to i32
''' + ps[ps.index('  %row ='):]
ps = ps.replace('!"cs"', '!"ps"').replace('null, !2, !7', '!7, !2, null')
ps = ps[:ps.index('!7 =')] + '''!7 = !{!8, null, null}
!8 = !{!9}
!9 = !{i32 0, !"SV_Position", i8 9, i8 3, !10, i8 4, i32 1, i8 4, i32 0, i8 0, null}
!10 = !{i32 0}
'''
shader('pixel', 0x65, ps)

for table in (False, True):
    # t0 at byte zero, u0 at byte eight. A table holds one AS SRV.
    srv = words(1, 56, 0, 1, 0, 0, 0) if table else words(0, 0)
    sig = words(1, 2, 24, 0, 56 + len(srv), 0)
    sig += words(0 if table else 3, 0, 48, 4, 0, 48 + len(srv)) + srv + words(0, 0)
    (out / ('table.rts' if table else 'root.rts')).write_bytes(chunk(b'RTS0', sig))

# The Metal compiler on M6 can terminate on a query and a texture
# sample with even one known coordinate. Exercise both, one, and none.
sig = words(1, 3, 24, 0, 124, 0, 0, 0, 60, 4, 0, 88, 0, 0, 96)
sig += words(1, 68, 0, 2, 0, 0, 0, 0, 0, 1, 104, 3, 1, 0, 0, 0)
(out / 'sample.rts').write_bytes(chunk(b'RTS0', sig))
sample = cs.replace('define void @main()', '''%dx.types.ResRet.f32 = type { float, float, float, float, i32 }
declare %dx.types.ResRet.f32 @dx.op.sampleLevel.f32(i32, %dx.types.Handle, %dx.types.Handle, float, float, float, float, i32, i32, i32, float)
define void @main()''')
sample = sample.replace('!3, !4, null, null', '!3, !4, null, !9').replace('!3 = !{!5}', '!3 = !{!5, !11}')
sample += '''!9 = !{!10}
!10 = !{i32 0, i8* undef, !"filter", i32 0, i32 0, i32 1, i32 0, null}
!11 = !{i32 1, i8* undef, !"image", i32 0, i32 1, i32 1, i32 2, i32 0, !12}
!12 = !{i32 0, i32 9}
'''
sample = sample.replace('%bits = bitcast float %distance to i32', '''%tex = call %dx.types.Handle @dx.op.createHandle(i32 57, i8 0, i32 1, i32 1, i1 false)
  %filter = call %dx.types.Handle @dx.op.createHandle(i32 57, i8 3, i32 0, i32 0, i1 false)
  %rgba = call %dx.types.ResRet.f32 @dx.op.sampleLevel.f32(i32 62, %dx.types.Handle %tex, %dx.types.Handle %filter, float X, float Y, float undef, float undef, i32 0, i32 0, i32 undef, float 0.0)
  %r = extractvalue %dx.types.ResRet.f32 %rgba, 0
  %bits = bitcast float %r to i32''')
for name, x, y in [('fixed', '0.5', '0.5'), ('mixed', '%xf', '0.5'), ('varying', '%xf', '%yf')]:
    shader(name, 0x50065, sample.replace('float X', 'float ' + x).replace('float Y', 'float ' + y))
