// SPDX-License-Identifier: MIT
// Shader model 6.6, 64-bit atomics. cs_max64: every thread takes the
// maximum of its own value, id * 0x100000001, into texel (0, 0) of a 64-bit
// typed UAV (an R32G32_UINT texture), so both halves take part.
// cs_add64: every thread adds ADD64_STEP to word 0 of a buffer and keeps
// what it found (the "with result" form, which goes through the lock
// table) in its own slot after it.

#define ADD64_STEP 0x80000001ull

RWTexture2D<uint64_t> tex64 : register(u0);
RWByteAddressBuffer buf64 : register(u0);

[numthreads(64, 1, 1)]
void cs_max64(uint3 id : SV_DispatchThreadID)
{
	InterlockedMax(tex64[uint2(0, 0)], (uint64_t)id.x * 0x100000001ull);
}

[numthreads(64, 1, 1)]
void cs_add64(uint3 id : SV_DispatchThreadID)
{
	uint64_t found;

	buf64.InterlockedAdd64(0, ADD64_STEP, found);
	buf64.Store<uint64_t>(8 + id.x * 8, found);
}
