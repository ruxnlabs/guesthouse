// SPDX-License-Identifier: MIT
// Host-side wire test for D3D12 placed textures inside a Kosmodrom MTLHeap.
// From dxmt-win, run:
//   cc -std=c11 -Wall -Wextra -Werror -I. -I../ruxnwddm tests/placed_tex_wire_test.c -o /tmp/placed-tex-test && /tmp/placed-tex-test

#include <assert.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>

#include "wm_kosm_placed_tex.h"

int main(void)
{
	struct wm_kosm_placed_tex_plan p0, p1, p_alias, p_shared;
	struct kosm_create_texture rec0, rec1, rec_alias;

	// 1. Private heap placement at offset 0 with 16 KiB heap_shift.
	assert(wm_kosm_plan_placed_texture(true, 42u, 4u << 20, 0x4000u, 0u, &p0));
	assert(p0.placed_in_heap);
	assert(p0.region == 42u);
	assert(p0.offset == 0x4000u);
	assert(p0.flags == (KOSM_TEXTURE_HEAP | KOSM_TEXTURE_OPTIMIZED));

	memset(&rec0, 0, sizeof(rec0));
	wm_kosm_fill_placed_texture_rec(&rec0, 100u, 7u, &p0, 64u, 64u, 1u, 1u,
					70u, 2u, 1u, 1u, 0x17u);
	assert(kosm_hdr_op(rec0.hdr) == KOSM_OP_CREATE_TEXTURE);
	assert(kosm_hdr_words(rec0.hdr) == KOSM_WORDS(struct kosm_create_texture));
	assert(rec0.memory.region == 42u);
	assert(rec0.memory.offset == 0x4000u);
	assert((rec0.flags & KOSM_TEXTURE_HEAP) != 0);
	assert((rec0.flags & KOSM_TEXTURE_OPTIMIZED) != 0);
	assert(rec0.linear_stride == 0u);

	// 2. Non-zero placed offset lands at heap_shift + offset (not 0).
	assert(wm_kosm_plan_placed_texture(true, 42u, 4u << 20, 0x4000u, 0x20000u, &p1));
	assert(p1.placed_in_heap);
	assert(p1.region == 42u);
	assert(p1.offset == 0x24000u);
	memset(&rec1, 0, sizeof(rec1));
	wm_kosm_fill_placed_texture_rec(&rec1, 101u, 8u, &p1, 64u, 64u, 1u, 1u,
					70u, 2u, 1u, 1u, 0x17u);
	assert(rec1.memory.region == 42u);
	assert(rec1.memory.offset == 0x24000u);

	// 3. Two textures placed at the same offset alias the exact same (heap, offset).
	assert(wm_kosm_plan_placed_texture(true, 42u, 4u << 20, 0x4000u, 0x20000u, &p_alias));
	memset(&rec_alias, 0, sizeof(rec_alias));
	wm_kosm_fill_placed_texture_rec(&rec_alias, 102u, 9u, &p_alias, 64u, 64u, 1u, 1u,
					70u, 2u, 1u, 1u, 0x17u);
	assert(rec_alias.memory.region == rec1.memory.region);
	assert(rec_alias.memory.offset == rec1.memory.offset);
	assert(rec_alias.flags == rec1.flags);

	// 4. Out-of-range offsets, zero heap id, and 32-bit overflow are rejected.
	assert(!wm_kosm_plan_placed_texture(true, 42u, 4u << 20, 0x4000u, 4u << 20, &p0));
	assert(!wm_kosm_plan_placed_texture(true, 42u, 4u << 20, 0x4000u, (4u << 20) + 65536u, &p0));
	assert(!wm_kosm_plan_placed_texture(true, 0u, 4u << 20, 0x4000u, 0u, &p0));
	assert(!wm_kosm_plan_placed_texture(true, 42u, UINT64_MAX, 0x10000u, 0xffff0000ull, &p0));
	assert(!wm_kosm_plan_placed_texture(true, 42u, 4u << 20, 0u, 0u, NULL));

	// 5. Shared (non-private) heaps keep standalone private-region allocation.
	assert(wm_kosm_plan_placed_texture(false, 0u, 4u << 20, 0x1000u, 0x10000u, &p_shared));
	assert(!p_shared.placed_in_heap);
	assert(p_shared.region == KOSM_REGION_PRIVATE);
	assert(p_shared.offset == 0u);
	assert(p_shared.flags == KOSM_TEXTURE_OPTIMIZED);

	printf("placed_tex_wire_test: PASS\n");
	return 0;
}
