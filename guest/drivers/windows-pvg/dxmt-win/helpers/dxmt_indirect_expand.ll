; SPDX-License-Identifier: MIT
;
; dxmt_indirect_expand: one thread per command of a Direct3D 12
; ExecuteIndirect. It copies the command's draw or dispatch arguments into
; a buffer of Metal indirect arguments (whose layouts are Direct3D's), as
; zeros for a command at or past the count buffer's count (a draw of no
; instances, a dispatch of no groups), and copies the command's root
; constants and root descriptors into its own copy of the root arguments.
; A dispatch or rays over the limits of dxmt_dispatch_guard.ll run nothing.
; Three words behind the last command's arguments then hold its size for the
; log, or that of a dispatch with very many groups. Of several such commands
; one is told, and the three words may be from different ones.
; Our own helper (not one of DXMT's), written as AIR so air2metallib builds
; it with no Metal compiler; the D3D12 command list encodes the draws.
;
; params, in uint32 words:
;   0 stride        words per command in args
;   1 max_count     MaxCommandCount
;   2 use_count     nonzero when count[0] limits the commands
;   3 draw_src      word of the draw or dispatch arguments in a command
;   4 draw_words    4 (draw), 5 (indexed draw) or 3 (dispatch)
;   5 root_words    words per copy of the root arguments
;   6 op_count      root-argument copies below
;   7 mode          0 draw, 1 rays: DispatchRays width, height, depth to
;                   16x4x1 threadgroups, 2 dispatch
;   8 + 4k          op k: source word in the command, destination word in
;                   the root arguments, word count
source_filename = "ruxn_helpers"
target datalayout = "e-p:64:64:64-i1:8:8-i8:8:8-i16:16:16-i32:32:32-i64:64:64-f32:32:32-f64:64:64-v16:16:16-v24:32:32-v32:32:32-v48:64:64-v64:64:64-v96:128:128-v128:128:128-v192:256:256-v256:256:256-v512:512:512-v1024:1024:1024-n8:16:32"
target triple = "air64-apple-macosx15.0.0"

define void @dxmt_indirect_expand(i32 addrspace(1)* noalias nocapture readonly %args, i32 addrspace(1)* noalias nocapture readonly %count, i32 addrspace(1)* noalias nocapture readonly %params, i32 addrspace(1)* noalias nocapture %draws, i32 addrspace(1)* noalias nocapture %roots, <3 x i32> %pos_v) local_unnamed_addr {
entry:
  %i = extractelement <3 x i32> %pos_v, i32 0
  %max_p = getelementptr inbounds i32, i32 addrspace(1)* %params, i64 1
  %max = load i32, i32 addrspace(1)* %max_p, align 4
  %in_range = icmp ult i32 %i, %max
  br i1 %in_range, label %body, label %done

body:
  %stride = load i32, i32 addrspace(1)* %params, align 4
  %use_p = getelementptr inbounds i32, i32 addrspace(1)* %params, i64 2
  %use_count = load i32, i32 addrspace(1)* %use_p, align 4
  %src_p = getelementptr inbounds i32, i32 addrspace(1)* %params, i64 3
  %draw_src = load i32, i32 addrspace(1)* %src_p, align 4
  %dw_p = getelementptr inbounds i32, i32 addrspace(1)* %params, i64 4
  %draw_words = load i32, i32 addrspace(1)* %dw_p, align 4
  %rw_p = getelementptr inbounds i32, i32 addrspace(1)* %params, i64 5
  %root_words = load i32, i32 addrspace(1)* %rw_p, align 4
  %ops_p = getelementptr inbounds i32, i32 addrspace(1)* %params, i64 6
  %op_count = load i32, i32 addrspace(1)* %ops_p, align 4
  %has_count = icmp ne i32 %use_count, 0
  br i1 %has_count, label %read_count, label %have_count

read_count:
  %counted = load i32, i32 addrspace(1)* %count, align 4
  br label %have_count

have_count:
  %n = phi i32 [ %max, %body ], [ %counted, %read_count ]
  %active = icmp ult i32 %i, %n
  %rec = mul i32 %i, %stride
  %out = mul i32 %i, %draw_words
  %rec_src = add i32 %rec, %draw_src
  %ray_p = getelementptr inbounds i32, i32 addrspace(1)* %params, i64 7
  %mode = load i32, i32 addrspace(1)* %ray_p, align 4
  %rays = icmp eq i32 %mode, 1
  %sized = icmp ne i32 %mode, 0
  %look = and i1 %sized, %active
  br i1 %look, label %dimensions, label %checked

dimensions:
  %r64 = zext i32 %rec_src to i64
  %x_p = getelementptr inbounds i32, i32 addrspace(1)* %args, i64 %r64
  %y_p = getelementptr inbounds i32, i32 addrspace(1)* %x_p, i64 1
  %z_p = getelementptr inbounds i32, i32 addrspace(1)* %x_p, i64 2
  %x = load i32, i32 addrspace(1)* %x_p, align 4
  %y = load i32, i32 addrspace(1)* %y_p, align 4
  %z = load i32, i32 addrspace(1)* %z_p, align 4
  %x64 = zext i32 %x to i64
  %y64 = zext i32 %y to i64
  %z64 = zext i32 %z to i64
  %xy = mul i64 %x64, %y64
  %xyz = mul i64 %xy, %z64
  %plane_ok = icmp ule i64 %xy, 1073741824
  %size_ok = icmp ule i64 %xyz, 1073741824
  %rays_ok = and i1 %plane_ok, %size_ok
  %x_ok = icmp ult i32 %x, 65536
  %y_ok = icmp ult i32 %y, 65536
  %z_ok = icmp ult i32 %z, 65536
  %all_ok = icmp ule i64 %xyz, 16777216
  %xy_ok = and i1 %x_ok, %y_ok
  %sides_ok = and i1 %xy_ok, %z_ok
  %usual = and i1 %sides_ok, %all_ok
  %max_ok = select i1 %rays, i1 %rays_ok, i1 %sides_ok
  %quiet = select i1 %rays, i1 %rays_ok, i1 %usual
  %has_x = icmp ne i32 %x, 0
  %has_y = icmp ne i32 %y, 0
  %has_z = icmp ne i32 %z, 0
  %has_xy = and i1 %has_x, %has_y
  %not_empty = and i1 %has_xy, %has_z
  %limit = and i1 %max_ok, %not_empty
  %loud = xor i1 %quiet, true
  %tell = and i1 %loud, %not_empty
  br i1 %tell, label %note, label %checked

note:
  %all_words = mul i32 %max, %draw_words
  %note64 = zext i32 %all_words to i64
  %note_x = getelementptr inbounds i32, i32 addrspace(1)* %draws, i64 %note64
  %note_y = getelementptr inbounds i32, i32 addrspace(1)* %note_x, i64 1
  %note_z = getelementptr inbounds i32, i32 addrspace(1)* %note_x, i64 2
  store i32 %x, i32 addrspace(1)* %note_x, align 4
  store i32 %y, i32 addrspace(1)* %note_y, align 4
  store i32 %z, i32 addrspace(1)* %note_z, align 4
  br label %checked

checked:
  %ok = phi i1 [ true, %have_count ], [ %limit, %dimensions ], [ %limit, %note ]
  %valid = and i1 %ok, %active
  br label %draw_head

draw_head:
  %w = phi i32 [ 0, %checked ], [ %w_next, %draw_body ]
  %more_w = icmp ult i32 %w, %draw_words
  br i1 %more_w, label %draw_body, label %ops_start

draw_body:
  %s = add i32 %rec_src, %w
  %s64 = zext i32 %s to i64
  %sp = getelementptr inbounds i32, i32 addrspace(1)* %args, i64 %s64
  %v = load i32, i32 addrspace(1)* %sp, align 4
  %is_xy = icmp ult i32 %w, 2
  %tiles = and i1 %is_xy, %rays
  %is_x = icmp eq i32 %w, 0
  %mask = select i1 %is_x, i32 15, i32 3
  %shift = select i1 %is_x, i32 4, i32 2
  %round = add i32 %v, %mask
  %groups = lshr i32 %round, %shift
  %converted = select i1 %tiles, i32 %groups, i32 %v
  %vv = select i1 %valid, i32 %converted, i32 0
  %d = add i32 %out, %w
  %d64 = zext i32 %d to i64
  %dp = getelementptr inbounds i32, i32 addrspace(1)* %draws, i64 %d64
  store i32 %vv, i32 addrspace(1)* %dp, align 4
  %w_next = add i32 %w, 1
  br label %draw_head

ops_start:
  %root_base = mul i32 %i, %root_words
  br i1 %valid, label %ops_head, label %done

ops_head:
  %k = phi i32 [ 0, %ops_start ], [ %k_next, %op_next ]
  %more_k = icmp ult i32 %k, %op_count
  br i1 %more_k, label %op_body, label %done

op_body:
  %k4 = shl i32 %k, 2
  %ob = add i32 %k4, 8
  %ob64 = zext i32 %ob to i64
  %o_src_p = getelementptr inbounds i32, i32 addrspace(1)* %params, i64 %ob64
  %o_src = load i32, i32 addrspace(1)* %o_src_p, align 4
  %o_dst_p = getelementptr inbounds i32, i32 addrspace(1)* %o_src_p, i64 1
  %o_dst = load i32, i32 addrspace(1)* %o_dst_p, align 4
  %o_n_p = getelementptr inbounds i32, i32 addrspace(1)* %o_src_p, i64 2
  %o_n = load i32, i32 addrspace(1)* %o_n_p, align 4
  %o_from = add i32 %rec, %o_src
  %o_to = add i32 %root_base, %o_dst
  br label %op_head

op_head:
  %j = phi i32 [ 0, %op_body ], [ %j_next, %op_word ]
  %more_j = icmp ult i32 %j, %o_n
  br i1 %more_j, label %op_word, label %op_next

op_word:
  %fs = add i32 %o_from, %j
  %fs64 = zext i32 %fs to i64
  %fp = getelementptr inbounds i32, i32 addrspace(1)* %args, i64 %fs64
  %fv = load i32, i32 addrspace(1)* %fp, align 4
  %ts = add i32 %o_to, %j
  %ts64 = zext i32 %ts to i64
  %tp = getelementptr inbounds i32, i32 addrspace(1)* %roots, i64 %ts64
  store i32 %fv, i32 addrspace(1)* %tp, align 4
  %j_next = add i32 %j, 1
  br label %op_head

op_next:
  %k_next = add i32 %k, 1
  br label %ops_head

done:
  ret void
}

!11 = !{void (i32 addrspace(1)*, i32 addrspace(1)*, i32 addrspace(1)*, i32 addrspace(1)*, i32 addrspace(1)*, <3 x i32>)* @dxmt_indirect_expand, !12, !13}
!12 = !{}
!13 = !{!14, !15, !16, !17, !18, !19}
!14 = !{i32 0, !"air.buffer", !"air.location_index", i32 0, i32 1, !"air.read", !"air.address_space", i32 1, !"air.arg_type_size", i32 4, !"air.arg_type_align_size", i32 4, !"air.arg_type_name", !"uint*", !"air.arg_name", !"args"}
!15 = !{i32 1, !"air.buffer", !"air.location_index", i32 1, i32 1, !"air.read", !"air.address_space", i32 1, !"air.arg_type_size", i32 4, !"air.arg_type_align_size", i32 4, !"air.arg_type_name", !"uint*", !"air.arg_name", !"count"}
!16 = !{i32 2, !"air.buffer", !"air.location_index", i32 2, i32 1, !"air.read", !"air.address_space", i32 1, !"air.arg_type_size", i32 4, !"air.arg_type_align_size", i32 4, !"air.arg_type_name", !"uint*", !"air.arg_name", !"params"}
!17 = !{i32 3, !"air.buffer", !"air.location_index", i32 3, i32 1, !"air.read_write", !"air.address_space", i32 1, !"air.arg_type_size", i32 4, !"air.arg_type_align_size", i32 4, !"air.arg_type_name", !"uint*", !"air.arg_name", !"draws"}
!18 = !{i32 4, !"air.buffer", !"air.location_index", i32 4, i32 1, !"air.read_write", !"air.address_space", i32 1, !"air.arg_type_size", i32 4, !"air.arg_type_align_size", i32 4, !"air.arg_type_name", !"uint*", !"air.arg_name", !"roots"}
!19 = !{i32 5, !"air.thread_position_in_grid", !"air.arg_type_name", !"uint3", !"air.arg_name", !"pos"}
!llvm.module.flags = !{!0, !1, !2, !3, !4, !5, !6, !7, !8}
!air.version = !{!9}
!air.language_version = !{!10}
!0 = !{i32 2, !"SDK Version", [2 x i32] [i32 15, i32 0]}
!1 = !{i32 1, !"wchar_size", i32 4}
!2 = !{i32 7, !"frame-pointer", i32 2}
!3 = !{i32 7, !"air.max_device_buffers", i32 31}
!4 = !{i32 7, !"air.max_constant_buffers", i32 31}
!5 = !{i32 7, !"air.max_threadgroup_buffers", i32 31}
!6 = !{i32 7, !"air.max_textures", i32 128}
!7 = !{i32 7, !"air.max_read_write_textures", i32 8}
!8 = !{i32 7, !"air.max_samplers", i32 16}
!9 = !{i32 2, i32 7, i32 0}
!10 = !{!"Metal", i32 3, i32 2, i32 0}
!air.kernel = !{!11}
