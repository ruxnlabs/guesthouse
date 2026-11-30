; SPDX-License-Identifier: MIT
;
; clear_texture_2d_array_float: one of DXMT's helper functions (dxmt_command.metal), written as AIR
; so air2metallib builds its metallib with no external Metal compiler.
source_filename = "ruxn_helpers"
target datalayout = "e-p:64:64:64-i1:8:8-i8:8:8-i16:16:16-i32:32:32-i64:64:64-f32:32:32-f64:64:64-v16:16:16-v24:32:32-v32:32:32-v48:64:64-v64:64:64-v96:128:128-v128:128:128-v192:256:256-v256:256:256-v512:512:512-v1024:1024:1024-n8:16:32"
target triple = "air64-apple-macosx15.0.0"

%struct._texture_2d_array_t = type opaque
declare i32 @air.get_width_texture_2d_array(%struct._texture_2d_array_t addrspace(1)*, i32) local_unnamed_addr
declare i32 @air.get_height_texture_2d_array(%struct._texture_2d_array_t addrspace(1)*, i32) local_unnamed_addr
declare i32 @air.get_array_size_texture_2d_array(%struct._texture_2d_array_t addrspace(1)*) local_unnamed_addr
declare void @air.write_texture_2d_array.v4f32(%struct._texture_2d_array_t addrspace(1)*, <2 x i32>, i32, <4 x float>, i32, i32) local_unnamed_addr

define void @clear_texture_2d_array_float(%struct._texture_2d_array_t addrspace(1)* %tex, <4 x float> addrspace(2)* noalias nocapture readonly %value, <3 x i32> %pos_v) local_unnamed_addr {
entry:
  %px = extractelement <3 x i32> %pos_v, i32 0
  %py = extractelement <3 x i32> %pos_v, i32 1
  %pz = extractelement <3 x i32> %pos_v, i32 2
  %w = call i32 @air.get_width_texture_2d_array(%struct._texture_2d_array_t addrspace(1)* %tex, i32 0)
  %h = call i32 @air.get_height_texture_2d_array(%struct._texture_2d_array_t addrspace(1)* %tex, i32 0)
  %a = call i32 @air.get_array_size_texture_2d_array(%struct._texture_2d_array_t addrspace(1)* %tex)
  %okw = icmp ult i32 %px, %w
  %okh = icmp ult i32 %py, %h
  %oka = icmp ult i32 %pz, %a
  %okwh = and i1 %okw, %okh
  %ok = and i1 %okwh, %oka
  br i1 %ok, label %do_write, label %done

do_write:
  %v4 = load <4 x float>, <4 x float> addrspace(2)* %value, align 16
  %xy = shufflevector <3 x i32> %pos_v, <3 x i32> undef, <2 x i32> <i32 0, i32 1>
  call void @air.write_texture_2d_array.v4f32(%struct._texture_2d_array_t addrspace(1)* %tex, <2 x i32> %xy, i32 %pz, <4 x float> %v4, i32 0, i32 3)
  br label %done

done:
  ret void
}

!11 = !{void (%struct._texture_2d_array_t addrspace(1)*, <4 x float> addrspace(2)*, <3 x i32>)* @clear_texture_2d_array_float, !12, !13}
!12 = !{}
!13 = !{!14, !15, !16}
!14 = !{i32 0, !"air.texture", !"air.location_index", i32 0, i32 1, !"air.read_write", !"air.arg_type_name", !"texture2d_array<float, access::read_write>", !"air.arg_name", !"tex"}
!15 = !{i32 1, !"air.buffer", !"air.buffer_size", i32 16, !"air.location_index", i32 1, i32 1, !"air.read", !"air.address_space", i32 2, !"air.arg_type_size", i32 16, !"air.arg_type_align_size", i32 16, !"air.arg_type_name", !"float4", !"air.arg_name", !"value"}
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
