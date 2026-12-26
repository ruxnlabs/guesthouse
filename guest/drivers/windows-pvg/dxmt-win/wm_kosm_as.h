// SPDX-License-Identifier: MIT
//
// Pure C11 wire encoders and validators for Kosmodrom 1.12 inline ray queries
// (KOSM_FEATURE_RAY_QUERY) and GPU-driven mesh draw ranges (KOSM_FEATURE_MESH_RANGE).
// Kept free of Windows headers so macOS host wire tests exercise the exact same code.

#ifndef WM_KOSM_AS_H
#define WM_KOSM_AS_H

#include <stdbool.h>
#include <stdint.h>
#include <string.h>

#include "kosm_records.h"

// AS build kind tracked on guest objects (matches host kh_as_kind).
#define WM_AS_KIND_UNBUILT	0u
#define WM_AS_KIND_BLAS		1u
#define WM_AS_KIND_TLAS		2u

static inline bool wm_kosm_as_query_encode(struct kosm_query_geometry_sizes *rec,
					   uint32_t shape, uint32_t slot,
					   uint32_t serial, uint32_t count)
{
	if (!rec || shape > KOSM_AS_BOXES || count > KOSM_AS_MAX_COUNT || !slot)
		return false;
	memset(rec, 0, sizeof(*rec));
	rec->hdr = KOSM_HDR(KOSM_OP_QUERY_AS_SIZES,
			    KOSM_WORDS(struct kosm_query_geometry_sizes), shape);
	rec->slot = slot;
	rec->serial = serial;
	rec->count = count;
	return true;
}

static inline bool wm_kosm_as_unpack_sizes(uint64_t packed,
					   uint64_t *result_bytes,
					   uint64_t *scratch_bytes)
{
	if (!packed)
		return false;
	if (result_bytes)
		*result_bytes = (uint32_t)packed;
	if (scratch_bytes)
		*scratch_bytes = (uint32_t)(packed >> 32);
	return true;
}

static inline bool wm_kosm_as_create_encode(struct kosm_create_as_storage *rec,
					    uint32_t id, uint32_t serial,
					    uint32_t bytes, uint32_t token_slot)
{
	if (!rec || !id || !token_slot || token_slot == id || !bytes)
		return false;
	memset(rec, 0, sizeof(*rec));
	rec->hdr = KOSM_HDR(KOSM_OP_CREATE_AS,
			    KOSM_WORDS(struct kosm_create_as_storage), 0);
	rec->id = id;
	rec->serial = serial;
	rec->bytes = bytes;
	rec->token_slot = token_slot;
	return true;
}

// Mirrors host validation in kosm_host_decode.c (KOSM_OP_S_BUILD_AS):
// - shape <= KOSM_AS_BOXES, count <= KOSM_AS_MAX_COUNT, opaque <= 1
// - scratch 256-byte aligned; TLAS input 8-byte aligned
// - input and scratch ranges must be non-overlapping
static inline bool wm_kosm_as_build_validate(uint32_t shape, uint32_t count,
					     uint32_t opaque, uint64_t input,
					     uint64_t scratch, uint32_t scratch_bytes)
{
	uint64_t input_bytes;

	if (shape > KOSM_AS_BOXES || count > KOSM_AS_MAX_COUNT || opaque > 1u)
		return false;
	if (!input || !scratch || (scratch & 255ull) != 0ull)
		return false;
	if (shape == KOSM_AS_INSTANCES && (input & 7ull) != 0ull)
		return false;
	input_bytes = (uint64_t)(count ? count : 1u) * (uint64_t)kosm_as_stride(shape);
	if (input <= scratch) {
		if (scratch - input < input_bytes)
			return false;
	} else if (scratch_bytes) {
		if (input - scratch < (uint64_t)scratch_bytes)
			return false;
	}
	return true;
}

static inline bool wm_kosm_as_build_encode(struct kosm_s_build_geometry *rec,
					   uint32_t as_id, uint32_t shape,
					   uint32_t count, uint32_t opaque,
					   uint64_t input, uint64_t scratch,
					   uint32_t scratch_bytes)
{
	if (!rec || !as_id ||
	    !wm_kosm_as_build_validate(shape, count, opaque, input, scratch, scratch_bytes))
		return false;
	memset(rec, 0, sizeof(*rec));
	rec->hdr = KOSM_HDR(KOSM_OP_S_BUILD_AS,
			    KOSM_WORDS(struct kosm_s_build_geometry), shape);
	rec->id = as_id;
	rec->count = count;
	rec->opaque = opaque;
	rec->input = kosm_u64_make(input);
	rec->scratch = kosm_u64_make(scratch);
	return true;
}

static inline bool wm_kosm_as_bind_encode(struct kosm_s_bind_as *rec,
					  uint32_t slot, uint32_t max_buffers,
					  uint32_t table_id, uint32_t scene_id)
{
	if (!rec || slot >= max_buffers || !table_id || !scene_id)
		return false;
	memset(rec, 0, sizeof(*rec));
	rec->hdr = KOSM_HDR(KOSM_OP_S_BIND_AS,
			    KOSM_WORDS(struct kosm_s_bind_as), slot);
	rec->table = table_id;
	rec->scene = scene_id;
	return true;
}

static inline bool wm_kosm_mesh_range_encode(struct kosm_s_mesh_range *rec,
					     uint64_t count_gpu_addr)
{
	if (!rec || !count_gpu_addr || (count_gpu_addr & 3ull) != 0ull)
		return false;
	memset(rec, 0, sizeof(*rec));
	rec->hdr = KOSM_HDR(KOSM_OP_S_MESH_RANGE,
			    KOSM_WORDS(struct kosm_s_mesh_range), 0);
	rec->count = kosm_u64_make(count_gpu_addr);
	return true;
}

static inline uint32_t wm_kosm_mesh_next_hdr(void)
{
	return KOSM_HDR(KOSM_OP_S_MESH_NEXT, 1u, 0u);
}

#endif
