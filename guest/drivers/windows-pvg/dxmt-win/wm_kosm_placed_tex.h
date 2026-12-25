// SPDX-License-Identifier: MIT
// Pure wire-placement helper for D3D12 placed textures inside a Metal heap.
// Included by wm_kosm_res.c and host-side wire tests.

#ifndef WM_KOSM_PLACED_TEX_H
#define WM_KOSM_PLACED_TEX_H

#include <stdbool.h>
#include <stdint.h>

#include "kosm_records.h"

struct wm_kosm_placed_tex_plan {
	uint32_t region;
	uint32_t offset;
	uint8_t flags;
	bool placed_in_heap;
};

static inline bool wm_kosm_plan_placed_texture(bool is_private, uint32_t heap_id,
					       uint64_t heap_size, uint64_t heap_shift,
					       uint64_t offset,
					       struct wm_kosm_placed_tex_plan *out)
{
	if (!out)
		return false;
	if (!is_private) {
		out->region = KOSM_REGION_PRIVATE;
		out->offset = 0;
		out->flags = KOSM_TEXTURE_OPTIMIZED;
		out->placed_in_heap = false;
		return true;
	}
	if (!heap_id || offset >= heap_size || heap_shift > UINT32_MAX ||
	    offset > (uint64_t)UINT32_MAX - heap_shift)
		return false;
	out->region = heap_id;
	out->offset = (uint32_t)(heap_shift + offset);
	out->flags = KOSM_TEXTURE_HEAP | KOSM_TEXTURE_OPTIMIZED;
	out->placed_in_heap = true;
	return true;
}

static inline void wm_kosm_fill_placed_texture_rec(struct kosm_create_texture *rec,
						   uint32_t id, uint32_t serial,
						   const struct wm_kosm_placed_tex_plan *plan,
						   uint32_t width, uint32_t height,
						   uint32_t depth, uint32_t layers,
						   uint16_t pixel_format, uint8_t type,
						   uint8_t samples, uint8_t levels,
						   uint32_t usage)
{
	rec->hdr = KOSM_HDR(KOSM_OP_CREATE_TEXTURE, KOSM_WORDS(struct kosm_create_texture), 0);
	rec->id = id;
	rec->serial = serial;
	rec->memory.region = plan->region;
	rec->memory.offset = plan->offset;
	rec->width = width;
	rec->height = height;
	rec->depth = depth;
	rec->layers = layers;
	rec->pixel_format = pixel_format;
	rec->type = type;
	rec->samples = samples;
	rec->levels = levels;
	rec->flags = plan->flags;
	rec->usage = usage;
	rec->linear_stride = 0;
}

#endif
