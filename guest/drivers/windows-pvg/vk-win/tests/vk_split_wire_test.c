// SPDX-License-Identifier: MIT
//
// Host C11 wire test for Windows KOSM_FEATURE_VK_SPLIT (KVK v1) record
// encoders and validators (vk-win/vk_split_win.h) against kosm_protocol.h.

#include <assert.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>

#include "../vk_split_win.h"

static void test_init_and_call(void)
{
	struct vk_split_init init;
	uint8_t call_buf[128];
	uint32_t payload[4] = { 0x00010001u, 16u, 0xdeadbeefu, 0x12345678u };

	assert(vk_split_encode_init(&init, 1u, 7u, 3u, 0u, 256u << 10));
	assert(kosm_hdr_op(init.hdr) == KOSM_OP_VK_INIT);
	assert(kosm_hdr_words(init.hdr) == 8u);
	assert(kosm_hdr_arg(init.hdr) == 0u);
	assert(init.vk_proto_version == KVK_PROTOCOL_VERSION);
	assert(init.sync_slot == 1u && init.sync_serial == 7u && init.reply_region == 3u);

	// Reject unaligned offset, zero region, or too-small reply buffer.
	assert(!vk_split_encode_init(&init, 1u, 7u, 0u, 0u, 4096u));
	assert(!vk_split_encode_init(&init, 1u, 7u, 3u, 8u, 4096u));
	assert(!vk_split_encode_init(&init, 1u, 7u, 3u, 0u, sizeof(struct vk_split_init_reply) - 4u));

	// Sync call encoding.
	uint32_t bytes = vk_split_encode_call(call_buf, sizeof(call_buf), true, 2u, 11u,
					      64u, 512u, payload, sizeof(payload));
	assert(bytes == sizeof(struct vk_split_call) + sizeof(payload));
	const struct vk_split_call *c = (const void *)call_buf;
	assert(kosm_hdr_op(c->hdr) == KOSM_OP_VK_CALL);
	assert(kosm_hdr_words(c->hdr) == bytes / 4u);
	assert(kosm_hdr_arg(c->hdr) == KVK_CALL_FLAG_SYNC);
	assert(c->sync_slot == 2u && c->sync_serial == 11u && c->reply_offset == 64u);
	assert(memcmp(call_buf + sizeof(*c), payload, sizeof(payload)) == 0);

	// Async call clears sync fields.
	bytes = vk_split_encode_call(call_buf, sizeof(call_buf), false, 99u, 99u,
				     64u, 512u, payload, sizeof(payload));
	assert(bytes == sizeof(struct vk_split_call) + sizeof(payload));
	assert(kosm_hdr_arg(c->hdr) == 0u);
	assert(c->sync_slot == KVK_SYNC_NONE && c->sync_serial == 0u && c->reply_capacity == 0u);

	// Reject oversized or unaligned inline call.
	assert(vk_split_encode_call(call_buf, sizeof(call_buf), false, 0, 0, 0, 0, payload, 5u) == 0);
	assert(vk_split_encode_call(call_buf, sizeof(call_buf), false, 0, 0, 0, 0, payload,
				    KVK_CALL_MAX_INLINE + 4u) == 0);

	// Boundary check: 20 + 1000 = 1020 bytes = 255 words (max 8-bit KOSM_HDR words field).
	uint8_t max_call_buf[1024];
	uint8_t max_payload[1004];
	memset(max_payload, 0x5au, sizeof(max_payload));
	const struct vk_split_call *mc = (const void *)max_call_buf;
	bytes = vk_split_encode_call(max_call_buf, sizeof(max_call_buf), true, 3u, 17u,
				     128u, 512u, max_payload, KVK_CALL_MAX_INLINE);
	assert(bytes == 1020u);
	assert(kosm_hdr_op(mc->hdr) == KOSM_OP_VK_CALL);
	assert(kosm_hdr_words(mc->hdr) == 255u);
	assert(kosm_hdr_arg(mc->hdr) == KVK_CALL_FLAG_SYNC);
	bytes = vk_split_encode_call(max_call_buf, sizeof(max_call_buf), false, 3u, 17u,
				     128u, 512u, max_payload, KVK_CALL_MAX_INLINE);
	assert(bytes == 1020u);
	assert(kosm_hdr_op(mc->hdr) == KOSM_OP_VK_CALL);
	assert(kosm_hdr_words(mc->hdr) == 255u);
	assert(kosm_hdr_arg(mc->hdr) == 0u);
	assert(vk_split_encode_call(max_call_buf, sizeof(max_call_buf), true, 3u, 17u,
				    128u, 512u, max_payload, KVK_CALL_MAX_INLINE + 4u) == 0);
}

static void test_blob_and_memory(void)
{
	struct vk_split_blob blob;
	struct kosm_ref ref = { .region = 4u, .offset = 4096u };
	struct vk_split_mem_import imp;
	struct vk_split_mem_release rel;

	assert(vk_split_encode_blob(&blob, ref, 2048u, true, 5u, 22u, 128u, 1024u));
	assert(kosm_hdr_op(blob.hdr) == KOSM_OP_VK_BLOB);
	assert(kosm_hdr_words(blob.hdr) == 8u);
	assert(kosm_hdr_arg(blob.hdr) == KVK_CALL_FLAG_SYNC);
	assert(blob.data.region == 4u && blob.data.offset == 4096u && blob.data_bytes == 2048u);
	assert(!vk_split_encode_blob(&blob, (struct kosm_ref){0, 0}, 64u, false, 0, 0, 0, 0));

	assert(vk_split_encode_mem_import(&imp, 1u, 10u, 6u, 16384u, 65536u, KVK_MEM_IMPORT_SURFACE));
	assert(kosm_hdr_op(imp.hdr) == KOSM_OP_VK_MEM_IMPORT);
	assert(kosm_hdr_words(imp.hdr) == 8u);
	assert(imp.dev_id == 1u && imp.mem_id == 10u && imp.region == 6u);
	assert(!vk_split_encode_mem_import(&imp, 1u, 10u, 6u, 4096u, 65536u, 0u));
	assert(!vk_split_encode_mem_import(&imp, 1u, 10u, 6u, 0u, 8192u, 0u));
	assert(!vk_split_encode_mem_import(&imp, 1u, 10u, 6u, 0u, 16384u, 0x80u));

	assert(vk_split_encode_mem_release(&rel, 1u, 10u));
	assert(kosm_hdr_op(rel.hdr) == KOSM_OP_VK_MEM_RELEASE);
	assert(kosm_hdr_words(rel.hdr) == 3u);
	assert(!vk_split_encode_mem_release(&rel, 0u, 10u));
}

static void test_submit_and_wait_gate(void)
{
	uint8_t buf[256];
	struct vk_split_sem_op wait = { .sem_id = 100u, .event_slot = 5u, .stage_mask = 0x100u,
					.value = kosm_u64_make(42ull) };
	struct kosm_ref cbs[2] = { { 7u, 0u }, { 7u, 65536u } };
	struct vk_split_sem_op sig = { .sem_id = 101u, .event_slot = KVK_SYNC_NONE,
				       .stage_mask = 0u, .value = kosm_u64_make(0ull) };

	uint32_t bytes = vk_split_encode_submit(buf, sizeof(buf), 2u, 55u, 99ull,
						12u, 99ull, &wait, 1u, cbs, 2u, &sig, 1u);
	assert(bytes == sizeof(struct vk_split_submit) + sizeof(wait) + sizeof(cbs) + sizeof(sig));
	const struct vk_split_submit *s = (const void *)buf;
	assert(kosm_hdr_op(s->hdr) == KOSM_OP_VK_SUBMIT);
	assert(kosm_hdr_words(s->hdr) == bytes / 4u);
	assert(kosm_hdr_arg(s->hdr) == 2u);
	assert(s->queue_id == 55u && kosm_u64_get(s->commit_no) == 99ull);
	assert(s->wait_count == 1u && s->cb_count == 2u && s->signal_count == 1u);

	// Verify packed trailing sections match exact wire order: waits, cbs, signals.
	const uint8_t *tail = buf + sizeof(*s);
	assert(memcmp(tail, &wait, sizeof(wait)) == 0);
	assert(memcmp(tail + sizeof(wait), cbs, sizeof(cbs)) == 0);
	assert(memcmp(tail + sizeof(wait) + sizeof(cbs), &sig, sizeof(sig)) == 0);

	// Reject out-of-range queue index or buffer overflow.
	assert(vk_split_encode_submit(buf, sizeof(buf), KOSM_MAX_QUEUES, 55u, 1ull,
				      KVK_SYNC_NONE, 0ull, NULL, 0u, cbs, 1u, NULL, 0u) == 0);
	assert(vk_split_encode_submit(buf, 32u, 0u, 55u, 1ull,
				      KVK_SYNC_NONE, 0ull, NULL, 0u, cbs, 1u, NULL, 0u) == 0);

	// Boundary check: 40 + 122 * 8 = 1016 bytes = 254 words fits 8-bit words;
	// 123 CBs = 1024 bytes = 256 words must be rejected.
	uint8_t max_sub_buf[1040];
	struct kosm_ref max_cbs[123];
	for (uint32_t i = 0; i < 123u; i++) {
		max_cbs[i].region = 7u;
		max_cbs[i].offset = i * 4096u;
	}
	const struct vk_split_submit *ms = (const void *)max_sub_buf;
	bytes = vk_split_encode_submit(max_sub_buf, sizeof(max_sub_buf), 2u, 55u, 100ull,
				       KVK_SYNC_NONE, 0ull, NULL, 0u, max_cbs, 122u, NULL, 0u);
	assert(bytes == 1016u);
	assert(kosm_hdr_op(ms->hdr) == KOSM_OP_VK_SUBMIT);
	assert(kosm_hdr_words(ms->hdr) == 254u);
	assert(kosm_hdr_arg(ms->hdr) == 2u);
	assert(vk_split_encode_submit(max_sub_buf, sizeof(max_sub_buf), 2u, 55u, 101ull,
				      KVK_SYNC_NONE, 0ull, NULL, 0u, max_cbs, 123u, NULL, 0u) == 0);

	struct vk_split_wait_gate wg;
	assert(vk_split_encode_wait_gate(&wg, 0u, 55u, 3u, 0u, 9u, KVK_SYNC_NONE, 123ull));
	assert(kosm_hdr_op(wg.hdr) == KOSM_OP_VK_WAIT_GATE);
	assert(kosm_hdr_words(wg.hdr) == 8u);
	assert(kosm_u64_get(wg.prod_commit) == 123ull);
}

static void test_ring_space_and_wrap(void)
{
	const uint32_t ring_sz = 256u << 10;
	uint32_t pad = 99u;

	// Non-wrapping record inside ring.
	assert(vk_split_ring_need(1024ull, ring_sz, 64u, &pad) == 64u);
	assert(pad == 0u);
	assert(vk_split_ring_has_room(1024ull, 0ull, ring_sz, 64u));

	// Full ring rejects any write; freeing 64 bytes permits exactly 64 bytes.
	assert(!vk_split_ring_has_room(ring_sz, 0ull, ring_sz, 64u));
	assert(vk_split_ring_has_room(ring_sz, 64ull, ring_sz, 64u));
	assert(!vk_split_ring_has_room(ring_sz, 60ull, ring_sz, 64u));

	// Corrupted tail > head (including uint64 wraparound) must fail closed.
	assert(!vk_split_ring_has_room(1024ull, 1028ull, ring_sz, 64u));
	assert(!vk_split_ring_has_room(100ull, UINT64_MAX, ring_sz, 64u));

	// Wrapping record near ring end includes pad bytes in total required room.
	uint64_t near_end = (uint64_t)ring_sz - 16ull;
	uint32_t need = vk_split_ring_need(near_end, ring_sz, 32u, &pad);
	assert(pad == 16u && need == 48u);
	assert(!vk_split_ring_has_room(near_end, 16ull, ring_sz, need));
	assert(vk_split_ring_has_room(near_end, 32ull, ring_sz, need));
	assert(vk_split_ring_wait_target(near_end, ring_sz, need) == 32ull);

	// High 64-bit offsets past multiple ring wraps.
	uint64_t high_head = (100ull * ring_sz) + ring_sz - 8ull;
	need = vk_split_ring_need(high_head, ring_sz, 40u, &pad);
	assert(pad == 8u && need == 48u);
	uint64_t target = vk_split_ring_wait_target(high_head, ring_sz, need);
	assert(vk_split_ring_has_room(high_head, target, ring_sz, need));
	assert(!vk_split_ring_has_room(high_head, target - 4ull, ring_sz, need));
}

static void test_dekker_doorbell_and_timeout_helpers(void)
{
	struct kosm_device_page dp;
	struct kosm_ctx_header hdr;

	memset(&dp, 0, sizeof(dp));
	memset(&hdr, 0, sizeof(hdr));

	// Missing device page or uninitialized magic MUST ALWAYS ring doorbell.
	assert(vk_split_should_ring_doorbell(NULL, &hdr, false));
	assert(vk_split_should_ring_doorbell(NULL, &hdr, true));
	assert(vk_split_should_ring_doorbell(&dp, &hdr, false));
	assert(vk_split_should_ring_doorbell(&dp, &hdr, true));

	// Live device page with awake kosm-ring suppresses doorbell both pre-init and active.
	dp.magic = KOSM_MAGIC;
	dp.helper_sleeping = 0u;
	hdr.vk_sleeping = 1u;
	assert(!vk_split_should_ring_doorbell(&dp, &hdr, false));
	assert(!vk_split_should_ring_doorbell(&dp, &hdr, true));

	// Sleeping kosm-ring BEFORE Split-ICD init MUST ring even if hdr->vk_sleeping == 0.
	dp.helper_sleeping = 1u;
	hdr.vk_sleeping = 0u;
	assert(vk_split_should_ring_doorbell(&dp, &hdr, false));

	// Sleeping kosm-ring AFTER Split-ICD init suppresses while kvk-decode is awake,
	// and rings once kvk-decode parks (vk_sleeping != 0).
	assert(!vk_split_should_ring_doorbell(&dp, &hdr, true));
	hdr.vk_sleeping = 1u;
	assert(vk_split_should_ring_doorbell(&dp, &hdr, true));
	assert(vk_split_should_ring_doorbell(&dp, NULL, true));

	// Helper liveness fails fast on non-OK context state or KOSM_HELPER_GONE.
	dp.helper_state = KOSM_HELPER_READY;
	hdr.state = KOSM_STATE_OK;
	assert(vk_split_helper_alive(&dp, &hdr));
	dp.helper_state = KOSM_HELPER_GONE;
	assert(!vk_split_helper_alive(&dp, &hdr));
	dp.helper_state = KOSM_HELPER_READY;
	hdr.state = KOSM_STATE_LOST;
	assert(!vk_split_helper_alive(&dp, &hdr));
	assert(!vk_split_helper_alive(&dp, NULL));

	// Ring batching watermark auto-flushes at 1/4 ring capacity (floor 4 KiB).
	const uint32_t ring_sz = 256u << 10;
	assert(!vk_split_ring_should_auto_flush(1000ull, 1000ull, ring_sz));
	assert(!vk_split_ring_should_auto_flush(65532ull, 0ull, ring_sz));
	assert(vk_split_ring_should_auto_flush(65536ull, 0ull, ring_sz));
	assert(!vk_split_ring_should_auto_flush(4092ull, 0ull, 4096u));
	assert(vk_split_ring_should_auto_flush(4096ull, 0ull, 4096u));

	// Timeout parsing clamps safely and rejects malformed input.
	assert(vk_split_parse_timeout_ms(NULL) == KVK_WIN_TIMEOUT_DEFAULT_MS);
	assert(vk_split_parse_timeout_ms("") == KVK_WIN_TIMEOUT_DEFAULT_MS);
	assert(vk_split_parse_timeout_ms("0") == KVK_WIN_TIMEOUT_DEFAULT_MS);
	assert(vk_split_parse_timeout_ms("abc") == KVK_WIN_TIMEOUT_DEFAULT_MS);
	assert(vk_split_parse_timeout_ms("500ms") == KVK_WIN_TIMEOUT_DEFAULT_MS);
	assert(vk_split_parse_timeout_ms("25") == KVK_WIN_TIMEOUT_MIN_MS);
	assert(vk_split_parse_timeout_ms("1250") == 1250u);
	assert(vk_split_parse_timeout_ms("999999999") == KVK_WIN_TIMEOUT_MAX_MS);
}

static void test_ring_batch_wrap_simulation(void)
{
	// Simulate writing a 3-record batch across ring wraparound into a 4 KiB ring buffer.
	enum { RING_SZ = 4096u, RING_MASK = RING_SZ - 1u };
	uint8_t ring[RING_SZ];
	memset(ring, 0xaa, sizeof(ring));

	uint64_t head = RING_SZ - 48u;
	uint64_t tail = RING_SZ - 512u;
	struct vk_split_init r0;
	struct vk_split_mem_release r1;
	struct vk_split_mem_import r2;
	assert(vk_split_encode_init(&r0, 1u, 1u, 2u, 0u, 65536u));
	assert(vk_split_encode_mem_release(&r1, 1u, 9u));
	assert(vk_split_encode_mem_import(&r2, 1u, 10u, 2u, 0u, 16384u, 0u));

	const void *recs[3] = { &r0, &r1, &r2 };
	const uint32_t sizes[3] = { sizeof(r0), sizeof(r1), sizeof(r2) };
	uint64_t pos = head, total_need = 0;
	for (uint32_t i = 0; i < 3u; i++) {
		uint32_t pad = 0;
		uint32_t n = vk_split_ring_need(pos, RING_SZ, sizes[i], &pad);
		total_need += n;
		pos += n;
	}
	// r0=32B at 4048..4080, r1=12B at 4080..4092, then 4B PAD at 4092..4096, r2=32B at 0..32.
	assert(total_need == 32u + 12u + 4u + 32u);
	assert(vk_split_ring_has_room(head, tail, RING_SZ, total_need));

	for (uint32_t i = 0; i < 3u; i++) {
		uint32_t pad = 0;
		(void)vk_split_ring_need(head, RING_SZ, sizes[i], &pad);
		if (pad) {
			uint32_t idx = (uint32_t)(head & RING_MASK);
			*(uint32_t *)(ring + idx) = KOSM_HDR(KOSM_OP_PAD, 0u, 0u);
			if (pad > 4u)
				memset(ring + idx + 4u, 0, pad - 4u);
			head += pad;
		}
		memcpy(ring + (head & RING_MASK), recs[i], sizes[i]);
		head += sizes[i];
	}
	assert(head == RING_SZ + 32u);
	assert(memcmp(ring + 4048u, &r0, sizeof(r0)) == 0);
	assert(memcmp(ring + 4080u, &r1, sizeof(r1)) == 0);
	assert(*(uint32_t *)(ring + 4092u) == KOSM_HDR(KOSM_OP_PAD, 0u, 0u));
	assert(memcmp(ring + 0u, &r2, sizeof(r2)) == 0);
}

int main(void)
{
	test_init_and_call();
	test_blob_and_memory();
	test_submit_and_wait_gate();
	test_ring_space_and_wrap();
	test_dekker_doorbell_and_timeout_helpers();
	test_ring_batch_wrap_simulation();
	printf("vk_split_wire_test: all assertions passed\n");
	return 0;
}
