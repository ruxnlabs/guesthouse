/* SPDX-License-Identifier: GPL-2.0-only OR MIT */
#ifndef GUESTHOUSE_KOSM_CURSOR_H
#define GUESTHOUSE_KOSM_CURSOR_H

/* Shared with linux-pvg via its driver/kosm_cursor.h symlink. The miniport
 * builds from this directory alone and DKMS receives a regular file. */
#include "kosm_protocol.h"

static inline struct kosm_k_cursor kosm_cursor_record(int shown, int32_t x, int32_t y)
{
	struct kosm_k_cursor record = {
		.hdr = KOSM_HDR(KOSM_OP_K_CURSOR, KOSM_WORDS(struct kosm_k_cursor), 0),
		.flags = shown ? KOSM_CURSOR_SHOWN : 0,
		.x = x,
		.y = y,
	};

	return record;
}

/* On failure the caller can still send the position and visibility alone. */
static inline int kosm_cursor_set_glyph(struct kosm_k_cursor *record,
					uint32_t width, uint32_t height,
					uint32_t hot_x, uint32_t hot_y, uint64_t address)
{
	if (!width || !height || width > KOSM_CURSOR_MOST_SIDE || height > KOSM_CURSOR_MOST_SIDE)
		return 0;

	record->flags |= KOSM_CURSOR_GLYPH;
	record->width = width;
	record->height = height;
	record->hot_x = hot_x < width ? hot_x : width - 1;
	record->hot_y = hot_y < height ? hot_y : height - 1;
	record->glyph = kosm_u64_make(address);
	return 1;
}

#endif
