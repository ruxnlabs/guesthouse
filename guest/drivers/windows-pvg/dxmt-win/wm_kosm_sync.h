// SPDX-License-Identifier: MIT
// Pure wire-sync helpers for Kosmodrom 1.12 cross-context GPU waits
// (KOSM_FEATURE_QUEUE_WAIT_CTX) and display commit waits (KOSM_FEATURE_SHOW_WAIT).
// Included by wm_kosm.c, wm_kosm_cb.c, and host-side wire tests.

#ifndef WM_KOSM_SYNC_H
#define WM_KOSM_SYNC_H

#include <stdbool.h>
#include <stdint.h>
#include <string.h>

#include "kosm_protocol.h"

#define WM_KOSM_MAX_PENDING_CTX_WAITS 32u

struct wm_kosm_wait_ctx_entry {
	uint32_t producer_ctx;
	uint32_t producer_queue;
	uint32_t producer_open_serial;
	uint64_t commit_no;
};

struct wm_kosm_wait_ctx_queue {
	struct wm_kosm_wait_ctx_entry items[WM_KOSM_MAX_PENDING_CTX_WAITS];
	unsigned count;
};

// Enqueue a cross-context wait, deduplicating by (ctx, queue, open_serial)
// and keeping the highest commit_no. Self-waits and zero commits are ignored.
static inline bool wm_kosm_wait_ctx_push(struct wm_kosm_wait_ctx_queue *q,
					 uint32_t self_ctx, uint32_t self_serial,
					 uint32_t producer_ctx, uint32_t producer_queue,
					 uint32_t producer_open_serial, uint64_t commit_no)
{
	if (!q || !commit_no || !producer_open_serial)
		return false;
	if (producer_ctx == self_ctx && producer_open_serial == self_serial && producer_queue == 0)
		return true;
	for (unsigned i = 0; i < q->count; i++) {
		struct wm_kosm_wait_ctx_entry *e = &q->items[i];

		if (e->producer_ctx == producer_ctx &&
		    e->producer_queue == producer_queue &&
		    e->producer_open_serial == producer_open_serial) {
			if (commit_no > e->commit_no)
				e->commit_no = commit_no;
			return true;
		}
	}
	if (q->count >= WM_KOSM_MAX_PENDING_CTX_WAITS)
		return false;
	q->items[q->count].producer_ctx = producer_ctx;
	q->items[q->count].producer_queue = producer_queue;
	q->items[q->count].producer_open_serial = producer_open_serial;
	q->items[q->count].commit_no = commit_no;
	q->count++;
	return true;
}

static inline void wm_kosm_fill_queue_wait_ctx(struct kosm_queue_wait_ctx *rec,
					       const struct wm_kosm_wait_ctx_entry *e)
{
	memset(rec, 0, sizeof(*rec));
	rec->hdr = KOSM_HDR(KOSM_OP_QUEUE_WAIT_CTX, KOSM_WORDS(struct kosm_queue_wait_ctx), 0);
	rec->producer_ctx = e->producer_ctx;
	rec->producer_queue = e->producer_queue;
	rec->producer_open_serial = e->producer_open_serial;
	rec->producer_commit_no = kosm_u64_make(e->commit_no);
	rec->pad = 0;
}

static inline void wm_kosm_fill_show_wait(struct kosm_k_show_wait *rec, uint32_t base_arg,
					  uint32_t mapping_id, uint32_t width, uint32_t height,
					  uint32_t pitch, uint32_t format, uint64_t seq,
					  uint32_t wait_ctx, uint32_t wait_queue,
					  uint32_t wait_open_serial, uint64_t wait_commit_no)
{
	memset(rec, 0, sizeof(*rec));
	rec->show.hdr = KOSM_HDR(KOSM_OP_K_SHOW, KOSM_WORDS(struct kosm_k_show_wait),
				 base_arg | KOSM_SHOW_WAIT_COMMIT);
	rec->show.mapping_id = mapping_id;
	rec->show.width = width;
	rec->show.height = height;
	rec->show.pitch = pitch;
	rec->show.format = format;
	rec->show.seq = kosm_u64_make(seq);
	rec->wait_ctx = wait_ctx;
	rec->wait_queue = wait_queue;
	rec->wait_commit_no = kosm_u64_make(wait_commit_no);
	rec->wait_open_serial = wait_open_serial;
}

static inline void wm_kosm_fill_surface_region_flags(bool imported, uint32_t surface_handle,
						     uint64_t surface_token, uint32_t *flags_out,
						     uint32_t *handle_out, uint64_t *token_out)
{
	if (imported) {
		*flags_out = KOSM_REGION_IMPORTED;
		*handle_out = 0;
		*token_out = surface_token;
	} else {
		*flags_out = 0;
		*handle_out = surface_handle;
		*token_out = 0;
	}
}

#endif
