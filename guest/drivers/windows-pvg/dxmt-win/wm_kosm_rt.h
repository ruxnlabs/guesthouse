// SPDX-License-Identifier: MIT
#pragma once
#include "wm_kosm_rt_plan.h"

// Protected by the context lock. A buffer may hold many AS at different VAs.
// The GPU-visible header is written by a dispatch for every build and copy.
struct wm_rt_storage {
	struct wm_rt_storage *next, *bucket_next;
	struct wm_rt_compaction *compaction;
	struct wm_rt_shape *shape;
	uint64_t buffer, va, size, token, resource_id, retained, span;
	uint32_t id, type, flags, count;
};

const struct kosm_rt_caps *wm_rt_caps(void);
bool wm_rt_query(const struct pvg_rt_inputs *in, struct wm_rt_plan *plan, uint64_t sizes[3]);
struct wm_rt_storage *wm_rt_lookup(obj_handle_t buffer, uint64_t va);
struct wm_rt_storage *wm_rt_allocate(struct wm_kosm_cb *cb, obj_handle_t buffer, uint64_t va,
				    uint64_t size, uint64_t span, uint32_t type, const struct wm_rt_storage *src);
const struct pvg_rt_command *wm_rt_encode(struct wm_kosm_enc *e, const struct pvg_rt_command *cmd);
void wm_rt_track_copy(obj_handle_t src, uint64_t src_offset, obj_handle_t dst, uint64_t dst_offset, uint64_t bytes);
bool wm_rt_alloc_slab(struct wm_kosm_cb *cb, uint64_t length, uint64_t *gpu);
uint64_t wm_rt_record_size(struct wm_kosm_cb *cb, struct wm_rt_storage *s);
uint64_t wm_rt_completed_size(const struct wm_rt_storage *s);
void wm_rt_forget_size(struct wm_rt_storage *s);
void wm_rt_retire(struct wm_kosm_cb *cb, uint64_t after);
bool wm_rt_alloc_scratch(struct wm_kosm_cb *cb, uint64_t length, uint64_t *gpu);

// CPU shape metadata for RT v2 commands. Input bytes remain GPU-resident.
// Serialized descriptors carry relative offsets into the captured data.
struct wm_rt_shape {
	uint32_t refs, type, flags, count;
	struct pvg_rt_geometry geometries[];
};
static inline uint64_t wm_rt_payload_offset(const struct wm_rt_storage *s)
{
	return s->type == KOSM_AS2_TOP ? wm_rt_instances_offset(s->count) : sizeof(struct kosm_as_header);
}
static inline uint64_t wm_rt_export_bytes(const struct wm_rt_storage *s, bool serial)
{
	uint64_t children = s->type == KOSM_AS2_TOP ? s->count : 0;
	return (serial ? 72 + children * 8 : 8) + s->retained - wm_rt_payload_offset(s);
}
void wm_rt_share_shape(struct wm_rt_storage *dst, const struct wm_rt_storage *src);
bool wm_rt_capture_shape(struct wm_rt_storage *s, const struct pvg_rt_inputs *in);
bool wm_rt_store_blob(obj_handle_t buffer, uint64_t va, const struct wm_rt_storage *s);
bool wm_rt_decode_blob(obj_handle_t buffer, uint64_t va, struct pvg_rt_inputs *in);
