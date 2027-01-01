#!/usr/bin/env python3
# SPDX-License-Identifier: MIT
"""Self-contained regression test for DXBC stage producer/consumer signature matching.

Usage: python3 check-stage-signatures.py ROOT OUT
Requires airconv-build.sh ROOT airconv_mac and a Metal 4 Mac.
Builds synthetic self-written DXBC shaders (never game shaders) covering:
  - GS with stripped/empty ISGN+OSGN declaring dcl_output o0.xy -> PS user(reg0_0)
  - GS with packed OSGN (o0.xy float + o0.zw uint) under one dcl_output o0.xyzw
  - GS with unwritten non-SV OSGN entry omitted from SHEX dcl_output
  - GS with SV_ClipDistance0 at reg 2 (draw-vertex + mesh paths)
  - Tessellation DS with stripped/empty OSGN declaring dcl_output o0.xy (mesh + post-tess)
"""
import re
import subprocess
import sys
from pathlib import Path

here = Path(__file__).resolve().parent
sys.path.insert(0, str(here.parent))
import make_dxbc as dx  # noqa: E402

DCL_GS_OUT_TOPO = 92
DCL_GS_IN_PRIM = 93
DCL_GS_MAX_VERTS = 94
DCL_INPUT = 95
DCL_INPUT_SGV = 96
DCL_INPUT_SIV = 97
DCL_INPUT_PS = 98
DCL_INPUT_PS_SIV = 100
DCL_OUTPUT = 101
DCL_OUTPUT_SIV = 103
DCL_GLOBAL_FLAGS = 106
HS_DECLS = 113
HS_CONTROL_POINT_PHASE = 114
HS_FORK_PHASE = 115
EMIT_STREAM = 117
DCL_STREAM = 143
DCL_IN_CP_COUNT = 147
DCL_OUT_CP_COUNT = 148
DCL_TESS_DOMAIN = 149
DCL_TESS_PART = 150
DCL_TESS_OUT_PRIM = 151
DCL_HS_MAX_TESS = 152

NAME_CLIP_DISTANCE = 2
NAME_FINAL_TRI_U = 17
NAME_FINAL_TRI_V = 18
NAME_FINAL_TRI_W = 19
NAME_FINAL_TRI_IN = 20

INTERP_CONSTANT = 1
INTERP_LINEAR = 2
INTERP_LINEAR_NOPERSP = 4

OP_STREAM = 16
OP_OUT_CP_ID = 22
OP_IN_CP = 25
OP_IN_DOMAIN = 28


def inst(op, *args, extra=0):
    return [dx.opcode(op, 1 + len(args), extra), *args]


def mask_op_2d(kind, mask):
    return 2 | (mask << 4) | (kind << 12) | (2 << 20)


def swz_op_2d(kind, swizzle):
    sel = 0
    for i, c in enumerate(swizzle):
        sel |= 'xyzw'.index(c) << (2 * i)
    return 2 | (1 << 2) | (sel << 4) | (kind << 12) | (2 << 20)


def sel_op_2d(kind, comp):
    return 2 | (2 << 2) | ('xyzw'.index(comp) << 4) | (kind << 12) | (2 << 20)


def stream_op():
    return (OP_STREAM << 12) | (1 << 20)


def shex(stage_id, instrs):
    body = [w for ins in instrs for w in ins]
    return dx.tokens([(stage_id << 16) | 0x50, 2 + len(body)] + body)


def make_vs_uv_pos_layer():
    """VS emitting o0.xy (UV), o1.xyzw (SV_Position), o2.x (layer)."""
    return dx.container([
        (b'ISGN', dx.signature([('SV_VertexID', 0, dx.NAME_VERTEX_ID, dx.UINT, 0, 0x1, 0x1)])),
        (b'OSGN', dx.signature([
            ('TEXCOORD', 0, dx.NAME_UNDEFINED, dx.FLOAT, 0, 0x3, 0x0),
            ('SV_Position', 0, dx.NAME_POSITION, dx.FLOAT, 1, 0xF, 0x0),
            ('TEXCOORD', 2, dx.NAME_UNDEFINED, dx.UINT, 2, 0x1, 0x0),
        ])),
        (b'SHEX', shex(1, [
            inst(DCL_INPUT_SGV, dx.mask_operand(dx.INPUT, 0x1), 0, dx.NAME_VERTEX_ID),
            inst(DCL_OUTPUT, dx.mask_operand(dx.OUTPUT, 0x3), 0),
            inst(DCL_OUTPUT_SIV, dx.mask_operand(dx.OUTPUT, 0xF), 1, dx.NAME_POSITION),
            inst(DCL_OUTPUT, dx.mask_operand(dx.OUTPUT, 0x1), 2),
            inst(dx.MOV, dx.mask_operand(dx.OUTPUT, 0x3), 0, dx.IMM32X4, dx.f32(0.25), dx.f32(0.5), 0, 0),
            inst(dx.MOV, dx.mask_operand(dx.OUTPUT, 0xF), 1, dx.IMM32X4, 0, 0, 0, dx.f32(1.0)),
            inst(dx.MOV, dx.mask_operand(dx.OUTPUT, 0x1), 2, dx.IMM32, 0),
            inst(dx.RET),
        ])),
    ])


def make_gs_passthrough(osgn_entries, emit_dcl_o0=True, empty_isgn=False):
    """GS forwarding 3 vertices: o0.xy (UV), o1.xyzw (SV_Position), o2.x (RTArrayIndex)."""
    ins = [
        inst(DCL_GLOBAL_FLAGS, extra=1 << 11),
        inst(DCL_INPUT, mask_op_2d(dx.INPUT, 0x3), 3, 0),
        inst(DCL_INPUT_SIV, mask_op_2d(dx.INPUT, 0xF), 3, 1, dx.NAME_POSITION),
        inst(DCL_INPUT, mask_op_2d(dx.INPUT, 0x1), 3, 2),
        inst(DCL_GS_IN_PRIM, extra=3 << 11),      # triangle
        inst(DCL_STREAM, stream_op(), 0),
        inst(DCL_GS_OUT_TOPO, extra=5 << 11),     # trianglestrip
    ]
    if emit_dcl_o0:
        ins.append(inst(DCL_OUTPUT, dx.mask_operand(dx.OUTPUT, 0x3), 0))
    ins += [
        inst(DCL_OUTPUT_SIV, dx.mask_operand(dx.OUTPUT, 0xF), 1, dx.NAME_POSITION),
        inst(DCL_OUTPUT_SIV, dx.mask_operand(dx.OUTPUT, 0x1), 2, dx.NAME_RENDER_TARGET_ARRAY_INDEX),
        inst(DCL_GS_MAX_VERTS, 3),
    ]
    for v in range(3):
        if emit_dcl_o0:
            ins.append(inst(dx.MOV, dx.mask_operand(dx.OUTPUT, 0x3), 0, swz_op_2d(dx.INPUT, 'xyxx'), v, 0))
        ins += [
            inst(dx.MOV, dx.mask_operand(dx.OUTPUT, 0xF), 1, swz_op_2d(dx.INPUT, 'xyzw'), v, 1),
            inst(dx.MOV, dx.mask_operand(dx.OUTPUT, 0x1), 2, sel_op_2d(dx.INPUT, 'x'), v, 2),
            inst(EMIT_STREAM, stream_op(), 0),
        ]
    ins.append(inst(dx.RET))
    isgn = [] if empty_isgn else [
        ('TEXCOORD', 0, dx.NAME_UNDEFINED, dx.FLOAT, 0, 0x3, 0x3),
        ('SV_Position', 0, dx.NAME_POSITION, dx.FLOAT, 1, 0xF, 0xF),
        ('TEXCOORD', 2, dx.NAME_UNDEFINED, dx.UINT, 2, 0x1, 0x1),
    ]
    return dx.container([
        (b'ISGN', dx.signature(isgn)),
        (b'OSGN', dx.signature(osgn_entries)),
        (b'SHEX', shex(2, ins)),
    ])


def make_ps_uv_pos_layer(with_layer=True):
    ins = [
        inst(DCL_INPUT_PS, dx.mask_operand(dx.INPUT, 0x3), 0, extra=INTERP_LINEAR_NOPERSP << 11),
        inst(DCL_INPUT_PS_SIV, dx.mask_operand(dx.INPUT, 0xF), 1, dx.NAME_POSITION, extra=INTERP_LINEAR_NOPERSP << 11),
    ]
    isgn = [
        ('TEXCOORD', 0, dx.NAME_UNDEFINED, dx.FLOAT, 0, 0x3, 0x3),
        ('SV_Position', 0, dx.NAME_POSITION, dx.FLOAT, 1, 0xF, 0xF),
    ]
    if with_layer:
        ins.append(inst(DCL_INPUT_PS_SIV, dx.mask_operand(dx.INPUT, 0x1), 2, dx.NAME_RENDER_TARGET_ARRAY_INDEX,
                        extra=INTERP_CONSTANT << 11))
        isgn.append(('SV_RenderTargetArrayIndex', 0, dx.NAME_RENDER_TARGET_ARRAY_INDEX, dx.UINT, 2, 0x1, 0x1))
    ins += [
        inst(DCL_OUTPUT, dx.mask_operand(dx.OUTPUT, 0xF), 0),
        inst(dx.MOV, dx.mask_operand(dx.OUTPUT, 0x3), 0, dx.swizzle_operand(dx.INPUT, 'xyxx'), 0),
        inst(dx.MOV, dx.mask_operand(dx.OUTPUT, 0xC), 0, dx.IMM32X4, 0, 0, 0, dx.f32(1.0)),
        inst(dx.RET),
    ]
    return dx.container([
        (b'ISGN', dx.signature(isgn)),
        (b'OSGN', dx.signature([('SV_Target', 0, dx.NAME_TARGET, dx.FLOAT, 0, 0xF, 0x0)])),
        (b'SHEX', shex(0, ins)),
    ])


def make_vs_packed():
    return dx.container([
        (b'ISGN', dx.signature([('SV_VertexID', 0, dx.NAME_VERTEX_ID, dx.UINT, 0, 0x1, 0x1)])),
        (b'OSGN', dx.signature([
            ('TEXCOORD', 0, dx.NAME_UNDEFINED, dx.FLOAT, 0, 0x3, 0x0),
            ('TEXCOORD', 1, dx.NAME_UNDEFINED, dx.UINT, 0, 0xC, 0x0),
            ('SV_Position', 0, dx.NAME_POSITION, dx.FLOAT, 1, 0xF, 0x0),
        ])),
        (b'SHEX', shex(1, [
            inst(DCL_INPUT_SGV, dx.mask_operand(dx.INPUT, 0x1), 0, dx.NAME_VERTEX_ID),
            inst(DCL_OUTPUT, dx.mask_operand(dx.OUTPUT, 0xF), 0),
            inst(DCL_OUTPUT_SIV, dx.mask_operand(dx.OUTPUT, 0xF), 1, dx.NAME_POSITION),
            inst(dx.MOV, dx.mask_operand(dx.OUTPUT, 0xF), 0, dx.IMM32X4, dx.f32(0.5), dx.f32(0.25), 7, 9),
            inst(dx.MOV, dx.mask_operand(dx.OUTPUT, 0xF), 1, dx.IMM32X4, 0, 0, 0, dx.f32(1.0)),
            inst(dx.RET),
        ])),
    ])


def make_gs_packed():
    """GS with packed OSGN (o0.xy float + o0.zw uint) under a single dcl_output o0.xyzw."""
    ins = [
        inst(DCL_INPUT, mask_op_2d(dx.INPUT, 0xF), 3, 0),
        inst(DCL_INPUT_SIV, mask_op_2d(dx.INPUT, 0xF), 3, 1, dx.NAME_POSITION),
        inst(DCL_GS_IN_PRIM, extra=3 << 11),
        inst(DCL_STREAM, stream_op(), 0),
        inst(DCL_GS_OUT_TOPO, extra=5 << 11),
        inst(DCL_OUTPUT, dx.mask_operand(dx.OUTPUT, 0xF), 0),
        inst(DCL_OUTPUT_SIV, dx.mask_operand(dx.OUTPUT, 0xF), 1, dx.NAME_POSITION),
        inst(DCL_GS_MAX_VERTS, 3),
    ]
    for v in range(3):
        ins += [
            inst(dx.MOV, dx.mask_operand(dx.OUTPUT, 0xF), 0, swz_op_2d(dx.INPUT, 'xyzw'), v, 0),
            inst(dx.MOV, dx.mask_operand(dx.OUTPUT, 0xF), 1, swz_op_2d(dx.INPUT, 'xyzw'), v, 1),
            inst(EMIT_STREAM, stream_op(), 0),
        ]
    ins.append(inst(dx.RET))
    sigs = [
        ('TEXCOORD', 0, dx.NAME_UNDEFINED, dx.FLOAT, 0, 0x3, 0x0),
        ('TEXCOORD', 1, dx.NAME_UNDEFINED, dx.UINT, 0, 0xC, 0x0),
        ('SV_Position', 0, dx.NAME_POSITION, dx.FLOAT, 1, 0xF, 0x0),
    ]
    return dx.container([
        (b'ISGN', dx.signature([(a, b, c, d, e, f, f) for a, b, c, d, e, f, _ in sigs])),
        (b'OSGN', dx.signature(sigs)),
        (b'SHEX', shex(2, ins)),
    ])


def make_ps_packed():
    return dx.container([
        (b'ISGN', dx.signature([
            ('TEXCOORD', 0, dx.NAME_UNDEFINED, dx.FLOAT, 0, 0x3, 0x3),
            ('TEXCOORD', 1, dx.NAME_UNDEFINED, dx.UINT, 0, 0xC, 0xC),
            ('SV_Position', 0, dx.NAME_POSITION, dx.FLOAT, 1, 0xF, 0xF),
        ])),
        (b'OSGN', dx.signature([('SV_Target', 0, dx.NAME_TARGET, dx.FLOAT, 0, 0xF, 0x0)])),
        (b'SHEX', shex(0, [
            inst(DCL_INPUT_PS, dx.mask_operand(dx.INPUT, 0x3), 0, extra=INTERP_LINEAR << 11),
            inst(DCL_INPUT_PS, dx.mask_operand(dx.INPUT, 0xC), 0, extra=INTERP_CONSTANT << 11),
            inst(DCL_INPUT_PS_SIV, dx.mask_operand(dx.INPUT, 0xF), 1, dx.NAME_POSITION, extra=INTERP_LINEAR_NOPERSP << 11),
            inst(DCL_OUTPUT, dx.mask_operand(dx.OUTPUT, 0xF), 0),
            inst(dx.MOV, dx.mask_operand(dx.OUTPUT, 0xF), 0, dx.swizzle_operand(dx.INPUT, 'xyzw'), 0),
            inst(dx.RET),
        ])),
    ])


def make_vs_clip():
    return dx.container([
        (b'ISGN', dx.signature([('SV_VertexID', 0, dx.NAME_VERTEX_ID, dx.UINT, 0, 0x1, 0x1)])),
        (b'OSGN', dx.signature([
            ('TEXCOORD', 0, dx.NAME_UNDEFINED, dx.FLOAT, 0, 0x3, 0x0),
            ('SV_Position', 0, dx.NAME_POSITION, dx.FLOAT, 1, 0xF, 0x0),
            ('SV_ClipDistance', 0, NAME_CLIP_DISTANCE, dx.FLOAT, 2, 0x1, 0x0),
        ])),
        (b'SHEX', shex(1, [
            inst(DCL_INPUT_SGV, dx.mask_operand(dx.INPUT, 0x1), 0, dx.NAME_VERTEX_ID),
            inst(DCL_OUTPUT, dx.mask_operand(dx.OUTPUT, 0x3), 0),
            inst(DCL_OUTPUT_SIV, dx.mask_operand(dx.OUTPUT, 0xF), 1, dx.NAME_POSITION),
            inst(DCL_OUTPUT_SIV, dx.mask_operand(dx.OUTPUT, 0x1), 2, NAME_CLIP_DISTANCE),
            inst(dx.MOV, dx.mask_operand(dx.OUTPUT, 0x3), 0, dx.IMM32X4, dx.f32(0.5), dx.f32(0.5), 0, 0),
            inst(dx.MOV, dx.mask_operand(dx.OUTPUT, 0xF), 1, dx.IMM32X4, 0, 0, 0, dx.f32(1.0)),
            inst(dx.MOV, dx.mask_operand(dx.OUTPUT, 0x1), 2, dx.IMM32, dx.f32(1.0)),
            inst(dx.RET),
        ])),
    ])


def make_gs_clip():
    ins = [
        inst(DCL_INPUT, mask_op_2d(dx.INPUT, 0x3), 3, 0),
        inst(DCL_INPUT_SIV, mask_op_2d(dx.INPUT, 0xF), 3, 1, dx.NAME_POSITION),
        inst(DCL_INPUT_SIV, mask_op_2d(dx.INPUT, 0x1), 3, 2, NAME_CLIP_DISTANCE),
        inst(DCL_GS_IN_PRIM, extra=3 << 11),
        inst(DCL_STREAM, stream_op(), 0),
        inst(DCL_GS_OUT_TOPO, extra=5 << 11),
        inst(DCL_OUTPUT, dx.mask_operand(dx.OUTPUT, 0x3), 0),
        inst(DCL_OUTPUT_SIV, dx.mask_operand(dx.OUTPUT, 0xF), 1, dx.NAME_POSITION),
        inst(DCL_OUTPUT_SIV, dx.mask_operand(dx.OUTPUT, 0x1), 2, NAME_CLIP_DISTANCE),
        inst(DCL_GS_MAX_VERTS, 3),
    ]
    for v in range(3):
        ins += [
            inst(dx.MOV, dx.mask_operand(dx.OUTPUT, 0x3), 0, swz_op_2d(dx.INPUT, 'xyxx'), v, 0),
            inst(dx.MOV, dx.mask_operand(dx.OUTPUT, 0xF), 1, swz_op_2d(dx.INPUT, 'xyzw'), v, 1),
            inst(dx.MOV, dx.mask_operand(dx.OUTPUT, 0x1), 2, sel_op_2d(dx.INPUT, 'x'), v, 2),
            inst(EMIT_STREAM, stream_op(), 0),
        ]
    ins.append(inst(dx.RET))
    sigs = [
        ('TEXCOORD', 0, dx.NAME_UNDEFINED, dx.FLOAT, 0, 0x3, 0x0),
        ('SV_Position', 0, dx.NAME_POSITION, dx.FLOAT, 1, 0xF, 0x0),
        ('SV_ClipDistance', 0, NAME_CLIP_DISTANCE, dx.FLOAT, 2, 0x1, 0x0),
    ]
    return dx.container([
        (b'ISGN', dx.signature([(a, b, c, d, e, f, f) for a, b, c, d, e, f, _ in sigs])),
        (b'OSGN', dx.signature(sigs)),
        (b'SHEX', shex(2, ins)),
    ])


def make_ps_clip():
    return dx.container([
        (b'ISGN', dx.signature([
            ('TEXCOORD', 0, dx.NAME_UNDEFINED, dx.FLOAT, 0, 0x3, 0x3),
            ('SV_Position', 0, dx.NAME_POSITION, dx.FLOAT, 1, 0xF, 0xF),
            ('SV_ClipDistance', 0, NAME_CLIP_DISTANCE, dx.FLOAT, 2, 0x1, 0x1),
        ])),
        (b'OSGN', dx.signature([('SV_Target', 0, dx.NAME_TARGET, dx.FLOAT, 0, 0xF, 0x0)])),
        (b'SHEX', shex(0, [
            inst(DCL_INPUT_PS, dx.mask_operand(dx.INPUT, 0x3), 0, extra=INTERP_LINEAR << 11),
            inst(DCL_INPUT_PS_SIV, dx.mask_operand(dx.INPUT, 0xF), 1, dx.NAME_POSITION, extra=INTERP_LINEAR_NOPERSP << 11),
            inst(DCL_INPUT_PS_SIV, dx.mask_operand(dx.INPUT, 0x1), 2, NAME_CLIP_DISTANCE, extra=INTERP_LINEAR << 11),
            inst(DCL_OUTPUT, dx.mask_operand(dx.OUTPUT, 0xF), 0),
            inst(dx.MOV, dx.mask_operand(dx.OUTPUT, 0x3), 0, dx.swizzle_operand(dx.INPUT, 'xyxx'), 0),
            inst(dx.MOV, dx.mask_operand(dx.OUTPUT, 0x4), 0, dx.select_operand(dx.INPUT, 'x'), 2),
            inst(dx.MOV, dx.mask_operand(dx.OUTPUT, 0x8), 0, dx.IMM32, dx.f32(1.0)),
            inst(dx.RET),
        ])),
    ])


def make_vs_tess():
    return dx.container([
        (b'ISGN', dx.signature([('SV_VertexID', 0, dx.NAME_VERTEX_ID, dx.UINT, 0, 0x1, 0x1)])),
        (b'OSGN', dx.signature([
            ('TEXCOORD', 0, dx.NAME_UNDEFINED, dx.FLOAT, 0, 0x3, 0x0),
            ('POSITION', 0, dx.NAME_UNDEFINED, dx.FLOAT, 1, 0xF, 0x0),
        ])),
        (b'SHEX', shex(1, [
            inst(DCL_INPUT_SGV, dx.mask_operand(dx.INPUT, 0x1), 0, dx.NAME_VERTEX_ID),
            inst(DCL_OUTPUT, dx.mask_operand(dx.OUTPUT, 0x3), 0),
            inst(DCL_OUTPUT, dx.mask_operand(dx.OUTPUT, 0xF), 1),
            inst(dx.MOV, dx.mask_operand(dx.OUTPUT, 0x3), 0, dx.IMM32X4, dx.f32(0.5), dx.f32(0.5), 0, 0),
            inst(dx.MOV, dx.mask_operand(dx.OUTPUT, 0xF), 1, dx.IMM32X4, 0, 0, 0, dx.f32(1.0)),
            inst(dx.RET),
        ])),
    ])


def make_hs_tess():
    cp_id_decl = (OP_OUT_CP_ID << 12)
    def vicp_rel_swz(swz):
        sel = 0
        for i, c in enumerate(swz):
            sel |= 'xyzw'.index(c) << (2 * i)
        return 2 | (1 << 2) | (sel << 4) | (OP_IN_CP << 12) | (2 << 20) | (2 << 22)

    return dx.container([
        (b'ISGN', dx.signature([
            ('TEXCOORD', 0, dx.NAME_UNDEFINED, dx.FLOAT, 0, 0x3, 0x3),
            ('POSITION', 0, dx.NAME_UNDEFINED, dx.FLOAT, 1, 0xF, 0xF),
        ])),
        (b'OSGN', dx.signature([
            ('TEXCOORD', 0, dx.NAME_UNDEFINED, dx.FLOAT, 0, 0x3, 0x0),
            ('POSITION', 0, dx.NAME_UNDEFINED, dx.FLOAT, 1, 0xF, 0x0),
        ])),
        (b'PCSG', dx.signature([
            ('SV_TessFactor', 0, NAME_FINAL_TRI_U, dx.FLOAT, 0, 0x1, 0x0),
            ('SV_TessFactor', 1, NAME_FINAL_TRI_V, dx.FLOAT, 1, 0x1, 0x0),
            ('SV_TessFactor', 2, NAME_FINAL_TRI_W, dx.FLOAT, 2, 0x1, 0x0),
            ('SV_InsideTessFactor', 0, NAME_FINAL_TRI_IN, dx.FLOAT, 3, 0x1, 0x0),
        ])),
        (b'SHEX', shex(3, [
            inst(HS_DECLS),
            inst(DCL_IN_CP_COUNT, extra=3 << 11),
            inst(DCL_OUT_CP_COUNT, extra=3 << 11),
            inst(DCL_TESS_DOMAIN, extra=2 << 11),
            inst(DCL_TESS_PART, extra=1 << 11),
            inst(DCL_TESS_OUT_PRIM, extra=3 << 11),
            inst(DCL_HS_MAX_TESS, dx.f32(4.0)),

            inst(HS_CONTROL_POINT_PHASE),
            inst(DCL_INPUT, cp_id_decl),
            inst(DCL_INPUT, mask_op_2d(OP_IN_CP, 0x3), 3, 0),
            inst(DCL_INPUT, mask_op_2d(OP_IN_CP, 0xF), 3, 1),
            inst(DCL_OUTPUT, dx.mask_operand(dx.OUTPUT, 0x3), 0),
            inst(DCL_OUTPUT, dx.mask_operand(dx.OUTPUT, 0xF), 1),
            inst(dx.MOV, dx.mask_operand(dx.OUTPUT, 0x3), 0, vicp_rel_swz('xyxx'), cp_id_decl, 0),
            inst(dx.MOV, dx.mask_operand(dx.OUTPUT, 0xF), 1, vicp_rel_swz('xyzw'), cp_id_decl, 1),
            inst(dx.RET),

            inst(HS_FORK_PHASE),
            inst(DCL_OUTPUT_SIV, dx.mask_operand(dx.OUTPUT, 0x1), 0, NAME_FINAL_TRI_U),
            inst(DCL_OUTPUT_SIV, dx.mask_operand(dx.OUTPUT, 0x1), 1, NAME_FINAL_TRI_V),
            inst(DCL_OUTPUT_SIV, dx.mask_operand(dx.OUTPUT, 0x1), 2, NAME_FINAL_TRI_W),
            inst(DCL_OUTPUT_SIV, dx.mask_operand(dx.OUTPUT, 0x1), 3, NAME_FINAL_TRI_IN),
            inst(dx.MOV, dx.mask_operand(dx.OUTPUT, 0x1), 0, dx.IMM32, dx.f32(2.0)),
            inst(dx.MOV, dx.mask_operand(dx.OUTPUT, 0x1), 1, dx.IMM32, dx.f32(2.0)),
            inst(dx.MOV, dx.mask_operand(dx.OUTPUT, 0x1), 2, dx.IMM32, dx.f32(2.0)),
            inst(dx.MOV, dx.mask_operand(dx.OUTPUT, 0x1), 3, dx.IMM32, dx.f32(2.0)),
            inst(dx.RET),
        ])),
    ])


def make_ds_stripped():
    vdomain_xyz = 2 | (0x7 << 4) | (OP_IN_DOMAIN << 12)
    return dx.container([
        (b'ISGN', dx.signature([])),
        (b'OSGN', dx.signature([])),
        (b'SHEX', shex(4, [
            inst(DCL_IN_CP_COUNT, extra=3 << 11),
            inst(DCL_TESS_DOMAIN, extra=2 << 11),
            inst(DCL_INPUT, vdomain_xyz),
            inst(DCL_INPUT, mask_op_2d(OP_IN_CP, 0x3), 3, 0),
            inst(DCL_INPUT, mask_op_2d(OP_IN_CP, 0xF), 3, 1),
            inst(DCL_OUTPUT, dx.mask_operand(dx.OUTPUT, 0x3), 0),
            inst(DCL_OUTPUT_SIV, dx.mask_operand(dx.OUTPUT, 0xF), 1, dx.NAME_POSITION),
            inst(dx.MOV, dx.mask_operand(dx.OUTPUT, 0x3), 0, swz_op_2d(OP_IN_CP, 'xyxx'), 0, 0),
            inst(dx.MOV, dx.mask_operand(dx.OUTPUT, 0xF), 1, swz_op_2d(OP_IN_CP, 'xyzw'), 0, 1),
            inst(dx.RET),
        ])),
    ])


def main():
    if len(sys.argv) != 3:
        sys.exit(f"usage: {sys.argv[0]} ROOT OUT")
    root, out = Path(sys.argv[1]).resolve(), Path(sys.argv[2]).resolve()
    out.mkdir(parents=True, exist_ok=True)
    shaders = out / 'shaders'
    shaders.mkdir(exist_ok=True)

    (shaders / 'vs_uv_pos_layer.dxbc').write_bytes(make_vs_uv_pos_layer())
    (shaders / 'gs_stripped_osgn.dxbc').write_bytes(make_gs_passthrough([], emit_dcl_o0=True, empty_isgn=True))
    (shaders / 'gs_unwritten_osgn.dxbc').write_bytes(make_gs_passthrough([
        ('TEXCOORD', 0, dx.NAME_UNDEFINED, dx.FLOAT, 0, 0x3, 0x0),
        ('SV_Position', 0, dx.NAME_POSITION, dx.FLOAT, 1, 0xF, 0x0),
        ('SV_RenderTargetArrayIndex', 0, dx.NAME_RENDER_TARGET_ARRAY_INDEX, dx.UINT, 2, 0x1, 0x0),
    ], emit_dcl_o0=False, empty_isgn=False))
    (shaders / 'ps_uv_pos_layer.dxbc').write_bytes(make_ps_uv_pos_layer(with_layer=True))
    (shaders / 'ps_uv_pos.dxbc').write_bytes(make_ps_uv_pos_layer(with_layer=False))
    (shaders / 'vs_packed.dxbc').write_bytes(make_vs_packed())
    (shaders / 'gs_packed_osgn.dxbc').write_bytes(make_gs_packed())
    (shaders / 'ps_packed.dxbc').write_bytes(make_ps_packed())
    (shaders / 'vs_clip.dxbc').write_bytes(make_vs_clip())
    (shaders / 'gs_clip.dxbc').write_bytes(make_gs_clip())
    (shaders / 'ps_clip.dxbc').write_bytes(make_ps_clip())
    (shaders / 'vs_tess.dxbc').write_bytes(make_vs_tess())
    (shaders / 'hs_tess.dxbc').write_bytes(make_hs_tess())
    (shaders / 'ds_stripped_osgn.dxbc').write_bytes(make_ds_stripped())

    mac, llvm = root / '.tools/airconv-mac', root / '.tools/llvm15-mac/lib'
    build = (here.parent / 'airconv-build.sh').read_text()
    libraries = re.search(r'LLVM_LIBS="(.*?)"', build, re.S)[1].split()
    exe = out / 'stage_signatures_test'
    subprocess.run([
        'clang++', '-std=c++20', '-O1', '-mmacosx-version-min=26.0', '-fobjc-arc',
        '-Wall', '-Wextra', '-Werror', '-DAIRCONV_STATIC',
        '-I', mac / 'include', here / 'stage_signatures_test.mm', '-o', exe,
        mac / 'lib/libairconv.a', '-L', llvm, *('-l' + l for l in libraries),
        '-framework', 'Foundation', '-framework', 'Metal',
    ], check=True)
    r = subprocess.run([exe, shaders])
    sys.exit(r.returncode)


if __name__ == '__main__':
    main()
