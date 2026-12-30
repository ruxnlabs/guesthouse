; SPDX-License-Identifier: MIT
; Two cases, and the default with a third, lead to one block. Its PHI has an
; entry for each edge.
target triple = "dxil-ms-dx"
%dx.types.Handle = type { i8* }
declare %dx.types.Handle @dx.op.createHandle(i32, i8, i32, i32, i1)
declare i32 @dx.op.threadId.i32(i32, i32)
declare void @dx.op.rawBufferStore.i32(i32, %dx.types.Handle, i32, i32, i32, i32, i32, i32, i8, i32)

define void @main() {
  %out = call %dx.types.Handle @dx.op.createHandle(i32 57, i8 1, i32 0, i32 0, i1 false)
  %x = call i32 @dx.op.threadId.i32(i32 93, i32 0)
  %twice = mul i32 %x, 2
  switch i32 %x, label %join [
    i32 1, label %some
    i32 2, label %some
    i32 3, label %join
    i32 5, label %other
  ]
some:
  %a = phi i32 [ 100, %0 ], [ 100, %0 ]
  %b = add i32 %a, %x
  br label %join
other:
  br label %join
join:
  %v = phi i32 [ %twice, %0 ], [ %twice, %0 ], [ %b, %some ], [ 500, %other ]
  %offset = mul i32 %x, 4
  call void @dx.op.rawBufferStore.i32(i32 140, %dx.types.Handle %out, i32 %offset, i32 undef, i32 %v, i32 undef, i32 undef, i32 undef, i8 1, i32 4)
  ret void
}

!dx.shaderModel = !{!0}
!dx.entryPoints = !{!1}
!dx.resources = !{!2}
!0 = !{!"cs", i32 6, i32 5}
!1 = !{void ()* @main, !"main", null, !2, !7}
!2 = !{null, !4, null, null}
!4 = !{!6}
!6 = !{i32 0, i8* undef, !"out", i32 0, i32 0, i32 1, i32 11, i1 false, i1 false, i1 false, null}
!7 = !{i32 4, !8}
!8 = !{i32 8, i32 1, i32 1}
