; SPDX-License-Identifier: MIT
;
; clear_texture_buffer_float: one of DXMT's helper functions (dxmt_command.metal), written as AIR
; so air2metallib builds its metallib with no external Metal compiler.
source_filename = "ruxn_helpers"
target datalayout = "e-p:64:64:64-i1:8:8-i8:8:8-i16:16:16-i32:32:32-i64:64:64-f32:32:32-f64:64:64-v16:16:16-v24:32:32-v32:32:32-v48:64:64-v64:64:64-v96:128:128-v128:128:128-v192:256:256-v256:256:256-v512:512:512-v1024:1024:1024-n8:16:32"
target triple = "air64-apple-macosx15.0.0"

%struct._texture_buffer_1d_t = type opaque
%struct.tb_args = type { <4 x float>, i32, i32 }

declare i32 @air.get_width_texture_buffer_1d(%struct._texture_buffer_1d_t addrspace(1)*) local_unnamed_addr
declare void @air.write_texture_buffer_1d.v4f32(%struct._texture_buffer_1d_t addrspace(1)*, i32, <4 x float>, i32) local_unnamed_addr

define void @clear_texture_buffer_float(%struct._texture_buffer_1d_t addrspace(1)* %tex, %struct.tb_args addrspace(2)* noalias nocapture readonly %args, <3 x i32> %pos_v) local_unnamed_addr {
entry:
  %pos = extractelement <3 x i32> %pos_v, i32 0
  %sz_ptr = getelementptr inbounds %struct.tb_args, %struct.tb_args addrspace(2)* %args, i64 0, i32 2
  %sz = load i32, i32 addrspace(2)* %sz_ptr, align 4
  %ok_sz = icmp ugt i32 %sz, %pos
  br i1 %ok_sz, label %check_w, label %done

check_w:
  %off_ptr = getelementptr inbounds %struct.tb_args, %struct.tb_args addrspace(2)* %args, i64 0, i32 1
  %off = load i32, i32 addrspace(2)* %off_ptr, align 16
  %idx = add i32 %pos, %off
  %w = call i32 @air.get_width_texture_buffer_1d(%struct._texture_buffer_1d_t addrspace(1)* %tex)
  %ok_w = icmp ugt i32 %w, %idx
  br i1 %ok_w, label %do_write, label %done

do_write:
  %v_ptr = getelementptr inbounds %struct.tb_args, %struct.tb_args addrspace(2)* %args, i64 0, i32 0
  %v4 = load <4 x float>, <4 x float> addrspace(2)* %v_ptr, align 16
  call void @air.write_texture_buffer_1d.v4f32(%struct._texture_buffer_1d_t addrspace(1)* %tex, i32 %idx, <4 x float> %v4, i32 3)
  br label %done

done:
  ret void
}

!11 = !{void (%struct._texture_buffer_1d_t addrspace(1)*, %struct.tb_args addrspace(2)*, <3 x i32>)* @clear_texture_buffer_float, !12, !13}
!12 = !{}
!13 = !{!14, !15, !16}
!14 = !{i32 0, !"air.texture", !"air.location_index", i32 0, i32 1, !"air.read_write", !"air.arg_type_name", !"texture_buffer<float, access::read_write>", !"air.arg_name", !"tex"}
!15 = !{i32 1, !"air.buffer", !"air.buffer_size", i32 32, !"air.location_index", i32 1, i32 1, !"air.read", !"air.address_space", i32 2, !"air.arg_type_size", i32 32, !"air.arg_type_align_size", i32 16, !"air.arg_type_name", !"DXMTClearTextureBufferFloat", !"air.arg_name", !"args"}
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
