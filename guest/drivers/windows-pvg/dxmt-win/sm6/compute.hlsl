// SPDX-License-Identifier: MIT
// Compute for shader model 6.0. cs_index: each thread stores its own
// number in word number of u0, as d3d12tri's DXBC compute shader does.
// cs_wave: each thread stores the lane count and how many lanes of its
// wave are active, packed as count | active << 16, which checks the wave
// operations the driver reports.

RWByteAddressBuffer u0 : register(u0);

[numthreads(64, 1, 1)]
void cs_index(uint3 id : SV_DispatchThreadID)
{
	u0.Store(id.x * 4, id.x);
}

[numthreads(64, 1, 1)]
void cs_wave(uint3 id : SV_DispatchThreadID)
{
	uint active = WaveActiveCountBits(true);
	u0.Store(id.x * 4, WaveGetLaneCount() | (active << 16));
}

// cs_base: as cs_index from word `base` on, base being a root constant,
// for ExecuteIndirect with a root-constant argument (d3d12more).
cbuffer Base : register(b0)
{
	uint base;
};

[numthreads(64, 1, 1)]
void cs_base(uint3 id : SV_DispatchThreadID)
{
	u0.Store((id.x + base) * 4, id.x + base);
}

// cs_alloc: every thread whose number says so takes the next free word of
// u0, in two rounds, the way Unreal's WaveInterlockedAdd lets the lanes of a
// wave share one atomic add (its Nanite culling hands out the slots of its
// visible clusters like this): the wave's first lane adds the count of the
// lanes that take, the others read what it found and add their place among
// them. Word 255 is the counter; a taken word gets 1 + thread + 1000 * round.
[numthreads(64, 1, 1)]
void cs_alloc(uint3 id : SV_DispatchThreadID)
{
	for (uint round = 0; round < 2; round++) {
		if (((id.x >> round) & 3) == 1) {
			uint first = 0;
			uint lanes = WaveActiveCountBits(true);

			if (WaveIsFirstLane())
				u0.InterlockedAdd(255 * 4, lanes, first);
			first = WaveReadLaneFirst(first) + WavePrefixCountBits(true);
			u0.Store(first * 4, 1 + id.x + 1000 * round);
		}
	}
}

// cs_alloc_sum: the other form of Unreal's WaveInterlockedAdd, where each
// lane takes a number of slots of its own (1 to 3 here): the wave's last
// active lane, found from the ballot, holds the wave's total, the first lane
// adds it, every lane starts at what the first found plus the sum of the
// lanes before it. This is the form Nanite's PersistentClusterCull uses for
// its candidate nodes and clusters. Word 255 counts; a taken word gets
// 1 + thread.
[numthreads(64, 1, 1)]
void cs_alloc_sum(uint3 id : SV_DispatchThreadID)
{
	if ((id.x & 3) != 2) {
		uint take = 1 + id.x % 3;
		uint before = WavePrefixSum(take);
		uint4 ballot = WaveActiveBallot(true);
		uint last = ballot.y != 0 ? 32 + firstbithigh(ballot.y) : firstbithigh(ballot.x);
		uint total = WaveReadLaneAt(before + take, last);
		uint first = 0;

		if (WaveIsFirstLane())
			u0.InterlockedAdd(255 * 4, total, first);
		first = WaveReadLaneFirst(first) + before;
		for (uint i = 0; i < take; i++)
			if (first + i < 255)
				u0.Store((first + i) * 4, 1 + id.x);
	}
}

// cs_count: every thread adds 1 to word 0 (d3d12more fencemany: a lost
// submit shows as a short count).
[numthreads(64, 1, 1)]
void cs_count(uint3 id : SV_DispatchThreadID)
{
	u0.InterlockedAdd(0, 1);
}
