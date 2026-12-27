; SPDX-License-Identifier: MIT
; A 6.3 library with a nested trace, callable and local constants.
; The validation image is the same as the inline test. The additional trace
; uses a zero instance mask, so reaching Miss is required to mark a hit.
target triple = "dxil-ms-dx"
%dx.types.Handle = type { i8* }
%Scene = type { i32 }
%Output = type { i32 }
%Local = type { i32 }
%CB = type { i32, i32, i32, i32 }
%Payload = type { i32, i32, i32, i32 }
%Triangle = type { <2 x float> }
@scene = external constant %Scene
@output = external constant %Output
@constants = external constant %Local

declare %dx.types.Handle @dx.op.createHandleForLib.Scene(i32, %Scene)
declare %dx.types.Handle @dx.op.createHandleForLib.Output(i32, %Output)
declare %dx.types.Handle @dx.op.createHandleForLib.Local(i32, %Local)
declare i32 @dx.op.dispatchRaysIndex.i32(i32, i8)
declare i32 @dx.op.dispatchRaysDimensions.i32(i32, i8)
declare void @dx.op.traceRay.Payload(i32, %dx.types.Handle, i32, i32, i32, i32, i32, float, float, float, float, float, float, float, float, %Payload*)
declare i32 @dx.op.instanceID.i32(i32)
declare float @dx.op.rayTCurrent.f32(i32)
declare void @dx.op.callShader.Payload(i32, i32, %Payload*)
declare %CB @dx.op.cbufferLoadLegacy.i32(i32, %dx.types.Handle, i32)
declare void @dx.op.rawBufferStore.i32(i32, %dx.types.Handle, i32, i32, i32, i32, i32, i32, i8, i32)

define void @Generate() {
  %s = load %Scene, %Scene* @scene
  %handle = call %dx.types.Handle @dx.op.createHandleForLib.Scene(i32 160, %Scene %s)
  %o = load %Output, %Output* @output
  %out = call %dx.types.Handle @dx.op.createHandleForLib.Output(i32 160, %Output %o)
  %x = call i32 @dx.op.dispatchRaysIndex.i32(i32 145, i8 0)
  %y = call i32 @dx.op.dispatchRaysIndex.i32(i32 145, i8 1)
  %width = call i32 @dx.op.dispatchRaysDimensions.i32(i32 146, i8 0)
  %row = mul i32 %width, %y
  %pixel = add i32 %row, %x
  %offset = mul i32 %pixel, 16
  %xf = uitofp i32 %x to float
  %yf = uitofp i32 %y to float
  %ox = fadd float %xf, 5.000000e-01
  %oy = fadd float %yf, 5.000000e-01
  %p = alloca %Payload
  store %Payload zeroinitializer, %Payload* %p
  call void @dx.op.traceRay.Payload(i32 157, %dx.types.Handle %handle, i32 0, i32 255, i32 0, i32 1, i32 0, float %ox, float %oy, float -1.0, float 0.0, float 0.0, float 0.0, float 1.0, float 4.0, %Payload* %p)
  %result = load %Payload, %Payload* %p
  %a = extractvalue %Payload %result, 0
  %b = extractvalue %Payload %result, 1
  %c = extractvalue %Payload %result, 2
  %d = extractvalue %Payload %result, 3
  call void @dx.op.rawBufferStore.i32(i32 140, %dx.types.Handle %out, i32 %offset, i32 undef, i32 %a, i32 %b, i32 %c, i32 %d, i8 15, i32 4)
  ret void
}

define void @Closest(%Payload* %p, %Triangle* %attr) {
  %id = call i32 @dx.op.instanceID.i32(i32 141)
  %idptr = getelementptr %Payload, %Payload* %p, i32 0, i32 1
  store i32 %id, i32* %idptr
  %t = call float @dx.op.rayTCurrent.f32(i32 154)
  %bits = bitcast float %t to i32
  %tptr = getelementptr %Payload, %Payload* %p, i32 0, i32 3
  store i32 %bits, i32* %tptr
  call void @dx.op.callShader.Payload(i32 159, i32 0, %Payload* %p)
  %s = load %Scene, %Scene* @scene
  %handle = call %dx.types.Handle @dx.op.createHandleForLib.Scene(i32 160, %Scene %s)
  call void @dx.op.traceRay.Payload(i32 157, %dx.types.Handle %handle, i32 0, i32 0, i32 0, i32 1, i32 0, float 32.0, float 24.0, float -1.0, float 0.0, float 0.0, float 0.0, float 1.0, float 4.0, %Payload* %p)
  ret void
}

define void @Callable(%Payload* %p) {
  %c = load %Local, %Local* @constants
  %cb = call %dx.types.Handle @dx.op.createHandleForLib.Local(i32 160, %Local %c)
  %vec = call %CB @dx.op.cbufferLoadLegacy.i32(i32 59, %dx.types.Handle %cb, i32 0)
  %value = extractvalue %CB %vec, 0
  %ptr = getelementptr %Payload, %Payload* %p, i32 0, i32 2
  store i32 %value, i32* %ptr
  ret void
}

define void @Miss(%Payload* %p) {
  %idptr = getelementptr %Payload, %Payload* %p, i32 0, i32 1
  %id = load i32, i32* %idptr
  %valid = icmp eq i32 %id, 123
  %flag = zext i1 %valid to i32
  %ptr = getelementptr %Payload, %Payload* %p, i32 0, i32 0
  store i32 %flag, i32* %ptr
  ret void
}

declare void @dx.op.ignoreHit(i32)

; Count one invocation even on the shared edge of two coplanar triangles.
define void @Ignore(%Payload* %p, %Triangle* %attr) {
  %ptr = getelementptr %Payload, %Payload* %p, i32 0, i32 0
  %old = load i32, i32* %ptr
  %new = add i32 %old, 1
  store i32 %new, i32* %ptr
  call void @dx.op.ignoreHit(i32 155)
  unreachable
}

!dx.shaderModel = !{!0}
!dx.entryPoints = !{!1, !2, !3, !4, !5, !17}
!dx.resources = !{!6}
!0 = !{!"lib", i32 6, i32 3}
!1 = !{null, !"", null, !6, null}
!2 = !{void ()* @Generate, !"Generate", null, null, !7}
!3 = !{void (%Payload*, %Triangle*)* @Closest, !"Closest", null, null, !8}
!4 = !{void (%Payload*)* @Miss, !"Miss", null, null, !9}
!5 = !{void (%Payload*)* @Callable, !"Callable", null, null, !10}
!6 = !{!11, !12, !13, null}
!7 = !{i32 8, i32 7}
!8 = !{i32 8, i32 10}
!9 = !{i32 8, i32 11}
!10 = !{i32 8, i32 12}
!11 = !{!14}
!12 = !{!15}
!13 = !{!16}
!14 = !{i32 0, %Scene* @scene, !"scene", i32 0, i32 0, i32 1, i32 16, i32 0, null}
!15 = !{i32 0, %Output* @output, !"output", i32 0, i32 0, i32 1, i32 11, i1 false, i1 false, i1 false, null}
!16 = !{i32 0, %Local* @constants, !"local", i32 1, i32 0, i32 1, i32 4, null}
!17 = !{void (%Payload*, %Triangle*)* @Ignore, !"Ignore", null, null, !18}
!18 = !{i32 8, i32 9}
