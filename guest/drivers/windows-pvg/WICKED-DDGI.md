# WickedEngine's DDGI asks for too many thread groups

WickedEngine 0.72.156 (also its `master` on 2027-01-01) dispatches 131072 x 1 x 1 thread groups when DDGI
starts. Direct3D 12 allows 65535 in a dimension (`D3D12_CS_DISPATCH_MAX_THREAD_GROUPS_PER_DIMENSION`), for an
indirect dispatch too. This is a fault of the program, not of our driver, and the driver does not work around it.

## What is seen

On our Direct3D 12 driver, when DDGI starts after `SetDDGIEnabled(true)`:

```
err:   a dispatch of 131072 x 1 x 1 groups left out, compute shader 0x5abbd670bbf13bd9 (1 so far)
```

The driver checks the counts on the GPU (`dxmt-win/helpers/dxmt_dispatch_guard.ll`, the limit in
`dxmt-win/pvg_dispatch_guard.hpp`) and runs nothing when one is too large. DDGI's first frame then traces no rays,
while the engine's later passes of that frame still run and read an empty ray buffer. Our Vulkan driver offers
2^31 - 1 groups in x (`maxComputeWorkGroupCount`), so the same dispatch is allowed there and runs.

## Where it comes from

- `wiScene.h`: the default grid has 32 x 8 x 32 = 8192 probes.
- `ddgi_rayallocationCS.hlsl`: on DDGI's first frame (`push.frameIndex == 0`) each probe gets
  `DDGI_MAX_RAYCOUNT` = 512 rays, 4194304 together.
- `ddgi_indirectprepareCS.hlsl`: writes `(rayCount + 31) / 32` = 131072 as the groups in x, and 1 and 1.

Later frames give a probe at most the chosen ray count, 256 unless a program sets another. Should every probe of the
default grid want them all, that is 65536 groups, still one too many.

## The cure, in WickedEngine

Rows of 32768 groups: 131072 x 1 x 1 becomes 32768 x 4 x 1. **Both shaders have to change.** The ray tracing shader
takes its ray from `DTid.x` alone. With the new counts and the old index it would trace the first quarter of the
rays four times and the rest never.

`ShaderInterop_DDGI.h`:

```hlsl
static const uint DDGI_RAYTRACE_THREADCOUNT = 32;
static const uint DDGI_RAYTRACE_GROUPS_PER_ROW = 32768; // a dimension of a dispatch ends at 65535
```

`ddgi_indirectprepareCS.hlsl`:

```hlsl
	uint rayCount = rayallocationBuffer[0];
	uint groupCount = (rayCount + DDGI_RAYTRACE_THREADCOUNT - 1) / DDGI_RAYTRACE_THREADCOUNT;
	rayallocationBuffer[0] = min(groupCount, DDGI_RAYTRACE_GROUPS_PER_ROW);
	rayallocationBuffer[1] = (groupCount + DDGI_RAYTRACE_GROUPS_PER_ROW - 1) / DDGI_RAYTRACE_GROUPS_PER_ROW;
	rayallocationBuffer[2] = 1;
	rayallocationBuffer[3] = rayCount;
```

`ddgi_raytraceCS.hlsl`, with `[numthreads(DDGI_RAYTRACE_THREADCOUNT, 1, 1)]` in place of its own `THREADCOUNT`:

```hlsl
	const uint allocIndex = DTid.y * DDGI_RAYTRACE_GROUPS_PER_ROW * DDGI_RAYTRACE_THREADCOUNT + DTid.x;
	if (allocIndex >= allocCount)
		return;
	const uint rayAlloc = rayallocationBuffer[4 + allocIndex];
	...
	rng.init(allocIndex.xx, GetFrame().frame_count);
```

The bound that is there already ends the threads of a last row that is not full. The random numbers need the new index
too, or rays one row apart would share theirs. Up to 32768 groups nothing changes: one row, the same index.

Checked by counting on the CPU for 4, 33, 1048576, 1048580, 2500000 and 4194304 rays: each ray is traced exactly
once. With the counts alone changed, rays are missed from 1048580 on. Not built into WickedEngine and not run on a GPU.

A grid of more than 65535 probes would also pass the limit in the three direct dispatches with one group for each
probe (`ddgi_rayallocationCS`, `ddgi_updateCS`, `ddgi_updateCS_depth`). The default grid is far from that.

## Why the driver does not help out

Metal would run 131072 x 1 x 1 in one dispatch, as our Vulkan driver shows. The limit is kept on purpose:

- It is Direct3D's. A program that breaks it is not promised anything on other drivers either.
- The check stands between the GPU and group counts that were never written, or overwritten. A higher limit for one
  program would let more of those through for all, and a dispatch that does not end takes the Mac's GPU with it.

Splitting the dispatch in the driver would be worse: each part would begin again at group 0, so `SV_GroupID` and
`SV_DispatchThreadID` would have to be shifted in every compute shader, for counts that only the GPU knows.
