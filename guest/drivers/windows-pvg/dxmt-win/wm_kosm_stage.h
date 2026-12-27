// SPDX-License-Identifier: MIT
// The staging ring: bytes a ring record names, which the Mac reads later. Pure
// logic, shared by wm_kosm.c and tests/stage_test.c.
//
// Bytes are free again when the Mac has consumed the record that names them.
// Where that record ends is known only once it is written: records differ in
// length, and one may start behind a gap at the end of the ring. A position
// guessed too far would never be reached, one guessed too short would free
// bytes the Mac has still to read.

#ifndef WM_KOSM_STAGE_H
#define WM_KOSM_STAGE_H

#include <stdbool.h>
#include <stdint.h>

#define WM_STAGE_RECS		1024u
#define WM_STAGE_UNWRITTEN	UINT64_MAX

struct wm_stage {
	uint32_t size, head;
	unsigned first, count;	// the entries in use, oldest first
	struct { uint32_t start, was; uint64_t behind; } at[WM_STAGE_RECS];
};

enum wm_stage_answer { WM_STAGE_PUT, WM_STAGE_WAIT, WM_STAGE_NEVER };

// Room for size bytes at *offset. WAIT: not before the Mac has consumed the
// ring up to *until. After PUT the caller writes its record and says so.
static inline enum wm_stage_answer wm_stage_put(struct wm_stage *s, uint32_t size, uint64_t consumed,
						uint32_t *offset, uint64_t *until)
{
	uint64_t need = ((uint64_t)size + 63) & ~63ull;
	uint32_t start;

	while (s->count && s->at[s->first].behind <= consumed) {
		s->first = (s->first + 1) % WM_STAGE_RECS;
		s->count--;
	}
	if (!need || need > s->size)
		return WM_STAGE_NEVER;
	if (!s->count) {
		s->head = start = 0;
	} else {
		uint32_t oldest = s->at[s->first].start;

		*until = s->at[s->first].behind;
		if (s->count == WM_STAGE_RECS)
			return WM_STAGE_WAIT;
		if (s->head > oldest && s->head + need <= s->size)
			start = s->head;
		else if (s->head > oldest && need <= oldest)
			start = 0;
		else if (s->head < oldest && s->head + need <= oldest)
			start = s->head;
		else
			return WM_STAGE_WAIT;
	}
	unsigned i = (s->first + s->count++) % WM_STAGE_RECS;

	s->at[i].start = start;
	s->at[i].was = s->head;		// where to go back to
	s->at[i].behind = WM_STAGE_UNWRITTEN;
	s->head = start + (uint32_t)need;
	*offset = start;
	return WM_STAGE_PUT;
}

// The record that names the latest bytes ends at ring_end in the ring. 0: it
// was not written, and the bytes are free.
static inline void wm_stage_written(struct wm_stage *s, uint64_t ring_end)
{
	unsigned i = (s->first + s->count - 1) % WM_STAGE_RECS;

	if (ring_end) {
		s->at[i].behind = ring_end;
	} else {
		s->head = s->at[i].was;
		s->count--;
	}
}

#endif
