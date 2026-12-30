// SPDX-License-Identifier: MIT
//
// Windows guest transport and C11 wire codec for Kosmodrom Host Split-ICD
// Vulkan (KOSM_FEATURE_VK_SPLIT / KVK protocol v1).
// Wire layouts match Mesa's src/kosmickrisp/bridge/remote/kosm_vk_proto.h.

#ifndef VK_SPLIT_WIN_H
#define VK_SPLIT_WIN_H

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <string.h>

#include "kosm_protocol.h"

#define KVK_PROTOCOL_VERSION	1u
#define KVK_ID_NONE		0u
#define KVK_ID_MAX		0x00ffffffu
#define KVK_SYNC_NONE		0xffffffffu
#define KVK_CALL_FLAG_SYNC	(1u << 0)
#define KVK_MEM_IMPORT_SURFACE	(1u << 0)
#define KVK_CALL_MAX_INLINE	1000u
#define KVK_PAGE_ALIGN		16384u
#define KVK_WIN_TIMEOUT_DEFAULT_MS	5000u
#define KVK_WIN_TIMEOUT_MIN_MS		100u
#define KVK_WIN_TIMEOUT_MAX_MS		60000u

struct vk_split_init {
	uint32_t hdr;
	uint32_t vk_proto_version;
	uint32_t flags;
	uint32_t sync_slot;
	uint32_t sync_serial;
	uint32_t reply_region;
	uint32_t reply_offset;
	uint32_t reply_capacity;
};
KOSM_STATIC_ASSERT(sizeof(struct vk_split_init) == 32, "vk_split_init");

struct vk_split_call {
	uint32_t hdr;
	uint32_t sync_slot;
	uint32_t sync_serial;
	uint32_t reply_offset;
	uint32_t reply_capacity;
};
KOSM_STATIC_ASSERT(sizeof(struct vk_split_call) == 20, "vk_split_call");

struct vk_split_blob {
	uint32_t hdr;
	struct kosm_ref data;
	uint32_t data_bytes;
	uint32_t sync_slot;
	uint32_t sync_serial;
	uint32_t reply_offset;
	uint32_t reply_capacity;
};
KOSM_STATIC_ASSERT(sizeof(struct vk_split_blob) == 32, "vk_split_blob");

struct vk_split_mem_import {
	uint32_t hdr;
	uint32_t dev_id;
	uint32_t mem_id;
	uint32_t region;
	uint32_t region_offset;
	uint32_t size;
	uint32_t flags;
	uint32_t pad;
};
KOSM_STATIC_ASSERT(sizeof(struct vk_split_mem_import) == 32, "vk_split_mem_import");

struct vk_split_mem_release {
	uint32_t hdr;
	uint32_t dev_id;
	uint32_t mem_id;
};
KOSM_STATIC_ASSERT(sizeof(struct vk_split_mem_release) == 12, "vk_split_mem_release");

struct vk_split_sem_op {
	uint32_t sem_id;
	uint32_t event_slot;
	uint32_t stage_mask;
	uint32_t pad;
	struct kosm_u64 value;
};
KOSM_STATIC_ASSERT(sizeof(struct vk_split_sem_op) == 24, "vk_split_sem_op");

struct vk_split_submit {
	uint32_t hdr;
	uint32_t queue_id;
	struct kosm_u64 commit_no;
	uint32_t fence_slot;
	uint32_t pad;
	struct kosm_u64 fence_val;
	uint16_t wait_count;
	uint16_t cb_count;
	uint16_t signal_count;
	uint16_t flags;
};
KOSM_STATIC_ASSERT(sizeof(struct vk_split_submit) == 40, "vk_split_submit");

struct vk_split_wait_gate {
	uint32_t hdr;
	uint32_t queue_id;
	uint32_t prod_ctx;
	uint32_t prod_queue;
	uint32_t prod_serial;
	uint32_t gate_slot;
	struct kosm_u64 prod_commit;
};
KOSM_STATIC_ASSERT(sizeof(struct vk_split_wait_gate) == 32, "vk_split_wait_gate");

struct vk_split_reply_hdr {
	int32_t vk_result;
	uint32_t payload_bytes;
};
KOSM_STATIC_ASSERT(sizeof(struct vk_split_reply_hdr) == 8, "vk_split_reply_hdr");

struct vk_split_init_reply {
	struct vk_split_reply_hdr hdr;
	uint32_t protocol_version;
	uint32_t api_version;
	uint32_t driver_version;
	uint32_t vendor_id;
	uint32_t device_id;
	uint32_t device_type;
	char device_name[256];
	uint8_t pipeline_cache_uuid[16];
	uint32_t queue_family_count;
	uint32_t queue_flags;
	uint32_t queue_count;
	uint32_t timestamp_valid_bits;
	uint32_t min_image_transfer_granularity[3];
	uint32_t buffer_align;
	struct kosm_u64 device_local_heap_size;
	struct kosm_u64 host_visible_heap_size;
	uint32_t limits_offset;
	uint32_t limits_bytes;
	uint32_t features_offset;
	uint32_t features_bytes;
	uint32_t sparse_props_offset;
	uint32_t sparse_props_bytes;
	uint32_t format_props_offset;
	uint32_t format_props_count;
	uint32_t extensions_offset;
	uint32_t extensions_count;
	uint32_t max_multi_draw_count;
	uint32_t ext_feature_bits;
	uint32_t ext_feature_bits2;
	uint32_t max_xfb_streams;
	uint32_t max_xfb_buffers;
	uint32_t max_push_descriptors;
	uint32_t ext_feature_bits3;
	uint32_t wsi_linear_align_B;
	uint32_t ext_format_props_offset;
	uint32_t ext_format_props_count;
	struct kosm_u64 max_buffer_size;
	uint32_t max_custom_border_samplers;
	uint32_t pad_init;
};
KOSM_STATIC_ASSERT(sizeof(struct vk_split_init_reply) == 448, "vk_split_init_reply");

// Pure C11 wire encoders & validators.

static inline bool vk_split_encode_init(struct vk_split_init *rec, uint32_t sync_slot,
					uint32_t sync_serial, uint32_t reply_region,
					uint32_t reply_offset, uint32_t reply_capacity)
{
	if (!rec || !reply_region || (reply_offset & 15u) != 0u ||
	    reply_capacity < sizeof(struct vk_split_init_reply))
		return false;
	memset(rec, 0, sizeof(*rec));
	rec->hdr = KOSM_HDR(KOSM_OP_VK_INIT, KOSM_WORDS(*rec), 0u);
	rec->vk_proto_version = KVK_PROTOCOL_VERSION;
	rec->sync_slot = sync_slot;
	rec->sync_serial = sync_serial;
	rec->reply_region = reply_region;
	rec->reply_offset = reply_offset;
	rec->reply_capacity = reply_capacity;
	return true;
}

static inline uint32_t vk_split_encode_call(void *dst, size_t dst_cap, bool sync,
					    uint32_t sync_slot, uint32_t sync_serial,
					    uint32_t reply_offset, uint32_t reply_capacity,
					    const void *payload, uint32_t payload_bytes)
{
	uint32_t total;
	struct vk_split_call hdr;

	if (!dst || !payload || !payload_bytes || (payload_bytes & 3u) != 0u ||
	    payload_bytes > KVK_CALL_MAX_INLINE)
		return 0;
	total = (uint32_t)sizeof(hdr) + payload_bytes;
	if (total > dst_cap)
		return 0;
	memset(&hdr, 0, sizeof(hdr));
	hdr.hdr = KOSM_HDR(KOSM_OP_VK_CALL, total / 4u, sync ? KVK_CALL_FLAG_SYNC : 0u);
	hdr.sync_slot = sync ? sync_slot : KVK_SYNC_NONE;
	hdr.sync_serial = sync ? sync_serial : 0u;
	hdr.reply_offset = sync ? reply_offset : 0u;
	hdr.reply_capacity = sync ? reply_capacity : 0u;
	memcpy(dst, &hdr, sizeof(hdr));
	memcpy((uint8_t *)dst + sizeof(hdr), payload, payload_bytes);
	return total;
}

static inline bool vk_split_encode_blob(struct vk_split_blob *rec, struct kosm_ref data,
					uint32_t data_bytes, bool sync,
					uint32_t sync_slot, uint32_t sync_serial,
					uint32_t reply_offset, uint32_t reply_capacity)
{
	if (!rec || !data.region || !data_bytes || (data_bytes & 3u) != 0u)
		return false;
	memset(rec, 0, sizeof(*rec));
	rec->hdr = KOSM_HDR(KOSM_OP_VK_BLOB, KOSM_WORDS(*rec), sync ? KVK_CALL_FLAG_SYNC : 0u);
	rec->data = data;
	rec->data_bytes = data_bytes;
	rec->sync_slot = sync ? sync_slot : KVK_SYNC_NONE;
	rec->sync_serial = sync ? sync_serial : 0u;
	rec->reply_offset = sync ? reply_offset : 0u;
	rec->reply_capacity = sync ? reply_capacity : 0u;
	return true;
}

static inline bool vk_split_encode_mem_import(struct vk_split_mem_import *rec,
					      uint32_t dev_id, uint32_t mem_id,
					      uint32_t region, uint32_t region_offset,
					      uint32_t size, uint32_t flags)
{
	if (!rec || !dev_id || !mem_id || !region || !size ||
	    (region_offset & (KVK_PAGE_ALIGN - 1u)) != 0u ||
	    (size & (KVK_PAGE_ALIGN - 1u)) != 0u ||
	    (flags & ~KVK_MEM_IMPORT_SURFACE) != 0u)
		return false;
	memset(rec, 0, sizeof(*rec));
	rec->hdr = KOSM_HDR(KOSM_OP_VK_MEM_IMPORT, KOSM_WORDS(*rec), 0u);
	rec->dev_id = dev_id;
	rec->mem_id = mem_id;
	rec->region = region;
	rec->region_offset = region_offset;
	rec->size = size;
	rec->flags = flags;
	return true;
}

static inline bool vk_split_encode_mem_release(struct vk_split_mem_release *rec,
					       uint32_t dev_id, uint32_t mem_id)
{
	if (!rec || !dev_id || !mem_id)
		return false;
	memset(rec, 0, sizeof(*rec));
	rec->hdr = KOSM_HDR(KOSM_OP_VK_MEM_RELEASE, KOSM_WORDS(*rec), 0u);
	rec->dev_id = dev_id;
	rec->mem_id = mem_id;
	return true;
}

static inline uint32_t vk_split_encode_submit(void *dst, size_t dst_cap, uint32_t queue_idx,
					      uint32_t queue_id, uint64_t commit_no,
					      uint32_t fence_slot, uint64_t fence_val,
					      const struct vk_split_sem_op *waits, uint16_t wait_count,
					      const struct kosm_ref *cbs, uint16_t cb_count,
					      const struct vk_split_sem_op *signals, uint16_t signal_count)
{
	size_t w_bytes = (size_t)wait_count * sizeof(*waits);
	size_t c_bytes = (size_t)cb_count * sizeof(*cbs);
	size_t s_bytes = (size_t)signal_count * sizeof(*signals);
	size_t total = sizeof(struct vk_split_submit) + w_bytes + c_bytes + s_bytes;
	struct vk_split_submit hdr;
	uint8_t *p;

	if (!dst || queue_idx >= KOSM_MAX_QUEUES || !queue_id || total > dst_cap ||
	    total / 4u > 0xffu)
		return 0;
	if ((wait_count && !waits) || (cb_count && !cbs) || (signal_count && !signals))
		return 0;
	memset(&hdr, 0, sizeof(hdr));
	hdr.hdr = KOSM_HDR(KOSM_OP_VK_SUBMIT, (uint32_t)(total / 4u), queue_idx);
	hdr.queue_id = queue_id;
	hdr.commit_no = kosm_u64_make(commit_no);
	hdr.fence_slot = fence_slot;
	hdr.fence_val = kosm_u64_make(fence_val);
	hdr.wait_count = wait_count;
	hdr.cb_count = cb_count;
	hdr.signal_count = signal_count;
	p = (uint8_t *)dst;
	memcpy(p, &hdr, sizeof(hdr));
	p += sizeof(hdr);
	if (w_bytes) {
		memcpy(p, waits, w_bytes);
		p += w_bytes;
	}
	if (c_bytes) {
		memcpy(p, cbs, c_bytes);
		p += c_bytes;
	}
	if (s_bytes)
		memcpy(p, signals, s_bytes);
	return (uint32_t)total;
}

static inline bool vk_split_encode_wait_gate(struct vk_split_wait_gate *rec, uint32_t queue_idx,
					     uint32_t queue_id, uint32_t prod_ctx,
					     uint32_t prod_queue, uint32_t prod_serial,
					     uint32_t gate_slot, uint64_t prod_commit)
{
	if (!rec || queue_idx >= KOSM_MAX_QUEUES || !queue_id)
		return false;
	memset(rec, 0, sizeof(*rec));
	rec->hdr = KOSM_HDR(KOSM_OP_VK_WAIT_GATE, KOSM_WORDS(*rec), queue_idx);
	rec->queue_id = queue_id;
	rec->prod_ctx = prod_ctx;
	rec->prod_queue = prod_queue;
	rec->prod_serial = prod_serial;
	rec->gate_slot = gate_slot;
	rec->prod_commit = kosm_u64_make(prod_commit);
	return true;
}

static inline uint32_t vk_split_ring_need(uint64_t head, uint32_t ring_size,
					  uint32_t bytes, uint32_t *pad_out)
{
	uint32_t mask = ring_size - 1u;
	uint32_t idx = (uint32_t)(head & mask);
	uint32_t pad = bytes > ring_size - idx ? (ring_size - idx) : 0u;

	if (pad_out)
		*pad_out = pad;
	return pad + bytes;
}

static inline bool vk_split_ring_has_room(uint64_t head, uint64_t tail,
					  uint32_t ring_size, uint64_t need)
{
	if (tail > head)
		return false;
	uint64_t used = head - tail;

	return need <= (uint64_t)ring_size && used <= (uint64_t)ring_size &&
	       (uint64_t)ring_size - used >= need;
}

static inline uint64_t vk_split_ring_wait_target(uint64_t head, uint32_t ring_size,
						 uint64_t need)
{
	uint64_t keep = need <= (uint64_t)ring_size ? ((uint64_t)ring_size - need) : 0ull;

	return head > keep ? (head - keep) : 0ull;
}

/* Dekker doorbell decision paired with kosm_host_ring.c and kosm_host_vk.c.
 * Caller must store-release hdr->ring_head and execute an __ATOMIC_SEQ_CST
 * fence before calling this helper. Suppress BAR 4 doorbell writes only when
 * the device page is live (dp != NULL && magic == KOSM_MAGIC) and the active
 * host reader (kosm-ring, or kvk-decode once Split-ICD is active) is awake. */
static inline bool vk_split_should_ring_doorbell(const struct kosm_device_page *dp,
						 const struct kosm_ctx_header *hdr,
						 bool vk_split_active)
{
	if (!dp || __atomic_load_n(&dp->magic, __ATOMIC_ACQUIRE) != KOSM_MAGIC)
		return true;
	if (__atomic_load_n(&dp->helper_sleeping, __ATOMIC_ACQUIRE) == 0u)
		return false;
	if (vk_split_active && hdr &&
	    __atomic_load_n(&hdr->vk_sleeping, __ATOMIC_ACQUIRE) == 0u)
		return false;
	return true;
}

static inline bool vk_split_helper_alive(const struct kosm_device_page *dp,
					 const struct kosm_ctx_header *hdr)
{
	if (!hdr || __atomic_load_n(&hdr->state, __ATOMIC_ACQUIRE) != KOSM_STATE_OK)
		return false;
	if (dp && __atomic_load_n(&dp->magic, __ATOMIC_ACQUIRE) == KOSM_MAGIC &&
	    __atomic_load_n(&dp->helper_state, __ATOMIC_ACQUIRE) == KOSM_HELPER_GONE)
		return false;
	return true;
}

static inline bool vk_split_ring_should_auto_flush(uint64_t ring_head,
						   uint64_t published_head,
						   uint32_t ring_size)
{
	uint32_t threshold = ring_size >> 2;

	if (threshold < 4096u)
		threshold = 4096u;
	return ring_head - published_head >= (uint64_t)threshold;
}

static inline uint32_t vk_split_parse_timeout_ms(const char *s)
{
	uint64_t v = 0;

	if (!s || !*s)
		return KVK_WIN_TIMEOUT_DEFAULT_MS;
	while (*s >= '0' && *s <= '9') {
		v = v * 10ull + (uint64_t)(*s - '0');
		if (v >= KVK_WIN_TIMEOUT_MAX_MS)
			return KVK_WIN_TIMEOUT_MAX_MS;
		s++;
	}
	if (*s != '\0' || v == 0ull)
		return KVK_WIN_TIMEOUT_DEFAULT_MS;
	if (v < KVK_WIN_TIMEOUT_MIN_MS)
		return KVK_WIN_TIMEOUT_MIN_MS;
	return (uint32_t)v;
}

#ifdef _WIN32
struct vk_split_win_ctx {
	void *gdi32;
	void *pfn_escape;
	void *pfn_close_adapter;
	void *pfn_destroy_device;
	void *ring_lock;
	unsigned int adapter;
	unsigned int device;
	unsigned int ctx_index;
	unsigned int version;
	unsigned int features;
	struct kosm_ctx_header *hdr;
	const struct kosm_device_page *dp;
	volatile uint32_t *doorbell;
	uint8_t *ring;
	uint32_t ring_size;
	uint32_t ring_mask;
	struct kosm_value_slot *values;
	uint32_t values_count;
	const struct kosm_region_slot *regions;
	uint32_t regions_count;
	uint64_t ring_head;
	uint64_t published_head;
	uint64_t cached_tail;
	uint32_t next_serial;
	uint32_t timeout_ms;
	bool vk_split_active;
	uint32_t reply_region;
	uint32_t reply_serial;
	uint32_t reply_size;
	uint8_t *reply_va;
	struct vk_split_init_reply init_reply;
};

bool vk_split_win_open(struct vk_split_win_ctx *ctx, char *err, size_t err_cap);
void vk_split_win_close(struct vk_split_win_ctx *ctx);
bool vk_split_win_ring_write(struct vk_split_win_ctx *ctx, const void *rec, uint32_t bytes);
bool vk_split_win_ring_write_batch(struct vk_split_win_ctx *ctx, const void *const *recs,
				   const uint32_t *sizes, uint32_t count, bool publish);
void vk_split_win_flush(struct vk_split_win_ctx *ctx);
void vk_split_win_publish(struct vk_split_win_ctx *ctx);
bool vk_split_win_wait_value(struct vk_split_win_ctx *ctx, uint32_t slot, uint32_t serial,
			     uint64_t *val_out, uint32_t *status_out);
#endif

#endif
