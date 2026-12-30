// SPDX-License-Identifier: MIT
// Run the actual RT v2 recorder on a Mac with a local ring and value slots.
#include <assert.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdlib.h>
#include <stdio.h>
#include <string.h>

#define WM_KOSM_ENC_PRIV_H
#define WINEMETAL_API
static unsigned lock_entries;
#define EnterCriticalSection(x) ((void)++lock_entries)
#define LeaveCriticalSection(x) ((void)0)
typedef int SRWLOCK;
#define SRWLOCK_INIT 0
#define AcquireSRWLockExclusive(x) assert(!(*(x))++)
#define ReleaseSRWLockExclusive(x) assert(!--(*(x)))
static void wm_kosm_lock(void) { EnterCriticalSection(&lock); }
static unsigned wm_kosm_let_go(void) { return 1; }
static void wm_kosm_take_again(unsigned held) { assert(held == 1); }
#define KOSM_MTL_STAGE_DISPATCH (1u << 27)
#define KOSM_MTL_STAGE_AS (1u << 29)
#define KOSM_MTL_STAGE_ALL 0x7c00001fu

typedef uint64_t obj_handle_t;
struct WMTMemoryPointer { void *ptr; };
struct wm_kosm_obj {
	uint64_t size, gpu_address;
	int subkind;
	void *cpu_va;
	struct wm_rt_blob *rt_blobs;
	struct wm_rt_storage *structures;
};
struct object { struct { struct wm_kosm_obj kosm; } u; };
struct wm_kosm_cb { unsigned as_geometries, pending_for_dispatch, pending_for_blit, pending_for_render, has_as, failed; struct wm_rt_scratch *rt_scratch; struct wm_rt_storage *rt_replaced;
	struct wm_rt_compaction *rt_sizes; };
struct wm_kosm_enc { struct wm_kosm_cb *cb; unsigned sub_ops, has_pipeline; bool as_barrier; };
struct wm_kosm_slab { int unused; };

#include "../wm_kosm_rt.h"

enum { K_BUFFER = 1, WK_BUFFER, MAX_IDS = 42000 };
static struct object buffer;
static struct wm_kosm_slab slab;
static union { struct kosm_device_page dp; unsigned char data[4096]; } page;
static struct kosm_as_geometry geometry[8];
static uint64_t values[MAX_IDS];
static uint32_t ids, queries, creates, destroys, dispatches, barriers, queue_as, encoder_as;
static uint32_t records[4096], words, refused, waits, reaps;
static uint64_t retired_after, completed, query_value;
static uint64_t wm_kosm_completed(void) { return completed; }

static bool wm_open_device(void) { return true; }
static bool query_supported;
static bool wm_kosm_has_ray_query(void) { return query_supported; }
static const struct kosm_device_page *wm_kosm_device_page(void) { return &page.dp; }
static uint32_t wm_kosm_next_serial(void) { return 7; }
static uint32_t wm_kosm_alloc_id(bool low) { (void)low; assert(ids + 1 < MAX_IDS); return ++ids; }
static void wm_kosm_free_id(uint32_t id) { (void)id; }
static void wm_kosm_defer_id_destroy(uint32_t id, uint64_t after) { assert(id && after); retired_after = after; destroys++; }
static uint64_t wm_kosm_last_commit(void) { return 9; }
static bool wm_kosm_wait_queue(uint64_t last, uint32_t timeout)
{
	assert(last == 9 && timeout);
	waits++;
	return true;
}
static void wm_kosm_reap(void) { reaps++; }
static uint32_t wm_kosm_cs_table(void) { return 1; }
static struct object *get(uint64_t id, int kind) { return id == 1 && kind == K_BUFFER ? &buffer : NULL; }
static void wm_kosm_fail_cb(struct wm_kosm_cb *cb, const char *why) { (void)why; cb->failed++; }
static uint32_t wm_kosm_helper_function(const char *name) { assert(name); return 42; }

static bool wm_kosm_ring_write(const void *rec, uint32_t bytes)
{
	uint32_t hdr = *(const uint32_t *)rec;
	assert(bytes == kosm_hdr_words(hdr) * 4);
	assert(!kosm_hdr_arg(hdr));
	switch (kosm_hdr_op(hdr)) {
	case KOSM_OP_QUERY_AS_SIZES2: {
		const struct kosm_query_as_sizes2 *r = rec;
		assert(r->slot[0] != r->slot[1] && r->slot[1] != r->slot[2] && r->slot[0] != r->slot[2]);
		if (r->type == KOSM_AS2_TOP) {
			assert(!r->geometries.region && !r->geometries.offset);
		} else {
			assert(r->geometries.region == 11 && !kosm_u64_get(geometry[0].input));
		}
		values[r->slot[0]] = 4096;
		values[r->slot[1]] = 1280;
		values[r->slot[2]] = 0;
		queries++;
		break;
	}
	case KOSM_OP_CREATE_AS2: {
		const struct kosm_create_as2 *r = rec;
		assert(r->id && r->token_slot && r->id != r->token_slot && !r->pad);
		values[r->id] = 100 + r->id;
		values[r->token_slot] = 300 + r->id;
		creates++;
		break;
	}
	case KOSM_OP_CREATE_COMPUTE_PIPELINE: break;
	default: assert(0);
	}
	return true;
}

static bool wm_kosm_wait_value(uint32_t slot, uint32_t serial, uint64_t *result, uint32_t *status)
{
	assert(serial == 7 && slot < MAX_IDS);
	*status = refused ? KOSM_ERR_LIMIT : 0;
	if (refused)
		refused--;
	*result = values[slot];
	return true;
}

static bool wm_kosm_shared_alloc(uint64_t bytes, uint64_t align, bool high, struct wm_kosm_slab **s,
				  uint32_t *region, uint32_t *offset, uint32_t *len, uint64_t *gpu, void **mapped)
{
	if (align == 8) {
		assert(bytes == 8 && !high);
		*s = &slab; *region = 11; *offset = 0; *len = bytes; *gpu = 0x81000; *mapped = &query_value;
		return true;
	}
	assert(bytes <= sizeof(geometry) && align == 4 && !high);
	*s = &slab; *region = 11; *offset = 0; *len = bytes; *gpu = 0; *mapped = geometry;
	return true;
}

static void wm_kosm_shared_free_deferred(struct wm_kosm_slab *s, uint32_t off, uint32_t len, uint64_t after)
{
	assert(s == &slab && !off && len && after);
}

static void *wm_kosm_alloc_geometry(struct wm_kosm_cb *cb, uint32_t bytes, struct kosm_ref *ref)
{
	assert(cb && bytes <= sizeof(geometry));
	ref->region = 12;
	ref->offset = 0;
	return geometry;
}

static bool wm_kosm_alloc_inline_bytes(struct wm_kosm_cb *cb, const void *p, uint64_t len, uint64_t *gpu)
{
	assert(cb && p && len);
	*gpu = 0x3000;
	return true;
}

static void wm_kosm_stream_emit_obj(struct wm_kosm_cb *cb, uint32_t op, uint32_t id)
{
	assert(cb && op == KOSM_OP_S_COMPUTE_PIPELINE && id);
	dispatches++;
}
static void wm_kosm_emit_set_addr(struct wm_kosm_enc *e, uint32_t table, uint32_t slot, uint64_t address)
{
	assert(e && table == 1 && !slot && address == 0x3000);
}
static void wm_kosm_emit_set_table(struct wm_kosm_enc *e, uint32_t op, uint32_t stages, uint32_t table)
{
	assert(e && op == KOSM_OP_S_COMPUTE_TABLE && !stages && table == 1);
}
static void wm_kosm_emit_barrier(struct wm_kosm_cb *cb, uint32_t arg, uint32_t after, uint32_t before)
{
	assert(cb && (arg == KOSM_BARRIER_ENCODER_STAGES || arg == KOSM_BARRIER_QUEUE_STAGES));
	assert((after | before) & KOSM_MTL_STAGE_AS);
	if (before == KOSM_MTL_STAGE_AS) {
		queue_as += arg == KOSM_BARRIER_QUEUE_STAGES && after == KOSM_MTL_STAGE_ALL;
		encoder_as += arg == KOSM_BARRIER_ENCODER_STAGES && after == KOSM_MTL_STAGE_AS;
	}
	barriers++;
}

static void *wm_kosm_stream_emit_fixed(struct wm_kosm_cb *cb, uint32_t bytes)
{
	assert(cb && words + bytes / 4 <= sizeof(records) / 4);
	uint32_t *r = records + words;
	words += bytes / 4;
	return r;
}

static bool wm_kosm_temp_buffer(uint64_t size, uint32_t *id, uint64_t *gpu)
{
	assert(size > (16u << 20));
	if (size == UINT64_MAX)
		return false;
	*gpu = 0x40000;
	*id = wm_kosm_alloc_id(false);
	return true;
}

uint32_t wm_kosm_slab_bytes(void) { return 4096; }

bool wm_rt_alloc_slab(struct wm_kosm_cb *cb, uint64_t length, uint64_t *gpu)
{
	assert(cb && length);
	if (length > wm_kosm_slab_bytes()) {
		wm_kosm_fail_cb(cb, "out of shared inline bytes");
		return false;
	}
	*gpu = 0x30000;
	return true;
}

#include "../wm_kosm_rt.c"
#include "../wm_kosm_rt_encode.c"

int main(void)
{
	struct kosm_rt_caps *caps = (void *)(page.data + KOSM_RT_CAPS_OFFSET);
	*caps = (struct kosm_rt_caps){.bytes = sizeof(*caps), .max_instances = 128, .max_geometries = 8,
		.max_primitives = 1024, .vertex_formats = UINT64_MAX, .max_as_bytes = 16384};
	buffer.u.kosm = (struct wm_kosm_obj){.size = 65536, .gpu_address = 0x10000, .subkind = WK_BUFFER};
	struct wm_kosm_cb cb = {0};
	// The DXMT wait at the start of a pass already counts as an operation.
	struct wm_kosm_enc e = {.cb = &cb, .sub_ops = 1};
	struct pvg_rt_geometry desc = {.vertices = 3, .format = PVG_RT_R32G32B32_FLOAT, .stride = 12, .input = 0x3000};
	struct pvg_rt_command cmd = {.dst = 0x10000, .dst_buffer = 1, .scratch = 0x20000,
		.inputs = {.flags = 3, .count = 1, .geometries = &desc}};
	// This command can be recorded on a separate list before its
	// source even exists. No host IDs may be baked into the packet.
	struct pvg_rt_command replay = {.operation = PVG_RT_CLONE, .src_buffer = 1, .dst_buffer = 1,
		.src = 0x13000, .dst = 0x15000};
	assert(!wm_rt_lookup(1, replay.src));
	struct pvg_rt_sizes sizes;
	assert(!RuxnKosmQueryAs2(&cmd.inputs, &sizes));
	assert(!RuxnKosmHasRaytracing());
	query_supported = true;
	page.dp.caps.features2 = KOSM_FEATURE2_RT_RENDER;
	assert(!RuxnKosmHasRaytracing());
	page.dp.caps.features2 = KOSM_FEATURE2_RT_V2;
	assert(!RuxnKosmHasRaytracing());
	page.dp.caps.features2 |= KOSM_FEATURE2_RT_RENDER;
	query_supported = false;
	assert(!RuxnKosmHasRaytracing());
	query_supported = true;
	unsigned before = lock_entries;
	wm_rt_track_copy(1, 0, 1, 8192, 4096);
	assert(lock_entries == before);
	assert(RuxnKosmHasRaytracing());
	before = lock_entries;
	wm_rt_track_copy(1, 0, 1, 8192, 4096);
	assert(lock_entries == before + 1);
	assert(RuxnKosmQueryAs2(&cmd.inputs, &sizes) && sizes.result == 4096 && sizes.build == 1280 && !sizes.update);
	wm_rt_encode(&e, &cmd);
	assert(cb.has_as && !cb.failed && creates == 1 && queries == 1 && dispatches == 2);
	struct kosm_s_build_as2 *b = (void *)(records + words - KOSM_WORDS(*b));
	assert(kosm_hdr_op(b->hdr) == KOSM_OP_S_BUILD_AS2 && !b->src && b->dst && b->geometries.region == 12);
	assert(kosm_u64_get(geometry[0].input) == 0x3000 && kosm_u64_get(b->scratch) == 0x20000);
	uint32_t blas = b->dst;
	cmd.src_buffer = 1;
	cmd.src = cmd.dst;
	cmd.inputs.flags |= PVG_RT_PERFORM_UPDATE;
	desc.input += 256;
	wm_rt_encode(&e, &cmd);
	b = (void *)(records + words - KOSM_WORDS(*b));
	assert(kosm_hdr_arg(b->hdr) == KOSM_AS2_UPDATE && b->src == blas && b->dst == blas);
	assert(!kosm_u64_get(b->scratch_bytes) && queries == 1 && creates == 1);
	assert(dispatches == 3); // Capture only, no header kernel for an in-place BLAS refit.
	cmd.dst += 0x1000;
	cmd.inputs = (struct pvg_rt_inputs){.top = 1, .count = 4, .flags = 3, .instances = 0x30000};
	wm_rt_encode(&e, &cmd);
	b = (void *)(records + words - KOSM_WORDS(*b));
	assert(!b->geometries.region && b->type == KOSM_AS2_TOP && kosm_u64_get(b->instances) == 0x20000);
	assert(kosm_u64_get(b->scratch) == 0x20200 && creates == 2 && queries == 2);
	assert(dispatches == 4); // Still translate every TLAS instance.
	assert(queue_as == 1 && encoder_as == 2);
	cmd.operation = PVG_RT_COMPACTED_SIZE;
	cmd.dst = 0x40000;
	uint32_t pos = words;
	e = (struct wm_kosm_enc){.cb = &cb, .sub_ops = 1};
	wm_rt_encode(&e, &cmd);
	assert(queue_as == 2);
	struct kosm_s_write_as_size *size = (void *)(records + pos);
	assert(kosm_hdr_op(size->hdr) == KOSM_OP_S_WRITE_AS_SIZE && size->id == blas);
	cmd.operation = PVG_RT_COMPACT;
	cmd.dst = 0x1f800;
	e = (struct wm_kosm_enc){.cb = &cb, .sub_ops = 1};
	wm_rt_encode(&e, &cmd);
	assert(queue_as == 3);
	struct kosm_s_copy_as *c = (void *)(records + words - KOSM_WORDS(*c));
	assert(kosm_hdr_arg(c->hdr) == KOSM_AS2_COMPACT && c->src == blas && c->src != c->dst);
	assert(wm_rt_lookup(1, cmd.dst)->size == 2048);
	cmd.operation = PVG_RT_CLONE;
	cmd.src = cmd.dst;
	cmd.dst = 0x13000;
	e = (struct wm_kosm_enc){.cb = &cb, .sub_ops = 1};
	wm_rt_encode(&e, &cmd);
	assert(queue_as == 4);
	assert(!cb.failed && barriers >= 9 && creates == 4 && cb.as_geometries == 3);
	// The same application VA may be reused for a larger clone, then a
	// top-level clone, then a BLAS. The host fixes type and size at CREATE.
	uint32_t old = wm_rt_lookup(1, cmd.dst)->id;
	const uint64_t sources[] = {0x10000, 0x11000, 0x10000};
	for (uint32_t i = 0; i < 3; i++) {
		cmd.src = sources[i];
		struct wm_rt_storage *source = wm_rt_lookup(1, cmd.src);
		wm_rt_encode(&e, &cmd);
		c = (void *)(records + words - KOSM_WORDS(*c));
		struct wm_rt_storage *current = wm_rt_lookup(1, cmd.dst);
		assert(!cb.failed && c->src == source->id && c->dst == current->id && current->id != old);
		assert(current->type == source->type && current->size == source->size);
		// A second queue may submit and retire first. The replaced
		// structure belongs to this submission until its commit.
		struct wm_kosm_cb unrelated = {0};
		wm_rt_retire(&unrelated, 10);
		assert(cb.rt_replaced && creates == i + 5 && destroys == i);
		wm_rt_retire(&cb, 11);
		assert(!cb.rt_replaced && retired_after == 11 && destroys == i + 1);
		old = current->id;
	}
	// Replaying the same copy can reuse the storage without another round trip.
	wm_rt_encode(&e, &cmd);
	assert(!cb.failed && creates == 7 && destroys == 3 && wm_rt_lookup(1, cmd.dst)->id == old);
	// Reuse both addresses for alternating levels. Keep a constant
	// working set and resolve the copy source anew on every execution.
	for (uint32_t i = 0; i != 100; ++i) {
		cmd.src = i % 2 ? 0x10000 : 0x11000;
		wm_rt_encode(&e, &cmd);
		wm_rt_encode(&e, &replay);
		c = (void *)(records + words - KOSM_WORDS(*c));
		struct wm_rt_storage *a = wm_rt_lookup(1, replay.src), *z = wm_rt_lookup(1, replay.dst);
		wm_rt_retire(&cb, 12);
		assert(!cb.failed && creates - destroys == 5 && c->src == a->id && c->dst == z->id);
		assert(z->count == (i % 2 ? 1u : 4u) && z->retained == (i % 2 ? 160u : 336u));
	}
	// Refitting a compacted BLAS in place uses its actual storage.
	cmd.operation = PVG_RT_BUILD;
	cmd.src = cmd.dst = 0x1f800;
	cmd.inputs = (struct pvg_rt_inputs){.flags = 3 | PVG_RT_PERFORM_UPDATE, .count = 1, .geometries = &desc};
	uint32_t compact = wm_rt_lookup(1, cmd.src)->id;
	wm_rt_encode(&e, &cmd);
	b = (void *)(records + words - KOSM_WORDS(*b));
	assert(!cb.failed && kosm_hdr_arg(b->hdr) == KOSM_AS2_UPDATE && b->src == compact && b->dst == compact);
	assert(wm_rt_lookup(1, cmd.dst)->size == 2048);
	// Three independent small geometry updates use one capture dispatch
	// and three immutable geometry slots, followed by a separate TLAS.
	struct pvg_rt_command group[4] = {cmd, cmd, cmd, cmd};
	uint64_t va[] = {0x10000, 0x13000, 0x15000};
	for (uint32_t i = 0; i < 3; ++i) {
		group[i].type = PVG_RT_COMMAND;
		group[i].src = group[i].dst = va[i];
		group[i].next.ptr = &group[i + 1];
	}
	group[3].type = PVG_RT_COMMAND;
	group[3].inputs.top = 1;
	uint32_t prior = dispatches;
	assert(wm_rt_encode(&e, group) == group + 2 && !cb.failed && dispatches == prior + 1);
	for (uint32_t i = 0; i < 3; ++i) {
		b = (void *)(records + words - (3 - i) * KOSM_WORDS(*b));
		assert(b->dst == wm_rt_lookup(1, va[i])->id && b->src == b->dst &&
		       b->geometries.offset == i * sizeof(*geometry));
	}
	// Record deserialize before serialize, replay in the opposite order.
	// A subsequent copy moves the blob, then the original AS changes role.
	struct pvg_rt_command load = {.operation = PVG_RT_DESERIALIZE, .src_buffer = 1, .dst_buffer = 1,
		.src = 0x1b000, .dst = 0x1c000};
	struct pvg_rt_command save = {.operation = PVG_RT_SERIALIZE, .src_buffer = 1, .dst_buffer = 1,
		.src = 0x10000, .dst = 0x1a000};
	wm_rt_encode(&e, &save);
	assert(!cb.failed && wm_rt_export_bytes(wm_rt_lookup(1, save.src), true) == 168);
	wm_rt_track_copy(1, 0xa000, 1, 0xb000, 168);
	cmd.operation = PVG_RT_CLONE;
	cmd.src = 0x11000;
	cmd.dst = save.src;
	wm_rt_encode(&e, &cmd);
	wm_rt_encode(&e, &load);
	b = (void *)(records + words - KOSM_WORDS(*b));
	assert(!cb.failed && b->type == KOSM_AS2_BOTTOM && b->count == 1);
	assert(kosm_u64_get(geometry[0].input) == load.src + 72 + 56);
	save.src = 0x11000;
	save.dst = load.src;
	wm_rt_encode(&e, &save);
	wm_rt_encode(&e, &load);
	b = (void *)(records + words - KOSM_WORDS(*b));
	assert(!cb.failed && b->type == KOSM_AS2_TOP && b->count == 4);
	assert(wm_rt_export_bytes(wm_rt_lookup(1, load.dst), false) == 264);
	// Standalone upload with no per-address metadata.
	uint64_t upload[21] = PVG_RT_SERIAL_ID;
	upload[4] = sizeof(upload);
	upload[5] = 4096;
	upload[7] = KOSM_AS2_BOTTOM;
	upload[8] = 1;
	upload[11] = (uint64_t)PVG_RT_R32G32B32_FLOAT << 32;
	upload[12] = 3ull << 32;
	upload[14] = 120;
	upload[15] = 12;
	buffer.u.kosm.cpu_va = upload;
	// An upload destination may have serialized ranges but no AS.
	struct wm_kosm_obj target = {.size = sizeof(upload)};
	struct wm_rt_shape *shape = make_shape(KOSM_AS2_BOTTOM, 0, 0);
	assert(shape && remember_blob(&target, 0, sizeof(upload), shape));
	assert(!target.structures && shape->refs == 2);
	wm_rt_free_buffer(&target, 13);
	assert(!target.rt_blobs && shape->refs == 1);
	release_shape(shape);
	struct pvg_rt_inputs info;
	assert(wm_rt_decode_blob(1, 0x10000, &info));
	assert(info.count == 1 && info.geometries->input == 0x10000 + 128 && info.geometries->vertices == 3);
	free((void *)info.geometries);
	upload[4]--;
	assert(!wm_rt_decode_blob(1, 0x10000, &info));
	upload[4]++;
	upload[8] = UINT64_MAX;
	assert(!wm_rt_decode_blob(1, 0x10000, &info));
	buffer.u.kosm.cpu_va = NULL;
	wm_rt_retire(&cb, 13);
	wm_rt_free_buffer(&buffer.u.kosm, 13);
	assert(destroys == creates && !wm_rt_lookup(1, cmd.src));

	// Compact into a large pool and clone into exactly the smaller
	// size. Before the result is available, the host may need full-size
	// private storage. A completed query lets it use the smaller size.
	struct wm_kosm_cb owner = {0};
	struct wm_kosm_enc pass = {.cb = &owner};
	words = 0;
	cmd = (struct pvg_rt_command){.dst = 0x10000, .dst_buffer = 1, .scratch = 0x20000,
		.inputs = {.flags = 3, .count = 1, .geometries = &desc}};
	wm_rt_encode(&pass, &cmd);
	cmd.operation = PVG_RT_COMPACTED_SIZE;
	cmd.src_buffer = 1;
	cmd.src = 0x10000;
	cmd.dst = 0x40000;
	pos = words;
	wm_rt_encode(&pass, &cmd);
	size = (void *)(records + pos);
	assert(kosm_u64_get(size->dst) == 0x81000);
	query_value = 2048;
	assert(!wm_rt_completed_size(wm_rt_lookup(1, cmd.src)));
	wm_rt_retire(&owner, 15);
	for (unsigned ready = 0; ready < 2; ++ready) {
		completed = ready ? 15 : 14;
		cmd.operation = PVG_RT_COMPACT;
		cmd.src = 0x10000;
		cmd.dst = 0x12000;
		wm_rt_encode(&pass, &cmd);
		uint64_t actual = ready ? 2048 : 4096;
		assert(!owner.failed && wm_rt_lookup(1, cmd.dst)->size == actual);
		cmd.operation = PVG_RT_CLONE;
		cmd.src = cmd.dst;
		cmd.dst = 0x1f800;
		wm_rt_encode(&pass, &cmd);
		assert(!owner.failed && wm_rt_lookup(1, cmd.dst)->size == actual);
	}
	wm_rt_retire(&owner, 16);
	wm_rt_free_buffer(&buffer.u.kosm, 16);
	assert(destroys == creates);

	// Stream a 4 KiB structure up a 16 MiB pool in 256-byte steps.
	// Every later build invalidates the preceding structure. The first
	// creation is refused once (both reply slots) to test budget recovery.
	buffer.u.kosm.size = 16u << 20;
	refused = 2;
	for (unsigned i = 0; i < 20000; i++) {
		struct wm_kosm_cb frame = {0};
		struct wm_kosm_enc pass = {.cb = &frame};
		words = 0;
		cmd = (struct pvg_rt_command){.dst = 0x10000 + 256ull * i, .dst_buffer = 1, .scratch = 0x2000000,
			.inputs = {.flags = 3, .count = 1, .geometries = &desc}};
		wm_rt_encode(&pass, &cmd);
		wm_rt_retire(&frame, 14);
		assert(!frame.failed && wm_rt_lookup(1, cmd.dst) && !wm_rt_lookup(1, cmd.dst - 256));
		assert(creates - destroys == 1 && !buffer.u.kosm.structures->next);
	}
	assert(waits == 1 && reaps == 1);
	wm_rt_free_buffer(&buffer.u.kosm, 14);
	assert(destroys == creates && !wm_rt_lookup(1, cmd.src));
	uint64_t scratch_gpu;
	assert(wm_rt_alloc_scratch(&cb, 4096, &scratch_gpu) && scratch_gpu == 0x30000);
	assert(!wm_rt_alloc_scratch(&cb, UINT64_MAX, &scratch_gpu) && !cb.rt_scratch);
	assert(wm_rt_alloc_scratch(&cb, 32u << 20, &scratch_gpu) && scratch_gpu == 0x40000 && !cb.failed);
	assert(wm_rt_alloc_scratch(&cb, 17u << 20, &scratch_gpu) && destroys == creates);
	wm_rt_retire(&cb, 17);
	assert(!cb.rt_scratch && destroys == creates + 2);
	wm_rt_retire(&cb, 17);
	assert(destroys == creates + 2);
	puts("RT v2 query/cache, build/refit, TLAS, postbuild, compact, clone and retirement passed");
	return 0;
}
