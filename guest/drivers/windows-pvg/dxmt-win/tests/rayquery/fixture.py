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
shader('switch', 0x50065, Path(__file__).with_name('switch.ll').read_text())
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

def key(name):
    h = 2166136261
    for b in name.encode():
        h = ((h ^ b) * 16777619) & 0xffffffff
    return h or 1

shader('pipeline', 0x60063, Path(__file__).with_name('pipeline.ll').read_text())
lib = (out / 'pipeline.dxil').read_bytes()
exports = b''.join(words(0, key(n), key(n)) for n in ('Generate', 'Closest', 'Miss', 'Callable'))
# An inherited default precedes an explicit binding. Only Callable
# overrides b0,space1 to read byte 32 instead of the default byte 36.
binding = words(0, 1, 0, 1, 4, 1) + words(key('Callable'), 1, 0, 1, 0, 1)
packet = words(0x52585650, 1, 2, 0, 1, 4, 2, 0) + exports + binding + words(len(lib)) + lib
(out / 'pipeline.rt').write_bytes(packet)
(out / 'invalid.rt').write_bytes(packet[:-4])

def variant(name, source, version=0x60063):
    shader(name, version, source)
    code = (out / (name + '.dxil')).read_bytes()
    header = words(0x52585650, 1, 2, 0, 1, 4, 2, 0)
    (out / (name + '.rt')).write_bytes(header + exports + binding + words(len(code)) + code)

# The same ray for TraceRay. Member 0 of the payload is set by Miss alone.
source = Path(__file__).with_name('pipeline.ll').read_text().replace('define void @', load_type, 1)
call = next(line for line in source.splitlines() if 'float %ox, float %oy' in line)
source = source.replace(call, ray(call))
source = source.replace('i32 %offset, i32 undef, i32 %a', 'i32 32, i32 undef, i32 %a')
source = source.replace('%valid = icmp eq i32 %id, 123', '%valid = icmp ne i32 %id, 7')
variant('rays-pipeline', source)

# Each invocation of the inner loop is bounded at 80. The old guard
# accumulated all 5120 iterations, skipping the final store to the UAV.
base = Path(__file__).with_name('pipeline.ll').read_text()
variant('loops', base.replace('  %result = load %Payload', '''  br label %outer
outer:
  %i = phi i32 [ 0, %0 ], [ %inext, %latch ]
  %prior = phi i32 [ 0, %0 ], [ %sum, %latch ]
  br label %inner
inner:
  %j = phi i32 [ 0, %outer ], [ %jnext, %inner ]
  %prev = phi i32 [ %prior, %outer ], [ %sum, %inner ]
  %sum = add i32 %prev, 1
  %jnext = add i32 %j, 1
  %repeat = icmp ult i32 %jnext, 80
  br i1 %repeat, label %inner, label %latch
latch:
  %inext = add i32 %i, 1
  %more = icmp ult i32 %inext, 64
  br i1 %more, label %outer, label %done
done:
  %error = sub i32 %sum, 5120
  %result = load %Payload''').replace('  %a = extractvalue %Payload %result, 0',
    '  %hit = extractvalue %Payload %result, 0\n  %a = or i32 %hit, %error'))


# 6.6 annotates both global descriptors and local constants. A second
# library uses an unbounded synthetic heap range alongside the bound ones.
sm66 = base.replace('!"lib", i32 6, i32 3', '!"lib", i32 6, i32 6')
sm66 = sm66.replace('%Scene = type', '''%Props = type { i32, i32 }
declare %dx.types.Handle @dx.op.annotateHandle(i32, %dx.types.Handle, %Props)
%Scene = type''')
for dest, kind, size in (('cb', 13, 4), ('out', 4107, 0)):
    line = next(x for x in sm66.splitlines() if x.startswith('  %' + dest + ' = call'))
    sm66 = sm66.replace(line, line.replace(' = call', '.orig = call') +
        f'\n  %{dest} = call %dx.types.Handle @dx.op.annotateHandle(i32 216, '
        f'%dx.types.Handle %{dest}.orig, %Props {{ i32 {kind}, i32 {size} }})')
variant('sm66', sm66, 0x60066)
heap = sm66.replace('define void @Generate()', '''declare %dx.types.Handle @dx.op.createHandleFromHeap(i32, i32, i1, i1)
define void @Generate()''')
heap = heap.replace('@dx.op.createHandleForLib.Output(i32 160, %Output %o)',
    '@dx.op.createHandleFromHeap(i32 218, i32 2, i1 false, i1 false)')
variant('sm66-heap', heap, 0x60066)
direct = bytearray((out / 'root.rts').read_bytes())
struct.pack_into('<I', direct, 44 + 20, 0x400)  # CBV_SRV_UAV_HEAP_DIRECTLY_INDEXED
(out / 'heap.rts').write_bytes(direct)

# Two callable exports each contain a call. A naive expansion clones
# both at every site and exhausts the shader budget before depth 31.
calls = base.replace('  store i32 %value, i32* %ptr', '''  store i32 %value, i32* %ptr
  call void @dx.op.callShader.Payload(i32 159, i32 1, %Payload* %p)
  %updated = load i32, i32* %ptr
  %result = sub i32 %updated, 1
  store i32 %result, i32* %ptr''')
calls = calls.replace('define void @Miss', '''define void @Other(%Payload* %p) {
  %ptr = getelementptr %Payload, %Payload* %p, i32 0, i32 2
  %before = load i32, i32* %ptr
  %more = icmp ult i32 %before, 37
  br i1 %more, label %again, label %done
again:
  call void @dx.op.callShader.Payload(i32 159, i32 0, %Payload* %p)
  br label %done
done:
  %next = add i32 %before, 1
  store i32 %next, i32* %ptr
  ret void
}

define void @Miss''').replace('!5, !17}', '!5, !17, !19}')
calls += '!19 = !{void (%Payload*)* @Other, !"Other", null, null, !10}\n'
shader('calls', 0x60063, calls)
code = (out / 'calls.dxil').read_bytes()
heads = words(0x52585650, 1, 2, 0, 1, 5, 2, 0) + exports + words(0, key('Other'), key('Other'))
(out / 'calls.rt').write_bytes(heads + binding + words(len(code)) + code)

# Collections may contribute more than 256 separate libraries.
many = [words(0, key('Generate'), key('Generate'))]
many += [words(i, key('Miss'), key('Miss' + str(i))) for i in range(1, 257)]
header = words(0x52585650, 1, 1, 0, len(many), len(many), 0, 0)
(out / 'libraries.rt').write_bytes(header + b''.join(many) + (words(len(lib)) + lib) * len(many))

# Two names share Callable's layout, while a third name uses the next
# DWORD in the same shader record. Preserve independent exported IDs.
aliases = b''.join(words(0, key('Callable'), key(n)) for n in ('Same', 'Shifted'))
layouts = words(key('Same'), 1, 0, 1, 0, 1) + words(key('Shifted'), 1, 0, 1, 4, 1)
packet = words(0x52585650, 1, 2, 0, 1, 6, 4, 0) + exports + aliases + binding + layouts + words(len(lib)) + lib
(out / 'aliases.rt').write_bytes(packet)

# t0/u0 in the ray-generation record. Descriptor tables carry a GPU VA,
# followed by the same 32-byte entries as global tables, including metadata.
for name, srv, uav in [('descriptors', (3, 0, 0), (4, 8, 0)),
                       ('ranges', (0x10, 0, 1), (0x111, 0, 1))]:
    local = words(key('Generate'), 0, 0, *srv) + words(key('Generate'), 0, 0, *uav)
    packet = words(0x52585650, 1, 2, 0, 1, 4, 4, 0) + exports + binding + local + words(len(lib)) + lib
    (out / (name + '.rt')).write_bytes(packet)

# A callable at the deepest level must not consume any of the declared 31
# TraceRay levels. Only closest-hit recursively issues a second ray.
deep = Path(__file__).with_name('pipeline.ll').read_text()
deep = deep.replace('  call void @dx.op.callShader.Payload(i32 159, i32 0, %Payload* %p)', """  %n = getelementptr %Payload, %Payload* %p, i32 0, i32 0
  %prev = load i32, i32* %n
  %count = add i32 %prev, 1
  store i32 %count, i32* %n
  %more = icmp ult i32 %count, 31
  br i1 %more, label %again, label %last
last:
  call void @dx.op.callShader.Payload(i32 159, i32 0, %Payload* %p)
  ret void
again:""").replace('i32 0, i32 0, i32 0, i32 1, i32 0, float 32.0', 'i32 0, i32 255, i32 0, i32 1, i32 0, float 32.0')
shader('deep', 0x60063, deep)
depth_lib = (out / 'deep.dxil').read_bytes()
packet = words(0x52585650, 1, 31, 0, 1, 4, 2, 0) + exports + binding + words(len(depth_lib)) + depth_lib
(out / 'deep.rt').write_bytes(packet)

# A non-opaque quad shares an exact diagonal. IgnoreHit still updates the payload.
edge = b''.join(words(0, key(n), key(n)) for n in ('Generate', 'Ignore'))
packet = words(0x52585650, 1, 1, 0, 1, 2, 0, 0) + edge + words(len(lib)) + lib
(out / 'edge.rt').write_bytes(packet)

# Two equally oriented surfaces two ULPs apart. Left half starts 2^-18
# inside the edge. Right half hits it exactly, without any shared vertices.
layer = Path(__file__).with_name('pipeline.ll').read_text().replace(
    '%ox = fadd float %xf, 5.000000e-01',
    '%inside = icmp ult i32 %x, 32\n  %ox = select i1 %inside, float 0x3ED0000000000000, float 0.0'
).replace('float %ox, float %oy, float -1.0', 'float %ox, float 0.25, float 0.0')
shader('layer', 0x60063, layer)
lib = (out / 'layer.dxil').read_bytes()
packet = words(0x52585650, 1, 1, 0, 1, 2, 0, 0) + edge + words(len(lib)) + lib
(out / 'layer.rt').write_bytes(packet)

shader('typed', 0x60063, Path(__file__).with_name('typed.ll').read_text())
lib = (out / 'typed.dxil').read_bytes()
rg = key('Generate')
local = words(rg, 0, 0, 0x10, 0, 2) + words(rg, 0, 0, 0x211, 0, 1) + words(rg, 0, 0, 0x13, 8, 1)
packet = words(0x52585650, 1, 1, 0, 1, 1, 3, 0) + words(0, rg, rg) + local + words(len(lib)) + lib
(out / 'typed.rt').write_bytes(packet)
(out / 'empty.rts').write_bytes(chunk(b'RTS0', words(1, 0, 24, 0, 24, 0)))

# A local static sampler uses its own immutable table, with a 64-bit
# descriptor address instead of an offset into the shader record.
static = words(rg, 0, 0, 0x10, 0, 2) + words(rg, 0, 0, 0x211, 0, 1) + words(rg, 0, 0, 5, 0x200, 1)
packet = words(0x52585650, 1, 1, 0, 1, 1, 3, 0) + words(0, rg, rg) + static + words(len(lib)) + lib
(out / 'static.rt').write_bytes(packet)

# One state object for seven ray generation shaders (raygen.py).
shader('raygen', 0x60063, Path(__file__).with_name('raygen.ll').read_text())

# Shaders of a library that share a static (globals.py), and one that leaves it
# to a function it calls.
globals_ = Path(__file__).with_name('globals.ll').read_text()
shader('globals', 0x60063, globals_)
helper = """define internal i32 @Helper() noinline {
  %v = load i32, i32* getelementptr inbounds (%State, %State* @state, i32 0, i32 0)
  ret i32 %v
}

define void @Outer("""
shader('globals-called', 0x60063, globals_.replace('define void @Outer(', helper).replace(
    '%sixty = load i32, i32* getelementptr inbounds (%State, %State* @state, i32 0, i32 0)', '%sixty = call i32 @Helper()'))
