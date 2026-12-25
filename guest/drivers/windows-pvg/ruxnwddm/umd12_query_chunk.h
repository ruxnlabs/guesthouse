// SPDX-License-Identifier: MIT
// Pure chunking helpers for timestamp query heaps larger than Apple AGX's
// 4096-entry MTL4CounterHeap limit. Included by umd12_query.c and host tests.

#ifndef RUXNWDDM_UMD12_QUERY_CHUNK_H
#define RUXNWDDM_UMD12_QUERY_CHUNK_H

#include <stdint.h>

#define UMD12_MTL4_COUNTER_HEAP_MAX	4096u

struct umd12_query_slice {
	uint32_t chunk;
	uint32_t local_start;
	uint32_t count;
	uint64_t dst_offset;
};

static inline uint32_t umd12_query_chunk_count(uint32_t total)
{
	if (!total)
		return 0u;
	return (total - 1u) / UMD12_MTL4_COUNTER_HEAP_MAX + 1u;
}

static inline uint32_t umd12_query_chunk_size(uint32_t total, uint32_t chunk)
{
	uint32_t nchunks = umd12_query_chunk_count(total);
	uint32_t start;

	if (chunk >= nchunks)
		return 0u;
	start = chunk * UMD12_MTL4_COUNTER_HEAP_MAX;
	return (total - start) > UMD12_MTL4_COUNTER_HEAP_MAX
		? UMD12_MTL4_COUNTER_HEAP_MAX
		: (total - start);
}

static inline void umd12_query_chunk_index(uint32_t index, uint32_t *chunk_out,
					   uint32_t *local_out)
{
	*chunk_out = index / UMD12_MTL4_COUNTER_HEAP_MAX;
	*local_out = index % UMD12_MTL4_COUNTER_HEAP_MAX;
}

// Advance a resolve range [pos, pos + rem) by one chunk-bounded slice.
// Returns 1 while slices remain, 0 when done.
static inline int umd12_query_resolve_next(uint32_t *pos, uint32_t *rem,
					   uint64_t *dst_offset, uint32_t elem_bytes,
					   struct umd12_query_slice *out)
{
	uint32_t chunk, local, take;

	if (!*rem)
		return 0;
	umd12_query_chunk_index(*pos, &chunk, &local);
	take = UMD12_MTL4_COUNTER_HEAP_MAX - local;
	if (take > *rem)
		take = *rem;
	out->chunk = chunk;
	out->local_start = local;
	out->count = take;
	out->dst_offset = *dst_offset;
	*pos += take;
	*rem -= take;
	*dst_offset += (uint64_t)take * elem_bytes;
	return 1;
}

#endif
