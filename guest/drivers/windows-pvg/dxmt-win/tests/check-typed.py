# SPDX-License-Identifier: MIT
"""Check typed DXIL operations and mixed colour and depth views in one range."""
from pathlib import Path
import os
import re
import struct
import subprocess
import sys

tools = Path(sys.argv[1]) / '.tools'
out = Path(sys.argv[2])
out.mkdir(parents=True, exist_ok=True)
llvm = tools / 'llvm15-mac/bin'

subprocess.run([os.environ.get('HOST_CXX', '/usr/bin/clang++'), '-std=c++17',
                '-Wall', '-Wextra', '-Werror', '-fsanitize=address,undefined',
                Path(__file__).with_name('texel_window_test.cpp'), '-o', out / 'texel-window'], check=True)
subprocess.run([(out / 'texel-window').resolve()], check=True)

def words(*v):
    return struct.pack('<%dI' % len(v), *v)

def chunk(tag, data):
    return b'DXBC' + bytes(16) + words(1, 44 + len(data), 1, 36) + tag + words(len(data)) + data

def compile_ir(name, source, root):
    data = subprocess.run([llvm / 'llvm-as', '-o', '-', '-'], input=source.encode(),
                          stdout=subprocess.PIPE, check=True).stdout
    program = words(0x50065, 6 + len(data) // 4) + b'DXIL' + words(0x105, 16, len(data)) + data
    shader = out / (name + '.dxil')
    shader.write_bytes(chunk(b'DXIL', program))
    return convert(name, shader, root)

def convert(name, shader, root):
    lib = out / (name + '.metallib')
    subprocess.run([tools / 'airconv-mac/bin/airconvtest', shader, lib, 'cs_main', root], check=True)
    data = lib.read_bytes()
    start = data.index(b'BC\xc0\xde')
    length = struct.unpack_from('<I', data, start - 8)[0]
    ir = out / (name + '.ll')
    subprocess.run([llvm / 'llvm-dis', '-o', ir, '-'], input=data[start:start+length], check=True)
    text = ir.read_text()
    return text

# One descriptor table with an SRV at t0 and a UAV at u0.
root = out / 'typed.rts'
root.write_bytes(chunk(b'RTS0', words(1, 1, 24, 0, 84, 0, 0, 0, 36, 2, 44,
                                    0, 1, 0, 0, 0, 1, 1, 0, 0, 1)))

def check(name, src, dst, ty, kind, expected, copy=False):
    # Resource metadata carries the sample type. The operation and ResRet
    # carry the shader type. Keep a real arithmetic use between load/store.
    op = 'fadd' if ty in ('half', 'float') else 'add'
    one = '1.0' if op == 'fadd' else '1'
    if copy:
        # A zero-sized output and a one-element input deliberately underflow
        # to a logical out-of-bounds index. Exercise both GetDimensions calls.
        body = f"""  %sd = call %dx.types.Dimensions @dx.op.getDimensions(i32 72, %dx.types.Handle %t, i32 0)
  %dd = call %dx.types.Dimensions @dx.op.getDimensions(i32 72, %dx.types.Handle %u, i32 0)
  %sc = extractvalue %dx.types.Dimensions %sd, 0
  %dc = extractvalue %dx.types.Dimensions %dd, 0
  %si = sub i32 %sc, 2
  %di = sub i32 %dc, 1
  %r = call %dx.types.ResRet.{kind} @dx.op.bufferLoad.{kind}(i32 68, %dx.types.Handle %t, i32 %si, i32 undef)
  %x = extractvalue %dx.types.ResRet.{kind} %r, 0
  %y = extractvalue %dx.types.ResRet.{kind} %r, 1
  %z = extractvalue %dx.types.ResRet.{kind} %r, 2
  %w = extractvalue %dx.types.ResRet.{kind} %r, 3
  call void @dx.op.bufferStore.{kind}(i32 69, %dx.types.Handle %u, i32 %di, i32 undef, {ty} %x, {ty} %y, {ty} %z, {ty} %w, i8 15)
"""
    else:
        body = f"""  %r = call %dx.types.ResRet.{kind} @dx.op.bufferLoad.{kind}(i32 68, %dx.types.Handle %t, i32 0, i32 undef)
  %v = extractvalue %dx.types.ResRet.{kind} %r, 0
  %x = {op} {ty} %v, {one}
  call void @dx.op.bufferStore.{kind}(i32 69, %dx.types.Handle %u, i32 0, i32 undef, {ty} %x, {ty} undef, {ty} undef, {ty} undef, i8 1)
"""
    source = f'''target triple = "dxil-ms-dx"
%dx.types.Handle = type {{ i8* }}
%dx.types.ResRet.{kind} = type {{ {ty}, {ty}, {ty}, {ty}, i32 }}
declare %dx.types.Handle @dx.op.createHandle(i32, i8, i32, i32, i1)
declare %dx.types.ResRet.{kind} @dx.op.bufferLoad.{kind}(i32, %dx.types.Handle, i32, i32)
declare void @dx.op.bufferStore.{kind}(i32, %dx.types.Handle, i32, i32, {ty}, {ty}, {ty}, {ty}, i8)
%dx.types.Dimensions = type {{ i32, i32, i32, i32 }}
declare %dx.types.Dimensions @dx.op.getDimensions(i32, %dx.types.Handle, i32)
define void @main() {{
  %t = call %dx.types.Handle @dx.op.createHandle(i32 57, i8 0, i32 0, i32 0, i1 false)
  %u = call %dx.types.Handle @dx.op.createHandle(i32 57, i8 1, i32 0, i32 0, i1 false)
{body}  ret void
}}
!dx.shaderModel = !{{!0}}
!dx.entryPoints = !{{!1}}
!dx.resources = !{{!2}}
!0 = !{{!"cs", i32 6, i32 5}}
!1 = !{{void ()* @main, !"main", null, !2, !9}}
!2 = !{{!3, !4, null, null}}
!3 = !{{!5}}
!4 = !{{!6}}
!5 = !{{i32 0, i8* undef, !"src", i32 0, i32 0, i32 1, i32 10, i32 0, !7}}
!6 = !{{i32 0, i8* undef, !"dst", i32 0, i32 0, i32 1, i32 10, i1 false, i1 false, i1 false, !8}}
!7 = !{{i32 0, i32 {src}}}
!8 = !{{i32 0, i32 {dst}}}
!9 = !{{i32 4, !10}}
!10 = !{{i32 1, i32 1, i32 1}}
'''
    text = compile_ir(name, source, root)
    if copy:
        run_copy(name, text, ty)
    for token in ['air.read_texture_buffer_1d', 'air.write_texture_buffer_1d', *expected]:
        assert token in text, (name, token)
    assert 'fptrunc half' not in text, name

check('half-to-float', 8, 9, 'float', 'f32', ['fpext '])
check('float-to-half', 9, 8, 'float', 'f32', ['fptrunc '])
check('short-to-int', 2, 4, 'i32', 'i32', ['sext '])
check('ushort-to-uint', 3, 5, 'i32', 'i32', ['zext '])
check('int-to-short', 4, 2, 'i32', 'i32', ['trunc '])
check('native-half', 8, 8, 'half', 'f16', ['v4f16'])

def run_copy(name, text, ty):
    # Keep the converted AIR control flow, indexing and descriptor accesses.
    # Replace the two Metal intrinsics only, then use the host ABI.
    ir = text[text.index('%argument_buffer_struct ='):text.index('declare ')]
    ir = re.sub(r' addrspace\(\d+\)| #\d+', '', ir)
    ir = re.sub(r'@air.read_texture_buffer_1d\.[\w.]+', '@read_texel', ir)
    ir = re.sub(r'@air.write_texture_buffer_1d\.[\w.]+', '@emit', ir)
    v = f'<4 x {ty}>'
    t = '%struct._texture_buffer_1d_t*'
    ir += f"""
declare {v} @fetch({t}, i32)
declare void @emit({t}, i32, {v}, i32)
define {{ {v}, i8 }} @read_texel({t} %t, i32 %i, i32 %access) {{
  %v = call {v} @fetch({t} %t, i32 %i)
  %r = insertvalue {{ {v}, i8 }} zeroinitializer, {v} %v, 0
  ret {{ {v}, i8 }} %r
}}
"""
    host = out / (name + '-host.ll')
    host.write_text(ir)
    subprocess.run([os.environ.get('HOST_CC', '/usr/bin/clang'), '-Wno-override-module',
                    '-Wall', '-Wextra', '-Werror', '-DLANE=' + ('float' if ty == 'float' else 'uint32_t'), host,
                    Path(__file__).with_name('typed_buffer_test.c'), '-o', out / name], check=True)
    subprocess.run([(out / name).resolve()], check=True)

for name, component, ty, kind in [('rgb32f', 9, 'float', 'f32'), ('rgb32i', 4, 'i32', 'i32'),
                                  ('rgb32u', 5, 'i32', 'i32')]:
    check(name, component, component, ty, kind, [], copy=True)

def legacy_copy():
    # The same operation in SM5 bytecode. Its UAV destination takes a
    # different descriptor path from a DXIL store or a DXBC read.
    body = []
    def inst(op, *args):
        body.extend([op | ((len(args) + 1) << 24), *args])
    inst(88 | (1 << 11), 0x107000, 0, 0x4444)   # dcl_resource_buffer uint4 t0
    inst(156 | (1 << 11), 0x11e000, 0, 0x4444)  # dcl_uav_typed_buffer uint4 u0
    inst(104, 2)                                 # dcl_temps 2
    inst(155, 1, 1, 1)                           # dcl_thread_group 1, 1, 1
    inst(121, 0x100012, 0, 0x107006, 0)           # bufinfo r0.x, t0
    inst(121, 0x100022, 0, 0x11e006, 0)           # bufinfo r0.y, u0
    inst(30, 0x100032, 0, 0x100e46, 0, 0x4002,   # iadd r0.xy, r0.xy, (-2, -1)
         0xfffffffe, 0xffffffff, 0, 0)
    inst(45, 0x1000f2, 1, 0x100006, 0, 0x107e46, 0)   # ld r1, r0.x, t0
    inst(164, 0x11e0f2, 0, 0x100556, 0, 0x100e46, 1) # store_uav_typed u0, r0.y, r1
    inst(62)                                          # ret
    code = words(0x50050, len(body) + 2, *body)
    shader = out / 'legacy.dxbc'
    shader.write_bytes(b'DXBC' + bytes(16) + words(1, 84 + len(code), 3, 44, 60, 76)
                       + b'ISGN' + words(8, 0, 8) + b'OSGN' + words(8, 0, 8)
                       + b'SHEX' + words(len(code)) + code)
    run_copy('legacy', convert('legacy', shader, root), 'i32')

legacy_copy()

# The same unbounded SRV range holds a colour texture and a shadow map.
# Use the green and blue lanes in the result. A depth read loses both.
mixed_root = out / 'mixed.rts'
mixed_root.write_bytes(chunk(b'RTS0', words(
    1, 2, 24, 0, 124, 0, 0, 0, 48, 0, 0, 96,
    2, 56, 1, 1, 0, 0, 0, 0, 0xffffffff, 0, 24, 1,
    1, 104, 3, 2, 0, 0, 0)))

def mixed(name, cmp_op, cmp_opcode, cmp_offsets, component):
    source = f'''target triple = "dxil-ms-dx"
%dx.types.Handle = type {{ i8* }}
%dx.types.ResRet.f32 = type {{ float, float, float, float, i32 }}
declare %dx.types.Handle @dx.op.createHandle(i32, i8, i32, i32, i1)
declare %dx.types.ResRet.f32 @dx.op.sampleLevel.f32(i32, %dx.types.Handle, %dx.types.Handle, float, float, float, float, i32, i32, i32, float)
declare %dx.types.ResRet.f32 @dx.op.{cmp_op}.f32(i32, %dx.types.Handle, %dx.types.Handle, float, float, float, float, i32, i32, i32, float)
declare void @dx.op.bufferStore.f32(i32, %dx.types.Handle, i32, i32, float, float, float, float, i8)
define void @main() {{
  %t = call %dx.types.Handle @dx.op.createHandle(i32 57, i8 0, i32 0, i32 1, i1 false)
  %d = call %dx.types.Handle @dx.op.createHandle(i32 57, i8 0, i32 0, i32 3, i1 false)
  %s = call %dx.types.Handle @dx.op.createHandle(i32 57, i8 3, i32 0, i32 0, i1 false)
  %c = call %dx.types.Handle @dx.op.createHandle(i32 57, i8 3, i32 1, i32 1, i1 false)
  %u = call %dx.types.Handle @dx.op.createHandle(i32 57, i8 1, i32 0, i32 0, i1 false)
  %tex = call %dx.types.ResRet.f32 @dx.op.sampleLevel.f32(i32 62, %dx.types.Handle %t, %dx.types.Handle %s, float 0.5, float 0.5, float undef, float undef, i32 0, i32 0, i32 undef, float 0.0)
  %shadow = call %dx.types.ResRet.f32 @dx.op.{cmp_op}.f32(i32 {cmp_opcode}, %dx.types.Handle %d, %dx.types.Handle %c, float 0.5, float 0.5, float undef, float undef, i32 0, i32 0, i32 {cmp_offsets}, float 0.5)
  %g = extractvalue %dx.types.ResRet.f32 %tex, 1
  %b = extractvalue %dx.types.ResRet.f32 %tex, 2
  %v = extractvalue %dx.types.ResRet.f32 %shadow, 0
  call void @dx.op.bufferStore.f32(i32 69, %dx.types.Handle %u, i32 0, i32 undef, float %g, float %b, float %v, float 1.0, i8 15)
  ret void
}}
!dx.shaderModel = !{{!0}}
!dx.entryPoints = !{{!1}}
!dx.resources = !{{!2}}
!0 = !{{!"cs", i32 6, i32 5}}
!1 = !{{void ()* @main, !"main", null, !2, !9}}
!2 = !{{!3, !4, null, !11}}
!3 = !{{!5}}
!4 = !{{!6}}
!5 = !{{i32 0, i8* undef, !"textures", i32 24, i32 0, i32 -1, i32 2, i32 0, !7}}
!6 = !{{i32 0, i8* undef, !"out", i32 0, i32 0, i32 1, i32 10, i1 false, i1 false, i1 false, !8}}
!7 = !{{i32 0, i32 {component}}}
!8 = !{{i32 0, i32 9}}
!9 = !{{i32 4, !10}}
!10 = !{{i32 1, i32 1, i32 1}}
!11 = !{{!12, !13}}
!12 = !{{i32 0, i8* undef, !"linear", i32 0, i32 0, i32 1, i32 0, null}}
!13 = !{{i32 1, i8* undef, !"shadow", i32 0, i32 1, i32 1, i32 1, null}}
'''
    text = compile_ir(name, source, mixed_root)
    colour = 'v4f16' if component == 8 else 'v4f32'
    compare = 'gather' if cmp_opcode == 74 else 'sample'
    assert '@air.sample_texture_2d.' + colour in text, name
    assert '@air.' + compare + '_compare_depth_2d.' in text, name
    assert '@air.sample_depth_2d.' not in text, name

mixed('colour-shadow', 'sampleCmpLevelZero', 65, 'undef', 8)
mixed('colour-gather', 'textureGatherCmp', 74, '0', 9)
