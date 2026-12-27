// SPDX-License-Identifier: MIT
// Pure DXR -> Kosmodrom RT v2 lowering. Queries must not dereference GPU
// addresses. Builds use the same shape, including for a zero-primitive BLAS.
#pragma once

#include <stdbool.h>
#include <string.h>

#include "pvg_dxr.h"
#include "kosm_records.h"

struct wm_rt_format {
	uint16_t metal;
	uint8_t size, align;
};

static inline struct wm_rt_format wm_rt_format(uint32_t dxgi)
{
#define F(name, metal, bytes, align) case PVG_RT_##name: return (struct wm_rt_format){KOSM_AS_FORMAT_##metal, bytes, align}
	switch (dxgi) {
	F(R32G32B32A32_FLOAT, RGBA32_FLOAT, 16, 4);
	F(R32G32B32_FLOAT, RGB32_FLOAT, 12, 4);
	F(R32G32_FLOAT, RG32_FLOAT, 8, 4);
	F(R16G16B16A16_FLOAT, RGBA16_FLOAT, 8, 2);
	F(R16G16_FLOAT, RG16_FLOAT, 4, 2);
	F(R16G16B16A16_SNORM, RGBA16_SNORM, 8, 2);
	F(R16G16_SNORM, RG16_SNORM, 4, 2);
	F(R16G16B16A16_UNORM, RGBA16_UNORM, 8, 2);
	F(R16G16_UNORM, RG16_UNORM, 4, 2);
	F(R8G8B8A8_SNORM, RGBA8_SNORM, 4, 1);
	F(R8G8_SNORM, RG8_SNORM, 2, 1);
	F(R8G8B8A8_UNORM, RGBA8_UNORM, 4, 1);
	F(R8G8_UNORM, RG8_UNORM, 2, 1);
	F(R10G10B10A2_UNORM, RGB10A2_UNORM, 4, 4);
	default: return (struct wm_rt_format){0};
	}
#undef F
}

struct wm_rt_plan {
	uint32_t type, flags, count;
	uint64_t preparation; // prefix of scratch for packed geometry or instances
	uint64_t header;      // header, contributions and self-contained build inputs
};

static inline uint64_t wm_rt_align(uint64_t bytes)
{
	return (bytes + 255ull) & ~255ull;
}

static inline bool wm_rt_range(uint64_t address, uint64_t bytes, uint32_t align)
{
	return address && !(address & (align - 1u)) && bytes <= UINT64_MAX - address;
}

static inline bool wm_rt_geometry(const struct kosm_rt_caps *caps, const struct pvg_rt_geometry *g,
				  struct kosm_as_geometry *out, bool query, uint64_t scratch,
				  uint64_t *prefix)
{
	uint64_t input = g->input, stride = g->stride;

	memset(out, 0, sizeof(*out));
	if (stride > UINT32_MAX || (g->flags & ~3u))
		return false;
	out->flags = g->flags;
	out->stride = (uint32_t)stride;
	if (g->boxes) {
		out->type = KOSM_AS_BOXES;
		out->primitives = g->vertices;
		if (stride < 24 || stride % 4)
			return false;
		if (!query && g->vertices) {
			if (!wm_rt_range(input, stride * g->vertices, 4))
				return false;
			out->input = kosm_u64_make(input);
		}
		return true;
	}

	struct wm_rt_format fmt = wm_rt_format(g->format);
	if (!fmt.size || !(caps->vertex_formats & (1ull << fmt.metal)))
		return false;
	out->type = KOSM_AS_TRIANGLES;
	out->vertex_format = fmt.metal;
	if (g->transform)
		out->flags |= KOSM_AS_GEOMETRY_TRANSFORM;
	switch (g->index_format) {
	case 0:
		if (g->index_count)
			return false;
		break;
	case PVG_RT_R16_UINT: out->index_type = KOSM_AS_INDEX_UINT16; break;
	case PVG_RT_R32_UINT: out->index_type = KOSM_AS_INDEX_UINT32; break;
	default: return false;
	}
	uint32_t count = out->index_type ? g->index_count : g->vertices;
	out->primitives = count / 3;
	if (count % 3 || (count && !g->vertices) || (!query && count && input % fmt.align))
		return false;

	// DXR permits a stride of zero and sub-word vertex alignment. Keep
	// indices and the original format even when a GPU repack is necessary.
	// Prebuild inputs need not carry the addresses used by the build.
	bool pack = stride < fmt.size || stride % fmt.align || (!query && (input & 3u));
	if (pack)
		out->stride = fmt.size;
	if (!out->primitives)
		return true;
	if (pack || (query && fmt.align < 4)) {
		uint64_t bytes = (uint64_t)g->vertices * fmt.size;
		if (!query && (!wm_rt_range(scratch, *prefix + bytes, 256) ||
			       !wm_rt_range(input, (g->vertices - 1ull) * stride + fmt.size, 1)))
			return false;
		input = scratch + *prefix;
		*prefix += wm_rt_align(bytes);
	}
	if (query)
		return true;
	uint64_t bytes = (g->vertices - 1ull) * out->stride + fmt.size;
	if (!wm_rt_range(input, bytes, 4) || (g->transform && !wm_rt_range(g->transform, 48, 4)))
		return false;
	if (out->index_type) {
		uint32_t size = out->index_type == KOSM_AS_INDEX_UINT16 ? 2 : 4;
		if (!wm_rt_range(g->indices, (uint64_t)count * size, size))
			return false;
		out->indices = kosm_u64_make(g->indices);
	}
	out->input = kosm_u64_make(input);
	out->input_bytes = kosm_u64_make(bytes);
	out->transform = kosm_u64_make(g->transform);
	return true;
}

// Keep the GPU inputs in build order inside the AS allocation. Offsets in
// each 56-byte D3D12 geometry descriptor are relative to the AS. Deindexing
// keeps a primitive's two edge endpoints addressable after a refit or clone.
#define WM_RT_DESC_BYTES 56u
static inline uint64_t wm_rt_instances_offset(uint32_t count)
{
	return (sizeof(struct kosm_as_header) + 4ull * count + 7) & ~7ull;
}

static inline uint32_t wm_rt_capture_stride(const struct pvg_rt_geometry *g)
{
	return g->boxes ? 24 : g->format == PVG_RT_R32G32B32A32_FLOAT ? 16 : 12;
}

static inline uint64_t wm_rt_capture_bytes(const struct pvg_rt_geometry *g, uint32_t primitives)
{
	uint64_t count = (uint64_t)primitives * (g->boxes ? 1u : 3u);
	return (count * wm_rt_capture_stride(g) + 7ull) / 8 * 8 + (g->transform && count ? 48 : 0);
}

static inline bool wm_rt_plan(const struct kosm_rt_caps *caps, const struct pvg_rt_inputs *in,
			      struct kosm_as_geometry *g, bool query, uint64_t scratch,
			      struct wm_rt_plan *plan)
{
	if (!caps || !in || in->top > 1 || in->pointers > 1 || in->flags & ~63u ||
	    ((in->flags & KOSM_AS2_PREFER_FAST_BUILD) && (in->flags & KOSM_AS2_PREFER_FAST_TRACE)))
		return false;
	*plan = (struct wm_rt_plan){
		.type = in->top ? KOSM_AS2_TOP : KOSM_AS2_BOTTOM,
		.flags = in->flags & ~PVG_RT_PERFORM_UPDATE,
		.count = in->count,
		.header = sizeof(struct kosm_as_header),
	};
	if (in->flags & PVG_RT_PERFORM_UPDATE)
		plan->flags |= KOSM_AS2_ALLOW_UPDATE;
	if (in->top) {
		if (in->count > caps->max_instances || in->count > PVG_RT_MAX_INSTANCES)
			return false;
		plan->header = wm_rt_instances_offset(in->count) + 64ull * in->count;
		plan->preparation = wm_rt_align((uint64_t)in->count * sizeof(struct kosm_as_instance));
		return query || !in->count ||
			(wm_rt_range(in->instances, (uint64_t)in->count * (in->pointers ? 8u : 64u), 8) &&
			 wm_rt_range(scratch, plan->preparation, 256));
	}
	if (in->count > caps->max_geometries || in->count > PVG_RT_MAX_GEOMETRIES ||
	    (in->count && (!in->geometries || !g)))
		return false;
	plan->header += (uint64_t)WM_RT_DESC_BYTES * in->count;
	uint64_t primitives = 0;
	for (uint32_t i = 0; i < in->count; i++) {
		if (!wm_rt_geometry(caps, &in->geometries[i], &g[i], query, scratch, &plan->preparation) ||
		    g[i].type != g[0].type)
			return false;
		plan->header += wm_rt_capture_bytes(&in->geometries[i], g[i].primitives);
		primitives += g[i].primitives;
		if (primitives > caps->max_primitives || primitives > KOSM_AS2_PRIMITIVES_MOST)
			return false;
	}
	return true;
}

static inline bool wm_rt_sizes(const struct wm_rt_plan *plan, const uint64_t host[3],
			       struct pvg_rt_sizes *out)
{
	if (!host[0] || host[0] > UINT64_MAX - 255 || host[1] > UINT64_MAX - 255 - plan->preparation ||
	    host[2] > UINT64_MAX - 255 - plan->preparation)
		return false;
	out->result = wm_rt_align(host[0] > plan->header ? host[0] : plan->header);
	out->build = plan->preparation + wm_rt_align(host[1]);
	out->update = (plan->flags & KOSM_AS2_ALLOW_UPDATE) ? plan->preparation + wm_rt_align(host[2]) : 0;
	return true;
}
