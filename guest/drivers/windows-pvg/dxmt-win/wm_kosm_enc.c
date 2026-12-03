// SPDX-License-Identifier: MIT
//
// Kosmodrom render, blit, and compute encoder command translation for winemetal.dll (Protocol 1.4).

#include "wm_kosm_enc_priv.h"

static bool warned_patch_drop;

static void note_enc_drop(const char *msg)
{
	if (!warned_patch_drop) {
		warned_patch_drop = true;
		pvg_log("kosm: %s", msg);
	}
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
}

static void flush_compute_table(struct wm_kosm_enc *e)
{
	if (e->cs_dirty) {
		wm_kosm_emit_set_table(e, KOSM_OP_S_COMPUTE_TABLE, 0, wm_kosm_cs_table());
		e->cs_dirty = false;
	}
}

static void set_render_buf(struct wm_kosm_enc *e, bool frag, uint32_t idx,
			   obj_handle_t buf_h, uint64_t offset)
{
	uint64_t gpu = 0;

	if (!buf_h || idx >= KOSM_ARG_MAX_BUFFERS)
		return;
	if (!wm_kosm_buf_info(buf_h, offset, NULL, &gpu, NULL, NULL))
		return;
	wm_kosm_emit_set_addr(e, frag ? wm_kosm_fs_table() : wm_kosm_vs_table(), idx, gpu);
	if (frag) {
		e->fs_base[idx] = gpu - offset;
		e->fs_dirty = true;
	} else {
		e->vs_base[idx] = gpu - offset;
		e->vs_dirty = true;
	}
}

static void set_render_buf_off(struct wm_kosm_enc *e, bool frag, uint32_t idx, uint64_t offset)
{
	if (idx >= KOSM_ARG_MAX_BUFFERS)
		return;
	uint64_t base = frag ? e->fs_base[idx] : e->vs_base[idx];

	if (!base)
		return;
	wm_kosm_emit_set_addr(e, frag ? wm_kosm_fs_table() : wm_kosm_vs_table(), idx, base + offset);
	if (frag)
		e->fs_dirty = true;
	else
		e->vs_dirty = true;
}

static uint32_t wmt_render_stages_to_mtl(uint32_t s)
{
	uint32_t out = 0;

	if (s & WMTRenderStageVertex)
		out |= KOSM_MTL_STAGE_VERTEX;
	if (s & WMTRenderStageFragment)
		out |= KOSM_MTL_STAGE_FRAGMENT;
	return out ? out : (KOSM_MTL_STAGE_VERTEX | KOSM_MTL_STAGE_FRAGMENT);
}

static void handle_render_cmd(struct wm_kosm_enc *e, const struct wmtcmd_base *cmd)
{
	struct wm_kosm_cb *cb = e->cb;

	switch (cmd->type) {
	case WMTRenderCommandNop:
	case WMTRenderCommandUseResource:
		break;
	case WMTRenderCommandSetVertexBuffer:
	case WMTRenderCommandSetFragmentBuffer: {
		const struct wmtcmd_render_setbuffer *c = (const void *)cmd;
		set_render_buf(e, cmd->type == WMTRenderCommandSetFragmentBuffer,
			       c->index, c->buffer, c->offset);
		break;
	}
	case WMTRenderCommandSetFragmentBytes: {
		const struct wmtcmd_render_setbytes *c = (const void *)cmd;
		uint64_t gpu = 0;

		if (c->index >= KOSM_ARG_MAX_BUFFERS)
			break;
		if (!wm_kosm_alloc_inline_bytes(cb, c->bytes.ptr, c->length, &gpu))
			break;
		wm_kosm_emit_set_addr(e, wm_kosm_fs_table(), c->index, gpu);
		e->fs_base[c->index] = gpu;
		e->fs_dirty = true;
		break;
	}
	case WMTRenderCommandSetVertexBufferOffset:
	case WMTRenderCommandSetFragmentBufferOffset: {
		const struct wmtcmd_render_setbufferoffset *c = (const void *)cmd;
		set_render_buf_off(e, cmd->type == WMTRenderCommandSetFragmentBufferOffset,
				   c->index, c->offset);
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
		uint32_t clip = c->depth_clip_mode != WMTDepthClipModeClip ? 1u : 0u;

		wm_kosm_stream_emit_hdr(cb, KOSM_OP_S_FILL_MODE, fill);
		e->cull_mode = c->cull_mode & 3u;
		e->winding = c->winding & 1u;
		e->depth_clip = clip;
		wm_kosm_stream_emit_hdr(cb, KOSM_OP_S_RASTER,
				KOSM_RASTER_ARG(e->cull_mode, e->winding, e->depth_clip));
		if (c->depth_bias != 0.0f || c->scole_scale != 0.0f || c->depth_bias_clamp != 0.0f) {
			struct kosm_s_depth_bias *db = wm_kosm_stream_emit(cb, sizeof(*db));
			if (db) {
				db->hdr = KOSM_HDR(KOSM_OP_S_DEPTH_BIAS, KOSM_WORDS(*db), 0);
				db->bias = c->depth_bias;
				db->slope_scale = c->scole_scale;
				db->clamp = c->depth_bias_clamp;
			}
		} else {
			struct kosm_s_depth_bias *db = wm_kosm_stream_emit(cb, sizeof(*db));
			if (db)
				db->hdr = KOSM_HDR(KOSM_OP_S_DEPTH_BIAS, KOSM_WORDS(*db), 0);
		}
		break;
	}
	case WMTRenderCommandSetViewports:
	case WMTRenderCommandSetViewport: {
		uint32_t cnt = 1;
		const struct WMTViewport *vp;
		if (cmd->type == WMTRenderCommandSetViewports) {
			const struct wmtcmd_render_setviewports *c = (const void *)cmd;
			cnt = c->viewport_count ? (c->viewport_count > 16 ? 16 : c->viewport_count) : 0;
			vp = (const struct WMTViewport *)c->viewports.ptr;
		} else {
			const struct wmtcmd_render_setviewport *c = (const void *)cmd;
			vp = &c->viewport;
		}
		if (!cnt || !vp)
			break;
		uint32_t *hdr = wm_kosm_stream_emit(cb, 4 + cnt * sizeof(struct kosm_viewport));
		if (!hdr)
			break;
		*hdr = KOSM_HDR(KOSM_OP_S_VIEWPORTS, 1 + cnt * KOSM_WORDS(struct kosm_viewport), cnt);
		struct kosm_viewport *out = (struct kosm_viewport *)(hdr + 1);
		for (uint32_t i = 0; i < cnt; i++) {
			out[i].x = (float)vp[i].originX;
			out[i].y = (float)vp[i].originY;
			out[i].width = (float)vp[i].width;
			out[i].height = (float)vp[i].height;
			out[i].znear = (float)vp[i].znear;
			out[i].zfar = (float)vp[i].zfar;
		}
		break;
	}
	case WMTRenderCommandSetScissorRects:
	case WMTRenderCommandSetScissorRect: {
		uint32_t cnt = 1;
		const struct WMTScissorRect *sr;
		if (cmd->type == WMTRenderCommandSetScissorRects) {
			const struct wmtcmd_render_setscissorrects *c = (const void *)cmd;
			cnt = c->rect_count ? (c->rect_count > 16 ? 16 : c->rect_count) : 0;
			sr = (const struct WMTScissorRect *)c->scissor_rects.ptr;
		} else {
			const struct wmtcmd_render_setscissorrect *c = (const void *)cmd;
			sr = &c->scissor_rect;
		}
		if (!cnt || !sr)
			break;
		uint32_t *hdr = wm_kosm_stream_emit(cb, 4 + cnt * sizeof(struct kosm_scissor));
		if (!hdr)
			break;
		*hdr = KOSM_HDR(KOSM_OP_S_SCISSORS, 1 + cnt * KOSM_WORDS(struct kosm_scissor), cnt);
		struct kosm_scissor *out = (struct kosm_scissor *)(hdr + 1);
		for (uint32_t i = 0; i < cnt; i++) {
			out[i].x = (uint32_t)sr[i].x;
			out[i].y = (uint32_t)sr[i].y;
			out[i].width = (uint32_t)sr[i].width;
			out[i].height = (uint32_t)sr[i].height;
		}
		break;
	}
	case WMTRenderCommandSetPSO: {
		const struct wmtcmd_render_setpso *c = (const void *)cmd;
		struct object *p = get(c->pso, K_RENDER_PIPELINE);
		if (!p || p->u.kosm.subkind != WK_RENDER_PIPELINE)
			break;
		wm_kosm_stream_emit_obj(cb, KOSM_OP_S_RENDER_PIPELINE, p->u.kosm.id);
		e->has_pipeline = true;
		e->blending = p->u.kosm.blending;
		break;
	}
	case WMTRenderCommandSetDSSO:
	case WMTRenderCommandSetDepthStencilState: {
		obj_handle_t h;
		if (cmd->type == WMTRenderCommandSetDSSO) {
			const struct wmtcmd_render_setdsso *c = (const void *)cmd;
			h = c->dsso;
		} else {
			const struct wmtcmd_render_setdepthstencilstate *c = (const void *)cmd;
			h = c->depth_stencil_state;
		}
		struct object *d = get(h, K_DEPTH_STENCIL);
		if (d && d->u.kosm.subkind == WK_DEPTH_STENCIL)
			wm_kosm_stream_emit_obj(cb, KOSM_OP_S_DEPTH_STENCIL, d->u.kosm.id);
		break;
	}
	case WMTRenderCommandSetBlendFactorAndStencilRef:
	case WMTRenderCommandSetBlendFactor: {
		const struct wmtcmd_render_setblendcolor *c = (const void *)cmd;
		struct kosm_s_blend_color *bc = wm_kosm_stream_emit(cb, sizeof(*bc));
		if (bc) {
			bc->hdr = KOSM_HDR(KOSM_OP_S_BLEND_COLOR, KOSM_WORDS(*bc), 0);
			bc->r = c->red;
			bc->g = c->green;
			bc->b = c->blue;
			bc->a = c->alpha;
		}
		if (cmd->type == WMTRenderCommandSetBlendFactorAndStencilRef) {
			uint32_t v = c->stencil_ref;
			if (v <= 0xffu) {
				wm_kosm_stream_emit_hdr(cb, KOSM_OP_S_STENCIL_REF, v | (v << 8));
			} else {
				struct kosm_s_stencil_ref *sr = wm_kosm_stream_emit(cb, sizeof(*sr));
				if (sr) {
					sr->hdr = KOSM_HDR(KOSM_OP_S_STENCIL_REF, KOSM_WORDS(*sr), 0);
					sr->front = v;
					sr->back = v;
				}
			}
		}
		break;
	}
	case WMTRenderCommandSetStencilRef: {
		const struct wmtcmd_render_setstencilref *c = (const void *)cmd;
		uint32_t v = c->stencil_ref;
		if (v <= 0xffu) {
			wm_kosm_stream_emit_hdr(cb, KOSM_OP_S_STENCIL_REF, v | (v << 8));
		} else {
			struct kosm_s_stencil_ref *sr = wm_kosm_stream_emit(cb, sizeof(*sr));
			if (sr) {
				sr->hdr = KOSM_HDR(KOSM_OP_S_STENCIL_REF, KOSM_WORDS(*sr), 0);
				sr->front = v;
				sr->back = v;
			}
		}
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
		if (!e->has_pipeline)
			break;
		flush_render_tables(e);
		struct kosm_s_draw *d = wm_kosm_stream_emit(cb, sizeof(*d));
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
		if (!e->has_pipeline || !wm_kosm_buf_info(c->index_buffer, c->index_buffer_offset,
						 NULL, &idx_gpu, &idx_avail, NULL))
			break;
		flush_render_tables(e);
		struct kosm_s_draw_indexed *d = wm_kosm_stream_emit(cb, sizeof(*d));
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
		if (!e->has_pipeline || !wm_kosm_buf_info(c->indirect_args_buffer, c->indirect_args_offset,
						 NULL, &ind_gpu, NULL, NULL))
			break;
		flush_render_tables(e);
		struct kosm_s_indirect *d = wm_kosm_stream_emit(cb, sizeof(*d));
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
		if (!e->has_pipeline ||
		    !wm_kosm_buf_info(c->index_buffer, c->index_buffer_offset, NULL, &idx_gpu, &idx_avail, NULL) ||
		    !wm_kosm_buf_info(c->indirect_args_buffer, c->indirect_args_offset, NULL, &ind_gpu, NULL, NULL))
			break;
		flush_render_tables(e);
		struct kosm_s_draw_indexed_indirect *d = wm_kosm_stream_emit(cb, sizeof(*d));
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
		struct object *f = get(c->fence, K_FENCE);
		if (!f || f->u.kosm.subkind != WK_FENCE)
			break;
		struct kosm_s_fence *r = wm_kosm_stream_emit(cb, sizeof(*r));
		if (!r)
			break;
		r->hdr = KOSM_HDR(cmd->type == WMTRenderCommandUpdateFence ?
				  KOSM_OP_S_FENCE_UPDATE : KOSM_OP_S_FENCE_WAIT,
				  KOSM_WORDS(*r), 0);
		r->fence = f->u.kosm.id;
		r->stages = wmt_render_stages_to_mtl(c->stages);
		break;
	}
	case WMTRenderCommandSetMeshBuffer:
	case WMTRenderCommandSetMeshBufferOffset:
	case WMTRenderCommandSetObjectBuffer:
	case WMTRenderCommandSetObjectBufferOffset:
	case WMTRenderCommandDrawMeshThreadgroups:
	case WMTRenderCommandDrawMeshThreadgroupsIndirect:
	case WMTRenderCommandDXMTGeometryDraw:
	case WMTRenderCommandDXMTGeometryDrawIndexed:
	case WMTRenderCommandDXMTGeometryDrawIndirect:
	case WMTRenderCommandDXMTGeometryDrawIndexedIndirect:
	case WMTRenderCommandDXMTTessellationMeshDraw:
	case WMTRenderCommandDXMTTessellationMeshDrawIndexed:
	case WMTRenderCommandDXMTTessellationMeshDrawIndirect:
	case WMTRenderCommandDXMTTessellationMeshDrawIndexedIndirect:
		note_enc_drop("dropped tessellation/mesh/geometry command on Metal 4");
		break;
	default:
		wm_kosm_fail_cb(cb, "unsupported render command");
		break;
	}
}

static void emit_copy_buf_tex(struct wm_kosm_enc *e, uint32_t op, uint32_t opt,
			      struct kosm_ref bref, uint32_t stride, uint32_t img_bytes,
			      uint32_t tex_id, uint32_t slice, uint32_t level,
			      const uint32_t org[3], const uint32_t sz[3])
{
	struct kosm_s_copy_buffer_texture *cp = wm_kosm_stream_emit(e->cb, sizeof(*cp));

	if (!cp)
		return;
	cp->hdr = KOSM_HDR(op, KOSM_WORDS(*cp), opt & 7u);
	cp->buffer = bref;
	cp->stride = stride;
	cp->image_2d_bytes = sz[2] > 1 ? img_bytes : 0u;
	cp->texture = tex_id;
	cp->slice = (uint16_t)slice;
	cp->level = (uint16_t)level;
	cp->origin[0] = org[0];
	cp->origin[1] = org[1];
	cp->origin[2] = org[2];
	cp->size[0] = sz[0];
	cp->size[1] = sz[1];
	cp->size[2] = sz[2];
	e->sub_ops++;
}

static void handle_blit_cmd(struct wm_kosm_enc *e, const struct wmtcmd_base *cmd)
{
	struct wm_kosm_cb *cb = e->cb;

	if (cmd->type == WMTBlitCommandNop)
		return;
	if (e->sub_ops > 0 && cmd->type != WMTBlitCommandWaitForFence &&
	    cmd->type != WMTBlitCommandUpdateFence)
		wm_kosm_emit_barrier(cb, KOSM_BARRIER_ENCODER_STAGES, KOSM_MTL_STAGE_BLIT, KOSM_MTL_STAGE_BLIT);

	switch (cmd->type) {
	case WMTBlitCommandCopyFromBufferToBuffer: {
		const struct wmtcmd_blit_copy_from_buffer_to_buffer *c = (const void *)cmd;
		struct kosm_s_copy_buffer *cp;
		struct kosm_ref sref = {0}, dref = {0};
		if (!wm_kosm_buf_info(c->src, c->src_offset, &sref, NULL, NULL, NULL) ||
		    !wm_kosm_buf_info(c->dst, c->dst_offset, &dref, NULL, NULL, NULL))
			break;
		cp = wm_kosm_stream_emit(cb, sizeof(*cp));
		if (!cp)
			break;
		cp->hdr = KOSM_HDR(KOSM_OP_S_COPY_BUFFER, KOSM_WORDS(*cp), 0);
		cp->src = sref;
		cp->dst = dref;
		cp->size = (uint32_t)c->copy_length;
		e->sub_ops++;
		break;
	}
	case WMTBlitCommandFillBuffer: {
		const struct wmtcmd_blit_fillbuffer *c = (const void *)cmd;
		struct kosm_ref dref = {0};
		struct wm_kosm_obj *bo = NULL;
		if (!wm_kosm_buf_info(c->buffer, c->offset, &dref, NULL, NULL, &bo))
			break;
		if (c->value == 0 && bo->fresh)
			break;
		struct kosm_s_fill_buffer *fb = wm_kosm_stream_emit(cb, sizeof(*fb));
		if (!fb)
			break;
		fb->hdr = KOSM_HDR(KOSM_OP_S_FILL_BUFFER, KOSM_WORDS(*fb), c->value & 0xffu);
		fb->dst = dref;
		fb->length = (uint32_t)c->length;
		e->sub_ops++;
		break;
	}
	case WMTBlitCommandCopyFromBufferToTexture:
	case WMTBlitCommandCopyFromBufferToTextureWithBlitOption:
	case WMTBlitCommandCopyFromTextureToBuffer:
	case WMTBlitCommandCopyFromTextureToBufferWithBlitOption: {
		bool to_tex = (cmd->type == WMTBlitCommandCopyFromBufferToTexture ||
			       cmd->type == WMTBlitCommandCopyFromBufferToTextureWithBlitOption);
		obj_handle_t buf_h, tex_h;
		uint64_t boff, bpr, bpi;
		uint32_t lvl, slice, opt = 0;
		struct WMTOrigin org;
		struct WMTSize sz;
		if (to_tex) {
			const struct wmtcmd_blit_copy_from_buffer_to_texture *c = (const void *)cmd;
			buf_h = c->src; tex_h = c->dst; boff = c->src_offset;
			bpr = c->bytes_per_row; bpi = c->bytes_per_image;
			slice = c->slice; lvl = c->level; org = c->origin; sz = c->size;
			if (cmd->type == WMTBlitCommandCopyFromBufferToTextureWithBlitOption) {
				const struct wmtcmd_blit_copy_from_buffer_to_texture_withblitoption *o = (const void *)cmd;
				opt = o->options; lvl = o->level;
			}
		} else {
			const struct wmtcmd_blit_copy_from_texture_to_buffer *c = (const void *)cmd;
			buf_h = c->dst; tex_h = c->src; boff = c->offset;
			bpr = c->bytes_per_row; bpi = c->bytes_per_image;
			slice = c->slice; lvl = c->level; org = c->origin; sz = c->size;
			if (cmd->type == WMTBlitCommandCopyFromTextureToBufferWithBlitOption) {
				const struct wmtcmd_blit_copy_from_texture_to_buffer_withblitoption *o = (const void *)cmd;
				opt = o->options; lvl = o->level;
			}
		}
		struct kosm_ref bref = {0};
		struct object *t = get(tex_h, K_TEXTURE);
		if (!t || t->u.kosm.subkind != WK_TEXTURE || !wm_kosm_buf_info(buf_h, boff, &bref, NULL, NULL, NULL))
			break;
		uint32_t borg[3] = { (uint32_t)org.x, (uint32_t)org.y, (uint32_t)org.z };
		uint32_t bsz[3] = { (uint32_t)sz.width, (uint32_t)sz.height, (uint32_t)(sz.depth ? sz.depth : 1) };
		emit_copy_buf_tex(e, to_tex ? KOSM_OP_S_COPY_BUFFER_TEXTURE : KOSM_OP_S_COPY_TEXTURE_BUFFER,
				  opt, bref, (uint32_t)bpr, (uint32_t)bpi, t->u.kosm.id, slice, lvl, borg, bsz);
		break;
	}
	case WMTBlitCommandCopyFromTextureToTexture: {
		const struct wmtcmd_blit_copy_from_texture_to_texture *c = (const void *)cmd;
		struct object *st = get(c->src, K_TEXTURE);
		struct object *dt = get(c->dst, K_TEXTURE);
		if (!st || !dt || st->u.kosm.subkind != WK_TEXTURE || dt->u.kosm.subkind != WK_TEXTURE)
			break;
		uint32_t sw = (uint32_t)c->src_size.width, sh = (uint32_t)c->src_size.height;
		uint32_t sd = c->src_size.depth ? (uint32_t)c->src_size.depth : 1u;
		if (!sw || !sh || c->src_level >= st->u.kosm.tex_levels || c->dst_level >= dt->u.kosm.tex_levels)
			break;
		if (st->u.kosm.tex_info.sample_count > 1 || dt->u.kosm.tex_info.sample_count > 1)
			break;
		uint32_t s_slice = st->u.kosm.tex_info.type == WMTTextureType3D ? 0u : (uint32_t)c->src_slice;
		uint32_t d_slice = dt->u.kosm.tex_info.type == WMTTextureType3D ? 0u : (uint32_t)c->dst_slice;
		uint32_t s_bc = wm_kosm_bc_bytes(st->u.kosm.tex_info.pixel_format);
		uint32_t d_bc = wm_kosm_bc_bytes(dt->u.kosm.tex_info.pixel_format);
		if ((s_bc == 0) != (d_bc == 0)) {
			uint32_t s_bpp = wm_kosm_bpp(st->u.kosm.tex_info.pixel_format);
			uint32_t d_bpp = wm_kosm_bpp(dt->u.kosm.tex_info.pixel_format);
			uint32_t dw, dh, row_bytes;
			uint64_t img_bytes, total;
			struct kosm_ref tmp = {0};

			if (!s_bc && d_bc && s_bpp == d_bc) {
				uint32_t dlw = dt->u.kosm.tex_info.width >> c->dst_level;
				uint32_t dlh = dt->u.kosm.tex_info.height >> c->dst_level;
				uint32_t daw = ((dlw ? dlw : 1u) + 3u) & ~3u;
				uint32_t dah = ((dlh ? dlh : 1u) + 3u) & ~3u;
				if (c->dst_origin.x >= daw || c->dst_origin.y >= dah)
					break;
				dw = sw * 4u;
				dh = sh * 4u;
				if (dw > daw - (uint32_t)c->dst_origin.x)
					dw = daw - (uint32_t)c->dst_origin.x;
				if (dh > dah - (uint32_t)c->dst_origin.y)
					dh = dah - (uint32_t)c->dst_origin.y;
				row_bytes = (sw * s_bpp + 255u) & ~255u;
				img_bytes = (uint64_t)row_bytes * sh;
			} else if (s_bc && !d_bc && d_bpp == s_bc) {
				dw = (sw + 3u) / 4u;
				dh = (sh + 3u) / 4u;
				row_bytes = (dw * d_bpp + 255u) & ~255u;
				img_bytes = (uint64_t)row_bytes * dh;
			} else {
				break;
			}
			total = img_bytes * sd;
			if (!img_bytes || total > 0xffffffffULL ||
			    !wm_kosm_alloc_temp_ref(cb, (uint32_t)total, &tmp))
				break;
			uint32_t sorg[3] = { (uint32_t)c->src_origin.x, (uint32_t)c->src_origin.y, (uint32_t)c->src_origin.z };
			uint32_t ssz[3] = { sw, sh, sd };
			uint32_t dorg[3] = { (uint32_t)c->dst_origin.x, (uint32_t)c->dst_origin.y, (uint32_t)c->dst_origin.z };
			uint32_t dsz[3] = { dw, dh, sd };
			emit_copy_buf_tex(e, KOSM_OP_S_COPY_TEXTURE_BUFFER, 0, tmp, row_bytes,
					  (uint32_t)img_bytes, st->u.kosm.id, s_slice, (uint32_t)c->src_level, sorg, ssz);
			wm_kosm_emit_barrier(cb, KOSM_BARRIER_ENCODER_STAGES, KOSM_MTL_STAGE_BLIT, KOSM_MTL_STAGE_BLIT);
			emit_copy_buf_tex(e, KOSM_OP_S_COPY_BUFFER_TEXTURE, 0, tmp, row_bytes,
					  (uint32_t)img_bytes, dt->u.kosm.id, d_slice, (uint32_t)c->dst_level, dorg, dsz);
			break;
		}
		struct kosm_s_copy_texture *cp = wm_kosm_stream_emit(cb, sizeof(*cp));
		if (!cp)
			break;
		cp->hdr = KOSM_HDR(KOSM_OP_S_COPY_TEXTURE, KOSM_WORDS(*cp), 0);
		cp->src = st->u.kosm.id;
		cp->dst = dt->u.kosm.id;
		cp->src_slice = (uint16_t)s_slice;
		cp->src_level = (uint16_t)c->src_level;
		cp->dst_slice = (uint16_t)d_slice;
		cp->dst_level = (uint16_t)c->dst_level;
		cp->src_origin[0] = (uint32_t)c->src_origin.x;
		cp->src_origin[1] = (uint32_t)c->src_origin.y;
		cp->src_origin[2] = (uint32_t)c->src_origin.z;
		cp->size[0] = sw;
		cp->size[1] = sh;
		cp->size[2] = sd;
		cp->dst_origin[0] = (uint32_t)c->dst_origin.x;
		cp->dst_origin[1] = (uint32_t)c->dst_origin.y;
		cp->dst_origin[2] = (uint32_t)c->dst_origin.z;
		e->sub_ops++;
		break;
	}
	case WMTBlitCommandCopyTexture: {
		const struct wmtcmd_blit_copy_texture *c = (const void *)cmd;
		struct object *st = get(c->src, K_TEXTURE);
		struct object *dt = get(c->dst, K_TEXTURE);
		if (!st || !dt)
			break;
		uint32_t lvls = st->u.kosm.tex_levels < dt->u.kosm.tex_levels ?
				st->u.kosm.tex_levels : dt->u.kosm.tex_levels;
		if (!lvls)
			lvls = 1;
		for (uint32_t lvl = 0; lvl < lvls; lvl++) {
			struct kosm_s_copy_texture *cp = wm_kosm_stream_emit(cb, sizeof(*cp));
			if (!cp)
				break;
			uint32_t w = st->u.kosm.tex_info.width >> lvl;
			uint32_t h = st->u.kosm.tex_info.height >> lvl;
			cp->hdr = KOSM_HDR(KOSM_OP_S_COPY_TEXTURE, KOSM_WORDS(*cp), 0);
			cp->src = st->u.kosm.id;
			cp->dst = dt->u.kosm.id;
			cp->src_level = (uint16_t)lvl;
			cp->dst_level = (uint16_t)lvl;
			cp->size[0] = w ? w : 1;
			cp->size[1] = h ? h : 1;
			cp->size[2] = 1;
			e->sub_ops++;
		}
		break;
	}
	case WMTBlitCommandGenerateMipmaps: {
		const struct wmtcmd_blit_generate_mipmaps *c = (const void *)cmd;
		struct object *t = get(c->texture, K_TEXTURE);
		if (!t || t->u.kosm.subkind != WK_TEXTURE || t->u.kosm.tex_levels <= 1)
			break;
		struct kosm_s_object *o = wm_kosm_stream_emit(cb, sizeof(*o));
		if (!o)
			break;
		o->hdr = KOSM_HDR(KOSM_OP_S_GENERATE_MIPMAPS, KOSM_WORDS(*o), 0);
		o->id = t->u.kosm.id;
		e->sub_ops++;
		break;
	}
	case WMTBlitCommandUpdateFence:
	case WMTBlitCommandWaitForFence: {
		const struct wmtcmd_blit_fence_op *c = (const void *)cmd;
		struct object *f = get(c->fence, K_FENCE);
		if (!f || f->u.kosm.subkind != WK_FENCE)
			break;
		struct kosm_s_fence *r = wm_kosm_stream_emit(cb, sizeof(*r));
		if (!r)
			break;
		r->hdr = KOSM_HDR(cmd->type == WMTBlitCommandUpdateFence ?
				  KOSM_OP_S_FENCE_UPDATE : KOSM_OP_S_FENCE_WAIT,
				  KOSM_WORDS(*r), 0);
		r->fence = f->u.kosm.id;
		r->stages = KOSM_MTL_STAGE_BLIT;
		e->sub_ops++;
		break;
	}
	default:
		wm_kosm_fail_cb(cb, "unsupported blit command");
		break;
	}
}

static uint32_t kosm_persistent_max_groups(void)
{
	static int max_groups = -1;

	if (max_groups < 0) {
		char value[16];
		DWORD n = GetEnvironmentVariableA("RUXN_PERSISTENT_GROUPS", value, sizeof(value));

		if (n && n < sizeof(value)) {
			if (n == 1 && value[0] == '0') {
				max_groups = 0;
			} else {
				int v = atoi(value);
				max_groups = v < 1 ? 1 : (v > 65535 ? 65535 : v);
			}
		} else {
			max_groups = 128;
		}
	}
	return (uint32_t)max_groups;
}

static void handle_compute_cmd(struct wm_kosm_enc *e, const struct wmtcmd_base *cmd)
{
	struct wm_kosm_cb *cb = e->cb;

	switch (cmd->type) {
	case WMTComputeCommandNop:
	case WMTComputeCommandUseResource:
		break;
	case WMTComputeCommandSetPSO: {
		const struct wmtcmd_compute_setpso *c = (const void *)cmd;
		struct object *p = get(c->pso, K_COMPUTE_PIPELINE);
		if (!p || p->u.kosm.subkind != WK_COMPUTE_PIPELINE)
			break;
		wm_kosm_stream_emit_obj(cb, KOSM_OP_S_COMPUTE_PIPELINE, p->u.kosm.id);
		e->has_pipeline = true;
		e->persistent_compute = p->u.kosm.persistent_compute;
		e->local_threads[0] = (uint16_t)(c->threadgroup_size.width ? c->threadgroup_size.width : 1);
		e->local_threads[1] = (uint16_t)(c->threadgroup_size.height ? c->threadgroup_size.height : 1);
		e->local_threads[2] = (uint16_t)(c->threadgroup_size.depth ? c->threadgroup_size.depth : 1);
		break;
	}
	case WMTComputeCommandSetBuffer: {
		const struct wmtcmd_compute_setbuffer *c = (const void *)cmd;
		uint64_t gpu = 0;
		if (c->index >= KOSM_ARG_MAX_BUFFERS || !c->buffer ||
		    !wm_kosm_buf_info(c->buffer, c->offset, NULL, &gpu, NULL, NULL))
			break;
		wm_kosm_emit_set_addr(e, wm_kosm_cs_table(), c->index, gpu);
		e->cs_base[c->index] = gpu - c->offset;
		e->cs_dirty = true;
		break;
	}
	case WMTComputeCommandSetBufferOffset: {
		const struct wmtcmd_compute_setbufferoffset *c = (const void *)cmd;
		if (c->index >= KOSM_ARG_MAX_BUFFERS || !e->cs_base[c->index])
			break;
		wm_kosm_emit_set_addr(e, wm_kosm_cs_table(), c->index, e->cs_base[c->index] + c->offset);
		e->cs_dirty = true;
		break;
	}
	case WMTComputeCommandSetBytes: {
		const struct wmtcmd_compute_setbytes *c = (const void *)cmd;
		uint64_t gpu = 0;
		if (c->index >= KOSM_ARG_MAX_BUFFERS || !wm_kosm_alloc_inline_bytes(cb, c->bytes.ptr, c->length, &gpu))
			break;
		wm_kosm_emit_set_addr(e, wm_kosm_cs_table(), c->index, gpu);
		e->cs_base[c->index] = gpu;
		e->cs_dirty = true;
		break;
	}
	case WMTComputeCommandSetTexture: {
		const struct wmtcmd_compute_settexture *c = (const void *)cmd;
		wm_kosm_emit_set_tex(e, wm_kosm_cs_table(), c->index, c->texture);
		e->cs_dirty = true;
		break;
	}
	case WMTComputeCommandDispatch:
	case WMTComputeCommandDispatchThreads: {
		const struct wmtcmd_compute_dispatch *c = (const void *)cmd;
		if (!e->has_pipeline)
			break;
		if (!e->concurrent && e->sub_ops > 0)
			wm_kosm_emit_barrier(cb, KOSM_BARRIER_ENCODER_STAGES, KOSM_MTL_STAGE_DISPATCH, KOSM_MTL_STAGE_DISPATCH);
		flush_compute_table(e);
		struct kosm_s_dispatch *d = wm_kosm_stream_emit(cb, sizeof(*d));
		if (!d)
			break;
		bool by_threads = cmd->type == WMTComputeCommandDispatchThreads;
		uint32_t g0 = (uint32_t)(c->size.width ? c->size.width : 1);
		uint32_t g1 = (uint32_t)(c->size.height ? c->size.height : 1);
		uint32_t g2 = (uint32_t)(c->size.depth ? c->size.depth : 1);
		if (!by_threads && e->persistent_compute && g1 == 1 && g2 == 1) {
			uint32_t max_g = kosm_persistent_max_groups();
			if (max_g && g0 > max_g)
				g0 = max_g;
		}
		d->hdr = KOSM_HDR(by_threads ? KOSM_OP_S_DISPATCH : KOSM_OP_S_DISPATCH_GROUPS,
				  KOSM_WORDS(*d), 0);
		d->grid[0] = g0;
		d->grid[1] = g1;
		d->grid[2] = g2;
		d->local[0] = e->local_threads[0];
		d->local[1] = e->local_threads[1];
		d->local[2] = e->local_threads[2];
		e->sub_ops++;
		break;
	}
	case WMTComputeCommandDispatchIndirect: {
		const struct wmtcmd_compute_dispatch_indirect *c = (const void *)cmd;
		uint64_t ind_gpu = 0;
		if (!e->has_pipeline ||
		    !wm_kosm_buf_info(c->indirect_args_buffer, c->indirect_args_offset, NULL, &ind_gpu, NULL, NULL))
			break;
		if (!e->concurrent && e->sub_ops > 0)
			wm_kosm_emit_barrier(cb, KOSM_BARRIER_ENCODER_STAGES, KOSM_MTL_STAGE_DISPATCH, KOSM_MTL_STAGE_DISPATCH);
		flush_compute_table(e);
		struct kosm_s_dispatch_indirect *d = wm_kosm_stream_emit(cb, sizeof(*d));
		if (!d)
			break;
		d->hdr = KOSM_HDR(KOSM_OP_S_DISPATCH_INDIRECT, KOSM_WORDS(*d), 0);
		d->indirect = kosm_u64_make(ind_gpu);
		d->local[0] = e->local_threads[0];
		d->local[1] = e->local_threads[1];
		d->local[2] = e->local_threads[2];
		e->sub_ops++;
		break;
	}
	case WMTComputeCommandMemoryBarrier:
		wm_kosm_emit_barrier(cb, KOSM_BARRIER_ENCODER_STAGES, KOSM_MTL_STAGE_DISPATCH, KOSM_MTL_STAGE_DISPATCH);
		break;
	case WMTComputeCommandUpdateFence:
	case WMTComputeCommandWaitForFence: {
		const struct wmtcmd_compute_fence_op *c = (const void *)cmd;
		struct object *f = get(c->fence, K_FENCE);
		if (!f || f->u.kosm.subkind != WK_FENCE)
			break;
		struct kosm_s_fence *r = wm_kosm_stream_emit(cb, sizeof(*r));
		if (!r)
			break;
		r->hdr = KOSM_HDR(cmd->type == WMTComputeCommandUpdateFence ?
				  KOSM_OP_S_FENCE_UPDATE : KOSM_OP_S_FENCE_WAIT,
				  KOSM_WORDS(*r), 0);
		r->fence = f->u.kosm.id;
		r->stages = KOSM_MTL_STAGE_DISPATCH;
		e->sub_ops++;
		break;
	}
	default:
		wm_kosm_fail_cb(cb, "unsupported compute command");
		break;
	}
}

void wm_kosm_encode_render(obj_handle_t encoder, const struct wmtcmd_base *cmd_head)
{
	EnterCriticalSection(&lock);
	struct object *eo = get(encoder, K_ENCODER);
	struct wm_kosm_enc *e = eo ? eo->u.kosm_enc : NULL;

	if (e && !e->ended && e->kind == 0) {
		for (; cmd_head && !e->cb->failed; cmd_head = (const struct wmtcmd_base *)cmd_head->next.ptr)
			handle_render_cmd(e, cmd_head);
	}
	LeaveCriticalSection(&lock);
}

void wm_kosm_encode_blit(obj_handle_t encoder, const struct wmtcmd_base *cmd_head)
{
	EnterCriticalSection(&lock);
	struct object *eo = get(encoder, K_ENCODER);
	struct wm_kosm_enc *e = eo ? eo->u.kosm_enc : NULL;

	if (e && !e->ended && e->kind == 1) {
		for (; cmd_head && !e->cb->failed; cmd_head = (const struct wmtcmd_base *)cmd_head->next.ptr)
			handle_blit_cmd(e, cmd_head);
	}
	LeaveCriticalSection(&lock);
}

void wm_kosm_encode_compute(obj_handle_t encoder, const struct wmtcmd_base *cmd_head)
{
	EnterCriticalSection(&lock);
	struct object *eo = get(encoder, K_ENCODER);
	struct wm_kosm_enc *e = eo ? eo->u.kosm_enc : NULL;

	if (e && !e->ended && e->kind == 2) {
		for (; cmd_head && !e->cb->failed; cmd_head = (const struct wmtcmd_base *)cmd_head->next.ptr)
			handle_compute_cmd(e, cmd_head);
	}
	LeaveCriticalSection(&lock);
}

