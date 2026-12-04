; SPDX-License-Identifier: MIT
;
; dxmt_occlusion_binary: one thread per binary occlusion query. Each 64-bit
; visibility result (a sample count) becomes 1 if any sample passed, else
; 0, as Direct3D's binary occlusion queries give. Our own helper, written
; as AIR so air2metallib builds it with no Metal compiler.
source_filename = "ruxn_helpers"
target datalayout = "e-p:64:64:64-i1:8:8-i8:8:8-i16:16:16-i32:32:32-i64:64:64-f32:32:32-f64:64:64-v16:16:16-v24:32:32-v32:32:32-v48:64:64-v64:64:64-v96:128:128-v128:128:128-v192:256:256-v256:256:256-v512:512:512-v1024:1024:1024-n8:16:32"
target triple = "air64-apple-macosx15.0.0"

define void @dxmt_occlusion_binary(i32 addrspace(1)* noalias nocapture readonly %src, i32 addrspace(1)* noalias nocapture %dst, i32 addrspace(1)* noalias nocapture readonly %count, <3 x i32> %pos_v) local_unnamed_addr {
entry:
  %i = extractelement <3 x i32> %pos_v, i32 0
  %n = load i32, i32 addrspace(1)* %count, align 4
  %in_range = icmp ult i32 %i, %n
  br i1 %in_range, label %body, label %done

body:
  %lo_w = shl i32 %i, 1
  %lo64 = zext i32 %lo_w to i64
  %lo_p = getelementptr inbounds i32, i32 addrspace(1)* %src, i64 %lo64
  %lo = load i32, i32 addrspace(1)* %lo_p, align 4
  %hi_p = getelementptr inbounds i32, i32 addrspace(1)* %lo_p, i64 1
  %hi = load i32, i32 addrspace(1)* %hi_p, align 4
  %any = or i32 %lo, %hi
  %nz = icmp ne i32 %any, 0
  %bit = zext i1 %nz to i32
  %dlo_p = getelementptr inbounds i32, i32 addrspace(1)* %dst, i64 %lo64
  store i32 %bit, i32 addrspace(1)* %dlo_p, align 4
  %dhi_p = getelementptr inbounds i32, i32 addrspace(1)* %dlo_p, i64 1
  store i32 0, i32 addrspace(1)* %dhi_p, align 4
  br label %done

done:
  ret void
}

!11 = !{void (i32 addrspace(1)*, i32 addrspace(1)*, i32 addrspace(1)*, <3 x i32>)* @dxmt_occlusion_binary, !12, !13}
!12 = !{}
!13 = !{!14, !15, !16, !17}
!14 = !{i32 0, !"air.buffer", !"air.location_index", i32 0, i32 1, !"air.read", !"air.address_space", i32 1, !"air.arg_type_size", i32 4, !"air.arg_type_align_size", i32 4, !"air.arg_type_name", !"uint*", !"air.arg_name", !"src"}
!15 = !{i32 1, !"air.buffer", !"air.location_index", i32 1, i32 1, !"air.read_write", !"air.address_space", i32 1, !"air.arg_type_size", i32 4, !"air.arg_type_align_size", i32 4, !"air.arg_type_name", !"uint*", !"air.arg_name", !"dst"}
!16 = !{i32 2, !"air.buffer", !"air.location_index", i32 2, i32 1, !"air.read", !"air.address_space", i32 1, !"air.arg_type_size", i32 4, !"air.arg_type_align_size", i32 4, !"air.arg_type_name", !"uint*", !"air.arg_name", !"count"}
!17 = !{i32 3, !"air.thread_position_in_grid", !"air.arg_type_name", !"uint3", !"air.arg_name", !"pos"}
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
