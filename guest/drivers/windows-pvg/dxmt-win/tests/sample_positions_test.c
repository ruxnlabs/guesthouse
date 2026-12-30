// SPDX-License-Identifier: MIT
// Build on the host. Exercise both limits in every coordinate and verify
// the exact byte count written after the render pass's clear values.
#include "../pvg_sample_positions.h"
#include <assert.h>

int main(void)
{
	struct pvg_sample_positions state = {0};
	int8_t xy[16];

	for (unsigned n = 2; n <= 8; n *= 2) {
		for (int k = -8; k <= 7; ++k) {
			for (unsigned i = 0; i < 16; ++i)
				xy[i] = (int8_t)(((i + k + 8) % 16) - 8);
			assert(pvg_set_positions(&state, n, 1, xy));
			assert(!pvg_set_positions(&state, n, 1, xy));
			float p[18];
			for (unsigned i = 0; i < 18; ++i)
				p[i] = -1;
			pvg_encode_positions(p + 1, &state);
			for (unsigned i = 0; i < n * 2; ++i)
				assert(p[i + 1] == (xy[i] + 8) * (1.0f / 16));
			assert(p[0] == -1 && p[1 + n * 2] == -1);
			struct pvg_sample_positions before = state;
			for (int j = -128; j <= 127; ++j) {
				if (j >= -8 && j <= 7)
					continue;
				xy[2 * n - 1] = (int8_t)j;
				assert(!pvg_set_positions(&state, n, 1, xy));
			}
			assert(!memcmp(&state, &before, sizeof(state)));
		}
	}
	memset(xy, 0, sizeof(xy));
	assert(!pvg_set_positions(&state, 8, 4, xy));
	assert(!pvg_set_positions(&state, 4, 1, NULL));
	assert(!pvg_set_positions(&state, 16, 1, xy));
	assert(!pvg_set_positions(&state, 3, 1, xy));
	assert(pvg_set_positions(&state, 0, 0, NULL));
	assert(!state.count && !pvg_set_positions(&state, 0, 0, NULL));
}
