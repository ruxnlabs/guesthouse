// SPDX-License-Identifier: MIT
// Host-side unit test for MTL4CounterHeap timestamp query chunking (>4096 entries).
// From ruxnwddm, run:
//   cc -std=c11 -Wall -Wextra -Werror tests/query_chunk_test.c -o /tmp/query-chunk-test && /tmp/query-chunk-test

#include <assert.h>
#include <stdint.h>
#include <stdio.h>

#include "../umd12_query_chunk.h"

int main(void)
{
	uint32_t chunk, local;
	uint32_t pos, rem, n;
	uint64_t dst;
	struct umd12_query_slice s[4];

	// 1. Chunk counts and per-chunk sizes.
	assert(umd12_query_chunk_count(0u) == 0u);
	assert(umd12_query_chunk_count(1u) == 1u);
	assert(umd12_query_chunk_count(4096u) == 1u);
	assert(umd12_query_chunk_count(4097u) == 2u);
	assert(umd12_query_chunk_count(8192u) == 2u);
	assert(umd12_query_chunk_count(10000u) == 3u);

	assert(umd12_query_chunk_size(8192u, 0u) == 4096u);
	assert(umd12_query_chunk_size(8192u, 1u) == 4096u);
	assert(umd12_query_chunk_size(8192u, 2u) == 0u);
	assert(umd12_query_chunk_size(10000u, 0u) == 4096u);
	assert(umd12_query_chunk_size(10000u, 1u) == 4096u);
	assert(umd12_query_chunk_size(10000u, 2u) == 1808u);
	assert(umd12_query_chunk_size(10000u, 3u) == 0u);

	// 2. EndQuery routing across chunk boundaries (BeamNG 8192-query heap).
	umd12_query_chunk_index(0u, &chunk, &local);
	assert(chunk == 0u && local == 0u);
	umd12_query_chunk_index(4095u, &chunk, &local);
	assert(chunk == 0u && local == 4095u);
	umd12_query_chunk_index(4096u, &chunk, &local);
	assert(chunk == 1u && local == 0u);
	umd12_query_chunk_index(8191u, &chunk, &local);
	assert(chunk == 1u && local == 4095u);

	// 3. ResolveQueryData straddling boundary [4090, 4106) at base offset 128.
	pos = 4090u;
	rem = 16u;
	dst = 128u;
	n = 0u;
	while (umd12_query_resolve_next(&pos, &rem, &dst, 8u, &s[n]))
		n++;
	assert(n == 2u);
	assert(s[0].chunk == 0u && s[0].local_start == 4090u && s[0].count == 6u && s[0].dst_offset == 128u);
	assert(s[1].chunk == 1u && s[1].local_start == 0u && s[1].count == 10u && s[1].dst_offset == 128u + 48u);
	assert(pos == 4106u && rem == 0u && dst == 128u + 16u * 8u);

	// 4. Full-heap resolve across 3 chunks [0, 10000).
	pos = 0u;
	rem = 10000u;
	dst = 64u;
	n = 0u;
	while (umd12_query_resolve_next(&pos, &rem, &dst, 8u, &s[n]))
		n++;
	assert(n == 3u);
	assert(s[0].chunk == 0u && s[0].local_start == 0u && s[0].count == 4096u && s[0].dst_offset == 64u);
	assert(s[1].chunk == 1u && s[1].local_start == 0u && s[1].count == 4096u && s[1].dst_offset == 64u + 4096u * 8u);
	assert(s[2].chunk == 2u && s[2].local_start == 0u && s[2].count == 1808u && s[2].dst_offset == 64u + 8192u * 8u);

	// 5. Single-chunk resolve does not split.
	pos = 100u;
	rem = 50u;
	dst = 0u;
	n = 0u;
	while (umd12_query_resolve_next(&pos, &rem, &dst, 8u, &s[n]))
		n++;
	assert(n == 1u);
	assert(s[0].chunk == 0u && s[0].local_start == 100u && s[0].count == 50u && s[0].dst_offset == 0u);

	printf("query_chunk_test: PASS\n");
	return 0;
}
