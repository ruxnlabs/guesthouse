; SPDX-License-Identifier: MIT
; What DXC leaves of a "static": one variable of the module that several shaders
; of a library use. Each call of a shader has its own, with its first value.
target triple = "dxil-ms-dx"
%dx.types.Handle = type { i8* }
%Output = type { i32 }
%Payload = type { i32 }
%State = type { i32, [2 x i32] }
@output = external constant %Output
@state = internal global %State { i32 7, [2 x i32] [i32 3, i32 4] }, align 4
@scratch = internal global [4 x i32] undef, align 4

declare %dx.types.Handle @dx.op.createHandleForLib.Output(i32, %Output)
declare i32 @dx.op.dispatchRaysIndex.i32(i32, i8)
declare void @dx.op.callShader.Payload(i32, i32, %Payload*)
declare void @dx.op.rawBufferStore.i32(i32, %dx.types.Handle, i32, i32, i32, i32, i32, i32, i8, i32)

define void @Generate() {
  %x = call i32 @dx.op.dispatchRaysIndex.i32(i32 145, i8 0)
  %first = load i32, i32* getelementptr inbounds (%State, %State* @state, i32 0, i32 0)
  store i32 100, i32* getelementptr inbounds (%State, %State* @state, i32 0, i32 0)
  %slot = and i32 %x, 3
  %place = getelementptr [4 x i32], [4 x i32]* @scratch, i32 0, i32 %slot
  %five = add i32 %x, 5
  store i32 %five, i32* %place
  %p = alloca %Payload
  store %Payload zeroinitializer, %Payload* %p
  call void @dx.op.callShader.Payload(i32 159, i32 0, %Payload* %p)
  call void @dx.op.callShader.Payload(i32 159, i32 0, %Payload* %p)
  call void @dx.op.callShader.Payload(i32 159, i32 1, %Payload* %p)
  %mark = getelementptr %Payload, %Payload* %p, i32 0, i32 0
  %left = load i32, i32* %mark
  %mine = load i32, i32* getelementptr inbounds (%State, %State* @state, i32 0, i32 0)
  %back = load i32, i32* %place
  %o = load %Output, %Output* @output
  %out = call %dx.types.Handle @dx.op.createHandleForLib.Output(i32 160, %Output %o)
  call void @dx.op.rawBufferStore.i32(i32 140, %dx.types.Handle %out, i32 0, i32 undef, i32 %first, i32 %left, i32 %mine, i32 %back, i8 15, i32 4)
  ret void
}

; Appends the first value, 7, and changes it and an array element for itself.
define void @Inner(%Payload* %p) {
  %mark = getelementptr %Payload, %Payload* %p, i32 0, i32 0
  %old = load i32, i32* %mark
  %seven = load i32, i32* getelementptr inbounds (%State, %State* @state, i32 0, i32 0)
  %four = load i32, i32* getelementptr inbounds (%State, %State* @state, i32 0, i32 1, i32 1)
  %ten = mul i32 %old, 10
  %a = add i32 %ten, %seven
  %b = add i32 %a, %four
  %c = sub i32 %b, 4
  store i32 %c, i32* %mark
  store i32 50, i32* getelementptr inbounds (%State, %State* @state, i32 0, i32 0)
  store i32 51, i32* getelementptr inbounds (%State, %State* @state, i32 0, i32 1, i32 1)
  ret void
}

; Appends what it left before the call within.
define void @Outer(%Payload* %p) {
  %mark = getelementptr %Payload, %Payload* %p, i32 0, i32 0
  store i32 60, i32* getelementptr inbounds (%State, %State* @state, i32 0, i32 0)
  call void @dx.op.callShader.Payload(i32 159, i32 0, %Payload* %p)
  %now = load i32, i32* %mark
  %sixty = load i32, i32* getelementptr inbounds (%State, %State* @state, i32 0, i32 0)
  %hundred = mul i32 %now, 100
  %sum = add i32 %hundred, %sixty
  store i32 %sum, i32* %mark
  ret void
}

!dx.shaderModel = !{!0}
!dx.entryPoints = !{!1, !2, !3, !4}
!dx.resources = !{!5}
!0 = !{!"lib", i32 6, i32 3}
!1 = !{null, !"", null, !5, null}
!2 = !{void ()* @Generate, !"Generate", null, null, !6}
!3 = !{void (%Payload*)* @Inner, !"Inner", null, null, !7}
!4 = !{void (%Payload*)* @Outer, !"Outer", null, null, !7}
!5 = !{null, !8, null, null}
!6 = !{i32 8, i32 7}
!7 = !{i32 8, i32 12}
!8 = !{!9}
!9 = !{i32 0, %Output* @output, !"output", i32 0, i32 0, i32 1, i32 11, i1 false, i1 false, i1 false, null}
