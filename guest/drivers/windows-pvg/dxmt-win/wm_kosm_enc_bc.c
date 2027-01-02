// SPDX-License-Identifier: MIT
//
// Kosmodrom blit and compute encoder command translation for winemetal.dll (Protocol 1.10).

#include "wm_kosm_enc_priv.h"
#include "wm_kosm_rt.h"

static void flush_compute_table(struct wm_kosm_enc *e)
{
	if (e->cs_dirty) {
		wm_kosm_emit_set_table(e, KOSM_OP_S_COMPUTE_TABLE, 0, wm_kosm_cs_table());
		e->cs_dirty = false;
	}
}

static void emit_copy_buf_tex(struct wm_kosm_enc *e, uint32_t op, uint32_t opt,
			      struct kosm_ref bref, uint32_t stride, uint32_t img_bytes,
			      uint32_t tex_id, uint32_t slice, uint32_t level,
			      const uint32_t org[3], const uint32_t sz[3])
{
	struct kosm_s_copy_buffer_texture *cp = wm_kosm_stream_emit_fixed(e->cb, sizeof(*cp));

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
	e->has_stage_work = true;
}

// DXMT emits a separate copy for each word of WriteBufferImmediate.
// Adjacent words can share one copy if the whole source and destination
// ranges are disjoint. Private buffer IDs can alias via a placed heap.
static const struct wmtcmd_base *copy_run(const struct wmtcmd_base *cmd, struct kosm_s_copy_buffer *cp)
{
	const struct wmtcmd_blit_copy_from_buffer_to_buffer *first = (const void *)cmd;
	uint64_t src_left, dst_left, limit;
	uint32_t src = cp->src.offset, dst = cp->dst.offset;
	uint32_t wire_limit = UINT32_MAX - (src > dst ? src : dst);

	if (!first->copy_length ||
	    first->src_offset > UINT32_MAX || first->dst_offset > UINT32_MAX ||
	    first->src_offset > src || first->dst_offset > dst)
		return cmd;
	if (!wm_kosm_buf_info(first->src, first->src_offset, NULL, NULL, &src_left, NULL) ||
	    !wm_kosm_buf_info(first->dst, first->dst_offset, NULL, NULL, &dst_left, NULL))
		return cmd;
	limit = src_left < dst_left ? src_left : dst_left;
	if (limit > wire_limit)
		limit = wire_limit;
	if (cp->src.region == cp->dst.region) {
		uint32_t distance = src > dst ? src - dst : dst - src;

		if (limit > distance)
			limit = distance;
	}
	if (first->copy_length > limit)
		return cmd;
	while (cp->size < limit && cmd->next.ptr) {
		const struct wmtcmd_base *base = cmd->next.ptr;
		if (base->type != WMTBlitCommandCopyFromBufferToBuffer)
			break;
		const struct wmtcmd_blit_copy_from_buffer_to_buffer *next = (const void *)base;

		if (next->src != first->src ||
		    next->dst != first->dst || next->src_offset != first->src_offset + cp->size ||
		    next->dst_offset != first->dst_offset + cp->size || !next->copy_length ||
		    next->copy_length > limit - cp->size)
			break;
		cp->size += (uint32_t)next->copy_length;
		cmd = (const void *)next;
	}
	return cmd;
}

static void blit_hazard_sync(struct wm_kosm_enc *e, uint32_t r0, uint32_t w0)
{
	(void)r0;
	(void)w0;
	// Placed D3D12 resources can alias the same heap under distinct handles,
	// and consecutive blits can form WAR hazards; keep encoder-stage sync.
	// In OPT mode gate on real prior GPU work (gpu_ops > 1 after before_op)
	// so WaitForFence/UpdateFence alone does not emit a spurious barrier.
	bool prior = (e->cb->barrier_mode == WM_BARRIER_MODE_OPT)
		? (e->gpu_ops > 1)
		: (e->sub_ops > 0);
	if (prior)
		wm_kosm_emit_barrier(e->cb, KOSM_BARRIER_ENCODER_STAGES,
				     KOSM_MTL_STAGE_BLIT, KOSM_MTL_STAGE_BLIT);
}

static uint32_t tex_depth(const struct WMTTextureInfo *t, uint32_t level)
{
	uint32_t d = t->type == WMTTextureType3D ? t->depth >> level : 1u;

	return d ? d : 1u;
}

static const struct wmtcmd_base *handle_blit_cmd(struct wm_kosm_enc *e, const struct wmtcmd_base *cmd)
{
	struct wm_kosm_cb *cb = e->cb;

	if (cmd->type == WMTBlitCommandNop)
		return cmd;

	switch (cmd->type) {
	case WMTBlitCommandCopyFromBufferToBuffer: {
		const struct wmtcmd_blit_copy_from_buffer_to_buffer *c = (const void *)cmd;
		struct kosm_s_copy_buffer *cp;
		struct kosm_ref sref = {0}, dref = {0};
		if (!wm_kosm_buf_info(c->src, c->src_offset, &sref, NULL, NULL, NULL) ||
		    !wm_kosm_buf_info(c->dst, c->dst_offset, &dref, NULL, NULL, NULL)) {
			LENS_FAULT(LENS_LEFT_OUT, "copy without buffers");
			break;
		}
		wm_kosm_barrier_before_op(e);
		blit_hazard_sync(e, (uint32_t)c->src, (uint32_t)c->dst);
		cp = wm_kosm_stream_emit_fixed(cb, sizeof(*cp));
		if (!cp)
			break;
		cp->hdr = KOSM_HDR(KOSM_OP_S_COPY_BUFFER, KOSM_WORDS(*cp), 0);
		cp->src = sref;
		cp->dst = dref;
		cp->size = (uint32_t)c->copy_length;
		const struct wmtcmd_base *base = cmd->next.ptr;
		if (base && base->type == WMTBlitCommandCopyFromBufferToBuffer) {
			const struct wmtcmd_blit_copy_from_buffer_to_buffer *next = (const void *)base;
			if (next->dst_offset - c->dst_offset == c->copy_length &&
			    !(sref.region & dref.region & KOSM_REF_BUFFER_BIT) &&
			    next->src_offset - c->src_offset == c->copy_length)
				cmd = copy_run(cmd, cp);
		}
		wm_rt_track_copy(c->src, c->src_offset, c->dst, c->dst_offset, cp->size);
		e->sub_ops++;
		if (cp->size)
			e->has_stage_work = true;
		break;
	}
	case WMTBlitCommandFillBuffer: {
		const struct wmtcmd_blit_fillbuffer *c = (const void *)cmd;
		struct kosm_ref dref = {0};
		bool was_fresh = false;
		if (!wm_kosm_buf_info(c->buffer, c->offset, &dref, NULL, NULL, &was_fresh))
			break;
		if (c->value == 0 && was_fresh)
			break;
		wm_kosm_barrier_before_op(e);
		blit_hazard_sync(e, 0, (uint32_t)c->buffer);
		struct kosm_s_fill_buffer *fb = wm_kosm_stream_emit_fixed(cb, sizeof(*fb));
		if (!fb)
			break;
		fb->hdr = KOSM_HDR(KOSM_OP_S_FILL_BUFFER, KOSM_WORDS(*fb), c->value & 0xffu);
		fb->dst = dref;
		fb->length = (uint32_t)c->length;
		e->sub_ops++;
		if (fb->length)
			e->has_stage_work = true;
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
		uint32_t tid = 0;
		if (!wm_kosm_lookup_tex_meta(tex_h, &tid, NULL, NULL) ||
		    !wm_kosm_buf_info(buf_h, boff, &bref, NULL, NULL, NULL)) {
			LENS_FAULT(LENS_LEFT_OUT, "copy between buffer and texture without both resources");
			break;
		}
		wm_kosm_cb_note_surface(cb, wm_kosm_tex_surface_token(tex_h), to_tex);
		wm_kosm_barrier_before_op(e);
		blit_hazard_sync(e, to_tex ? (uint32_t)buf_h : (uint32_t)tex_h,
				 to_tex ? (uint32_t)tex_h : (uint32_t)buf_h);
		uint32_t borg[3] = { (uint32_t)org.x, (uint32_t)org.y, (uint32_t)org.z };
		uint32_t bsz[3] = { (uint32_t)sz.width, (uint32_t)sz.height, (uint32_t)(sz.depth ? sz.depth : 1) };
		emit_copy_buf_tex(e, to_tex ? KOSM_OP_S_COPY_BUFFER_TEXTURE : KOSM_OP_S_COPY_TEXTURE_BUFFER,
				  opt, bref, (uint32_t)bpr, (uint32_t)bpi, tid, slice, lvl, borg, bsz);
		break;
	}
	case WMTBlitCommandCopyFromTextureToTexture: {
		const struct wmtcmd_blit_copy_from_texture_to_texture *c = (const void *)cmd;
		uint32_t sid = 0, did = 0, s_levels = 0, d_levels = 0;
		struct WMTTextureInfo sinfo, dinfo;
		if (!wm_kosm_lookup_tex_meta(c->src, &sid, &s_levels, &sinfo) ||
		    !wm_kosm_lookup_tex_meta(c->dst, &did, &d_levels, &dinfo)) {
			LENS_FAULT(LENS_LEFT_OUT, "copy without both textures");
			break;
		}
		wm_kosm_cb_note_surface(cb, wm_kosm_tex_surface_token(c->src), false);
		wm_kosm_cb_note_surface(cb, wm_kosm_tex_surface_token(c->dst), true);
		uint32_t sw = (uint32_t)c->src_size.width, sh = (uint32_t)c->src_size.height;
		uint32_t sd = c->src_size.depth ? (uint32_t)c->src_size.depth : 1u;
		if (!sw || !sh)
			break;
		if (c->src_level >= s_levels || c->dst_level >= d_levels) {
			LENS_FAULT(LENS_LEFT_OUT, "copy with mip level out of range");
			break;
		}
		if (sinfo.sample_count > 1 || dinfo.sample_count > 1) {
			LENS_FAULT(LENS_LEFT_OUT, "multisampled texture copy");
			break;
		}
		uint32_t s_slice = sinfo.type == WMTTextureType3D ? 0u : (uint32_t)c->src_slice;
		uint32_t d_slice = dinfo.type == WMTTextureType3D ? 0u : (uint32_t)c->dst_slice;
		uint32_t s_bc = wm_kosm_bc_bytes(sinfo.pixel_format);
		uint32_t d_bc = wm_kosm_bc_bytes(dinfo.pixel_format);
		if ((s_bc == 0) != (d_bc == 0)) {
			uint32_t s_bpp = wm_kosm_bpp(sinfo.pixel_format);
			uint32_t d_bpp = wm_kosm_bpp(dinfo.pixel_format);
			uint32_t dw, dh, row_bytes;
			uint64_t img_bytes, total;
			struct kosm_ref tmp = {0};

			if (!s_bc && d_bc && s_bpp == d_bc) {
				uint32_t dlw = dinfo.width >> c->dst_level;
				uint32_t dlh = dinfo.height >> c->dst_level;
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
				LENS_FAULT(LENS_LEFT_OUT, "texture copy with incompatible block sizes");
				break;
			}
			total = img_bytes * sd;
			if (!img_bytes || total > 0xffffffffULL ||
			    !wm_kosm_alloc_temp_ref(cb, (uint32_t)total, &tmp)) {
				LENS_FAULT(LENS_LEFT_OUT, "texture copy without staging space");
				break;
			}
			wm_kosm_barrier_before_op(e);
			blit_hazard_sync(e, (uint32_t)c->src, (uint32_t)c->dst);
			uint32_t sorg[3] = { (uint32_t)c->src_origin.x, (uint32_t)c->src_origin.y, (uint32_t)c->src_origin.z };
			uint32_t ssz[3] = { sw, sh, sd };
			uint32_t dorg[3] = { (uint32_t)c->dst_origin.x, (uint32_t)c->dst_origin.y, (uint32_t)c->dst_origin.z };
			uint32_t dsz[3] = { dw, dh, sd };
			emit_copy_buf_tex(e, KOSM_OP_S_COPY_TEXTURE_BUFFER, 0, tmp, row_bytes,
					  (uint32_t)img_bytes, sid, s_slice, (uint32_t)c->src_level, sorg, ssz);
			wm_kosm_emit_barrier(cb, KOSM_BARRIER_ENCODER_STAGES, KOSM_MTL_STAGE_BLIT, KOSM_MTL_STAGE_BLIT);
			emit_copy_buf_tex(e, KOSM_OP_S_COPY_BUFFER_TEXTURE, 0, tmp, row_bytes,
					  (uint32_t)img_bytes, did, d_slice, (uint32_t)c->dst_level, dorg, dsz);
			break;
		}
		wm_kosm_barrier_before_op(e);
		blit_hazard_sync(e, (uint32_t)c->src, (uint32_t)c->dst);
		struct kosm_s_copy_texture *cp = wm_kosm_stream_emit_fixed(cb, sizeof(*cp));
		if (!cp)
			break;
		cp->hdr = KOSM_HDR(KOSM_OP_S_COPY_TEXTURE, KOSM_WORDS(*cp), 0);
		cp->src = sid;
		cp->dst = did;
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
		e->has_stage_work = true;
		break;
	}
	case WMTBlitCommandCopyTexture: {
		const struct wmtcmd_blit_copy_texture *c = (const void *)cmd;
		uint32_t sid = 0, did = 0, s_levels = 0, d_levels = 0;
		struct WMTTextureInfo sinfo, dinfo;
		if (!wm_kosm_lookup_tex_meta(c->src, &sid, &s_levels, &sinfo) ||
		    !wm_kosm_lookup_tex_meta(c->dst, &did, &d_levels, &dinfo)) {
			LENS_FAULT(LENS_LEFT_OUT, "copy without both textures");
			break;
		}
		// What Direct3D does not allow, and several samples. The helper would
		// refuse the record, and with it the context.
		if (sid == did || sinfo.width != dinfo.width || sinfo.height != dinfo.height ||
		    sinfo.sample_count > 1 || dinfo.sample_count > 1) {
			LENS_FAULT(LENS_LEFT_OUT, "whole texture copy with incompatible resources or samples");
			break;
		}
		wm_kosm_cb_note_surface(cb, wm_kosm_tex_surface_token(c->src), false);
		wm_kosm_cb_note_surface(cb, wm_kosm_tex_surface_token(c->dst), true);
		wm_kosm_barrier_before_op(e);
		blit_hazard_sync(e, (uint32_t)c->src, (uint32_t)c->dst);
		uint32_t lvls = s_levels < d_levels ? s_levels : d_levels;
		uint32_t s_slices = wm_kosm_tex_slices(&sinfo), d_slices = wm_kosm_tex_slices(&dinfo);
		uint32_t slices = s_slices < d_slices ? s_slices : d_slices;
		if (!lvls)
			lvls = 1;
		// Metal's copy of a whole texture. A record holds one slice of one level,
		// of a volume all the depth slices.
		for (uint32_t lvl = 0; lvl < lvls; lvl++) {
			uint32_t w = sinfo.width >> lvl;
			uint32_t h = sinfo.height >> lvl;
			uint32_t sd = tex_depth(&sinfo, lvl), dd = tex_depth(&dinfo, lvl);
			for (uint32_t slice = 0; slice < slices; slice++) {
				struct kosm_s_copy_texture *cp = wm_kosm_stream_emit_fixed(cb, sizeof(*cp));
				if (!cp)
					return cmd;
				cp->hdr = KOSM_HDR(KOSM_OP_S_COPY_TEXTURE, KOSM_WORDS(*cp), 0);
				cp->src = sid;
				cp->dst = did;
				cp->src_slice = (uint16_t)slice;
				cp->src_level = (uint16_t)lvl;
				cp->dst_slice = (uint16_t)slice;
				cp->dst_level = (uint16_t)lvl;
				cp->size[0] = w ? w : 1;
				cp->size[1] = h ? h : 1;
				cp->size[2] = sd < dd ? sd : dd;
				e->sub_ops++;
				e->has_stage_work = true;
			}
		}
		break;
	}
	case WMTBlitCommandGenerateMipmaps: {
		const struct wmtcmd_blit_generate_mipmaps *c = (const void *)cmd;
		uint32_t tid = 0, lvls = 0;
		if (!wm_kosm_lookup_tex_meta(c->texture, &tid, &lvls, NULL) || lvls <= 1)
			break;
		wm_kosm_cb_note_surface(cb, wm_kosm_tex_surface_token(c->texture), true);
		wm_kosm_barrier_before_op(e);
		blit_hazard_sync(e, (uint32_t)c->texture, (uint32_t)c->texture);
		struct kosm_s_object *o = wm_kosm_stream_emit(cb, sizeof(*o));
		if (!o)
			break;
		o->hdr = KOSM_HDR(KOSM_OP_S_GENERATE_MIPMAPS, KOSM_WORDS(*o), 0);
		o->id = tid;
		e->sub_ops++;
		e->has_stage_work = true;
		break;
	}
	case WMTBlitCommandUpdateFence:
	case WMTBlitCommandWaitForFence: {
		const struct wmtcmd_blit_fence_op *c = (const void *)cmd;
		uint32_t fid = 0;
		if (!wm_kosm_lookup_id_size(c->fence, K_FENCE, WK_FENCE, &fid, NULL))
			break;
		bool is_update = (cmd->type == WMTBlitCommandUpdateFence);
		if (is_update)
			wm_kosm_barrier_before_update_fence(e, fid);
		struct kosm_s_fence *r = wm_kosm_stream_emit(cb, sizeof(*r));
		if (!r)
			break;
		r->hdr = KOSM_HDR(is_update ? KOSM_OP_S_FENCE_UPDATE : KOSM_OP_S_FENCE_WAIT,
				  KOSM_WORDS(*r), 0);
		r->fence = fid;
		r->stages = KOSM_MTL_STAGE_BLIT;
		if (is_update)
			wm_kosm_barrier_note_update_fence(e, fid, KOSM_MTL_STAGE_BLIT);
		else
			wm_kosm_barrier_note_wait_fence(e, fid, KOSM_MTL_STAGE_BLIT);
		e->sub_ops++;
		break;
	}
	case WMTBlitCommandWriteTimestamp: {
		const struct wmtcmd_blit_writetimestamp *c = (const void *)cmd;
		uint32_t ch_id = 0;
		uint64_t ch_size = 0;
		if (!wm_kosm_lookup_id_size(c->heap, K_COUNTER_HEAP, WK_COUNTER_HEAP, &ch_id, &ch_size) ||
		    c->index >= ch_size)
			break;
		bool had_sub_ops = e->sub_ops > 0;
		wm_kosm_barrier_split_blit(e, false);
		wm_kosm_stream_emit_hdr(cb, KOSM_OP_S_END_ENCODER, 0);
		struct kosm_s_timestamp *ts = wm_kosm_stream_emit(cb, sizeof(*ts));
		if (ts) {
			ts->hdr = KOSM_HDR(KOSM_OP_S_CB_TIMESTAMP, KOSM_WORDS(*ts), 0);
			ts->heap = ch_id;
			ts->index = c->index;
		}
		wm_kosm_stream_emit_hdr(cb, KOSM_OP_S_COMPUTE_BEGIN, 0);
		if (had_sub_ops && cb->barrier_mode == WM_BARRIER_MODE_LEGACY)
			wm_kosm_emit_barrier(cb, KOSM_BARRIER_QUEUE_STAGES,
					     KOSM_MTL_STAGE_DISPATCH | KOSM_MTL_STAGE_BLIT,
					     KOSM_MTL_STAGE_DISPATCH | KOSM_MTL_STAGE_BLIT);
		e->cs_dirty = true;
		e->has_pipeline = false;
		e->bound_pso_id = 0;
		e->sub_ops = 0;
		e->as_barrier = false;
		e->gpu_ops = 0;
		e->has_stage_work = false;
		e->waited_fence_id = 0;
		e->waited_fence_stages = 0;
		e->flushed_pending_stages = 0;
		e->flushed_pending_after = 0;
		e->flushed_fence_stages = 0;
		e->flushed_fence_after = 0;
		e->promoted_fence = false;
		e->trailing_fence_id = 0;
		e->trailing_fence_stages = 0;
		break;
	}
	case WMTBlitCommandResolveCounters: {
		const struct wmtcmd_blit_resolvecounters *c = (const void *)cmd;
		uint32_t ch_id = 0;
		uint64_t ch_size = 0, dst_gpu = 0, dst_avail = 0;
		uint32_t fid = wm_kosm_resolve_fence();
		if (!wm_kosm_lookup_id_size(c->sample_buffer, K_COUNTER_HEAP, WK_COUNTER_HEAP,
					    &ch_id, &ch_size) ||
		    !c->len || c->start >= ch_size || c->len > ch_size - c->start ||
		    !wm_kosm_buf_info(c->dst_buffer, c->dst_offset, NULL, &dst_gpu, &dst_avail, NULL) ||
		    dst_avail < (uint64_t)c->len * sizeof(uint64_t))
			break;
		wm_kosm_barrier_split_blit(e, true);
		if (fid) {
			struct kosm_s_fence *fu = wm_kosm_stream_emit(cb, sizeof(*fu));
			if (fu) {
				fu->hdr = KOSM_HDR(KOSM_OP_S_FENCE_UPDATE, KOSM_WORDS(*fu), 0);
				fu->fence = fid;
				fu->stages = KOSM_MTL_STAGE_DISPATCH | KOSM_MTL_STAGE_BLIT;
			}
		}
		wm_kosm_stream_emit_hdr(cb, KOSM_OP_S_END_ENCODER, 0);
		struct kosm_s_resolve_counters *rc = wm_kosm_stream_emit(cb, sizeof(*rc));
		if (rc) {
			rc->hdr = KOSM_HDR(KOSM_OP_S_RESOLVE_COUNTERS, KOSM_WORDS(*rc), 0);
			rc->heap = ch_id;
			rc->start = c->start;
			rc->count = c->len;
			rc->dst_address = kosm_u64_make(dst_gpu);
			rc->dst_length = kosm_u64_make(dst_avail);
			rc->wait_fence = fid;
			rc->update_fence = fid;
		}
		wm_kosm_stream_emit_hdr(cb, KOSM_OP_S_COMPUTE_BEGIN, 0);
		if (fid) {
			struct kosm_s_fence *fw = wm_kosm_stream_emit(cb, sizeof(*fw));
			if (fw) {
				fw->hdr = KOSM_HDR(KOSM_OP_S_FENCE_WAIT, KOSM_WORDS(*fw), 0);
				fw->fence = fid;
				fw->stages = KOSM_MTL_STAGE_DISPATCH | KOSM_MTL_STAGE_BLIT;
			}
		}
		if (cb->barrier_mode == WM_BARRIER_MODE_LEGACY)
			wm_kosm_emit_barrier(cb, KOSM_BARRIER_QUEUE_STAGES, KOSM_MTL_STAGE_BLIT, KOSM_MTL_STAGE_ALL);
		cb->pending_for_render |= (KOSM_MTL_STAGE_DISPATCH | KOSM_MTL_STAGE_BLIT);
		cb->pending_for_dispatch |= (KOSM_MTL_STAGE_DISPATCH | KOSM_MTL_STAGE_BLIT);
		cb->pending_for_blit |= (KOSM_MTL_STAGE_DISPATCH | KOSM_MTL_STAGE_BLIT);
		e->cs_dirty = true;
		e->has_pipeline = false;
		e->bound_pso_id = 0;
		e->sub_ops = 0;
		e->gpu_ops = 0;
		e->has_stage_work = false;
		e->waited_fence_id = 0;
		e->waited_fence_stages = 0;
		e->flushed_pending_stages = 0;
		e->flushed_pending_after = 0;
		e->flushed_fence_stages = 0;
		e->flushed_fence_after = 0;
		e->promoted_fence = false;
		e->trailing_fence_id = 0;
		e->trailing_fence_stages = 0;
		break;
	}
	default:
		wm_kosm_fail_cb(cb, "unsupported blit command");
		break;
	}
	return cmd;
}

// Checked here as the Mac checks it, which gives up the whole context for a
// record it refuses. A slot not prepared draws nothing, so DXMT looks at the
// same limits before it chooses this way (d3d12_command_list_multi_draw.inc)
// and draws one by one what is past them.
_Static_assert(WMT_MULTI_DRAW_SLOTS == KOSM_MULTI_SLOTS && WMT_MULTI_DRAW_MOST == KOSM_MULTI_COUNT_MOST &&
	       WMT_MULTI_DRAW_WAITING_MOST == KOSM_MULTI_COMMIT_MOST &&
	       WMT_MULTI_DRAW_STRIDE_MOST == KOSM_MULTI_STRIDE_MOST, "the limits DXMT keeps to");
static void prepare_multi_draw(struct wm_kosm_enc *e, const struct wmtcmd_compute_prepare_multi_draw *c)
{
	struct wm_kosm_cb *cb = e->cb;
	const bool indexed = c->index_buffer != 0;
	const uint32_t size = indexed ? 20 : 16;
	uint64_t args = 0, args_left = 0, count = 0, count_left = 0, index = 0, index_left = 0;
	uint32_t max = c->max_count;

	// What an earlier prepare left in the slot is not to be drawn. It stays
	// in multi_total, which so is never less than what the Mac counts.
	if (cb->multi_waiting && c->slot < KOSM_MULTI_SLOTS)
		cb->multi_waiting[c->slot] = 0;
	if (!wm_kosm_multi_draw() || c->slot >= KOSM_MULTI_SLOTS || !max || max > KOSM_MULTI_COUNT_MOST ||
	    c->stride < size || c->stride > KOSM_MULTI_STRIDE_MOST || (c->stride & 3) ||
	    !wm_kosm_buf_info(c->indirect_args_buffer, c->indirect_args_offset, NULL, &args, &args_left, NULL) ||
	    args_left < size || (args & 3))
		return;
	if (c->count_buffer &&
	    (!wm_kosm_buf_info(c->count_buffer, c->count_offset, NULL, &count, &count_left, NULL) ||
	     count_left < 4 || (count & 3)))
		return;
	if (indexed &&
	    (!wm_kosm_buf_info(c->index_buffer, c->index_buffer_offset, NULL, &index, &index_left, NULL) ||
	     (index & (c->index_type ? 3 : 1))))
		return;
	// an application may ask for more than its buffer holds
	if ((uint64_t)(max - 1) * c->stride > args_left - size)
		max = (uint32_t)((args_left - size) / c->stride) + 1;
	if (!cb->multi_waiting && !(cb->multi_waiting = calloc(KOSM_MULTI_SLOTS, sizeof(*cb->multi_waiting)))) {
		wm_kosm_fail_cb(cb, "no memory for the indirect draws");
		return;
	}
	if (max > KOSM_MULTI_COMMIT_MOST - cb->multi_total) {
		static bool said;
		if (!said)
			pvg_log("kosm: too many indirect draws wait in one command buffer; %u left out", max);
		said = true;
		return;
	}
	if (!e->concurrent &&
	    (cb->barrier_mode == WM_BARRIER_MODE_OPT ? e->gpu_ops > e->multi_ops
						     : e->sub_ops > e->multi_ops))
		wm_kosm_emit_barrier(cb, KOSM_BARRIER_ENCODER_STAGES, KOSM_MTL_STAGE_DISPATCH, KOSM_MTL_STAGE_DISPATCH);
	wm_kosm_barrier_before_op(e);
	struct kosm_s_multi_prepare *p = wm_kosm_stream_emit(cb, sizeof(*p));
	if (!p)
		return;
	p->hdr = KOSM_HDR(KOSM_OP_S_MULTI_PREPARE, KOSM_WORDS(*p), c->slot);
	p->flags = KOSM_DRAW_ARG(c->primitive_type, indexed ? c->index_type & 1u : 0, 0) |
		   (indexed ? KOSM_MULTI_INDEXED : 0);
	p->args = kosm_u64_make(args);
	p->count = kosm_u64_make(count);
	p->stride = c->stride;
	p->max_count = max;
	p->first = count ? c->first : 0;
	p->index_address = kosm_u64_make(index);
	p->index_length = kosm_u64_make(index_left);
	cb->multi_waiting[c->slot] = max;
	cb->multi_total += max;
	e->has_pipeline = false;	// the Mac's encoder has none after
	e->bound_pso_id = 0;
	e->sub_ops++;
	e->multi_ops++;
}

static void handle_compute_cmd(struct wm_kosm_enc *e, const struct wmtcmd_base *cmd)
{
	struct wm_kosm_cb *cb = e->cb;

	switch (cmd->type) {
	case WMTComputeCommandNop:
		break;
	case WMTComputeCommandUseResource: {
		const struct wmtcmd_compute_useresource *c = (const void *)cmd;
		uint64_t tok = wm_kosm_tex_surface_token(c->resource);

		if (tok) {
			if (c->usage & WMTResourceUsageWrite)
				wm_kosm_cb_note_surface(cb, tok, true);
			if (c->usage & (WMTResourceUsageRead | WMTResourceUsageSample))
				wm_kosm_cb_note_surface(cb, tok, false);
		}
		break;
	}
	case WMTComputeCommandSetPSO: {
		const struct wmtcmd_compute_setpso *c = (const void *)cmd;
		uint32_t pid = 0;
		bool persistent = false;
		if (!wm_kosm_lookup_compute_pso(c->pso, &pid, &persistent))
			break;
		e->persistent_compute = persistent;
		e->local_threads[0] = (uint16_t)(c->threadgroup_size.width ? c->threadgroup_size.width : 1);
		e->local_threads[1] = (uint16_t)(c->threadgroup_size.height ? c->threadgroup_size.height : 1);
		e->local_threads[2] = (uint16_t)(c->threadgroup_size.depth ? c->threadgroup_size.depth : 1);
		if (e->has_pipeline && e->bound_pso_id == pid)
			break;
		wm_kosm_stream_emit_obj(cb, KOSM_OP_S_COMPUTE_PIPELINE, pid);
		e->has_pipeline = true;
		e->bound_pso_id = pid;
		break;
	}
	case WMTComputeCommandSetBuffer: {
		const struct wmtcmd_compute_setbuffer *c = (const void *)cmd;
		uint64_t gpu = 0;
		if (c->index >= KOSM_ARG_MAX_BUFFERS ||
		    (c->buffer && !wm_kosm_buf_info(c->buffer, c->offset, NULL, &gpu, NULL, NULL)))
			break;
		if (wm_kosm_emit_set_addr(e, wm_kosm_cs_table(), c->index, gpu))
			e->cs_dirty = true;
		e->cs_base[c->index] = c->buffer ? gpu - c->offset : 0;
		break;
	}
	case WMTComputeCommandSetBufferOffset: {
		const struct wmtcmd_compute_setbufferoffset *c = (const void *)cmd;
		if (c->index >= KOSM_ARG_MAX_BUFFERS || !e->cs_base[c->index])
			break;
		if (wm_kosm_emit_set_addr(e, wm_kosm_cs_table(), c->index, e->cs_base[c->index] + c->offset))
			e->cs_dirty = true;
		break;
	}
	case WMTComputeCommandSetBytes: {
		const struct wmtcmd_compute_setbytes *c = (const void *)cmd;
		uint64_t gpu = 0;
		if (c->index >= KOSM_ARG_MAX_BUFFERS || !wm_kosm_alloc_inline_bytes(cb, c->bytes.ptr, c->length, &gpu))
			break;
		if (wm_kosm_emit_set_addr(e, wm_kosm_cs_table(), c->index, gpu))
			e->cs_dirty = true;
		e->cs_base[c->index] = gpu;
		break;
	}
	case WMTComputeCommandSetTexture: {
		const struct wmtcmd_compute_settexture *c = (const void *)cmd;
		wm_kosm_emit_set_tex(e, wm_kosm_cs_table(), c->index, c->texture);
		e->cs_dirty = true;
		break;
	}
	case PVG_RT_PARALLEL:
	case WMTComputeCommandDispatch:
	case WMTComputeCommandDispatchThreads: {
		const struct wmtcmd_compute_dispatch *c = (const void *)cmd;
		if (!c->size.width || !c->size.height || !c->size.depth)
			break;
		if (!e->has_pipeline) {
			LENS_FAULT(LENS_LEFT_OUT, "dispatch without a pipeline");
			break;
		}
		if (cmd->type != PVG_RT_PARALLEL && !e->concurrent &&
		    (cb->barrier_mode == WM_BARRIER_MODE_OPT ? e->gpu_ops > 0 : e->sub_ops > 0) &&
		    !e->compute_had_barrier)
			wm_kosm_emit_barrier(cb, KOSM_BARRIER_ENCODER_STAGES, KOSM_MTL_STAGE_DISPATCH, KOSM_MTL_STAGE_DISPATCH);
		e->compute_had_barrier = false;
		wm_kosm_barrier_before_op(e);
		flush_compute_table(e);
		struct kosm_s_dispatch *d = wm_kosm_stream_emit_fixed(cb, sizeof(*d));
		if (!d)
			break;
		bool by_threads = cmd->type == WMTComputeCommandDispatchThreads;
		uint32_t g0 = (uint32_t)c->size.width;
		uint32_t g1 = (uint32_t)c->size.height;
		uint32_t g2 = (uint32_t)c->size.depth;
		if (!by_threads && e->persistent_compute && g1 == 1 && g2 == 1) {
			uint32_t max_g = wm_persistent_max_groups();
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
		e->has_stage_work = true;
		break;
	}
	case WMTComputeCommandDispatchIndirect: {
		const struct wmtcmd_compute_dispatch_indirect *c = (const void *)cmd;
		uint64_t ind_gpu = 0;
		if (!e->has_pipeline ||
		    !wm_kosm_buf_info(c->indirect_args_buffer, c->indirect_args_offset, NULL, &ind_gpu, NULL, NULL)) {
			LENS_FAULT(LENS_LEFT_OUT, "indirect dispatch without a pipeline or arguments");
			break;
		}
		if (!e->concurrent &&
		    (cb->barrier_mode == WM_BARRIER_MODE_OPT ? e->gpu_ops > 0 : e->sub_ops > 0) &&
		    !e->compute_had_barrier)
			wm_kosm_emit_barrier(cb, KOSM_BARRIER_ENCODER_STAGES, KOSM_MTL_STAGE_DISPATCH, KOSM_MTL_STAGE_DISPATCH);
		e->compute_had_barrier = false;
		wm_kosm_barrier_before_op(e);
		flush_compute_table(e);
		struct kosm_s_dispatch_indirect *d = wm_kosm_stream_emit_fixed(cb, sizeof(*d));
		if (!d)
			break;
		d->hdr = KOSM_HDR(KOSM_OP_S_DISPATCH_INDIRECT, KOSM_WORDS(*d), 0);
		d->indirect = kosm_u64_make(ind_gpu);
		d->local[0] = e->local_threads[0];
		d->local[1] = e->local_threads[1];
		d->local[2] = e->local_threads[2];
		e->sub_ops++;
		e->has_stage_work = true;
		break;
	}
	case WMTComputeCommandPrepareMultiDraw:
		prepare_multi_draw(e, (const void *)cmd);
		break;
	case WMTComputeCommandMemoryBarrier:
		wm_kosm_emit_barrier(cb, KOSM_BARRIER_ENCODER_STAGES, KOSM_MTL_STAGE_DISPATCH, KOSM_MTL_STAGE_DISPATCH);
		e->compute_had_barrier = true;
		break;
	case WMTComputeCommandUpdateFence:
	case WMTComputeCommandWaitForFence: {
		const struct wmtcmd_compute_fence_op *c = (const void *)cmd;
		uint32_t fid = 0;
		if (!wm_kosm_lookup_id_size(c->fence, K_FENCE, WK_FENCE, &fid, NULL))
			break;
		bool is_update = (cmd->type == WMTComputeCommandUpdateFence);
		if (is_update)
			wm_kosm_barrier_before_update_fence(e, fid);
		struct kosm_s_fence *r = wm_kosm_stream_emit(cb, sizeof(*r));
		if (!r)
			break;
		r->hdr = KOSM_HDR(is_update ? KOSM_OP_S_FENCE_UPDATE : KOSM_OP_S_FENCE_WAIT,
				  KOSM_WORDS(*r), 0);
		r->fence = fid;
		r->stages = KOSM_MTL_STAGE_DISPATCH;
		if (is_update)
			wm_kosm_barrier_note_update_fence(e, fid, KOSM_MTL_STAGE_DISPATCH);
		else
			wm_kosm_barrier_note_wait_fence(e, fid, KOSM_MTL_STAGE_DISPATCH);
		e->sub_ops++;
		break;
	}
	case WMTComputeCommandWriteTimestamp: {
		const struct wmtcmd_compute_writetimestamp *c = (const void *)cmd;
		uint32_t ch_id = 0;
		uint64_t ch_size = 0;
		if (!wm_kosm_lookup_id_size(c->heap, K_COUNTER_HEAP, WK_COUNTER_HEAP, &ch_id, &ch_size) ||
		    c->index >= ch_size)
			break;
		wm_kosm_barrier_before_op(e);
		struct kosm_s_timestamp *ts = wm_kosm_stream_emit(cb, sizeof(*ts));
		if (!ts)
			break;
		ts->hdr = KOSM_HDR(KOSM_OP_S_COMPUTE_TIMESTAMP, KOSM_WORDS(*ts), (1u << 8));
		ts->heap = ch_id;
		ts->index = c->index;
		e->sub_ops++;
		break;
	}
	default:
		wm_kosm_fail_cb(cb, "unsupported compute command");
		break;
	}
}

void wm_kosm_encode_blit(obj_handle_t encoder, const struct wmtcmd_base *cmd_head)
{
	obj_handle_t cb_h = 0;
	struct wm_kosm_enc *e = NULL;

	if (!wm_kosm_pin_enc(encoder, &cb_h, &e))
		return;
	EnterCriticalSection(&e->cb->cb_lock);
	if (!e->ended && e->kind == 1) {
		for (; cmd_head && !e->cb->failed; cmd_head = (const struct wmtcmd_base *)cmd_head->next.ptr)
			cmd_head = handle_blit_cmd(e, cmd_head);
	}
	LeaveCriticalSection(&e->cb->cb_lock);
	NSObject_release(cb_h);
	NSObject_release(encoder);
}

void wm_kosm_encode_compute(obj_handle_t encoder, const struct wmtcmd_base *cmd_head)
{
	obj_handle_t cb_h = 0;
	struct wm_kosm_enc *e = NULL;

	if (!wm_kosm_pin_enc(encoder, &cb_h, &e))
		return;
	EnterCriticalSection(&e->cb->cb_lock);
	if (!e->ended && e->kind == 2) {
		for (; cmd_head && !e->cb->failed; cmd_head = (const struct wmtcmd_base *)cmd_head->next.ptr) {
			if (cmd_head->type == PVG_RT_COMMAND) {
				wm_kosm_barrier_before_op(e);
				cmd_head = (const void *)wm_rt_encode(e, (const void *)cmd_head);
				if (!e->cb->failed) {
					e->has_stage_work = true;
					e->bound_pso_id = 0;
				}
			} else {
				handle_compute_cmd(e, cmd_head);
			}
		}
	}
	LeaveCriticalSection(&e->cb->cb_lock);
	NSObject_release(cb_h);
	NSObject_release(encoder);
}

