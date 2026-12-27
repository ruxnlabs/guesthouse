// SPDX-License-Identifier: MIT
// D3D12 specifies signed offsets in sixteenths from a pixel's center.
// Metal uses the same axes and a floating-point origin at the top left.
#pragma once
#include <stdint.h>
#include <stdbool.h>
#include <string.h>

struct pvg_sample_positions {
	uint8_t count;
	int8_t xy[16];
};

static inline bool pvg_set_positions(struct pvg_sample_positions *out, unsigned samples,
				     unsigned pixels, const void *positions)
{
	struct pvg_sample_positions next = {0};
	if (samples || pixels) {
		if (pixels != 1 || (samples != 2 && samples != 4 && samples != 8) || !positions)
			return false;
		next.count = (uint8_t)samples;
		memcpy(next.xy, positions, samples * 2);
		for (unsigned i = 0; i < samples * 2; ++i)
			if (next.xy[i] < -8 || next.xy[i] > 7)
				return false;
	}
	if (!memcmp(out, &next, sizeof(next)))
		return false;
	*out = next;
	return true;
}

static inline void pvg_encode_positions(void *tail, const struct pvg_sample_positions *positions)
{
	for (unsigned i = 0; i < positions->count * 2u; ++i) {
		float offset = (positions->xy[i] + 8) * (1.0f / 16);
		memcpy((uint8_t *)tail + i * sizeof(offset), &offset, sizeof(offset));
	}
}

#ifdef WINEMETAL_API
#ifdef __cplusplus
extern "C" {
#endif
WINEMETAL_API obj_handle_t RuxnKosmBeginRenderAtSamples(obj_handle_t, struct WMTRenderPassInfo *,
						       const struct pvg_sample_positions *);
#ifdef __cplusplus
}
#endif
#endif
