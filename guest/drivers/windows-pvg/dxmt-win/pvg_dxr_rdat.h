// SPDX-License-Identifier: MIT
// Read DXIL library runtime data for a DXR library with no export filter.
// DXBC parts and RDAT tables use byte offsets relative to their own headers.
#pragma once

#include "pvg_dxr_pipeline.h"
#include <stdint.h>
#include <string.h>

struct pvg_dxr_names {
	const uint8_t *strings;
	const uint8_t *functions;
	uint32_t bytes, count, stride;
	const uint8_t *indices, *resources;
	uint32_t nindices, nresources, resource_stride;
};

static inline uint32_t pvg_dxr_u32(const uint8_t *p)
{
	uint32_t value;
	memcpy(&value, p, sizeof(value));
	return value;
}

static inline int pvg_dxr_names_init(struct pvg_dxr_names *out, const uint8_t *blob, uint32_t size)
{
	const uint8_t *rdat = NULL;
	uint32_t bytes = 0;

	memset(out, 0, sizeof(*out));
	if (size < 32 || memcmp(blob, "DXBC", 4) || pvg_dxr_u32(blob + 24) != size)
		return 0;
	uint32_t chunks = pvg_dxr_u32(blob + 28);
	if (chunks > (size - 32) / 4)
		return 0;
	for (uint32_t i = 0; i < chunks; ++i) {
		uint32_t at = pvg_dxr_u32(blob + 32 + 4*i);
		if (at > size - 8)
			return 0;
		if (memcmp(blob + at, "RDAT", 4))
			continue;
		bytes = pvg_dxr_u32(blob + at + 4);
		if (bytes < 8 || bytes > size - at - 8)
			return 0;
		rdat = blob + at + 8;
		break;
	}
	if (!rdat || pvg_dxr_u32(rdat) != 0x10)
		return 0;
	uint32_t parts = pvg_dxr_u32(rdat + 4);
	if (parts > (bytes - 8) / 4)
		return 0;
	for (uint32_t i = 0; i < parts; ++i) {
		uint32_t at = pvg_dxr_u32(rdat + 8 + 4*i);
		if (at > bytes - 8)
			return 0;
		uint32_t length = pvg_dxr_u32(rdat + at + 4);
		if (length > bytes - at - 8)
			return 0;
		const uint8_t *data = rdat + at + 8;
		switch (pvg_dxr_u32(rdat + at)) {
		case 1: // StringBuffer
			out->strings = data;
			out->bytes = length;
			break;
		case 2: // IndexArrays
			if (length & 3)
				return 0;
			out->indices = data;
			out->nindices = length / 4;
			break;
		case 3: // ResourceTable
			if (length < 8)
				return 0;
			out->nresources = pvg_dxr_u32(data);
			out->resource_stride = pvg_dxr_u32(data + 4);
			if (out->resource_stride < 24 || out->nresources > (length - 8) / out->resource_stride)
				return 0;
			out->resources = data + 8;
			break;
		case 4: // FunctionTable
			if (length < 8)
				return 0;
			out->count = pvg_dxr_u32(data);
			out->stride = pvg_dxr_u32(data + 4);
			if (out->stride < 20 || out->count > (length - 8) / out->stride)
				return 0;
			out->functions = data + 8;
			break;
		}
	}
	return out->functions && out->strings && out->bytes;
}

// Return 1 for a ray shader, 0 for another stage, and -1 for a bad record.
static inline int pvg_dxr_name(const struct pvg_dxr_names *names, uint32_t i, const char **name)
{
	if (i >= names->count)
		return -1;
	const uint8_t *record = names->functions + i * names->stride;
	uint32_t stage = pvg_dxr_u32(record + 16);
	if (stage < 7 || stage > 12)
		return 0;
	uint32_t at = pvg_dxr_u32(record + 4); // UnmangledName
	if (at >= names->bytes || !names->strings[at] ||
	    !memchr(names->strings + at, 0, names->bytes - at))
		return -1;
	*name = (const char *)(names->strings + at);
	return 1;
}

// Without a global root, each resource a given export actually uses must
// have a matching local binding. Unselected functions can use other roots.
static inline int pvg_dxr_local_covers(const struct pvg_dxr_names *names, uint32_t i, uint32_t selector,
				      const struct pvg_dxr_binding *bindings, uint32_t count)
{
	if (i >= names->count)
		return 0;
	uint32_t at = pvg_dxr_u32(names->functions + i * names->stride + 8);
	if (at == UINT32_MAX)
		return 1;
	if (at >= names->nindices)
		return 0;
	uint32_t n = pvg_dxr_u32(names->indices + 4*at);
	if (n > names->nindices - at - 1)
		return 0;
	for (uint32_t j = 0; j < n; ++j) {
		uint32_t index = pvg_dxr_u32(names->indices + 4*(at + 1 + j));
		if (index >= names->nresources)
			return 0;
		const uint8_t *r = names->resources + index * names->resource_stride;
		uint32_t cls = pvg_dxr_u32(r), space = pvg_dxr_u32(r + 12);
		uint32_t lo = pvg_dxr_u32(r + 16), hi = pvg_dxr_u32(r + 20);
		if (cls > 3 || lo > hi)
			return 0;
		int found = 0;
		for (uint32_t k = 0; k < count && !found; ++k) {
			const struct pvg_dxr_binding *b = bindings + k;
			if ((b->selector && b->selector != selector) || b->space != space || b->reg > lo)
				continue;
			if ((b->kind & 0xf0) == 0x10)
				found = ((b->kind & 15) == cls && (b->count == UINT32_MAX || hi - b->reg < b->count));
			else if (b->reg == lo && lo == hi)
				found = cls == 2 ? b->kind == 1 || b->kind == 2 :
					cls == 3 ? b->kind == 5 : b->kind == cls + 3;
		}
		if (!found)
			return 0;
	}
	return 1;
}
