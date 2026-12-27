; SPDX-License-Identifier: MIT
;
; dxmt_dispatch_guard: one thread per indirect dispatch of a Direct3D 12
; command list, run before the first of them. A thread group count over 65535
; in a dimension is outside Direct3D's limits, and on this GPU a dispatch with
; a count such as a stray colour or address does not end: macOS stops it
; neither with an error nor after a time. Such a dispatch gets no groups, and
; its counts are left for the log. So are those of one with more than 2^24
; groups together: Direct3D allows it, so it runs, but three stray 16-bit
; numbers look like that. d3d12_command_list_dispatch_guard.inc places it,
; pvg_dispatch_guard.hpp has the same limits for the CPU.
; Our own helper (not one of DXMT's), written as AIR so air2metallib builds it
; with no Metal compiler.
;
; slots, 8 uint32 words for each dispatch:
;   0, 1  GPU address of the application's three counts
;   2..4  the counts to dispatch, all zero when refused
;   5..7  the counts when refused or very many, else zero
source_filename = "ruxn_helpers"
target datalayout = "e-p:64:64:64-i1:8:8-i8:8:8-i16:16:16-i32:32:32-i64:64:64-f32:32:32-f64:64:64-v16:16:16-v24:32:32-v32:32:32-v48:64:64-v64:64:64-v96:128:128-v128:128:128-v192:256:256-v256:256:256-v512:512:512-v1024:1024:1024-n8:16:32"
target triple = "air64-apple-macosx15.0.0"

define void @dxmt_dispatch_guard(i32 addrspace(1)* noalias nocapture %slots, <3 x i32> %pos_v) local_unnamed_addr {
entry:
  %i = extractelement <3 x i32> %pos_v, i32 0
  %word = shl i32 %i, 3
  %word64 = zext i32 %word to i64
  %slot = getelementptr inbounds i32, i32 addrspace(1)* %slots, i64 %word64
  %high_p = getelementptr inbounds i32, i32 addrspace(1)* %slot, i64 1
  %low = load i32, i32 addrspace(1)* %slot, align 4
  %high = load i32, i32 addrspace(1)* %high_p, align 4
  %low64 = zext i32 %low to i64
  %high64 = zext i32 %high to i64
  %top = shl i64 %high64, 32
  %address = or i64 %top, %low64
  %x_p = inttoptr i64 %address to i32 addrspace(1)*
  %y_p = getelementptr inbounds i32, i32 addrspace(1)* %x_p, i64 1
  %z_p = getelementptr inbounds i32, i32 addrspace(1)* %x_p, i64 2
  %x = load i32, i32 addrspace(1)* %x_p, align 4
  %y = load i32, i32 addrspace(1)* %y_p, align 4
  %z = load i32, i32 addrspace(1)* %z_p, align 4
  %x_ok = icmp ult i32 %x, 65536
  %y_ok = icmp ult i32 %y, 65536
  %z_ok = icmp ult i32 %z, 65536
  %xy_ok = and i1 %x_ok, %y_ok
  %sides_ok = and i1 %xy_ok, %z_ok
  %x64 = zext i32 %x to i64
  %y64 = zext i32 %y to i64
  %z64 = zext i32 %z to i64
  %xy = mul i64 %x64, %y64
  %xyz = mul i64 %xy, %z64
  %all_ok = icmp ule i64 %xyz, 16777216
  %usual = and i1 %sides_ok, %all_ok
  %no_x = icmp eq i32 %x, 0
  %no_y = icmp eq i32 %y, 0
  %no_z = icmp eq i32 %z, 0
  %no_xy = or i1 %no_x, %no_y
  %empty = or i1 %no_xy, %no_z
  %fine = or i1 %usual, %empty
  %out_x = select i1 %sides_ok, i32 %x, i32 0
  %out_y = select i1 %sides_ok, i32 %y, i32 0
  %out_z = select i1 %sides_ok, i32 %z, i32 0
  %log_x = select i1 %fine, i32 0, i32 %x
  %log_y = select i1 %fine, i32 0, i32 %y
  %log_z = select i1 %fine, i32 0, i32 %z
  %p2 = getelementptr inbounds i32, i32 addrspace(1)* %slot, i64 2
  store i32 %out_x, i32 addrspace(1)* %p2, align 4
  %p3 = getelementptr inbounds i32, i32 addrspace(1)* %slot, i64 3
  store i32 %out_y, i32 addrspace(1)* %p3, align 4
  %p4 = getelementptr inbounds i32, i32 addrspace(1)* %slot, i64 4
  store i32 %out_z, i32 addrspace(1)* %p4, align 4
  %p5 = getelementptr inbounds i32, i32 addrspace(1)* %slot, i64 5
  store i32 %log_x, i32 addrspace(1)* %p5, align 4
  %p6 = getelementptr inbounds i32, i32 addrspace(1)* %slot, i64 6
  store i32 %log_y, i32 addrspace(1)* %p6, align 4
  %p7 = getelementptr inbounds i32, i32 addrspace(1)* %slot, i64 7
  store i32 %log_z, i32 addrspace(1)* %p7, align 4
  ret void
}

!11 = !{void (i32 addrspace(1)*, <3 x i32>)* @dxmt_dispatch_guard, !12, !13}
!12 = !{}
!13 = !{!14, !15}
!14 = !{i32 0, !"air.buffer", !"air.location_index", i32 0, i32 1, !"air.read_write", !"air.address_space", i32 1, !"air.arg_type_size", i32 4, !"air.arg_type_align_size", i32 4, !"air.arg_type_name", !"uint*", !"air.arg_name", !"slots"}
!15 = !{i32 1, !"air.thread_position_in_grid", !"air.arg_type_name", !"uint3", !"air.arg_name", !"pos"}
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
