; SPDX-License-Identifier: MIT
;
; dxmt_ray_ask: one thread per DispatchRays, run in front of it. It says which
; ray generation shader the launch's record names, so that the driver can encode
; the kernel for that one (pvg_ray_launch.hpp). The table that holds the record
; may have been written by the command before.
; Our own helper (not one of DXMT's), written as AIR so air2metallib builds it
; with no Metal compiler.
;
; asks, 2 uint64 words for each launch:
;   0  GPU address of the D3D12_DISPATCH_RAYS_DESC the launch will read
;   1  GPU address of an indirect launch's three thread group counts, or 0
; answers, 2 uint32 words for each launch:
;   0  the first word of the shader identifier, 0 when nothing is launched: no
;      thread groups, no record, or one that is too short
;   1  1
source_filename = "ruxn_helpers"
target datalayout = "e-p:64:64:64-i1:8:8-i8:8:8-i16:16:16-i32:32:32-i64:64:64-f32:32:32-f64:64:64-v16:16:16-v24:32:32-v32:32:32-v48:64:64-v64:64:64-v96:128:128-v128:128:128-v192:256:256-v256:256:256-v512:512:512-v1024:1024:1024-n8:16:32"
target triple = "air64-apple-macosx15.0.0"

define void @dxmt_ray_ask(i64 addrspace(1)* noalias nocapture readonly %asks, i32 addrspace(1)* noalias nocapture %answers, <3 x i32> %pos_v) local_unnamed_addr {
entry:
  %i = extractelement <3 x i32> %pos_v, i32 0
  %word = shl i32 %i, 1
  %word64 = zext i32 %word to i64
  %ask = getelementptr inbounds i64, i64 addrspace(1)* %asks, i64 %word64
  %counts_p = getelementptr inbounds i64, i64 addrspace(1)* %ask, i64 1
  %record = load i64, i64 addrspace(1)* %ask, align 8
  %counts = load i64, i64 addrspace(1)* %counts_p, align 8
  %indirect = icmp ne i64 %counts, 0
  br i1 %indirect, label %count, label %look

count:
  %x_p = inttoptr i64 %counts to i32 addrspace(1)*
  %y_p = getelementptr inbounds i32, i32 addrspace(1)* %x_p, i64 1
  %z_p = getelementptr inbounds i32, i32 addrspace(1)* %x_p, i64 2
  %x = load i32, i32 addrspace(1)* %x_p, align 4
  %y = load i32, i32 addrspace(1)* %y_p, align 4
  %z = load i32, i32 addrspace(1)* %z_p, align 4
  %has_x = icmp ne i32 %x, 0
  %has_y = icmp ne i32 %y, 0
  %has_z = icmp ne i32 %z, 0
  %has_xy = and i1 %has_x, %has_y
  %has = and i1 %has_xy, %has_z
  br i1 %has, label %look, label %done

look:
  %record_p = inttoptr i64 %record to i64 addrspace(1)*
  %size_p = getelementptr inbounds i64, i64 addrspace(1)* %record_p, i64 1
  %raygen = load i64, i64 addrspace(1)* %record_p, align 4
  %size = load i64, i64 addrspace(1)* %size_p, align 4
  %there = icmp ne i64 %raygen, 0
  %whole = icmp uge i64 %size, 32
  %valid = and i1 %there, %whole
  br i1 %valid, label %read, label %done

read:
  %shader_p = inttoptr i64 %raygen to i32 addrspace(1)*
  %named = load i32, i32 addrspace(1)* %shader_p, align 4
  br label %done

done:
  %shader = phi i32 [ 0, %count ], [ 0, %look ], [ %named, %read ]
  %pair = shl i32 %i, 1
  %pair64 = zext i32 %pair to i64
  %answer = getelementptr inbounds i32, i32 addrspace(1)* %answers, i64 %pair64
  %given = getelementptr inbounds i32, i32 addrspace(1)* %answer, i64 1
  store i32 %shader, i32 addrspace(1)* %answer, align 4
  store i32 1, i32 addrspace(1)* %given, align 4
  ret void
}

!11 = !{void (i64 addrspace(1)*, i32 addrspace(1)*, <3 x i32>)* @dxmt_ray_ask, !12, !13}
!12 = !{}
!13 = !{!14, !15, !16}
!14 = !{i32 0, !"air.buffer", !"air.location_index", i32 0, i32 1, !"air.read", !"air.address_space", i32 1, !"air.arg_type_size", i32 8, !"air.arg_type_align_size", i32 8, !"air.arg_type_name", !"ulong*", !"air.arg_name", !"asks"}
!15 = !{i32 1, !"air.buffer", !"air.location_index", i32 1, i32 1, !"air.read_write", !"air.address_space", i32 1, !"air.arg_type_size", i32 4, !"air.arg_type_align_size", i32 4, !"air.arg_type_name", !"uint*", !"air.arg_name", !"answers"}
!16 = !{i32 2, !"air.thread_position_in_grid", !"air.arg_type_name", !"uint3", !"air.arg_name", !"pos"}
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
