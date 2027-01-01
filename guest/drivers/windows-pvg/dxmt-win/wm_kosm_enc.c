// SPDX-License-Identifier: MIT
//
// Kosmodrom render, blit, and compute encoder command translation for winemetal.dll (Protocol 1.4).

#include "wm_kosm_enc_priv.h"

static bool warned_patch_drop;

static void note_enc_drop(const char *msg)
{
	if (lens_enabled(LENS_LIGHT))
		lens_fault(LENS_LEFT_OUT, msg, msg);
	if (!warned_patch_drop) {
		warned_patch_drop = true;
		pvg_log("kosm: %s", msg);
	}
}

// Draws left out because their pipeline could not be made. Direct3D 11 makes
// it at the draw and has no error to return for it, so the count is in the
// user-mode driver's frame statistics (RUXNUMD_FRAME_STATS).
static volatile LONG draws_left_out;

__declspec(dllexport) unsigned WINAPI RuxnDrawsLeftOut(void)
{
	return (unsigned)draws_left_out;
}

static bool no_pipeline(const struct wm_kosm_enc *e)
{
	if (e->has_pipeline)
		return false;
	LENS_FAULT(LENS_LEFT_OUT, "draw without a pipeline");
	if (InterlockedIncrement(&draws_left_out) == 1)
		pvg_log("kosm: a draw is left out, its pipeline was not made");
	return true;
}

static void flush_render_tables(struct wm_kosm_enc *e)
{
	if (e->vs_dirty) {
		wm_kosm_emit_set_table(e, KOSM_OP_S_RENDER_TABLE, KOSM_MTL_RENDER_VERTEX, wm_kosm_vs_table());
		e->vs_dirty = false;
	}
	if (e->fs_dirty) {
		wm_kosm_emit_set_table(e, KOSM_OP_S_RENDER_TABLE, KOSM_MTL_RENDER_FRAGMENT, wm_kosm_fs_table());
		e->fs_dirty = false;
	}
	if (e->os_dirty && wm_kosm_os_table()) {
		wm_kosm_emit_set_table(e, KOSM_OP_S_RENDER_TABLE, KOSM_MTL_RENDER_OBJECT, wm_kosm_os_table());
		e->os_dirty = false;
	}
	if (e->ms_dirty && wm_kosm_ms_table()) {
		wm_kosm_emit_set_table(e, KOSM_OP_S_RENDER_TABLE, KOSM_MTL_RENDER_MESH, wm_kosm_ms_table());
		e->ms_dirty = false;
	}
}

enum rstage { RS_VS = 0, RS_FS = 1, RS_OS = 2, RS_MS = 3 };

static uint32_t rstage_table(enum rstage st)
{
	switch (st) {
	case RS_VS: return wm_kosm_vs_table();
	case RS_FS: return wm_kosm_fs_table();
	case RS_OS: return wm_kosm_os_table();
	case RS_MS: return wm_kosm_ms_table();
	}
	return 0;
}

static uint64_t *rstage_bases(struct wm_kosm_enc *e, enum rstage st, bool **dirty_out)
{
	switch (st) {
	case RS_VS: *dirty_out = &e->vs_dirty; return e->vs_base;
	case RS_FS: *dirty_out = &e->fs_dirty; return e->fs_base;
	case RS_OS: *dirty_out = &e->os_dirty; return e->os_base;
	case RS_MS: *dirty_out = &e->ms_dirty; return e->ms_base;
	}
	return NULL;
}

static void set_render_stage_buf(struct wm_kosm_enc *e, enum rstage st, uint32_t idx,
				 obj_handle_t buf_h, uint64_t offset)
{
	uint32_t tbl = rstage_table(st);
	bool *dirty = NULL;
	uint64_t *bases = rstage_bases(e, st, &dirty);
	uint64_t gpu = 0;

	if (!tbl || !bases || idx >= KOSM_ARG_MAX_BUFFERS)
		return;
	if (buf_h && !wm_kosm_buf_info(buf_h, offset, NULL, &gpu, NULL, NULL))
		return;
	if (st == RS_OS || st == RS_MS)
		e->used_mesh_ops = true;
	// Explicitly unbind a previous buffer in the reused argument table.
	if (wm_kosm_emit_set_addr(e, tbl, idx, gpu))
		*dirty = true;
	bases[idx] = buf_h ? gpu - offset : 0;
}

static void set_render_stage_buf_off(struct wm_kosm_enc *e, enum rstage st, uint32_t idx, uint64_t offset)
{
	uint32_t tbl = rstage_table(st);
	bool *dirty = NULL;
	uint64_t *bases = rstage_bases(e, st, &dirty);

	if (!tbl || !bases || idx >= KOSM_ARG_MAX_BUFFERS || !bases[idx])
		return;
	if (st == RS_OS || st == RS_MS)
		e->used_mesh_ops = true;
	if (wm_kosm_emit_set_addr(e, tbl, idx, bases[idx] + offset))
		*dirty = true;
}

static uint32_t wmt_render_stages_to_mtl(uint32_t s)
{
	uint32_t out = 0;

	if (s & WMTRenderStageVertex)
		out |= KOSM_MTL_STAGE_VERTEX;
	if (s & WMTRenderStageFragment)
		out |= KOSM_MTL_STAGE_FRAGMENT;
	if (s & WMTRenderStageObject)
		out |= KOSM_MTL_STAGE_OBJECT;
	if (s & WMTRenderStageMesh)
		out |= KOSM_MTL_STAGE_MESH;
	return out ? out : (KOSM_MTL_STAGE_VERTEX | KOSM_MTL_STAGE_FRAGMENT);
}

static void emit_draw_mesh(struct wm_kosm_enc *e, const uint32_t grid[3],
			   const uint32_t object_tg[3], const uint32_t mesh_tg[3])
{
	if (!grid[0] || !grid[1] || !grid[2])
		return;
	e->used_mesh_ops = true;
	wm_kosm_barrier_before_op(e);
	flush_render_tables(e);
	struct kosm_s_draw_mesh *d = wm_kosm_stream_emit(e->cb, sizeof(*d));
	if (!d)
		return;
	d->hdr = KOSM_HDR(KOSM_OP_S_DRAW_MESH, KOSM_WORDS(*d), 0);
	memcpy(d->grid, grid, sizeof(d->grid));
	memcpy(d->object_tg, object_tg, sizeof(d->object_tg));
	memcpy(d->mesh_tg, mesh_tg, sizeof(d->mesh_tg));
	e->sub_ops++;
}

static void emit_draw_mesh_indirect(struct wm_kosm_enc *e, uint64_t ind_gpu,
				    const uint32_t object_tg[3], const uint32_t mesh_tg[3])
{
	e->used_mesh_ops = true;
	wm_kosm_barrier_before_op(e);
	flush_render_tables(e);
	struct kosm_s_draw_mesh_indirect *d = wm_kosm_stream_emit(e->cb, sizeof(*d));
	if (!d)
		return;
	d->hdr = KOSM_HDR(KOSM_OP_S_DRAW_MESH_INDIRECT, KOSM_WORDS(*d), 0);
	d->indirect = kosm_u64_make(ind_gpu);
	memcpy(d->object_tg, object_tg, sizeof(d->object_tg));
	memcpy(d->mesh_tg, mesh_tg, sizeof(d->mesh_tg));
	e->sub_ops++;
}

static void emit_stencil_ref(struct wm_kosm_enc *e, uint32_t v)
{
	if (!e->stencil_ref_valid) {
		e->stencil_ref_valid = true;
		e->stencil_ref = v;
		if (!v)
			return;
	} else if (e->stencil_ref == v) {
		return;
	} else {
		e->stencil_ref = v;
	}
	if (v <= 0xffu) {
		wm_kosm_stream_emit_hdr(e->cb, KOSM_OP_S_STENCIL_REF, v | (v << 8));
	} else {
		struct kosm_s_stencil_ref *sr = wm_kosm_stream_emit_fixed(e->cb, sizeof(*sr));
		if (sr) {
			sr->hdr = KOSM_HDR(KOSM_OP_S_STENCIL_REF, KOSM_WORDS(*sr), 0);
			sr->front = v;
			sr->back = v;
		}
	}
}

static void emit_blend_color(struct wm_kosm_enc *e, float r, float g, float b, float a)
{
	bool all_zero = (r == 0.0f && g == 0.0f && b == 0.0f && a == 0.0f);
	float vals[4] = {
		all_zero ? 0.0f : r,
		all_zero ? 0.0f : g,
		all_zero ? 0.0f : b,
		all_zero ? 0.0f : a,
	};

	if (!e->blend_color_valid) {
		e->blend_color_valid = true;
		memcpy(e->blend_color, vals, sizeof(vals));
		if (all_zero)
			return;
	} else if (memcmp(e->blend_color, vals, sizeof(vals)) == 0) {
		return;
	} else {
		memcpy(e->blend_color, vals, sizeof(vals));
	}
	struct kosm_s_blend_color *bc = wm_kosm_stream_emit_fixed(e->cb, sizeof(*bc));
	if (bc) {
		bc->hdr = KOSM_HDR(KOSM_OP_S_BLEND_COLOR, KOSM_WORDS(*bc), 0);
		bc->r = vals[0];
		bc->g = vals[1];
		bc->b = vals[2];
		bc->a = vals[3];
	}
}

static void handle_render_cmd(struct wm_kosm_enc *e, const struct wmtcmd_base *cmd)
{
	struct wm_kosm_cb *cb = e->cb;

	switch (cmd->type) {
	case WMTRenderCommandNop: {
		const struct wmtcmd_render_nop *c = (const void *)cmd;

		if (c->reserved[0] == 0x5245u)
			e->has_exact_use = true;
		break;
	}
	case WMTRenderCommandUseResource: {
		const struct wmtcmd_render_useresource *c = (const void *)cmd;
		uint64_t tok = wm_kosm_tex_surface_token(c->resource);

		if (c->usage & WMTResourceUsageWrite) {
			if (!c->stages) {
				e->has_write_vs = true;
				e->has_write_om = true;
			} else {
				if (c->stages & WMTRenderStageVertex)
					e->has_write_vs = true;
				if (c->stages & (WMTRenderStageObject | WMTRenderStageMesh))
					e->has_write_om = true;
			}
		}
		if (tok) {
			if (c->usage & WMTResourceUsageWrite)
				wm_kosm_cb_note_surface(cb, tok, true);
			if (c->usage & (WMTResourceUsageRead | WMTResourceUsageSample))
				wm_kosm_cb_note_surface(cb, tok, false);
		}
		break;
	}
	case WMTRenderCommandSetVertexBuffer:
	case WMTRenderCommandSetFragmentBuffer:
	case WMTRenderCommandSetObjectBuffer:
	case WMTRenderCommandSetMeshBuffer: {
		const struct wmtcmd_render_setbuffer *c = (const void *)cmd;
		enum rstage st = cmd->type == WMTRenderCommandSetVertexBuffer ? RS_VS
			       : cmd->type == WMTRenderCommandSetFragmentBuffer ? RS_FS
			       : cmd->type == WMTRenderCommandSetObjectBuffer ? RS_OS : RS_MS;
		set_render_stage_buf(e, st, c->index, c->buffer, c->offset);
		break;
	}
	case WMTRenderCommandSetFragmentBytes: {
		const struct wmtcmd_render_setbytes *c = (const void *)cmd;
		uint64_t gpu = 0;

		if (c->index >= KOSM_ARG_MAX_BUFFERS)
			break;
		if (!wm_kosm_alloc_inline_bytes(cb, c->bytes.ptr, c->length, &gpu))
			break;
		if (wm_kosm_emit_set_addr(e, wm_kosm_fs_table(), c->index, gpu))
			e->fs_dirty = true;
		e->fs_base[c->index] = gpu;
		break;
	}
	case WMTRenderCommandSetVertexBufferOffset:
	case WMTRenderCommandSetFragmentBufferOffset:
	case WMTRenderCommandSetObjectBufferOffset:
	case WMTRenderCommandSetMeshBufferOffset: {
		const struct wmtcmd_render_setbufferoffset *c = (const void *)cmd;
		enum rstage st = cmd->type == WMTRenderCommandSetVertexBufferOffset ? RS_VS
			       : cmd->type == WMTRenderCommandSetFragmentBufferOffset ? RS_FS
			       : cmd->type == WMTRenderCommandSetObjectBufferOffset ? RS_OS : RS_MS;
		set_render_stage_buf_off(e, st, c->index, c->offset);
		break;
	}
	case WMTRenderCommandSetFragmentTexture: {
		const struct wmtcmd_render_settexture *c = (const void *)cmd;
		wm_kosm_emit_set_tex(e, wm_kosm_fs_table(), c->index, c->texture);
		e->fs_dirty = true;
		break;
	}
	case WMTRenderCommandSetRasterizerState: {
		const struct wmtcmd_render_setrasterizerstate *c = (const void *)cmd;
		uint32_t fill = c->fill_mode != WMTTriangleFillModeFill ? 1u : 0u;
		uint32_t cull = c->cull_mode & 3u;
		uint32_t wind = c->winding & 1u;
		uint32_t clip = c->depth_clip_mode != WMTDepthClipModeClip ? 1u : 0u;
		bool db_zero = (c->depth_bias == 0.0f && c->scole_scale == 0.0f &&
				c->depth_bias_clamp == 0.0f);
		float db_vals[3] = {
			db_zero ? 0.0f : c->depth_bias,
			db_zero ? 0.0f : c->scole_scale,
			db_zero ? 0.0f : c->depth_bias_clamp,
		};

		if (!e->fill_mode_valid) {
			e->fill_mode_valid = true;
			e->fill_mode = fill;
			if (fill)
				wm_kosm_stream_emit_hdr(cb, KOSM_OP_S_FILL_MODE, fill);
		} else if (e->fill_mode != fill) {
			e->fill_mode = fill;
			wm_kosm_stream_emit_hdr(cb, KOSM_OP_S_FILL_MODE, fill);
		}
		if (!e->raster_valid) {
			e->raster_valid = true;
			e->cull_mode = cull;
			e->winding = wind;
			e->depth_clip = clip;
			if (cull || wind || clip)
				wm_kosm_stream_emit_hdr(cb, KOSM_OP_S_RASTER,
							KOSM_RASTER_ARG(cull, wind, clip));
		} else if (e->cull_mode != cull || e->winding != wind || e->depth_clip != clip) {
			e->cull_mode = cull;
			e->winding = wind;
			e->depth_clip = clip;
			wm_kosm_stream_emit_hdr(cb, KOSM_OP_S_RASTER,
						KOSM_RASTER_ARG(cull, wind, clip));
		}
		if (!e->depth_bias_valid) {
			e->depth_bias_valid = true;
			e->depth_bias = db_vals[0];
			e->slope_scale = db_vals[1];
			e->depth_bias_clamp = db_vals[2];
			if (!db_zero) {
				struct kosm_s_depth_bias *db = wm_kosm_stream_emit_fixed(cb, sizeof(*db));
				if (db) {
					db->hdr = KOSM_HDR(KOSM_OP_S_DEPTH_BIAS, KOSM_WORDS(*db), 0);
					db->bias = db_vals[0];
					db->slope_scale = db_vals[1];
					db->clamp = db_vals[2];
				}
			}
		} else if (memcmp(&e->depth_bias, &db_vals[0], 4) != 0 ||
			   memcmp(&e->slope_scale, &db_vals[1], 4) != 0 ||
			   memcmp(&e->depth_bias_clamp, &db_vals[2], 4) != 0) {
			e->depth_bias = db_vals[0];
			e->slope_scale = db_vals[1];
			e->depth_bias_clamp = db_vals[2];
			struct kosm_s_depth_bias *db = wm_kosm_stream_emit_fixed(cb, sizeof(*db));
			if (db) {
				db->hdr = KOSM_HDR(KOSM_OP_S_DEPTH_BIAS, KOSM_WORDS(*db), 0);
				db->bias = db_vals[0];
				db->slope_scale = db_vals[1];
				db->clamp = db_vals[2];
			}
		}
		break;
	}
	case WMTRenderCommandSetViewports:
	case WMTRenderCommandSetViewport: {
		uint32_t cnt = 1;
		const struct WMTViewport *vp;
		if (cmd->type == WMTRenderCommandSetViewports) {
			const struct wmtcmd_render_setviewports *c = (const void *)cmd;
			cnt = c->viewport_count ? (c->viewport_count > KOSM_MAX_VIEWPORTS ? KOSM_MAX_VIEWPORTS : c->viewport_count) : 0;
			vp = (const struct WMTViewport *)c->viewports.ptr;
		} else {
			const struct wmtcmd_render_setviewport *c = (const void *)cmd;
			vp = &c->viewport;
		}
		if (!cnt || !vp)
			break;
		struct kosm_viewport tmp[KOSM_MAX_VIEWPORTS];
		for (uint32_t i = 0; i < cnt; i++) {
			tmp[i].x = (float)vp[i].originX;
			tmp[i].y = (float)vp[i].originY;
			tmp[i].width = (float)vp[i].width;
			tmp[i].height = (float)vp[i].height;
			tmp[i].znear = (float)vp[i].znear;
			tmp[i].zfar = (float)vp[i].zfar;
		}
		if (cnt == e->viewport_count &&
		    memcmp(tmp, e->viewports, cnt * sizeof(tmp[0])) == 0)
			break;
		uint32_t *hdr = wm_kosm_stream_emit(cb, 4 + cnt * sizeof(struct kosm_viewport));
		if (!hdr)
			break;
		*hdr = KOSM_HDR(KOSM_OP_S_VIEWPORTS, 1 + cnt * KOSM_WORDS(struct kosm_viewport), cnt);
		memcpy(hdr + 1, tmp, cnt * sizeof(tmp[0]));
		memcpy(e->viewports, tmp, cnt * sizeof(tmp[0]));
		e->viewport_count = cnt;
		break;
	}
	case WMTRenderCommandSetScissorRects:
	case WMTRenderCommandSetScissorRect: {
		uint32_t cnt = 1;
		const struct WMTScissorRect *sr;
		if (cmd->type == WMTRenderCommandSetScissorRects) {
			const struct wmtcmd_render_setscissorrects *c = (const void *)cmd;
			cnt = c->rect_count ? (c->rect_count > KOSM_MAX_VIEWPORTS ? KOSM_MAX_VIEWPORTS : c->rect_count) : 0;
			sr = (const struct WMTScissorRect *)c->scissor_rects.ptr;
		} else {
			const struct wmtcmd_render_setscissorrect *c = (const void *)cmd;
			sr = &c->scissor_rect;
		}
		if (!cnt || !sr)
			break;
		struct kosm_scissor tmp[KOSM_MAX_VIEWPORTS];
		for (uint32_t i = 0; i < cnt; i++) {
			tmp[i].x = (uint32_t)sr[i].x;
			tmp[i].y = (uint32_t)sr[i].y;
			tmp[i].width = (uint32_t)sr[i].width;
			tmp[i].height = (uint32_t)sr[i].height;
		}
		if (cnt == e->scissor_count &&
		    memcmp(tmp, e->scissors, cnt * sizeof(tmp[0])) == 0)
			break;
		uint32_t *hdr = wm_kosm_stream_emit(cb, 4 + cnt * sizeof(struct kosm_scissor));
		if (!hdr)
			break;
		*hdr = KOSM_HDR(KOSM_OP_S_SCISSORS, 1 + cnt * KOSM_WORDS(struct kosm_scissor), cnt);
		memcpy(hdr + 1, tmp, cnt * sizeof(tmp[0]));
		memcpy(e->scissors, tmp, cnt * sizeof(tmp[0]));
		e->scissor_count = cnt;
		break;
	}
	case WMTRenderCommandSetPSO: {
		const struct wmtcmd_render_setpso *c = (const void *)cmd;
		uint32_t pid = 0;
		bool blending = false, multi_draw = false;
		// One that was not made: its draws are left out, not drawn with
		// the pipeline before it.
		if (!wm_kosm_lookup_render_pso(c->pso, &pid, &blending, &multi_draw)) {
			e->has_pipeline = false;
			e->bound_pso_id = 0;
			break;
		}
		if (e->has_pipeline && e->bound_pso_id == pid)
			break;
		wm_kosm_stream_emit_obj(cb, KOSM_OP_S_RENDER_PIPELINE, pid);
		e->has_pipeline = true;
		e->bound_pso_id = pid;
		e->blending = blending;
		e->multi_draw = multi_draw;
		break;
	}
	case WMTRenderCommandSetDSSO:
	case WMTRenderCommandSetDepthStencilState: {
		obj_handle_t h;
		uint32_t ds_id = 0;
		if (cmd->type == WMTRenderCommandSetDSSO) {
			const struct wmtcmd_render_setdsso *c = (const void *)cmd;
			h = c->dsso;
		} else {
			const struct wmtcmd_render_setdepthstencilstate *c = (const void *)cmd;
			h = c->depth_stencil_state;
		}
		if (wm_kosm_lookup_id_size(h, K_DEPTH_STENCIL, WK_DEPTH_STENCIL, &ds_id, NULL) &&
		    (!e->ds_valid || e->bound_ds_id != ds_id)) {
			wm_kosm_stream_emit_obj(cb, KOSM_OP_S_DEPTH_STENCIL, ds_id);
			e->ds_valid = true;
			e->bound_ds_id = ds_id;
		}
		break;
	}
	case WMTRenderCommandSetBlendFactorAndStencilRef:
	case WMTRenderCommandSetBlendFactor: {
		const struct wmtcmd_render_setblendcolor *c = (const void *)cmd;
		emit_blend_color(e, c->red, c->green, c->blue, c->alpha);
		if (cmd->type == WMTRenderCommandSetBlendFactorAndStencilRef)
			emit_stencil_ref(e, c->stencil_ref);
		break;
	}
	case WMTRenderCommandSetStencilRef: {
		const struct wmtcmd_render_setstencilref *c = (const void *)cmd;
		emit_stencil_ref(e, c->stencil_ref);
		break;
	}
	case WMTRenderCommandSetVisibilityMode: {
		const struct wmtcmd_render_setvisibilitymode *c = (const void *)cmd;
		struct kosm_s_visibility_mode *vm;
		if (!e->has_vis && c->mode != 0)
			break;
		vm = wm_kosm_stream_emit(cb, sizeof(*vm));
		if (!vm)
			break;
		vm->hdr = KOSM_HDR(KOSM_OP_S_VISIBILITY_MODE, KOSM_WORDS(*vm), c->mode & 3u);
		if (c->mode != 0) {
			vm->result.region = e->vis_base.region;
			vm->result.offset = e->vis_base.offset + (uint32_t)c->offset;
		}
		break;
	}
	case WMTRenderCommandDraw: {
		const struct wmtcmd_render_draw *c = (const void *)cmd;
		if (no_pipeline(e))
			break;
		wm_kosm_barrier_before_op(e);
		flush_render_tables(e);
		struct kosm_s_draw *d = wm_kosm_stream_emit_fixed(cb, sizeof(*d));
		if (!d)
			break;
		d->hdr = KOSM_HDR(KOSM_OP_S_DRAW, KOSM_WORDS(*d), KOSM_DRAW_ARG(c->primitive_type, 0, 0));
		d->vertex_start = (uint32_t)c->vertex_start;
		d->vertex_count = (uint32_t)c->vertex_count;
		d->instance_count = (uint32_t)c->instance_count;
		d->base_instance = (uint32_t)c->base_instance;
		e->sub_ops++;
		break;
	}
	case WMTRenderCommandDrawIndexed: {
		const struct wmtcmd_render_draw_indexed *c = (const void *)cmd;
		uint64_t idx_gpu = 0, idx_avail = 0;
		if (no_pipeline(e) || !wm_kosm_buf_info(c->index_buffer, c->index_buffer_offset,
						 NULL, &idx_gpu, &idx_avail, NULL))
			break;
		wm_kosm_barrier_before_op(e);
		flush_render_tables(e);
		struct kosm_s_draw_indexed *d = wm_kosm_stream_emit_fixed(cb, sizeof(*d));
		if (!d)
			break;
		d->hdr = KOSM_HDR(KOSM_OP_S_DRAW_INDEXED, KOSM_WORDS(*d),
				  KOSM_DRAW_ARG(c->primitive_type, c->index_type & 1u, 0));
		d->index_count = (uint32_t)c->index_count;
		d->instance_count = (uint32_t)c->instance_count;
		d->base_vertex = (int32_t)c->base_vertex;
		d->base_instance = (uint32_t)c->base_instance;
		d->index_address = kosm_u64_make(idx_gpu);
		d->index_length = kosm_u64_make(idx_avail);
		e->sub_ops++;
		break;
	}
	case WMTRenderCommandDrawIndirect: {
		const struct wmtcmd_render_draw_indirect *c = (const void *)cmd;
		uint64_t ind_gpu = 0;
		if (no_pipeline(e) || !wm_kosm_buf_info(c->indirect_args_buffer, c->indirect_args_offset,
						 NULL, &ind_gpu, NULL, NULL))
			break;
		wm_kosm_barrier_before_op(e);
		flush_render_tables(e);
		struct kosm_s_indirect *d = wm_kosm_stream_emit_fixed(cb, sizeof(*d));
		if (!d)
			break;
		d->hdr = KOSM_HDR(KOSM_OP_S_DRAW_INDIRECT, KOSM_WORDS(*d), c->primitive_type & 7u);
		d->indirect = kosm_u64_make(ind_gpu);
		e->sub_ops++;
		break;
	}
	case WMTRenderCommandDrawIndexedIndirect: {
		const struct wmtcmd_render_draw_indexed_indirect *c = (const void *)cmd;
		uint64_t idx_gpu = 0, idx_avail = 0, ind_gpu = 0;
		if (no_pipeline(e) ||
		    !wm_kosm_buf_info(c->index_buffer, c->index_buffer_offset, NULL, &idx_gpu, &idx_avail, NULL) ||
		    !wm_kosm_buf_info(c->indirect_args_buffer, c->indirect_args_offset, NULL, &ind_gpu, NULL, NULL))
			break;
		wm_kosm_barrier_before_op(e);
		flush_render_tables(e);
		struct kosm_s_draw_indexed_indirect *d = wm_kosm_stream_emit_fixed(cb, sizeof(*d));
		if (!d)
			break;
		d->hdr = KOSM_HDR(KOSM_OP_S_DRAW_INDEXED_INDIRECT, KOSM_WORDS(*d),
				  KOSM_DRAW_ARG(c->primitive_type, c->index_type & 1u, 0));
		d->index_address = kosm_u64_make(idx_gpu);
		d->index_length = kosm_u64_make(idx_avail);
		d->indirect = kosm_u64_make(ind_gpu);
		e->sub_ops++;
		break;
	}
	case WMTRenderCommandMultiDraw: {
		const struct wmtcmd_render_multi_draw *c = (const void *)cmd;
		// One that was not prepared, or another pipeline, ends the context.
		if (c->slot >= KOSM_MULTI_SLOTS || !cb->multi_waiting || !cb->multi_waiting[c->slot])
			break;
		if (no_pipeline(e) || !e->multi_draw) {
			note_enc_drop("dropped indirect draws: the pipeline was not made for them");
			break;
		}
		wm_kosm_barrier_before_op(e);
		flush_render_tables(e);
		wm_kosm_stream_emit_hdr(cb, KOSM_OP_S_MULTI_DRAW, c->slot);
		cb->multi_total -= cb->multi_waiting[c->slot];
		cb->multi_waiting[c->slot] = 0;
		e->sub_ops++;
		break;
	}
	case WMTRenderCommandMemoryBarrier: {
		const struct wmtcmd_render_memory_barrier *c = (const void *)cmd;
		wm_kosm_emit_barrier(cb, KOSM_BARRIER_ENCODER_STAGES,
			     wmt_render_stages_to_mtl(c->stages_after),
			     wmt_render_stages_to_mtl(c->stages_before));
		break;
	}
	case WMTRenderCommandUpdateFence:
	case WMTRenderCommandWaitForFence: {
		const struct wmtcmd_render_fence_op *c = (const void *)cmd;
		uint32_t fid = 0;
		if (!wm_kosm_lookup_id_size(c->fence, K_FENCE, WK_FENCE, &fid, NULL))
			break;
		uint32_t st = wmt_render_stages_to_mtl(c->stages);
		bool is_update = (cmd->type == WMTRenderCommandUpdateFence);
		if (is_update)
			wm_kosm_barrier_before_update_fence(e, fid);
		struct kosm_s_fence *r = wm_kosm_stream_emit(cb, sizeof(*r));
		if (!r)
			break;
		r->hdr = KOSM_HDR(is_update ? KOSM_OP_S_FENCE_UPDATE : KOSM_OP_S_FENCE_WAIT,
				  KOSM_WORDS(*r), 0);
		r->fence = fid;
		r->stages = st;
		if (is_update)
			wm_kosm_barrier_note_update_fence(e, fid, st);
		else
			wm_kosm_barrier_note_wait_fence(e, fid, st);
		break;
	}
	case WMTRenderCommandDrawMeshThreadgroups: {
		const struct wmtcmd_render_draw_meshthreadgroups *c = (const void *)cmd;
		if (no_pipeline(e))
			break;
		uint32_t grid[3] = { (uint32_t)c->threadgroup_per_grid.width,
				     (uint32_t)c->threadgroup_per_grid.height,
				     (uint32_t)c->threadgroup_per_grid.depth };
		uint32_t otg[3] = { (uint32_t)c->object_threadgroup_size.width,
				    (uint32_t)c->object_threadgroup_size.height,
				    (uint32_t)c->object_threadgroup_size.depth };
		uint32_t mtg[3] = { (uint32_t)c->mesh_threadgroup_size.width,
				    (uint32_t)c->mesh_threadgroup_size.height,
				    (uint32_t)c->mesh_threadgroup_size.depth };
		emit_draw_mesh(e, grid, otg, mtg);
		break;
	}
	case WMTRenderCommandDrawMeshThreadgroupsIndirect: {
		const struct wmtcmd_render_draw_meshthreadgroups_indirect *c = (const void *)cmd;
		uint64_t ind_gpu = 0;
		if (no_pipeline(e) ||
		    !wm_kosm_buf_info(c->indirect_args_buffer, c->indirect_args_offset, NULL, &ind_gpu, NULL, NULL))
			break;
		uint32_t otg[3] = { (uint32_t)c->object_threadgroup_size.width,
				    (uint32_t)c->object_threadgroup_size.height,
				    (uint32_t)c->object_threadgroup_size.depth };
		uint32_t mtg[3] = { (uint32_t)c->mesh_threadgroup_size.width,
				    (uint32_t)c->mesh_threadgroup_size.height,
				    (uint32_t)c->mesh_threadgroup_size.depth };
		emit_draw_mesh_indirect(e, ind_gpu, otg, mtg);
		break;
	}
	case WMTRenderCommandDXMTTessellationMeshDraw:
	case WMTRenderCommandDXMTTessellationMeshDrawIndexed: {
		if (no_pipeline(e))
			break;
		uint32_t grid[3], otg[3], mtg[3] = { 32u, 1u, 1u };
		if (cmd->type == WMTRenderCommandDXMTTessellationMeshDrawIndexed) {
			const struct wmtcmd_render_dxmt_tessellation_mesh_draw_indexed *c = (const void *)cmd;
			set_render_stage_buf(e, RS_OS, SM50_BINDING_INDEX_INDEX_BUFFER,
					     c->index_buffer, c->index_buffer_offset);
			set_render_stage_buf_off(e, RS_OS, SM50_BINDING_INDEX_DRAW_ARGUMENTS,
						 c->draw_arguments_offset);
			grid[0] = c->patch_per_mesh_instance; grid[1] = c->instance_count; grid[2] = 1u;
			otg[0] = c->threads_per_patch; otg[1] = c->patch_per_group; otg[2] = 1u;
		} else {
			const struct wmtcmd_render_dxmt_tessellation_mesh_draw *c = (const void *)cmd;
			set_render_stage_buf_off(e, RS_OS, SM50_BINDING_INDEX_DRAW_ARGUMENTS,
						 c->draw_arguments_offset);
			grid[0] = c->patch_per_mesh_instance; grid[1] = c->instance_count; grid[2] = 1u;
			otg[0] = c->threads_per_patch; otg[1] = c->patch_per_group; otg[2] = 1u;
		}
		emit_draw_mesh(e, grid, otg, mtg);
		break;
	}
	case WMTRenderCommandDXMTTessellationMeshDrawIndirect:
	case WMTRenderCommandDXMTTessellationMeshDrawIndexedIndirect: {
		uint64_t disp_gpu = 0;
		obj_handle_t imm_buf = 0;
		uint32_t otg[3], mtg[3] = { 32u, 1u, 1u };
		if (no_pipeline(e))
			break;
		if (cmd->type == WMTRenderCommandDXMTTessellationMeshDrawIndexedIndirect) {
			const struct wmtcmd_render_dxmt_tessellation_mesh_draw_indexed_indirect *c = (const void *)cmd;
			if (!wm_kosm_buf_info(c->dispatch_args_buffer, c->dispatch_args_offset, NULL, &disp_gpu, NULL, NULL))
				break;
			set_render_stage_buf(e, RS_OS, SM50_BINDING_INDEX_INDEX_BUFFER,
					     c->index_buffer, c->index_buffer_offset);
			set_render_stage_buf(e, RS_OS, SM50_BINDING_INDEX_INDIRECT_ARGUMENTS,
					     c->indirect_args_buffer, c->indirect_args_offset);
			otg[0] = c->threads_per_patch; otg[1] = c->patch_per_group; otg[2] = 1u;
			imm_buf = c->imm_draw_arguments;
		} else {
			const struct wmtcmd_render_dxmt_tessellation_mesh_draw_indirect *c = (const void *)cmd;
			if (!wm_kosm_buf_info(c->dispatch_args_buffer, c->dispatch_args_offset, NULL, &disp_gpu, NULL, NULL))
				break;
			set_render_stage_buf(e, RS_OS, SM50_BINDING_INDEX_INDIRECT_ARGUMENTS,
					     c->indirect_args_buffer, c->indirect_args_offset);
			otg[0] = c->threads_per_patch; otg[1] = c->patch_per_group; otg[2] = 1u;
			imm_buf = c->imm_draw_arguments;
		}
		emit_draw_mesh_indirect(e, disp_gpu, otg, mtg);
		if (imm_buf)
			set_render_stage_buf(e, RS_OS, SM50_BINDING_INDEX_DRAW_ARGUMENTS, imm_buf, 0);
		break;
	}
	case WMTRenderCommandWriteTimestamp: {
		const struct wmtcmd_render_writetimestamp *c = (const void *)cmd;
		uint32_t ch_id = 0;
		uint64_t ch_size = 0;
		if (!wm_kosm_lookup_id_size(c->heap, K_COUNTER_HEAP, WK_COUNTER_HEAP, &ch_id, &ch_size) ||
		    c->index >= ch_size)
			break;
		wm_kosm_barrier_before_op(e);
		struct kosm_s_timestamp *ts = wm_kosm_stream_emit(cb, sizeof(*ts));
		if (!ts)
			break;
		uint32_t st = KOSM_MTL_STAGE_VERTEX | KOSM_MTL_STAGE_FRAGMENT |
			      KOSM_MTL_STAGE_OBJECT | KOSM_MTL_STAGE_MESH;
		ts->hdr = KOSM_HDR(KOSM_OP_S_RENDER_TIMESTAMP, KOSM_WORDS(*ts), (1u << 8) | st);
		ts->heap = ch_id;
		ts->index = c->index;
		e->sub_ops++;
		break;
	}
	case WMTRenderCommandSetTessellationFactorBuffer:
		note_enc_drop("dropped tessellation factors: Metal 4 has no command for them");
		break;
	case WMTRenderCommandDrawPatches:
	case WMTRenderCommandDrawPatchesIndirect:
		note_enc_drop("dropped draw of patches: Metal 4 has no command for it");
		break;
	case WMTRenderCommandDXMTGeometryDraw:
	case WMTRenderCommandDXMTGeometryDrawIndexed:
	case WMTRenderCommandDXMTGeometryDrawIndirect:
	case WMTRenderCommandDXMTGeometryDrawIndexedIndirect:
		note_enc_drop("dropped draw with a geometry shader: not done on Metal 4");
		break;
	default:
		wm_kosm_fail_cb(cb, "unsupported render command");
		break;
	}
}

void wm_kosm_encode_render(obj_handle_t encoder, const struct wmtcmd_base *cmd_head)
{
	obj_handle_t cb_h = 0;
	struct wm_kosm_enc *e = NULL;

	if (!wm_kosm_pin_enc(encoder, &cb_h, &e))
		return;
	EnterCriticalSection(&e->cb->cb_lock);
	if (!e->ended && e->kind == 0) {
		for (; cmd_head && !e->cb->failed; cmd_head = (const struct wmtcmd_base *)cmd_head->next.ptr)
			handle_render_cmd(e, cmd_head);
	}
	LeaveCriticalSection(&e->cb->cb_lock);
	NSObject_release(cb_h);
	NSObject_release(encoder);
}

