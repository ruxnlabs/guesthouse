// SPDX-License-Identifier: MIT
//
// Internal types and stream helpers shared between wm_kosm_cb.c and wm_kosm_enc.c.

#ifndef WM_KOSM_ENC_PRIV_H
#define WM_KOSM_ENC_PRIV_H

#include "wm_internal.h"
#include "wm_kosm.h"
#include "kosm_records.h"

#define MAX_STREAM_CHUNKS_INIT     16u
#define MAX_INLINE_RECS_INIT       32u
#define MAX_SYNC_RECS_INIT         16u
#define WM_KOSM_CB_MAX_SURFACES    16u
#define WM_KOSM_INLINE_CHUNK_BYTES (64u << 10)

enum wm_kosm_barrier_mode {
	WM_BARRIER_MODE_OFF = 0,
	WM_BARRIER_MODE_LEGACY = 1,
	WM_BARRIER_MODE_OPT = 2,
};

struct kosm_stream_chunk {
	uint32_t region;
	uint32_t offset;
	uint32_t cap;
	uint32_t used;
	uint8_t *va;
};

struct kosm_inline_rec {
	struct wm_kosm_slab *slab;
	uint32_t offset;
	uint32_t alloc_size;
};

struct kosm_sync_rec {
	uint32_t event_id;
	uint64_t value;
};

struct wm_kosm_cb {
	CRITICAL_SECTION cb_lock;	// Level 1: per-command-buffer & active encoder state

	struct kosm_stream_chunk *chunks;
	unsigned chunk_count;
	unsigned chunk_cap;

	struct wm_rt_scratch *rt_scratch;
	struct wm_rt_storage *rt_replaced;
	struct wm_rt_compaction *rt_sizes;
	struct kosm_inline_rec *inlines;
	unsigned inline_count;
	unsigned inline_cap;
	uint32_t inline_cur_reg;
	uint32_t inline_cur_off;
	uint32_t inline_cur_cap;
	uint32_t inline_cur_used;
	uint64_t inline_cur_gpu;
	uint8_t *inline_cur_va;

	struct kosm_sync_rec *waits;
	unsigned wait_count;
	unsigned wait_cap;

	struct kosm_sync_rec *signals;
	unsigned signal_count;
	unsigned signal_cap;

	// Draws prepared and not drawn yet, by slot (S_MULTI_PREPARE)
	uint32_t *multi_waiting;
	uint32_t multi_total;

	// Shared display surfaces read/written by this command buffer (published at commit).
	uint64_t surf_reads[WM_KOSM_CB_MAX_SURFACES];
	unsigned surf_read_count;
	uint64_t surf_writes[WM_KOSM_CB_MAX_SURFACES];
	unsigned surf_write_count;

	obj_handle_t open_encoder;
	uint64_t commit_no;
	uint32_t pending_for_render;
	uint32_t pending_for_dispatch;
	uint32_t pending_for_blit;
	uint32_t fence_after_render;
	uint32_t fence_after_dispatch;
	uint32_t fence_after_blit;
	uint32_t last_fence_id;
	uint8_t barrier_mode;
	bool has_work;
	bool has_non_empty_encoder;
	bool in_mesh_range;
	uint32_t as_geometries;
	bool has_as;
	bool committed;
	bool retired;
	bool failed;
	char why[192];

	// Most submissions need only one stream chunk, one inline chunk, and one event per direction.
	struct kosm_stream_chunk first_chunk;
	struct kosm_inline_rec first_inline;
	struct kosm_sync_rec first_wait, first_signal;
};

struct wm_kosm_enc {
	obj_handle_t cmdbuf_h;
	struct wm_kosm_cb *cb;
	uint8_t kind;		// 0 render, 1 blit, 2 compute
	bool concurrent;
	bool ended;
	bool failed;
	uint32_t width;
	uint32_t height;
	uint32_t op_count;
	uint32_t sub_ops;
	uint32_t gpu_ops;	// draws, dispatches, prepares, copies, fills, mipmaps, timestamps
	uint32_t multi_ops;	// prepares among them, which need no order
	bool compute_had_barrier;
	bool as_barrier;
	bool has_stage_work;
	bool has_clear_or_resolve;
	bool has_load_or_store;
	uint32_t waited_fence_id;
	uint32_t waited_fence_stages;
	uint32_t flushed_pending_stages;
	uint32_t flushed_pending_after;
	uint32_t flushed_fence_stages;
	uint32_t flushed_fence_after;
	bool promoted_fence;
	bool has_exact_use;
	bool has_write_vs;
	bool has_write_om;
	bool used_mesh_ops;
	uint32_t trailing_fence_id;
	uint32_t trailing_fence_stages;

	uint32_t rt_formats[KOSM_MAX_COLOR];
	uint64_t vs_base[KOSM_ARG_MAX_BUFFERS];
	uint64_t fs_base[KOSM_ARG_MAX_BUFFERS];
	uint64_t cs_base[KOSM_ARG_MAX_BUFFERS];
	uint64_t os_base[KOSM_ARG_MAX_BUFFERS];
	uint64_t ms_base[KOSM_ARG_MAX_BUFFERS];
	uint64_t vs_bound_gpu[KOSM_ARG_MAX_BUFFERS];
	uint64_t fs_bound_gpu[KOSM_ARG_MAX_BUFFERS];
	uint64_t cs_bound_gpu[KOSM_ARG_MAX_BUFFERS];
	uint64_t os_bound_gpu[KOSM_ARG_MAX_BUFFERS];
	uint64_t ms_bound_gpu[KOSM_ARG_MAX_BUFFERS];
	uint32_t vs_bound_valid;
	uint32_t fs_bound_valid;
	uint32_t cs_bound_valid;
	uint32_t os_bound_valid;
	uint32_t ms_bound_valid;
	uint32_t cur_addr_table;
	bool vs_dirty;
	bool fs_dirty;
	bool cs_dirty;
	bool os_dirty;
	bool ms_dirty;
	bool has_pipeline;
	bool multi_draw;	// the render pipeline takes S_MULTI_DRAW
	bool blending;
	bool persistent_compute;
	uint32_t bound_pso_id;
	uint32_t bound_ds_id;
	bool ds_valid;
	uint16_t local_threads[3];
	uint32_t fill_mode;
	bool fill_mode_valid;
	uint32_t cull_mode;
	uint32_t winding;
	uint32_t depth_clip;
	bool raster_valid;
	float depth_bias;
	float slope_scale;
	float depth_bias_clamp;
	bool depth_bias_valid;
	uint32_t stencil_ref;
	bool stencil_ref_valid;
	float blend_color[4];
	bool blend_color_valid;
	struct kosm_viewport viewports[KOSM_MAX_VIEWPORTS];
	uint32_t viewport_count;
	struct kosm_scissor scissors[KOSM_MAX_VIEWPORTS];
	uint32_t scissor_count;
	struct kosm_ref vis_base;
	bool has_vis;
};

void wm_kosm_fail_cb(struct wm_kosm_cb *cb, const char *why);
void wm_kosm_cb_note_surface(struct wm_kosm_cb *cb, uint64_t token, bool is_write);
uint64_t wm_kosm_tex_surface_token(obj_handle_t tex_h);
void *wm_kosm_stream_emit(struct wm_kosm_cb *cb, uint32_t bytes);

// Keep the zero fill next to the fixed-size record stores. This lets the
// compiler discard overwritten zeros while still clearing all wire padding.
// The regular emitter owns the first record, jumps and allocation failures.
static inline __attribute__((always_inline)) void *wm_kosm_stream_emit_fixed(struct wm_kosm_cb *cb, uint32_t bytes)
{
	if (cb && !cb->failed && cb->has_work && cb->chunk_count && !(bytes & 3u)) {
		struct kosm_stream_chunk *cur = &cb->chunks[cb->chunk_count - 1];

		if ((uint64_t)cur->used + bytes + sizeof(struct kosm_s_jump) <= cur->cap) {
			void *p = cur->va + cur->used;

			cur->used += bytes;
			memset(p, 0, bytes);
			return p;
		}
	}
	return wm_kosm_stream_emit(cb, bytes);
}

void wm_kosm_stream_emit_hdr(struct wm_kosm_cb *cb, uint32_t op, uint32_t arg);
void wm_kosm_stream_emit_obj(struct wm_kosm_cb *cb, uint32_t op, uint32_t id);
void wm_kosm_emit_barrier(struct wm_kosm_cb *cb, uint32_t arg, uint32_t after, uint32_t before);
enum wm_kosm_barrier_mode wm_kosm_pass_barriers_mode(void);
void wm_kosm_barrier_note_wait_fence(struct wm_kosm_enc *e, uint32_t fence_id, uint32_t stages);
void wm_kosm_barrier_before_update_fence(struct wm_kosm_enc *e, uint32_t fence_id);
void wm_kosm_barrier_note_update_fence(struct wm_kosm_enc *e, uint32_t fence_id, uint32_t stages);
void wm_kosm_barrier_before_op(struct wm_kosm_enc *e);
void wm_kosm_barrier_split_blit(struct wm_kosm_enc *e, bool for_resolve);
bool wm_kosm_buf_info(obj_handle_t buf_h, uint64_t offset, struct kosm_ref *ref_out,
		      uint64_t *gpu_out, uint64_t *avail_out, bool *was_fresh_out);
bool wm_kosm_pin_cb(obj_handle_t cb_h, struct wm_kosm_cb **cb_out);
bool wm_kosm_pin_enc(obj_handle_t enc_h, obj_handle_t *cb_h_out, struct wm_kosm_enc **enc_out);
bool wm_kosm_lookup_tex_meta(obj_handle_t tex_h, uint32_t *id_out, uint32_t *levels_out,
			     struct WMTTextureInfo *info_out);
bool wm_kosm_lookup_id_size(obj_handle_t h, enum kind kind, enum wm_kosm_subkind subkind,
			    uint32_t *id_out, uint64_t *size_out);
bool wm_kosm_lookup_render_pso(obj_handle_t pso_h, uint32_t *id_out, bool *blending_out,
			       bool *multi_draw_out);
bool wm_kosm_lookup_compute_pso(obj_handle_t pso_h, uint32_t *id_out, bool *persistent_out);
bool wm_kosm_alloc_inline_bytes(struct wm_kosm_cb *cb, const void *bytes, uint64_t length,
				uint64_t *gpu_out);
void *wm_kosm_alloc_geometry(struct wm_kosm_cb *cb, uint32_t length, struct kosm_ref *ref);
bool wm_kosm_alloc_temp_ref(struct wm_kosm_cb *cb, uint32_t length, struct kosm_ref *ref_out);
bool wm_kosm_emit_set_addr(struct wm_kosm_enc *e, uint32_t table, uint32_t slot, uint64_t addr);
void wm_kosm_emit_set_table(struct wm_kosm_enc *e, uint32_t op, uint32_t stages, uint32_t table);
void wm_kosm_emit_set_tex(struct wm_kosm_enc *e, uint32_t table, uint32_t idx, obj_handle_t tex_h);

#endif
