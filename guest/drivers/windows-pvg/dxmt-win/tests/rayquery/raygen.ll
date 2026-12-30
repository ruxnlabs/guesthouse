; SPDX-License-Identifier: MIT
; Ray generation shaders that reach different parts of one state object. Every
; shader leaves its mark in the payload, in the order they ran.
target triple = "dxil-ms-dx"
%dx.types.Handle = type { i8* }
%Scene = type { i32 }
%Output = type { i32 }
%Local = type { i32 }
%CB = type { i32, i32, i32, i32 }
%Payload = type { i32, i32 }
%Small = type { i32 }
%Triangle = type { <2 x float> }
@scene = external constant %Scene
@output = external constant %Output
@constants = external constant %Local

declare %dx.types.Handle @dx.op.createHandleForLib.Scene(i32, %Scene)
declare %dx.types.Handle @dx.op.createHandleForLib.Output(i32, %Output)
declare %dx.types.Handle @dx.op.createHandleForLib.Local(i32, %Local)
declare i32 @dx.op.dispatchRaysIndex.i32(i32, i8)
declare void @dx.op.traceRay.Payload(i32, %dx.types.Handle, i32, i32, i32, i32, i32, float, float, float, float, float, float, float, float, %Payload*)
declare void @dx.op.traceRay.Small(i32, %dx.types.Handle, i32, i32, i32, i32, i32, float, float, float, float, float, float, float, float, %Small*)
declare i32 @dx.op.primitiveIndex.i32(i32)
declare float @dx.op.rayTCurrent.f32(i32)
declare void @dx.op.ignoreHit(i32)
declare void @dx.op.acceptHitAndEndSearch(i32)
declare void @dx.op.callShader.Payload(i32, i32, %Payload*)
declare %CB @dx.op.cbufferLoadLegacy.i32(i32, %dx.types.Handle, i32)
declare i32 @dx.op.allocateRayQuery(i32, i32)
declare void @dx.op.rayQuery_TraceRayInline(i32, i32, %dx.types.Handle, i32, i32, float, float, float, float, float, float, float, float)
declare i1 @dx.op.rayQuery_StateScalar.i1(i32, i32)
declare i32 @dx.op.rayQuery_StateScalar.i32(i32, i32)
declare float @dx.op.rayQuery_StateScalar.f32(i32, i32)
declare void @dx.op.rayQuery_CommitNonOpaqueTriangleHit(i32, i32)
declare void @dx.op.rawBufferStore.i32(i32, %dx.types.Handle, i32, i32, i32, i32, i32, i32, i8, i32)

; Two sites, one of them in a loop, with a value alive across both.
; The output is found between the sites and used behind the second.
define void @Full() {
  %s = load %Scene, %Scene* @scene
  %as = call %dx.types.Handle @dx.op.createHandleForLib.Scene(i32 160, %Scene %s)
  %x = call i32 @dx.op.dispatchRaysIndex.i32(i32 145, i8 0)
  %p = alloca %Payload
  store %Payload zeroinitializer, %Payload* %p
  %mark = getelementptr %Payload, %Payload* %p, i32 0, i32 0
  br label %loop
loop:
  %i = phi i32 [ 0, %0 ], [ %next, %loop ]
  %sum = phi i32 [ %x, %0 ], [ %more, %loop ]
  call void @dx.op.traceRay.Payload(i32 157, %dx.types.Handle %as, i32 0, i32 255, i32 0, i32 1, i32 0, float 0.0, float 0.0, float 0.0, float 0.0, float 0.0, float 0.0, float 1.0, float 9.0, %Payload* %p)
  %seen = load i32, i32* %mark
  %times = mul i32 %sum, 7
  %more = add i32 %times, %seen
  %next = add i32 %i, 1
  %again = icmp ult i32 %next, 3
  br i1 %again, label %loop, label %after
after:
  %o = load %Output, %Output* @output
  %out = call %dx.types.Handle @dx.op.createHandleForLib.Output(i32 160, %Output %o)
  call void @dx.op.traceRay.Payload(i32 157, %dx.types.Handle %as, i32 16, i32 255, i32 1, i32 1, i32 1, float 0.0, float 0.0, float 0.0, float 0.0, float 0.0, float 0.0, float 1.0, float 9.0, %Payload* %p)
  %last = load i32, i32* %mark
  call void @dx.op.rawBufferStore.i32(i32 140, %dx.types.Handle %out, i32 0, i32 undef, i32 1, i32 %more, i32 %last, i32 %i, i8 15, i32 4)
  ret void
}

; ACCEPT_FIRST_HIT_AND_END_SEARCH | SKIP_CLOSEST_HIT_SHADER: any-hit and miss only.
define void @Shadow() {
  %s = load %Scene, %Scene* @scene
  %as = call %dx.types.Handle @dx.op.createHandleForLib.Scene(i32 160, %Scene %s)
  %p = alloca %Small
  store %Small { i32 5 }, %Small* %p
  call void @dx.op.traceRay.Small(i32 157, %dx.types.Handle %as, i32 12, i32 255, i32 0, i32 1, i32 2, float 0.0, float 0.0, float 0.0, float 0.0, float 0.0, float 0.0, float 1.0, float 9.0, %Small* %p)
  %mark = getelementptr %Small, %Small* %p, i32 0, i32 0
  %v = load i32, i32* %mark
  %o = load %Output, %Output* @output
  %out = call %dx.types.Handle @dx.op.createHandleForLib.Output(i32 160, %Output %o)
  call void @dx.op.rawBufferStore.i32(i32 140, %dx.types.Handle %out, i32 0, i32 undef, i32 2, i32 %v, i32 0, i32 0, i8 15, i32 4)
  ret void
}

; FORCE_OPAQUE: no any-hit, but what the closest-hit shader starts may have one.
define void @Opaque() {
  %s = load %Scene, %Scene* @scene
  %as = call %dx.types.Handle @dx.op.createHandleForLib.Scene(i32 160, %Scene %s)
  %p = alloca %Payload
  store %Payload zeroinitializer, %Payload* %p
  call void @dx.op.traceRay.Payload(i32 157, %dx.types.Handle %as, i32 1, i32 255, i32 0, i32 1, i32 0, float 0.0, float 0.0, float 0.0, float 0.0, float 0.0, float 0.0, float 1.0, float 9.0, %Payload* %p)
  %mark = getelementptr %Payload, %Payload* %p, i32 0, i32 0
  %v = load i32, i32* %mark
  %o = load %Output, %Output* @output
  %out = call %dx.types.Handle @dx.op.createHandleForLib.Output(i32 160, %Output %o)
  call void @dx.op.rawBufferStore.i32(i32 140, %dx.types.Handle %out, i32 0, i32 undef, i32 3, i32 %v, i32 0, i32 0, i8 15, i32 4)
  ret void
}

; Flags from the thread's index.
define void @Dynamic() {
  %s = load %Scene, %Scene* @scene
  %as = call %dx.types.Handle @dx.op.createHandleForLib.Scene(i32 160, %Scene %s)
  %flags = call i32 @dx.op.dispatchRaysIndex.i32(i32 145, i8 0)
  %p = alloca %Payload
  store %Payload zeroinitializer, %Payload* %p
  call void @dx.op.traceRay.Payload(i32 157, %dx.types.Handle %as, i32 %flags, i32 255, i32 0, i32 1, i32 0, float 0.0, float 0.0, float 0.0, float 0.0, float 0.0, float 0.0, float 1.0, float 9.0, %Payload* %p)
  %mark = getelementptr %Payload, %Payload* %p, i32 0, i32 0
  %v = load i32, i32* %mark
  %o = load %Output, %Output* @output
  %out = call %dx.types.Handle @dx.op.createHandleForLib.Output(i32 160, %Output %o)
  call void @dx.op.rawBufferStore.i32(i32 140, %dx.types.Handle %out, i32 0, i32 undef, i32 4, i32 %v, i32 0, i32 0, i8 15, i32 4)
  ret void
}

; Only the culling is chosen at run time: closest-hit never runs.
define void @Partly() {
  %s = load %Scene, %Scene* @scene
  %as = call %dx.types.Handle @dx.op.createHandleForLib.Scene(i32 160, %Scene %s)
  %x = call i32 @dx.op.dispatchRaysIndex.i32(i32 145, i8 0)
  %odd = trunc i32 %x to i1
  %cull = select i1 %odd, i32 64, i32 16
  %flags = or i32 %cull, 8
  %p = alloca %Payload
  store %Payload zeroinitializer, %Payload* %p
  call void @dx.op.traceRay.Payload(i32 157, %dx.types.Handle %as, i32 %flags, i32 255, i32 0, i32 1, i32 0, float 0.0, float 0.0, float 0.0, float 0.0, float 0.0, float 0.0, float 1.0, float 9.0, %Payload* %p)
  %mark = getelementptr %Payload, %Payload* %p, i32 0, i32 0
  %v = load i32, i32* %mark
  %o = load %Output, %Output* @output
  %out = call %dx.types.Handle @dx.op.createHandleForLib.Output(i32 160, %Output %o)
  call void @dx.op.rawBufferStore.i32(i32 140, %dx.types.Handle %out, i32 0, i32 undef, i32 5, i32 %v, i32 0, i32 0, i8 15, i32 4)
  ret void
}

; Would trace for ever but for the bound of its loop, then once more.
define void @Endless() {
  %s = load %Scene, %Scene* @scene
  %as = call %dx.types.Handle @dx.op.createHandleForLib.Scene(i32 160, %Scene %s)
  %p = alloca %Payload
  store %Payload zeroinitializer, %Payload* %p
  %mark = getelementptr %Payload, %Payload* %p, i32 0, i32 0
  br label %loop
loop:
  call void @dx.op.traceRay.Payload(i32 157, %dx.types.Handle %as, i32 0, i32 255, i32 0, i32 1, i32 0, float 0.0, float 0.0, float 0.0, float 0.0, float 0.0, float 0.0, float 1.0, float 9.0, %Payload* %p)
  %seen = load i32, i32* %mark
  %never = icmp eq i32 %seen, -559038737
  br i1 %never, label %after, label %loop
after:
  call void @dx.op.traceRay.Payload(i32 157, %dx.types.Handle %as, i32 16, i32 255, i32 1, i32 1, i32 1, float 0.0, float 0.0, float 0.0, float 0.0, float 0.0, float 0.0, float 1.0, float 9.0, %Payload* %p)
  %last = load i32, i32* %mark
  %o = load %Output, %Output* @output
  %out = call %dx.types.Handle @dx.op.createHandleForLib.Output(i32 160, %Output %o)
  call void @dx.op.rawBufferStore.i32(i32 140, %dx.types.Handle %out, i32 0, i32 undef, i32 6, i32 %last, i32 %seen, i32 0, i8 15, i32 4)
  ret void
}

; Traces nothing.
define void @Clear() {
  %o = load %Output, %Output* @output
  %out = call %dx.types.Handle @dx.op.createHandleForLib.Output(i32 160, %Output %o)
  call void @dx.op.rawBufferStore.i32(i32 140, %dx.types.Handle %out, i32 0, i32 undef, i32 7, i32 55, i32 0, i32 0, i8 15, i32 4)
  ret void
}

; Inline queries beside TraceRay: one is alive across both sites, the other is
; declared in the loop and new each time round, so it knows no hit before its ray.
define void @Inline() {
  %s = load %Scene, %Scene* @scene
  %as = call %dx.types.Handle @dx.op.createHandleForLib.Scene(i32 160, %Scene %s)
  %p = alloca %Payload
  store %Payload zeroinitializer, %Payload* %p
  %mark = getelementptr %Payload, %Payload* %p, i32 0, i32 0
  %q = call i32 @dx.op.allocateRayQuery(i32 178, i32 0)
  call void @dx.op.rayQuery_TraceRayInline(i32 179, i32 %q, %dx.types.Handle %as, i32 0, i32 255, float 0.0, float 0.0, float 0.0, float 0.0, float 0.0, float 0.0, float 1.0, float 9.0)
  br label %look
look:
  %found = call i1 @dx.op.rayQuery_StateScalar.i1(i32 180, i32 %q)
  br i1 %found, label %take, label %loop
take:
  call void @dx.op.rayQuery_CommitNonOpaqueTriangleHit(i32 182, i32 %q)
  br label %look
loop:
  %i = phi i32 [ 0, %look ], [ %next, %traced ]
  %sum = phi i32 [ 0, %look ], [ %more, %traced ]
  %known = phi i32 [ 0, %look ], [ %know, %traced ]
  %r = call i32 @dx.op.allocateRayQuery(i32 178, i32 1)
  %early = call i32 @dx.op.rayQuery_StateScalar.i32(i32 184, i32 %r)
  %know = add i32 %known, %early
  %odd = trunc i32 %i to i1
  br i1 %odd, label %without, label %with
with:
  call void @dx.op.rayQuery_TraceRayInline(i32 179, i32 %r, %dx.types.Handle %as, i32 0, i32 255, float 0.0, float 0.0, float 0.0, float 0.0, float 0.0, float 0.0, float 1.0, float 9.0)
  %any = call i1 @dx.op.rayQuery_StateScalar.i1(i32 180, i32 %r)
  br label %without
without:
  call void @dx.op.traceRay.Payload(i32 157, %dx.types.Handle %as, i32 0, i32 255, i32 0, i32 1, i32 0, float 0.0, float 0.0, float 0.0, float 0.0, float 0.0, float 0.0, float 1.0, float 9.0, %Payload* %p)
  br label %traced
traced:
  %seen = load i32, i32* %mark
  %status = call i32 @dx.op.rayQuery_StateScalar.i32(i32 184, i32 %r)
  %prim.t = call float @dx.op.rayQuery_StateScalar.f32(i32 200, i32 %r)
  %prim = fptoui float %prim.t to i32
  %a = mul i32 %sum, 7
  %b = add i32 %a, %seen
  %c = mul i32 %b, 5
  %d = add i32 %c, %status
  %e = mul i32 %d, 17
  %more = add i32 %e, %prim
  %next = add i32 %i, 1
  %again = icmp ult i32 %next, 4
  br i1 %again, label %loop, label %after
after:
  call void @dx.op.traceRay.Payload(i32 157, %dx.types.Handle %as, i32 16, i32 255, i32 1, i32 1, i32 1, float 0.0, float 0.0, float 0.0, float 0.0, float 0.0, float 0.0, float 1.0, float 9.0, %Payload* %p)
  %last = load i32, i32* %mark
  %first = call i32 @dx.op.rayQuery_StateScalar.i32(i32 184, i32 %q)
  %which.t = call float @dx.op.rayQuery_StateScalar.f32(i32 200, i32 %q)
  %which = fptoui float %which.t to i32
  %f = mul i32 %last, 3
  %g = add i32 %f, %first
  %h = mul i32 %g, 17
  %j = add i32 %h, %which
  %o = load %Output, %Output* @output
  %out = call %dx.types.Handle @dx.op.createHandleForLib.Output(i32 160, %Output %o)
  call void @dx.op.rawBufferStore.i32(i32 140, %dx.types.Handle %out, i32 0, i32 undef, i32 8, i32 %more, i32 %j, i32 %know, i8 15, i32 4)
  ret void
}

; Calls a callable shader and starts a ray of its own, then reads its hit again.
define void @ClosestA(%Payload* %p, %Triangle* %attr) {
  %mark = getelementptr %Payload, %Payload* %p, i32 0, i32 0
  %old = load i32, i32* %mark
  %prim = call i32 @dx.op.primitiveIndex.i32(i32 161)
  %a = mul i32 %old, 31
  %b = add i32 %a, %prim
  %c = add i32 %b, 11
  store i32 %c, i32* %mark
  call void @dx.op.callShader.Payload(i32 159, i32 0, %Payload* %p)
  %s = load %Scene, %Scene* @scene
  %as = call %dx.types.Handle @dx.op.createHandleForLib.Scene(i32 160, %Scene %s)
  call void @dx.op.traceRay.Payload(i32 157, %dx.types.Handle %as, i32 0, i32 255, i32 1, i32 1, i32 1, float 0.0, float 0.0, float 0.0, float 0.0, float 0.0, float 0.0, float 1.0, float 9.0, %Payload* %p)
  %after = load i32, i32* %mark
  %still = call i32 @dx.op.primitiveIndex.i32(i32 161)
  %t = call float @dx.op.rayTCurrent.f32(i32 154)
  %far = fptoui float %t to i32
  %e = xor i32 %after, %prim
  %f = mul i32 %e, %still
  %d = add i32 %f, %far
  store i32 %d, i32* %mark
  ret void
}

define void @ClosestB(%Payload* %p, %Triangle* %attr) {
  %mark = getelementptr %Payload, %Payload* %p, i32 0, i32 0
  %old = load i32, i32* %mark
  %c = load %Local, %Local* @constants
  %cb = call %dx.types.Handle @dx.op.createHandleForLib.Local(i32 160, %Local %c)
  %vec = call %CB @dx.op.cbufferLoadLegacy.i32(i32 59, %dx.types.Handle %cb, i32 0)
  %value = extractvalue %CB %vec, 0
  %a = mul i32 %old, 31
  %b = add i32 %a, %value
  store i32 %b, i32* %mark
  ret void
}

; Ignores odd triangles.
define void @AnyA(%Small* %p, %Triangle* %attr) {
  %mark = getelementptr %Small, %Small* %p, i32 0, i32 0
  %old = load i32, i32* %mark
  %prim = call i32 @dx.op.primitiveIndex.i32(i32 161)
  %a = mul i32 %old, 31
  %b = add i32 %a, 13
  store i32 %b, i32* %mark
  %odd = trunc i32 %prim to i1
  br i1 %odd, label %no, label %yes
no:
  call void @dx.op.ignoreHit(i32 155)
  unreachable
yes:
  ret void
}

define void @AnyB(%Small* %p, %Triangle* %attr) {
  %mark = getelementptr %Small, %Small* %p, i32 0, i32 0
  %old = load i32, i32* %mark
  %a = mul i32 %old, 31
  %b = add i32 %a, 17
  store i32 %b, i32* %mark
  call void @dx.op.acceptHitAndEndSearch(i32 156)
  unreachable
}

define void @MissA(%Small* %p) {
  %mark = getelementptr %Small, %Small* %p, i32 0, i32 0
  %old = load i32, i32* %mark
  %a = mul i32 %old, 31
  %b = add i32 %a, 19
  store i32 %b, i32* %mark
  ret void
}

; Starts a ray that skips closest-hit.
define void @MissB(%Small* %p) {
  %mark = getelementptr %Small, %Small* %p, i32 0, i32 0
  %old = load i32, i32* %mark
  %a = mul i32 %old, 31
  %b = add i32 %a, 23
  store i32 %b, i32* %mark
  %s = load %Scene, %Scene* @scene
  %as = call %dx.types.Handle @dx.op.createHandleForLib.Scene(i32 160, %Scene %s)
  call void @dx.op.traceRay.Small(i32 157, %dx.types.Handle %as, i32 8, i32 255, i32 0, i32 1, i32 0, float 0.0, float 0.0, float 0.0, float 0.0, float 0.0, float 0.0, float 1.0, float 9.0, %Small* %p)
  ret void
}

define void @CallA(%Payload* %p) {
  %mark = getelementptr %Payload, %Payload* %p, i32 0, i32 0
  %old = load i32, i32* %mark
  %a = mul i32 %old, 31
  %b = add i32 %a, 29
  store i32 %b, i32* %mark
  ret void
}

!dx.shaderModel = !{!0}
!dx.entryPoints = !{!1, !20, !21, !22, !23, !24, !25, !26, !27, !28, !29, !30, !31, !32, !33, !34}
!dx.resources = !{!6}
!0 = !{!"lib", i32 6, i32 3}
!1 = !{null, !"", null, !6, null}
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
!18 = !{i32 8, i32 9}
!20 = !{void ()* @Full, !"Full", null, null, !7}
!21 = !{void ()* @Shadow, !"Shadow", null, null, !7}
!22 = !{void ()* @Opaque, !"Opaque", null, null, !7}
!23 = !{void ()* @Dynamic, !"Dynamic", null, null, !7}
!24 = !{void ()* @Clear, !"Clear", null, null, !7}
!25 = !{void (%Payload*, %Triangle*)* @ClosestA, !"ClosestA", null, null, !8}
!26 = !{void (%Payload*, %Triangle*)* @ClosestB, !"ClosestB", null, null, !8}
!27 = !{void (%Small*, %Triangle*)* @AnyA, !"AnyA", null, null, !18}
!28 = !{void (%Small*, %Triangle*)* @AnyB, !"AnyB", null, null, !18}
!29 = !{void (%Small*)* @MissA, !"MissA", null, null, !9}
!30 = !{void (%Small*)* @MissB, !"MissB", null, null, !9}
!31 = !{void (%Payload*)* @CallA, !"CallA", null, null, !10}
!32 = !{void ()* @Partly, !"Partly", null, null, !7}
!33 = !{void ()* @Endless, !"Endless", null, null, !7}
!34 = !{void ()* @Inline, !"Inline", null, null, !7}
