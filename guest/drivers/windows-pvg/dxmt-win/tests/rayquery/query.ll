; SPDX-License-Identifier: MIT
; One bounded DXIL 6.5 query per pixel. The GPU test has one opaque triangle.
target triple = "dxil-ms-dx"
%dx.types.Handle = type { i8* }
declare %dx.types.Handle @dx.op.createHandle(i32, i8, i32, i32, i1)
declare i32 @dx.op.threadId.i32(i32, i32)
declare i32 @dx.op.allocateRayQuery(i32, i32)
declare void @dx.op.rayQuery_TraceRayInline(i32, i32, %dx.types.Handle, i32, i32, float, float, float, float, float, float, float, float)
declare i1 @dx.op.rayQuery_Proceed.i1(i32, i32)
declare i32 @dx.op.rayQuery_StateScalar.i32(i32, i32)
declare float @dx.op.rayQuery_StateScalar.f32(i32, i32)
declare void @dx.op.rawBufferStore.i32(i32, %dx.types.Handle, i32, i32, i32, i32, i32, i32, i8, i32)

define void @main() {
  %scene = call %dx.types.Handle @dx.op.createHandle(i32 57, i8 0, i32 0, i32 0, i1 false)
  %out = call %dx.types.Handle @dx.op.createHandle(i32 57, i8 1, i32 0, i32 0, i1 false)
  %x = call i32 @dx.op.threadId.i32(i32 93, i32 0)
  %y = call i32 @dx.op.threadId.i32(i32 93, i32 1)
  %xf = uitofp i32 %x to float
  %yf = uitofp i32 %y to float
  %ox = fadd float %xf, 5.000000e-01
  %oy = fadd float %yf, 5.000000e-01
  %row = mul i32 %y, 64
  %pixel = add i32 %row, %x
  %offset = mul i32 %pixel, 16
  %q = call i32 @dx.op.allocateRayQuery(i32 178, i32 512)
  call void @dx.op.rayQuery_TraceRayInline(i32 179, i32 %q, %dx.types.Handle %scene, i32 1, i32 255, float %ox, float %oy, float -1.0, float 0.0, float 0.0, float 0.0, float 1.0, float 4.0)
  %more = call i1 @dx.op.rayQuery_Proceed.i1(i32 180, i32 %q)
  %status = call i32 @dx.op.rayQuery_StateScalar.i32(i32 184, i32 %q)
  %hit = icmp eq i32 %status, 1
  br i1 %hit, label %triangle, label %sky
triangle:
  %id = call i32 @dx.op.rayQuery_StateScalar.i32(i32 208, i32 %q)
  %sbt = call i32 @dx.op.rayQuery_StateScalar.i32(i32 215, i32 %q)
  %distance = call float @dx.op.rayQuery_StateScalar.f32(i32 200, i32 %q)
  %bits = bitcast float %distance to i32
  call void @dx.op.rawBufferStore.i32(i32 140, %dx.types.Handle %out, i32 %offset, i32 undef, i32 %status, i32 %id, i32 %sbt, i32 %bits, i8 15, i32 4)
  ret void
sky:
  call void @dx.op.rawBufferStore.i32(i32 140, %dx.types.Handle %out, i32 %offset, i32 undef, i32 %status, i32 0, i32 0, i32 0, i8 15, i32 4)
  ret void
}

!dx.shaderModel = !{!0}
!dx.entryPoints = !{!1}
!dx.resources = !{!2}
!0 = !{!"cs", i32 6, i32 5}
!1 = !{void ()* @main, !"main", null, !2, !7}
!2 = !{!3, !4, null, null}
!3 = !{!5}
!4 = !{!6}
!5 = !{i32 0, i8* undef, !"scene", i32 0, i32 0, i32 1, i32 16, i32 0, null}
!6 = !{i32 0, i8* undef, !"out", i32 0, i32 0, i32 1, i32 11, i1 false, i1 false, i1 false, null}
!7 = !{i32 4, !8}
!8 = !{i32 8, i32 8, i32 1}
