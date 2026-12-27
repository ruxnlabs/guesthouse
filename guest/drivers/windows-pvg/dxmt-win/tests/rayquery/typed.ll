; SPDX-License-Identifier: MIT
; A local descriptor table with an SRV array and a UAV, and a sampler table.
target triple = "dxil-ms-dx"
%dx.types.Handle = type { i8* }
%dx.types.ResRet.f32 = type { float, float, float, float, i32 }
%Texture = type { i32 }
%Target = type { i32 }
%Sampler = type { i32 }
@tiles = external constant [2 x %Texture]
@target = external constant %Target
@sampler = external constant %Sampler

declare %dx.types.Handle @dx.op.createHandleForLib.Texture(i32, %Texture)
declare %dx.types.Handle @dx.op.createHandleForLib.Target(i32, %Target)
declare %dx.types.Handle @dx.op.createHandleForLib.Sampler(i32, %Sampler)
declare i32 @dx.op.dispatchRaysIndex.i32(i32, i8)
declare %dx.types.ResRet.f32 @dx.op.sampleLevel.f32(i32, %dx.types.Handle, %dx.types.Handle, float, float, float, float, i32, i32, i32, float)
declare void @dx.op.textureStore.f32(i32, %dx.types.Handle, i32, i32, i32, float, float, float, float, i8)

define void @Generate() {
  %x = call i32 @dx.op.dispatchRaysIndex.i32(i32 145, i8 0)
  %y = call i32 @dx.op.dispatchRaysIndex.i32(i32 145, i8 1)
  %idx = and i32 %x, 1
  %ptr = getelementptr [2 x %Texture], [2 x %Texture]* @tiles, i32 0, i32 %idx
  %t = load %Texture, %Texture* %ptr
  %s = load %Sampler, %Sampler* @sampler
  %o = load %Target, %Target* @target
  %tex = call %dx.types.Handle @dx.op.createHandleForLib.Texture(i32 160, %Texture %t)
  %filter = call %dx.types.Handle @dx.op.createHandleForLib.Sampler(i32 160, %Sampler %s)
  %dst = call %dx.types.Handle @dx.op.createHandleForLib.Target(i32 160, %Target %o)
  %rgba = call %dx.types.ResRet.f32 @dx.op.sampleLevel.f32(i32 62, %dx.types.Handle %tex, %dx.types.Handle %filter, float 0.5, float 0.5, float undef, float undef, i32 0, i32 0, i32 undef, float 0.0)
  %r = extractvalue %dx.types.ResRet.f32 %rgba, 0
  call void @dx.op.textureStore.f32(i32 67, %dx.types.Handle %dst, i32 %x, i32 %y, i32 undef, float %r, float 0.0, float 0.0, float 1.0, i8 15)
  ret void
}

!dx.shaderModel = !{!0}
!dx.entryPoints = !{!1, !2}
!dx.resources = !{!4}
!0 = !{!"lib", i32 6, i32 3}
!1 = !{null, !"", null, !4, null}
!2 = !{void ()* @Generate, !"Generate", null, null, !3}
!3 = !{i32 8, i32 7}
!4 = !{!5, !6, null, !7}
!5 = !{!8}
!6 = !{!9}
!7 = !{!10}
!8 = !{i32 0, [2 x %Texture]* @tiles, !"tiles", i32 0, i32 0, i32 2, i32 2, i32 0, !11}
!9 = !{i32 0, %Target* @target, !"target", i32 0, i32 0, i32 1, i32 2, i1 false, i1 false, i1 false, !11}
!10 = !{i32 0, %Sampler* @sampler, !"sampler", i32 0, i32 0, i32 1, i32 0, null}
!11 = !{i32 0, i32 9}
