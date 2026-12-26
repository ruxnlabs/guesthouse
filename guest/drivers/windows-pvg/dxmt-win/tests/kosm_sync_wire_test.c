// SPDX-License-Identifier: MIT
// Host-side wire test for KOSM_OP_QUEUE_WAIT_CTX dedup/encoding and K_SHOW_WAIT.
// From dxmt-win, run:
//   cc -std=c11 -Wall -Wextra -Werror -I. -I../ruxnwddm tests/kosm_sync_wire_test.c -o /tmp/kosm-sync-test && /tmp/kosm-sync-test

#include <assert.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>

#include "wm_kosm_sync.h"

int main(void)
{
	struct wm_kosm_wait_ctx_queue q;
	struct kosm_queue_wait_ctx wrec;
	struct kosm_k_show_wait srec;

	memset(&q, 0, sizeof(q));

	// 1. Self-wait and zero commit/serial are ignored.
	assert(!wm_kosm_wait_ctx_push(&q, 5u, 11u, 3u, 0u, 9u, 0u));
	assert(!wm_kosm_wait_ctx_push(&q, 5u, 11u, 3u, 0u, 0u, 100u));
	assert(wm_kosm_wait_ctx_push(&q, 5u, 11u, 5u, 0u, 11u, 100u));
	assert(q.count == 0u);

	// 2. Same producer deduplicates and keeps the maximum commit_no.
	assert(wm_kosm_wait_ctx_push(&q, 5u, 11u, 2u, 0u, 7u, 50u));
	assert(wm_kosm_wait_ctx_push(&q, 5u, 11u, 2u, 0u, 7u, 42u));
	assert(wm_kosm_wait_ctx_push(&q, 5u, 11u, 2u, 0u, 7u, 99u));
	assert(q.count == 1u);
	assert(q.items[0].producer_ctx == 2u);
	assert(q.items[0].producer_open_serial == 7u);
	assert(q.items[0].commit_no == 99u);

	// 3. Different serial on same ctx slot is kept distinct (reopened context).
	assert(wm_kosm_wait_ctx_push(&q, 5u, 11u, 2u, 0u, 8u, 12u));
	assert(q.count == 2u);

	// 4. Wire encoding for KOSM_OP_QUEUE_WAIT_CTX matches protocol 1.12.
	wm_kosm_fill_queue_wait_ctx(&wrec, &q.items[0]);
	assert(sizeof(wrec) == 28u);
	assert(kosm_hdr_op(wrec.hdr) == KOSM_OP_QUEUE_WAIT_CTX);
	assert(kosm_hdr_words(wrec.hdr) == 7u);
	assert(wrec.producer_ctx == 2u);
	assert(wrec.producer_queue == 0u);
	assert(wrec.producer_open_serial == 7u);
	assert(kosm_u64_get(wrec.producer_commit_no) == 99u);
	assert(wrec.pad == 0u);

	// 5. Wire encoding for KOSM_OP_K_SHOW with KOSM_SHOW_WAIT_COMMIT (56 bytes).
	wm_kosm_fill_show_wait(&srec, KOSM_SHOW_PQ, 17u, 2560u, 1440u, 10240u, 90u, 1234ull,
			       3u, 0u, 41u, 888ull);
	assert(sizeof(srec) == 56u);
	assert(kosm_hdr_op(srec.show.hdr) == KOSM_OP_K_SHOW);
	assert(kosm_hdr_words(srec.show.hdr) == 14u);
	assert(kosm_hdr_arg(srec.show.hdr) == (KOSM_SHOW_PQ | KOSM_SHOW_WAIT_COMMIT));
	assert(srec.show.mapping_id == 17u);
	assert(srec.show.width == 2560u && srec.show.height == 1440u);
	assert(kosm_u64_get(srec.show.seq) == 1234ull);
	assert(srec.wait_ctx == 3u && srec.wait_queue == 0u && srec.wait_open_serial == 41u);
	assert(kosm_u64_get(srec.wait_commit_no) == 888ull);

	// 6. Capacity limit fails cleanly without corrupting existing entries.
	for (uint32_t i = 0; i < WM_KOSM_MAX_PENDING_CTX_WAITS - 2u; i++)
		assert(wm_kosm_wait_ctx_push(&q, 5u, 11u, 100u + i, 0u, 1u, 10u + i));
	assert(q.count == WM_KOSM_MAX_PENDING_CTX_WAITS);
	assert(!wm_kosm_wait_ctx_push(&q, 5u, 11u, 999u, 0u, 1u, 10u));

	// 7. Surface region open flags: locally owned surfaces pass flags=0 + handle
	//    (enabling helper-owned IOSurface zero-copy scanout), while imported
	//    surfaces pass KOSM_REGION_IMPORTED + token.
	{
		uint32_t flags = 0xffu, handle = 0xffu;
		uint64_t token = 0xffull;

		wm_kosm_fill_surface_region_flags(false, 42u, 0x123456789abcdef0ull,
						  &flags, &handle, &token);
		assert(flags == 0u);
		assert(handle == 42u);
		assert(token == 0ull);

		wm_kosm_fill_surface_region_flags(true, 42u, 0x123456789abcdef0ull,
						  &flags, &handle, &token);
		assert(flags == KOSM_REGION_IMPORTED);
		assert(handle == 0u);
		assert(token == 0x123456789abcdef0ull);
	}

	printf("kosm_sync_wire_test: PASS\n");
	return 0;
}
