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

int main(void)
{
	test_init_and_call();
	test_blob_and_memory();
	test_submit_and_wait_gate();
	test_ring_space_and_wrap();
	printf("vk_split_wire_test: all assertions passed\n");
	return 0;
}
