# SPDX-License-Identifier: MIT
"""Run views of some of a volume's depth slices on the CPU.

python3 check-volumes.py ROOT OUT [DXMT]: after airconv-build.sh ROOT airconv_mac. DXMT is its
patched source, ROOT/build/dxmt-win/src unless named. The driver's own code makes the
descriptor and the clear, its converter the shaders. Metal's texture calls are stood in for."""
from pathlib import Path
import os
import re
import struct
import subprocess
import sys

root, out = map(Path, sys.argv[1:3])
dxmt = Path(sys.argv[3]) if len(sys.argv) > 3 else root / 'build/dxmt-win/src'
tools, here = root / '.tools', Path(__file__).resolve().parent
llvm = tools / 'llvm15-mac/bin'
out.mkdir(parents=True, exist_ok=True)

def words(*v):
    return struct.pack('<%dI' % len(v), *v)

def chunk(tag, data):
    return b'DXBC' + bytes(16) + words(1, 44 + len(data), 1, 36) + tag + words(len(data)) + data

# One table. The volume at u0 with a raw buffer at u1, or the volume at t0 with the buffer at u0.
(out / 'uav.rts').write_bytes(chunk(b'RTS0', words(1, 1, 24, 0, 64, 0, 0, 0, 36, 1, 44, 1, 2, 0, 0, 0)))
(out / 'srv.rts').write_bytes(chunk(b'RTS0', words(1, 1, 24, 0, 84, 0, 0, 0, 36, 2, 44, 0, 1, 0, 0, 0, 1, 1, 0, 0, 1)))

def convert(name, shader, rts):
    lib = out / (name + '.metallib')
    subprocess.run([tools / 'airconv-mac/bin/airconvtest', shader, lib, 'cs_main', out / rts], check=True,
                   stdout=subprocess.DEVNULL)
    data = lib.read_bytes()
    start = data.index(b'BC\xc0\xde')
    length = struct.unpack_from('<I', data, start - 8)[0]
    ir = subprocess.run([llvm / 'llvm-dis', '-o', '-', '-'], input=data[start:start+length],
                        stdout=subprocess.PIPE, check=True).stdout.decode()
    ir = ir[re.search(r'^%', ir, re.M).start():]
    ir = re.sub(r'^declare .*$|^!.*$|^attributes .*$|^; .*$', '', ir, flags=re.M)
    # The host's pointers, and one kernel of each name.
    ir = re.sub(r' addrspace\(\d+\)| #\d+|, ![\w.]+ !\d+', '', ir).replace('@cs_main', '@' + name)
    # A DXBC kernel takes the thread's place as an argument, a DXIL one asks for it.
    if f'@{name}(<3 x i32> %0' in ir:
        ir = ir.replace(f'@{name}(', f'@{name}_kernel(') + f'''
define void @{name}(%argument_buffer_struct* %table) {{
  %x = call i32 @mock_id(i32 0)
  %y = call i32 @mock_id(i32 1)
  %z = call i32 @mock_id(i32 2)
  %a = insertelement <3 x i32> zeroinitializer, i32 %x, i32 0
  %b = insertelement <3 x i32> %a, i32 %y, i32 1
  %c = insertelement <3 x i32> %b, i32 %z, i32 2
  call void @{name}_kernel(<3 x i32> %c, %argument_buffer_struct* %table)
  ret void
}}
'''
    (out / (name + '.ll')).write_text(ir + STAND_IN)

# Metal's calls on a volume, handed on number by number.
def call(result, name, args, body):
    return f'define linkonce_odr {result} @air.{name}({args}) {{\n{body}}}\n'

T = '%struct._texture_3d_t*'
AT = ''.join(f'  %{c} = extractelement <3 x i32> %p, i32 {i}\n' for i, c in enumerate('xyz'))
XYZ = f'{T} %t, i32 %x, i32 %y, i32 %z'
def lane(result, value):
    return AT + f'  %v = extractelement <4 x i32> {value}, i32 0\n  %r = call i32 @mock_{result}({XYZ}, i32 %v)\n'
STAND_IN = f'''
declare i32 @mock_id(i32)
declare i32 @mock_size({T}, i32)
declare i32 @mock_read({T}, i32, i32, i32)
declare void @mock_write({T}, i32, i32, i32, i32)
declare i32 @mock_add({T}, i32, i32, i32, i32)
declare i32 @mock_cas({T}, i32, i32, i32, i32, i32)
declare void @mock_max64({T}, i32, i32, i32, i64)
declare i64 @mock_read64({T}, i32, i32, i32)
declare void @mock_write64({T}, i32, i32, i32, i64)
''' + call('i32', 'get_global_id.i32', 'i32 %i', '  %r = call i32 @mock_id(i32 %i)\n  ret i32 %r\n') + ''.join(
    call('i32', f'get_{what}_texture_3d', f'{T} %t, i32 %level', f'  %r = call i32 @mock_size({T} %t, i32 {i})\n  ret i32 %r\n')
    for i, what in enumerate(('width', 'height', 'depth'))) + call(
    'void', 'fence_texture_3d', f'{T} %t', '  ret void\n') + call(
    'i32', 'get_num_mip_levels_texture_3d', f'{T} %t', '  ret i32 1\n') + ''.join(call(
    '{ <4 x i32>, i8 }', f'read_texture_3d.{sign}.v4i32', f'{T} %t, <3 x i32> %p, i32 %level, i32 %access', AT + f'''
  %r = call i32 @mock_read({XYZ})
  %c = insertelement <4 x i32> <i32 0, i32 0, i32 0, i32 1>, i32 %r, i32 0
  %s = insertvalue {{ <4 x i32>, i8 }} zeroinitializer, <4 x i32> %c, 0
  ret {{ <4 x i32>, i8 }} %s
''') for sign in 'us') + call(
    'void', 'write_texture_3d.u.v4i32', f'{T} %t, <3 x i32> %p, <4 x i32> %c, i32 %level, i32 %access', AT + f'''
  %v = extractelement <4 x i32> %c, i32 0
  call void @mock_write({XYZ}, i32 %v)
  ret void
''') + call(
    '<4 x i32>', 'atomic_fetch_add_explicit_texture_3d.u.v4i32',
    f'{T} %t, <3 x i32> %p, <4 x i32> %c, i32 %order, i32 %access', lane('add', '%c') + '''
  %s = insertelement <4 x i32> zeroinitializer, i32 %r, i32 0
  ret <4 x i32> %s
''') + call(
    'i1', 'atomic_compare_exchange_weak_explicit_texture_3d.u.v4i32',
    f'{T} %t, <3 x i32> %p, <4 x i32>* %e, <4 x i32> %c, i32 %o1, i32 %o2, i32 %access', AT + f'''
  %want = load <4 x i32>, <4 x i32>* %e
  %w = extractelement <4 x i32> %want, i32 0
  %v = extractelement <4 x i32> %c, i32 0
  %r = call i32 @mock_cas({XYZ}, i32 %w, i32 %v)
  %s = insertelement <4 x i32> zeroinitializer, i32 %r, i32 0
  store <4 x i32> %s, <4 x i32>* %e
  %same = icmp eq i32 %r, %w
  ret i1 %same
''') + call(
    'void', 'atomic_max_explicit_texture_3d.u.v4i64', f'{T} %t, <3 x i32> %p, <4 x i64> %c, i32 %order, i32 %access', AT + f'''
  %v = extractelement <4 x i64> %c, i32 0
  call void @mock_max64({XYZ}, i64 %v)
  ret void
''') + call(
    '{ <4 x i64>, i8 }', 'read_texture_3d.device_coherent.u.v4i64', f'{T} %t, <3 x i32> %p, i32 %level, i32 %access', AT + f'''
  %r = call i64 @mock_read64({XYZ})
  %c = insertelement <4 x i64> zeroinitializer, i64 %r, i32 0
  %s = insertvalue {{ <4 x i64>, i8 }} zeroinitializer, <4 x i64> %c, 0
  ret {{ <4 x i64>, i8 }} %s
''') + call(
    'void', 'write_texture_3d.device_coherent.u.v4i64', f'{T} %t, <3 x i32> %p, <4 x i64> %c, i32 %level, i32 %access', AT + f'''
  %v = extractelement <4 x i64> %c, i32 0
  call void @mock_write64({XYZ}, i64 %v)
  ret void
''') + call('void', 'atomic.fence', 'i32 %a, i32 %b, i32 %c', '  ret void\n') + call(
    'i1', 'simd_all', 'i1 %a', '  ret i1 %a\n') + call(
    'i32', 'atomic.global.xchg.i32', 'i32* %p, i32 %v, i32 %a, i32 %b, i1 %c', '''  %r = load i32, i32* %p
  store i32 %v, i32* %p
  ret i32 %r
''')

def dxil(name, rts, declares, body, resources):
    source = f'''target triple = "dxil-ms-dx"
%dx.types.Handle = type {{ i8* }}
%dx.types.Dimensions = type {{ i32, i32, i32, i32 }}
%dx.types.ResRet.i32 = type {{ i32, i32, i32, i32, i32 }}
declare %dx.types.Handle @dx.op.createHandle(i32, i8, i32, i32, i1)
declare i32 @dx.op.threadId.i32(i32, i32)
declare %dx.types.ResRet.i32 @dx.op.textureLoad.i32(i32, %dx.types.Handle, i32, i32, i32, i32, i32, i32, i32)
declare %dx.types.Dimensions @dx.op.getDimensions(i32, %dx.types.Handle, i32)
declare void @dx.op.rawBufferStore.i32(i32, %dx.types.Handle, i32, i32, i32, i32, i32, i32, i8, i32)
{declares}
define void @main() {{
  %x = call i32 @dx.op.threadId.i32(i32 93, i32 0)
  %y = call i32 @dx.op.threadId.i32(i32 93, i32 1)
  %z = call i32 @dx.op.threadId.i32(i32 93, i32 2)
{body}
  %d = call %dx.types.Dimensions @dx.op.getDimensions(i32 72, %dx.types.Handle %u, i32 0)
  %w = extractvalue %dx.types.Dimensions %d, 0
  %h = extractvalue %dx.types.Dimensions %d, 1
  %n = extractvalue %dx.types.Dimensions %d, 2
  call void @dx.op.rawBufferStore.i32(i32 140, %dx.types.Handle %b, i32 0, i32 undef, i32 %v, i32 %a, i32 %c, i32 0, i8 15, i32 4)
  call void @dx.op.rawBufferStore.i32(i32 140, %dx.types.Handle %b, i32 16, i32 undef, i32 %w, i32 %h, i32 %n, i32 0, i8 15, i32 4)
  ret void
}}
!dx.shaderModel = !{{!0}}
!dx.entryPoints = !{{!1}}
!dx.resources = !{{!2}}
!0 = !{{!"cs", i32 6, i32 6}}
!1 = !{{void ()* @main, !"main", null, !2, !9}}
!9 = !{{i32 4, !10}}
!10 = !{{i32 1, i32 1, i32 1}}
{resources}
'''
    code = subprocess.run([llvm / 'llvm-as', '-o', '-', '-'], input=source.encode(), stdout=subprocess.PIPE,
                          check=True).stdout
    shader = out / (name + '.dxil')
    shader.write_bytes(chunk(b'DXIL', words(0x50066, 6 + len(code) // 4) + b'DXIL' + words(0x106, 16, len(code)) + code))
    convert(name, shader, rts)

HANDLES = '''  %u = call %dx.types.Handle @dx.op.createHandle(i32 57, i8 {0}, i32 0, i32 0, i1 false)
  %b = call %dx.types.Handle @dx.op.createHandle(i32 57, i8 1, i32 {1}, i32 {1}, i1 false)
'''
LOAD = '''  %r = call %dx.types.ResRet.i32 @dx.op.textureLoad.i32(i32 66, %dx.types.Handle %u, i32 {0}, i32 %x, i32 %y, i32 %z, i32 {0}, i32 {0}, i32 {1})
  %v = extractvalue %dx.types.ResRet.i32 %r, 0
'''
def uavs(component):
    return f'''!2 = !{{null, !4, null, null}}
!4 = !{{!6, !7}}
!6 = !{{i32 0, i8* undef, !"volume", i32 0, i32 0, i32 1, i32 4, i1 false, i1 false, i1 false, !8}}
!7 = !{{i32 1, i8* undef, !"out", i32 0, i32 1, i32 1, i32 11, i1 false, i1 false, i1 false, null}}
!8 = !{{i32 0, i32 {component}}}'''

# Read, write, add to it and exchange it, each at the thread's place in the view.
dxil('dxil_uav', 'uav.rts', '''declare void @dx.op.textureStore.i32(i32, %dx.types.Handle, i32, i32, i32, i32, i32, i32, i32, i8)
declare i32 @dx.op.atomicBinOp.i32(i32, %dx.types.Handle, i32, i32, i32, i32, i32)
declare i32 @dx.op.atomicCompareExchange.i32(i32, %dx.types.Handle, i32, i32, i32, i32, i32)''',
     HANDLES.format(1, 1) + LOAD.format('undef', 'undef') + '''  %s = add i32 %v, 1000
  call void @dx.op.textureStore.i32(i32 67, %dx.types.Handle %u, i32 %x, i32 %y, i32 %z, i32 %s, i32 %s, i32 %s, i32 %s, i8 15)
  %a = call i32 @dx.op.atomicBinOp.i32(i32 78, %dx.types.Handle %u, i32 0, i32 %x, i32 %y, i32 %z, i32 7)
  %e = add i32 %a, 7
  %c = call i32 @dx.op.atomicCompareExchange.i32(i32 79, %dx.types.Handle %u, i32 %x, i32 %y, i32 %z, i32 %e, i32 5)''', uavs(5))
dxil('dxil_uav64', 'uav.rts', 'declare i64 @dx.op.atomicBinOp.i64(i32, %dx.types.Handle, i32, i32, i32, i32, i64)',
     HANDLES.format(1, 1) + '''  %v = add i32 0, 0
  %a = add i32 0, 0
  %c = add i32 0, 0
  %m = call i64 @dx.op.atomicBinOp.i64(i32 78, %dx.types.Handle %u, i32 7, i32 %x, i32 %y, i32 %z, i64 77)''', uavs(5))
# The same with the old value used, which goes through a table of locks.
dxil('dxil_lock64', 'uav.rts', 'declare i64 @dx.op.atomicBinOp.i64(i32, %dx.types.Handle, i32, i32, i32, i32, i64)',
     HANDLES.format(1, 1) + '''  %m = call i64 @dx.op.atomicBinOp.i64(i32 78, %dx.types.Handle %u, i32 0, i32 %x, i32 %y, i32 %z, i64 77)
  %v = trunc i64 %m to i32
  %a = add i32 0, 0
  %c = add i32 0, 0''', uavs(5))
# A read one slice further on. No HLSL gives a UAV an offset, but DXIL can.
dxil('dxil_offset', 'uav.rts', '', HANDLES.format(1, 1) + LOAD.format('undef', '1') + '  %a = add i32 0, 0\n  %c = add i32 0, 0', uavs(5))
# No offset moves the index of an array: with one and without, the same code.
arrays = []
for name, offset in (('dxil_array', '1'), ('dxil_array_plain', 'undef')):
    dxil(name, 'uav.rts', '', HANDLES.format(1, 1) + LOAD.format('undef', offset) + '  %a = add i32 0, 0\n  %c = add i32 0, 0',
         uavs(5).replace('!"volume", i32 0, i32 0, i32 1, i32 4,', '!"array", i32 0, i32 0, i32 1, i32 7,'))
    arrays.append((out / (name + '.ll')).read_text().replace(name, 'array'))
array_kept = 'texture_2d_array' in arrays[0] and arrays[0] == arrays[1]
print('ok   ' if array_kept else 'FAIL ', 'a layer of an array: DXIL, a read with an offset', sep='')
# A shader resource view has another second word and always shows the whole volume.
dxil('dxil_srv', 'srv.rts', '', HANDLES.format(0, 0) + LOAD.format('0', '0') + '  %a = add i32 0, 0\n  %c = add i32 0, 0',
     '''!2 = !{!3, !4, null, null}
!3 = !{!6}
!4 = !{!7}
!6 = !{i32 0, i8* undef, !"volume", i32 0, i32 0, i32 1, i32 4, i32 0, !8}
!7 = !{i32 0, i8* undef, !"out", i32 0, i32 0, i32 1, i32 11, i1 false, i1 false, i1 false, null}
!8 = !{i32 0, i32 5}''')

# dxil_uav again in SM5 bytecode, whose accesses the converter treats apart.
body = []
def inst(op, *args):
    body.extend([op | ((len(args) + 1) << 24), *args])
ID = 0x20a46                                        # vThreadID.xyzz
inst(156 | (5 << 11), 0x11e000, 0, 0x4444)           # dcl_uav_typed_texture3d uint4 u0
inst(157, 0x11e000, 1)                               # dcl_uav_raw u1
inst(95, 0x20072)                                    # dcl_input vThreadID.xyz
inst(104, 4)                                         # dcl_temps 4
inst(155, 1, 1, 1)                                   # dcl_thread_group 1, 1, 1
inst(163, 0x1000f2, 0, ID, 0x11ee46, 0)              # ld_uav_typed r0, vThreadID.xyzz, u0
inst(30, 0x1000f2, 1, 0x100006, 0, 0x4002, 1000, 1000, 1000, 1000)  # iadd r1, r0.x, 1000
inst(164, 0x11e0f2, 0, ID, 0x100e46, 1)              # store_uav_typed u0, vThreadID.xyzz, r1
inst(180, 0x100012, 2, 0x11e000, 0, ID, 0x4001, 7)   # imm_atomic_iadd r2.x, u0, vThreadID.xyzz, 7
inst(30, 0x100022, 2, 0x10000a, 2, 0x4001, 7)        # iadd r2.y, r2.x, 7
inst(185, 0x100042, 2, 0x11e000, 0, ID, 0x10001a, 2, 0x4001, 5)  # imm_atomic_cmp_exch r2.z, u0, .., r2.y, 5
inst(61 | (2 << 11), 0x1000f2, 3, 0x4001, 0, 0x11ee46, 0)  # resinfo_uint r3, 0, u0
inst(54, 0x100022, 0, 0x10000a, 2)                   # mov r0.y, r2.x
inst(54, 0x100042, 0, 0x10002a, 2)                   # mov r0.z, r2.z
inst(166, 0x11e0f2, 1, 0x4001, 0, 0x100e46, 0)       # store_raw u1, 0, r0
inst(166, 0x11e0f2, 1, 0x4001, 16, 0x100e46, 3)      # store_raw u1, 16, r3
inst(62)                                             # ret
code = words(0x50050, len(body) + 2, *body)
shader = out / 'dxbc_uav.dxbc'
shader.write_bytes(b'DXBC' + bytes(16) + words(1, 84 + len(code), 3, 44, 60, 76) + b'ISGN' + words(8, 0, 8)
                   + b'OSGN' + words(8, 0, 8) + b'SHEX' + words(len(code)) + code)
convert('dxbc_uav', shader, 'uav.rts')

def cut(source, begin, end):
    text = (dxmt / 'src' / source).read_text()
    start = text.index(begin)
    return text[start:text.index(end, start + len(begin))]

METHOD = '  virtual HRESULT STDMETHODCALLTYPE\n  '
(out / 'view.inc').write_text(cut('d3d12/d3d12_texture.cpp', METHOD + 'CreateUnorderedAccessView(', METHOD + 'CreateRenderTargetView('))
heap = '  virtual HRESULT\n  AddUnorderedAccessView(UINT Index, '
(out / 'heap.inc').write_text(cut('d3d12/d3d12_descriptor_heap.cpp', heap + 'Texture *', heap + 'Buffer *'))
(out / 'metadata.inc').write_text(cut('d3d12/d3d12_descriptor_heap.cpp', 'inline uint64_t\nTextureMetadata(', 'class '))
(out / 'clear.inc').write_text(cut('dxmt/dxmt_command_clear.hpp', 'template <typename Context> class ClearUAV', 'template <typename Context> class ClearRTV'))
(out / 'clear_list.inc').write_text(cut('d3d12/d3d12_command_list.cpp', '  void STDMETHODCALLTYPE\n  ClearUnorderedAccessViewUint(', '  void STDMETHODCALLTYPE DiscardResource('))
kernels = ''.join(cut('dxmt/dxmt_command.metal', f'struct DXMTClear{kind}Metadata', '};') + '};\n' for kind in ('Float', 'Uint'))
for kind in ('float', 'uint'):
    kernels += cut('dxmt/dxmt_command.metal', f'[[kernel]] void cs_clear_texture3d_{kind}(', '\n}\n') + '\n}\n'
(out / 'kernels.inc').write_text(re.sub(r'\[\[.*?\]\]', '', kernels).replace('constant ', 'const '))
src = dxmt / 'src'
subprocess.run([os.environ.get('HOST_CXX', '/usr/bin/clang++'), '-std=c++20', '-w', '-DDXMT_PAGE_SIZE=4096',
                '-fsanitize=address,undefined', '-fno-sanitize-recover=all',
                *('-I%s' % d for d in (out, here.parent, src / 'winemetal', dxmt / 'include',
                                       dxmt / 'include/native/windows', tools / 'airconv-mac/directx')),
                here / 'volume_view_test.cpp', *(out / (n + '.ll') for n in ('dxil_uav', 'dxil_uav64', 'dxil_lock64', 'dxil_offset', 'dxil_srv', 'dxbc_uav')),
                '-o', out / 'volumes'], check=True)
code = subprocess.run([(out / 'volumes').resolve()], timeout=60).returncode
sys.exit(code or not array_kept)
