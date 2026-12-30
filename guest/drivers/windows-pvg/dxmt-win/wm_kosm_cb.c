// SPDX-License-Identifier: MIT
//
// Kosmodrom command buffer, stream chunking, and sync/commit for winemetal.dll (Protocol 1.4).

#include "wm_kosm_enc_priv.h"
#include "wm_kosm_sync.h"
#include "wm_kosm_rt.h"
#include "pvg_sample_positions.h"

#define MAX_NO_ATTACH_TARGETS 32u

struct no_attach_cache {
	uint32_t width;
	uint32_t height;
	obj_handle_t tex;
};

static struct no_attach_cache no_attach[MAX_NO_ATTACH_TARGETS];
static unsigned no_attach_count;

void wm_kosm_fail_cb(struct wm_kosm_cb *cb, const char *why)
{
	if (cb && !cb->failed) {
		cb->failed = true;
		snprintf(cb->why, sizeof(cb->why), "%s", why ? why : "kosm encode failed");
		pvg_log("FAILED: kosm cb: %s", cb->why);
	}
}

void wm_kosm_cb_note_surface(struct wm_kosm_cb *cb, uint64_t token, bool is_write)
{
	uint64_t *arr;
	unsigned *cnt;

	if (!cb || !token)
		return;
	arr = is_write ? cb->surf_writes : cb->surf_reads;
	cnt = is_write ? &cb->surf_write_count : &cb->surf_read_count;
	for (unsigned i = 0; i < *cnt; i++) {
		if (arr[i] == token)
			return;
	}
	if (*cnt < WM_KOSM_CB_MAX_SURFACES)
		arr[(*cnt)++] = token;
}

// Move the embedded first entry to a heap array on the second append.
// Subsequent growth uses realloc. Leave the old storage intact on failure.
static void *grow_records(void *records, const void *first, unsigned *cap, unsigned initial, size_t stride)
{
	bool embedded = records == first;
	unsigned ncap = *cap > 1 ? *cap * 2 : initial;
	size_t bytes;
	void *more;

	if (ncap <= *cap || __builtin_mul_overflow(ncap, stride, &bytes))
		return NULL;
	more = realloc(embedded ? NULL : records, bytes);
	if (!more)
		return NULL;
	if (embedded)
		memcpy(more, first, stride);
	*cap = ncap;
	return more;
}

static bool append_chunk(struct wm_kosm_cb *cb)
{
	uint32_t reg = 0, off = 0, cap = 0;
	void *va = NULL;
	bool got;

	EnterCriticalSection(&lock);	// writes nothing to the ring
	got = wm_kosm_stream_chunk_alloc(&reg, &off, &cap, &va);
	LeaveCriticalSection(&lock);
	if (!got) {
		wm_kosm_fail_cb(cb, "out of stream chunks");
		return false;
	}
	if (cb->chunk_count == cb->chunk_cap) {
		struct kosm_stream_chunk *more = grow_records(cb->chunks, &cb->first_chunk, &cb->chunk_cap,
							     MAX_STREAM_CHUNKS_INIT, sizeof(*more));

		if (!more) {
			EnterCriticalSection(&lock);
			wm_kosm_stream_chunk_retire(reg, off, cap, wm_kosm_last_commit());
			LeaveCriticalSection(&lock);
			wm_kosm_fail_cb(cb, "out of memory for chunks");
			return false;
		}
		cb->chunks = more;
	}
	struct kosm_stream_chunk *ch = &cb->chunks[cb->chunk_count++];

	ch->region = reg;
	ch->offset = off;
	ch->cap = cap;
	ch->used = 0;
	ch->va = (uint8_t *)va;
	return true;
}

void *wm_kosm_stream_emit(struct wm_kosm_cb *cb, uint32_t bytes)
{
	uint32_t aligned = (bytes + 3u) & ~3u;
	struct kosm_stream_chunk *cur;

	if (!cb || cb->failed)
		return NULL;
	if (!cb->chunk_count) {
		if (!append_chunk(cb))
			return NULL;
		struct kosm_s_begin *sb = (void *)cb->chunks[0].va;

		sb->hdr = KOSM_HDR(KOSM_OP_S_BEGIN, KOSM_WORDS(struct kosm_s_begin),
				   KOSM_STREAM_DIALECT_KK);
		sb->pad = 0;
		cb->chunks[0].used = sizeof(*sb);
	}
	cur = &cb->chunks[cb->chunk_count - 1];
	if (cur->used + aligned + sizeof(struct kosm_s_jump) > cur->cap) {
		if (!append_chunk(cb))
			return NULL;
		struct kosm_stream_chunk *nxt = &cb->chunks[cb->chunk_count - 1];
		// Appending may have moved the previous chunk's descriptor.
		cur = nxt - 1;
		struct kosm_s_jump *jmp = (void *)(cur->va + cur->used);

		jmp->hdr = KOSM_HDR(KOSM_OP_S_JUMP, KOSM_WORDS(struct kosm_s_jump), 0);
		jmp->next.region = nxt->region;
		jmp->next.offset = nxt->offset;
		cur->used += sizeof(*jmp);
		cur = nxt;
	}
	if (cur->used + aligned + sizeof(struct kosm_s_jump) > cur->cap) {
		wm_kosm_fail_cb(cb, "stream record larger than chunk");
		return NULL;
	}
	void *p = cur->va + cur->used;

	memset(p, 0, aligned);
	cur->used += aligned;
	if (!cb->has_work) {
		cb->has_work = true;
		wm_kosm_uncommitted_inc();
	}
	return p;
}

void wm_kosm_stream_emit_hdr(struct wm_kosm_cb *cb, uint32_t op, uint32_t arg)
{
	uint32_t *w = wm_kosm_stream_emit_fixed(cb, 4);

	if (w)
		*w = KOSM_HDR(op, 1, arg);
}

void wm_kosm_stream_emit_obj(struct wm_kosm_cb *cb, uint32_t op, uint32_t id)
{
	if (id < 0x10000u) {
		wm_kosm_stream_emit_hdr(cb, op, id);
		return;
	}
	struct kosm_s_object *o = wm_kosm_stream_emit_fixed(cb, sizeof(*o));

	if (!o)
		return;
	o->hdr = KOSM_HDR(op, KOSM_WORDS(*o), 0);
	o->id = id;
}

void wm_kosm_emit_barrier(struct wm_kosm_cb *cb, uint32_t arg, uint32_t after, uint32_t before)
{
	struct kosm_s_barrier *b = wm_kosm_stream_emit_fixed(cb, sizeof(*b));

	if (!b)
		return;
	b->hdr = KOSM_HDR(KOSM_OP_S_BARRIER, KOSM_WORDS(*b), arg);
	b->after = after;
	b->before = before;
}

static bool alloc_cb_slab(struct wm_kosm_cb *cb, uint32_t length, uint32_t *reg_out,
			  uint32_t *off_out, uint64_t *gpu_out, void **va_out)
{
	uint32_t len = length ? length : 16;
	struct wm_kosm_slab *slab = NULL;
	uint32_t reg = 0, off = 0, alloc_sz = 0;
	uint64_t gpu = 0;
	void *va = NULL;
	bool got;

	EnterCriticalSection(&lock);
	got = wm_kosm_shared_alloc(len, 256, false, &slab, &reg, &off, &alloc_sz, &gpu, &va);
	LeaveCriticalSection(&lock);
	if (!got) {
		wm_kosm_fail_cb(cb, "out of shared inline bytes");
		return false;
	}
	if (cb->inline_count == cb->inline_cap) {
		unsigned ncap = cb->inline_cap ? cb->inline_cap * 2 : MAX_INLINE_RECS_INIT;
		struct kosm_inline_rec *more = realloc(cb->inlines, ncap * sizeof(*more));

		if (!more) {
			EnterCriticalSection(&lock);
			wm_kosm_shared_free_deferred(slab, off, alloc_sz, wm_kosm_last_commit());
			LeaveCriticalSection(&lock);
			wm_kosm_fail_cb(cb, "out of memory for inline list");
			return false;
		}
		cb->inlines = more;
		cb->inline_cap = ncap;
	}
	cb->inlines[cb->inline_count].slab = slab;
	cb->inlines[cb->inline_count].offset = off;
	cb->inlines[cb->inline_count].alloc_size = alloc_sz;
	cb->inline_count++;
	if (reg_out)
		*reg_out = reg;
	if (off_out)
		*off_out = off;
	if (gpu_out)
		*gpu_out = gpu;
	if (va_out)
		*va_out = va;
	return true;
}

bool wm_kosm_alloc_inline_bytes(struct wm_kosm_cb *cb, const void *bytes, uint64_t length,
			       uint64_t *gpu_out)
{
	void *va = NULL;

	if (!bytes && length)
		return false;
	if (!alloc_cb_slab(cb, (uint32_t)length, NULL, NULL, gpu_out, &va))
		return false;
	if (length)
		memcpy(va, bytes, (size_t)length);
	return true;
}

void *wm_kosm_alloc_geometry(struct wm_kosm_cb *cb, uint32_t length, struct kosm_ref *ref)
{
	void *va;
	if (!alloc_cb_slab(cb, length, &ref->region, &ref->offset, NULL, &va))
		return NULL;
	return va;
}

bool wm_rt_alloc_slab(struct wm_kosm_cb *cb, uint64_t length, uint64_t *gpu)
{
	return length && length <= UINT32_MAX && alloc_cb_slab(cb, (uint32_t)length, NULL, NULL, gpu, NULL);
}

bool wm_kosm_alloc_temp_ref(struct wm_kosm_cb *cb, uint32_t length, struct kosm_ref *ref_out)
{
	uint32_t reg = 0, off = 0;

	if (!alloc_cb_slab(cb, length, &reg, &off, NULL, NULL))
		return false;
	ref_out->region = reg;
	ref_out->offset = off;
	return true;
}

static bool is_uint_format(uint32_t fmt)
{
	switch (fmt & 0xfffu) {
	case WMTPixelFormatR8Uint: case WMTPixelFormatRG8Uint: case WMTPixelFormatRGBA8Uint:
	case WMTPixelFormatR16Uint: case WMTPixelFormatRG16Uint: case WMTPixelFormatRGBA16Uint:
	case WMTPixelFormatR32Uint: case WMTPixelFormatRG32Uint: case WMTPixelFormatRGBA32Uint:
	case WMTPixelFormatRGB10A2Uint:
		return true;
	default:
		return false;
	}
}

static bool is_sint_format(uint32_t fmt)
{
	switch (fmt & 0xfffu) {
	case WMTPixelFormatR8Sint: case WMTPixelFormatRG8Sint: case WMTPixelFormatRGBA8Sint:
	case WMTPixelFormatR16Sint: case WMTPixelFormatRG16Sint: case WMTPixelFormatRGBA16Sint:
	case WMTPixelFormatR32Sint: case WMTPixelFormatRG32Sint: case WMTPixelFormatRGBA32Sint:
		return true;
	default:
		return false;
	}
}

static uint32_t encode_clear_channel(double v, uint32_t fmt)
{
	uint32_t out = 0;

	if (is_uint_format(fmt)) {
		out = v <= 0.0 ? 0u : (uint32_t)v;
	} else if (is_sint_format(fmt)) {
		int32_t s = (int32_t)v;
		memcpy(&out, &s, 4);
	} else {
		float f = (float)v;
		memcpy(&out, &f, 4);
	}
	return out;
}

static obj_handle_t find_no_attach_target(uint32_t w, uint32_t h)
{
	for (unsigned i = 0; i < no_attach_count; i++)
		if (no_attach[i].width == w && no_attach[i].height == h)
			return no_attach[i].tex;
	return 0;
}

static obj_handle_t get_no_attach_target(uint32_t w, uint32_t h)
{
	struct WMTTextureInfo info = {
		.type = WMTTextureType2D, .pixel_format = WMTPixelFormatR8Unorm, .width = w, .height = h, .depth = 1,
		.mipmap_level_count = 1, .sample_count = 1, .array_length = 1,
		.usage = WMTTextureUsageRenderTarget, .options = WMTResourceStorageModePrivate,
	};
	obj_handle_t t = find_no_attach_target(w, h);

	if (t)
		return t;
	bool mine = wm_kosm_make_begin(MAKE_TARGET);

	t = find_no_attach_target(w, h);
	if (!t && mine && (t = wm_kosm_new_texture(&info)) && no_attach_count < MAX_NO_ATTACH_TARGETS)
		no_attach[no_attach_count++] = (struct no_attach_cache){ .width = w, .height = h, .tex = t };
	wm_kosm_make_end(MAKE_TARGET, t || !mine);
	return t;
}

void wm_kosm_emit_set_addr(struct wm_kosm_enc *e, uint32_t table, uint32_t slot, uint64_t addr)
{
	struct kosm_s_addr *a = wm_kosm_stream_emit_fixed(e->cb, sizeof(*a));

	if (!a)
		return;
	a->hdr = KOSM_HDR(KOSM_OP_S_ADDR, KOSM_WORDS(*a), slot);
	a->table = table;
	a->address = kosm_u64_make(addr);
}

void wm_kosm_emit_set_table(struct wm_kosm_enc *e, uint32_t op, uint32_t stages, uint32_t table)
{
	struct kosm_s_table *t = wm_kosm_stream_emit_fixed(e->cb, sizeof(*t));

	if (!t)
		return;
	t->hdr = KOSM_HDR(op, KOSM_WORDS(*t), stages);
	t->table = table;
}

void wm_kosm_emit_set_tex(struct wm_kosm_enc *e, uint32_t table, uint32_t idx, obj_handle_t tex_h)
{
	uint32_t tid = 0;
	uint64_t stok;
	struct kosm_s_texture *s;

	if (idx >= KOSM_ARG_MAX_TEXTURES || !wm_kosm_lookup_tex_meta(tex_h, &tid, NULL, NULL))
		return;
	stok = wm_kosm_tex_surface_token(tex_h);
	if (stok)
		wm_kosm_cb_note_surface(e->cb, stok, e->kind == 2);
	s = wm_kosm_stream_emit_fixed(e->cb, sizeof(*s));
	if (!s)
		return;
	s->hdr = KOSM_HDR(KOSM_OP_S_TEXTURE, KOSM_WORDS(*s), idx);
	s->table = table;
	s->texture = tid;
}

obj_handle_t wm_kosm_new_queue(void)
{
	obj_handle_t h;

	EnterCriticalSection(&lock);
	h = new_object(K_QUEUE);
	LeaveCriticalSection(&lock);
	return h;
}

obj_handle_t wm_kosm_new_command_buffer(obj_handle_t queue)
{
	obj_handle_t h = 0;
	struct wm_kosm_cb *cb;

	EnterCriticalSection(&lock);
	if (!get(queue, K_QUEUE))
		goto out;
	cb = calloc(1, sizeof(*cb));
	if (!cb)
		goto out;
	InitializeCriticalSection(&cb->cb_lock);
	cb->chunks = &cb->first_chunk;
	cb->waits = &cb->first_wait;
	cb->signals = &cb->first_signal;
	cb->chunk_cap = cb->wait_cap = cb->signal_cap = 1;
	cb->pending_for_render = KOSM_MTL_STAGE_ALL;
	cb->pending_for_compute = KOSM_MTL_STAGE_ALL;
	h = new_object(K_COMMAND_BUFFER);
	if (!h) {
		DeleteCriticalSection(&cb->cb_lock);
		free(cb);
		goto out;
	}
	autorelease(h);
	objects[h].u.kosm_cb = cb;
out:
	LeaveCriticalSection(&lock);
	return h;
}

static void retire_cb_allocations(struct wm_kosm_cb *cb, uint64_t after_commit)
{
	if (!cb || cb->retired)
		return;
	for (unsigned i = 0; i < cb->chunk_count; i++)
		wm_kosm_stream_chunk_retire(cb->chunks[i].region, cb->chunks[i].offset,
					    cb->chunks[i].cap, after_commit);
	for (unsigned i = 0; i < cb->inline_count; i++)
		wm_kosm_inline_retire(cb->inlines[i].slab, cb->inlines[i].offset,
				      cb->inlines[i].alloc_size, after_commit);
	wm_rt_retire(cb, after_commit);
	cb->retired = true;
}

void wm_kosm_free_cb(struct wm_kosm_cb *cb)
{
	if (!cb)
		return;
	if (cb->has_work && !cb->committed)
		wm_kosm_uncommitted_dec();
	retire_cb_allocations(cb, cb->commit_no ? cb->commit_no : wm_kosm_destroy_commit_no());
	DeleteCriticalSection(&cb->cb_lock);
	if (cb->chunks != &cb->first_chunk)
		free(cb->chunks);
	free(cb->inlines);
	free(cb->multi_waiting);
	if (cb->waits != &cb->first_wait)
		free(cb->waits);
	if (cb->signals != &cb->first_signal)
		free(cb->signals);
	free(cb);
}

void wm_kosm_free_enc(struct wm_kosm_enc *enc)
{
	free(enc);
}

static uint32_t render_stage_mask(void)
{
	return (wm_kosm_has_mesh() && wm_kosm_any_mesh_used())
		? (KOSM_MTL_STAGE_VERTEX | KOSM_MTL_STAGE_FRAGMENT |
		   KOSM_MTL_STAGE_OBJECT | KOSM_MTL_STAGE_MESH)
		: (KOSM_MTL_STAGE_VERTEX | KOSM_MTL_STAGE_FRAGMENT);
}

static bool pass_barriers_disabled(void)
{
	static int known = -1;
	int off = __atomic_load_n(&known, __ATOMIC_RELAXED);

	if (off < 0) {
		char v[4];

		off = (GetEnvironmentVariableA("RUXN_KOSM_PASS_BARRIERS", v, sizeof(v)) == 1 && v[0] == '0');
		__atomic_store_n(&known, off, __ATOMIC_RELAXED);
	}
	return off;
}

static const uint32_t k_compute_stages = KOSM_MTL_STAGE_DISPATCH | KOSM_MTL_STAGE_BLIT;

obj_handle_t wm_kosm_begin_render(obj_handle_t cmdbuf, struct WMTRenderPassInfo *info)
{
	return RuxnKosmBeginRenderAtSamples(cmdbuf, info, NULL);
}

WINEMETAL_API obj_handle_t RuxnKosmBeginRenderAtSamples(obj_handle_t cmdbuf, struct WMTRenderPassInfo *info,
						       const struct pvg_sample_positions *positions)
{
	struct wm_kosm_cb *cb = NULL;
	struct wm_kosm_enc *e = NULL;
	obj_handle_t eh = 0;
	uint32_t cmask = 0, n_att = 0, n_clr_words = 0, w = 0, h = 0, layers = 1, samples = 1;
	struct kosm_attachment atts[KOSM_MAX_COLOR + 2];
	uint32_t clr_words[KOSM_MAX_COLOR * 4 + 2];

	if (!info || !wm_kosm_pin_cb(cmdbuf, &cb))
		return 0;
	EnterCriticalSection(&cb->cb_lock);
	if (cb->open_encoder) {
		wm_kosm_fail_cb(cb, "render encoder begun while another is open");
		goto out;
	}
	e = calloc(1, sizeof(*e));
	if (!e)
		goto out;
	e->cmdbuf_h = cmdbuf;
	e->cb = cb;
	e->kind = 0;
	memset(atts, 0, sizeof(atts));
	for (unsigned i = 0; i < KOSM_MAX_COLOR; i++) {
		const struct WMTColorAttachmentInfo *ca = &info->colors[i];
		uint32_t tid = 0;
		struct WMTTextureInfo tinfo;
		if (!ca->texture || !wm_kosm_lookup_tex_meta(ca->texture, &tid, NULL, &tinfo))
			continue;
		wm_kosm_cb_note_surface(cb, wm_kosm_tex_surface_token(ca->texture), true);
		uint32_t fmt = tinfo.pixel_format;
		e->rt_formats[i] = fmt;
		cmask |= (1u << i);
		struct kosm_attachment *a = &atts[n_att++];
		a->texture = tid;
		a->slice = ca->slice;
		a->level = (uint8_t)ca->level;
		a->actions = (uint8_t)((ca->load_action & 3u) << KOSM_ATT_LOAD_SHIFT) |
			     (uint8_t)((ca->store_action & 7u) << KOSM_ATT_STORE_SHIFT);
		if (ca->load_action == WMTLoadActionClear) {
			a->actions |= KOSM_ATT_CLEAR;
			clr_words[n_clr_words++] = encode_clear_channel(ca->clear_color.r, fmt);
			clr_words[n_clr_words++] = encode_clear_channel(ca->clear_color.g, fmt);
			clr_words[n_clr_words++] = encode_clear_channel(ca->clear_color.b, fmt);
			clr_words[n_clr_words++] = encode_clear_channel(ca->clear_color.a, fmt);
		}
		if (ca->resolve_texture) {
			uint32_t rid = 0;
			if (wm_kosm_lookup_tex_meta(ca->resolve_texture, &rid, NULL, NULL)) {
				wm_kosm_cb_note_surface(cb, wm_kosm_tex_surface_token(ca->resolve_texture), true);
				a->actions |= KOSM_ATT_RESOLVE;
				a->resolve_texture = rid;
				a->resolve_slice = ca->resolve_slice;
				a->resolve_level = (uint8_t)ca->resolve_level;
			}
		}
		if (!w) {
			w = tinfo.width >> ca->level;
			h = tinfo.height >> ca->level;
			if (!w) w = 1;
			if (!h) h = 1;
			samples = tinfo.sample_count ? tinfo.sample_count : 1;
		}
	}
	bool has_depth = false, has_stencil = false;
	if (info->depth.texture) {
		uint32_t did = 0;
		struct WMTTextureInfo dinfo;
		if (wm_kosm_lookup_tex_meta(info->depth.texture, &did, NULL, &dinfo)) {
			has_depth = true;
			struct kosm_attachment *a = &atts[n_att++];
			a->texture = did;
			a->slice = info->depth.slice;
			a->level = (uint8_t)info->depth.level;
			a->actions = (uint8_t)((info->depth.load_action & 3u) << KOSM_ATT_LOAD_SHIFT) |
				     (uint8_t)((info->depth.store_action & 7u) << KOSM_ATT_STORE_SHIFT);
			if (info->depth.load_action == WMTLoadActionClear) {
				float fl = info->depth.clear_depth;
				if (fl < 0.0f) fl = 0.0f;
				if (fl > 1.0f) fl = 1.0f;
				a->actions |= KOSM_ATT_CLEAR;
				memcpy(&clr_words[n_clr_words++], &fl, 4);
			}
			if (!w) {
				w = dinfo.width >> info->depth.level;
				h = dinfo.height >> info->depth.level;
				if (!w) w = 1;
				if (!h) h = 1;
				samples = dinfo.sample_count ? dinfo.sample_count : 1;
			}
		}
	}
	if (info->stencil.texture) {
		uint32_t sid = 0;
		if (wm_kosm_lookup_tex_meta(info->stencil.texture, &sid, NULL, NULL)) {
			has_stencil = true;
			struct kosm_attachment *a = &atts[n_att++];
			a->texture = sid;
			a->slice = info->stencil.slice;
			a->level = (uint8_t)info->stencil.level;
			a->actions = (uint8_t)((info->stencil.load_action & 3u) << KOSM_ATT_LOAD_SHIFT) |
				     (uint8_t)((info->stencil.store_action & 7u) << KOSM_ATT_STORE_SHIFT);
			if (info->stencil.load_action == WMTLoadActionClear) {
				a->actions |= KOSM_ATT_CLEAR;
				clr_words[n_clr_words++] = info->stencil.clear_stencil & 0xffu;
			}
		}
	}
	if (!cmask && !has_depth && !has_stencil) {
		uint32_t nw = info->render_target_width ? info->render_target_width : 1;
		uint32_t nh = info->render_target_height ? info->render_target_height : 1;
		uint32_t ntid = 0;

		wm_kosm_lock();
		{
			obj_handle_t nt = get_no_attach_target(nw, nh);
			if (nt)
				wm_kosm_lookup_tex_meta(nt, &ntid, NULL, NULL);
		}
		LeaveCriticalSection(&lock);
		if (ntid) {
			cmask = 1u;
			atts[0].texture = ntid;
			atts[0].actions = 0;
			n_att = 1;
			w = nw;
			h = nh;
		}
	}
	if (info->render_target_width && info->render_target_height) {
		w = info->render_target_width;
		h = info->render_target_height;
	}
	if (!w) w = 1;
	if (!h) h = 1;
	if (info->render_target_array_length > 1)
		layers = info->render_target_array_length;
	if (info->default_raster_sample_count > 1)
		samples = info->default_raster_sample_count;
	if (info->visibility_buffer && wm_kosm_buf_info(info->visibility_buffer, 0, &e->vis_base, NULL, NULL, NULL))
		e->has_vis = true;

	uint32_t count = positions && positions->count == samples && samples <= 8 ? samples : 0;
	uint32_t arg = (count << 11) | cmask | (has_depth ? (1u << 8) : 0u) | (has_stencil ? (1u << 9) : 0u) |
		       (e->has_vis ? (1u << 10) : 0u);
	uint32_t words = KOSM_WORDS(struct kosm_s_render_begin) + n_att * 4 + n_clr_words + 2 * count;
	struct kosm_s_render_begin *rb = wm_kosm_stream_emit(cb, words * 4);
	if (!rb) {
		free(e);
		goto out;
	}
	rb->hdr = KOSM_HDR(KOSM_OP_S_RENDER_BEGIN, words, arg);
	rb->width = (uint16_t)w;
	rb->height = (uint16_t)h;
	rb->layers = (uint16_t)layers;
	rb->samples = (uint8_t)samples;
	if (e->has_vis)
		rb->visibility = e->vis_base;
	uint8_t *tail = (uint8_t *)(rb + 1);
	if (n_att) {
		memcpy(tail, atts, n_att * sizeof(struct kosm_attachment));
		tail += n_att * sizeof(struct kosm_attachment);
	}
	if (n_clr_words)
		memcpy(tail, clr_words, n_clr_words * 4);
	if (count)
		pvg_encode_positions(tail + n_clr_words * 4, positions);
	if (cb->pending_for_render) {
		wm_kosm_emit_barrier(cb, KOSM_BARRIER_QUEUE_STAGES,
				     cb->pending_for_render, render_stage_mask());
		cb->pending_for_render = 0;
	}

	// new_object() uses leaf obj_lock and autorelease() touches only this
	// thread's _Thread_local pool, so no global lock is needed per pass.
	eh = new_object(K_ENCODER);
	if (!eh) {
		free(e);
		goto out;
	}
	objects[eh].u.kosm_enc = e;
	autorelease(eh);
	cb->open_encoder = eh;
	cb->has_non_empty_encoder = true;
	e->width = w;
	e->height = h;
out:
	LeaveCriticalSection(&cb->cb_lock);
	NSObject_release(cmdbuf);
	return eh;
}

static obj_handle_t begin_compute_or_blit(obj_handle_t cmdbuf, uint8_t kind, bool concurrent)
{
	struct wm_kosm_cb *cb = NULL;
	struct wm_kosm_enc *e;
	obj_handle_t eh = 0;

	if (!wm_kosm_pin_cb(cmdbuf, &cb))
		return 0;
	EnterCriticalSection(&cb->cb_lock);
	if (cb->open_encoder) {
		wm_kosm_fail_cb(cb, "encoder begun while another is open");
		goto out;
	}
	e = calloc(1, sizeof(*e));
	if (!e)
		goto out;
	e->cmdbuf_h = cmdbuf;
	e->cb = cb;
	e->kind = kind;
	e->concurrent = concurrent;
	e->local_threads[0] = 1;
	e->local_threads[1] = 1;
	e->local_threads[2] = 1;
	wm_kosm_stream_emit_hdr(cb, KOSM_OP_S_COMPUTE_BEGIN, 0);
	if (cb->pending_for_compute) {
		wm_kosm_emit_barrier(cb, KOSM_BARRIER_QUEUE_STAGES,
				     cb->pending_for_compute, k_compute_stages);
		cb->pending_for_compute = 0;
	}

	eh = new_object(K_ENCODER);
	if (!eh) {
		free(e);
		goto out;
	}
	objects[eh].u.kosm_enc = e;
	autorelease(eh);
	cb->open_encoder = eh;
	cb->has_non_empty_encoder = true;
out:
	LeaveCriticalSection(&cb->cb_lock);
	NSObject_release(cmdbuf);
	return eh;
}

obj_handle_t wm_kosm_begin_blit(obj_handle_t cmdbuf)
{
	return begin_compute_or_blit(cmdbuf, 1, false);
}

obj_handle_t wm_kosm_begin_compute(obj_handle_t cmdbuf, bool concurrent)
{
	return begin_compute_or_blit(cmdbuf, 2, concurrent);
}

static void end_encoding_cb_locked(struct wm_kosm_cb *cb, struct wm_kosm_enc *e, obj_handle_t encoder)
{
	if (!e || e->ended)
		return;
	e->ended = true;
	if (cb->open_encoder == encoder)
		cb->open_encoder = 0;
	// Keep intra-CB inter-encoder barriers enabled by default: ruxnd3d12
	// relies on Metal's tracked hazards across compute/blit/render encoders
	// without emitting MTLFence on every D3D12 barrier. Allow opt-out via
	// RUXN_KOSM_PASS_BARRIERS=0 for diagnostics.
	if (!pass_barriers_disabled()) {
		if (e->kind == 0) {
			uint32_t rs = render_stage_mask();
			cb->pending_for_render |= rs;
			cb->pending_for_compute |= rs;
		} else if (e->sub_ops > 0) {
			cb->pending_for_render |= k_compute_stages;
			cb->pending_for_compute |= k_compute_stages;
		}
	}
	wm_kosm_stream_emit_hdr(cb, KOSM_OP_S_END_ENCODER, 0);
}

void wm_kosm_end_encoding(obj_handle_t encoder)
{
	obj_handle_t cb_h = 0;
	struct wm_kosm_enc *e = NULL;

	if (!wm_kosm_pin_enc(encoder, &cb_h, &e))
		return;
	EnterCriticalSection(&e->cb->cb_lock);
	end_encoding_cb_locked(e->cb, e, encoder);
	LeaveCriticalSection(&e->cb->cb_lock);
	NSObject_release(cb_h);
	NSObject_release(encoder);
}

static bool append_sync(struct kosm_sync_rec **arr, struct kosm_sync_rec *first, unsigned *cnt, unsigned *cap,
			obj_handle_t event, uint64_t value)
{
	uint32_t eid = 0;

	if (!wm_kosm_lookup_id_size(event, K_EVENT, WK_EVENT, &eid, NULL))
		return false;
	if (*cnt == *cap) {
		struct kosm_sync_rec *more = grow_records(*arr, first, cap, MAX_SYNC_RECS_INIT, sizeof(*more));
		if (!more)
			return false;
		*arr = more;
	}
	(*arr)[*cnt].event_id = eid;
	(*arr)[*cnt].value = value;
	(*cnt)++;
	return true;
}

void wm_kosm_cb_signal_event(obj_handle_t cmdbuf, obj_handle_t event, uint64_t value)
{
	struct wm_kosm_cb *cb = NULL;

	if (!wm_kosm_pin_cb(cmdbuf, &cb))
		return;
	EnterCriticalSection(&cb->cb_lock);
	append_sync(&cb->signals, &cb->first_signal, &cb->signal_count,
		    &cb->signal_cap, event, value);
	LeaveCriticalSection(&cb->cb_lock);
	NSObject_release(cmdbuf);
}

void wm_kosm_cb_wait_event(obj_handle_t cmdbuf, obj_handle_t event, uint64_t value)
{
	struct wm_kosm_cb *cb = NULL;

	if (!wm_kosm_pin_cb(cmdbuf, &cb))
		return;
	EnterCriticalSection(&cb->cb_lock);
	append_sync(&cb->waits, &cb->first_wait, &cb->wait_count,
		    &cb->wait_cap, event, value);
	LeaveCriticalSection(&cb->cb_lock);
	NSObject_release(cmdbuf);
}

void wm_kosm_cb_commit(obj_handle_t cmdbuf)
{
	struct wm_kosm_cb *cb = NULL;
	obj_handle_t open_enc = 0;
	uint64_t notify_reads[WM_KOSM_CB_MAX_SURFACES];
	uint64_t notify_writes[WM_KOSM_CB_MAX_SURFACES];
	unsigned n_reads = 0, n_writes = 0;
	uint64_t committed_cno = 0;

	if (!wm_kosm_pin_cb(cmdbuf, &cb))
		return;
	EnterCriticalSection(&cb->cb_lock);
	if (cb->committed)
		goto out;
	if (cb->open_encoder) {
		struct object *eo = wm_obj_pin(cb->open_encoder, K_ENCODER);

		if (eo) {
			open_enc = cb->open_encoder;
			end_encoding_cb_locked(cb, eo->u.kosm_enc, open_enc);
		} else {
			cb->open_encoder = 0;
		}
	}
	if (cb->has_work && !cb->failed)
		wm_kosm_stream_emit_hdr(cb, KOSM_OP_S_END, 0);

	wm_kosm_lock();
	{
		struct wm_kosm_wait_ctx_entry ctx_waits[WM_KOSM_MAX_PENDING_CTX_WAITS];
		unsigned nw = wm_kosm_drain_wait_ctx(ctx_waits, WM_KOSM_MAX_PENDING_CTX_WAITS);

		for (unsigned i = 0; i < nw; i++) {
			struct kosm_queue_wait_ctx wr;

			wm_kosm_fill_queue_wait_ctx(&wr, &ctx_waits[i]);
			wm_kosm_ring_write(&wr, sizeof(wr));
		}
	}
	for (unsigned i = 0; i < cb->wait_count; i++) {
		struct kosm_queue_event r;
		memset(&r, 0, sizeof(r));
		r.hdr = KOSM_HDR(KOSM_OP_QUEUE_WAIT, KOSM_WORDS(r), 0);
		r.event = cb->waits[i].event_id;
		r.value = kosm_u64_make(cb->waits[i].value);
		wm_kosm_ring_write(&r, sizeof(r));
	}
	if (cb->has_work && !cb->failed) {
		uint64_t cno = wm_kosm_next_commit_no();
		struct {
			struct kosm_commit c;
			struct kosm_ref ref;
		} cm;
		memset(&cm, 0, sizeof(cm));
		cm.c.hdr = KOSM_HDR(KOSM_OP_COMMIT, KOSM_WORDS(cm), cb->has_as ? KOSM_COMMIT_AS << 8 : 0);
		cm.c.commit_no = kosm_u64_make(cno);
		cm.ref.region = cb->chunks[0].region;
		cm.ref.offset = cb->chunks[0].offset;
		if (wm_kosm_ring_write(&cm, sizeof(cm))) {
			wm_kosm_note_commit(cno);
			cb->commit_no = cno;
			committed_cno = cno;
		} else {
			wm_kosm_fail_cb(cb, "commit ring write failed");
		}
	} else if (!cb->failed) {
		cb->commit_no = wm_kosm_last_commit();
	}
	if (cb->has_work)
		wm_kosm_uncommitted_dec();
	for (unsigned i = 0; i < cb->signal_count; i++) {
		struct kosm_queue_event r;
		memset(&r, 0, sizeof(r));
		r.hdr = KOSM_HDR(KOSM_OP_QUEUE_SIGNAL, KOSM_WORDS(r), 0);
		r.event = cb->signals[i].event_id;
		r.value = kosm_u64_make(cb->signals[i].value);
		wm_kosm_ring_write(&r, sizeof(r));
	}
	cb->committed = true;
	wm_kosm_publish();
	retire_cb_allocations(cb, cb->commit_no ? cb->commit_no : wm_kosm_last_commit());
	wm_kosm_reap();
	LeaveCriticalSection(&lock);
	if (committed_cno) {
		n_reads = cb->surf_read_count;
		if (n_reads)
			memcpy(notify_reads, cb->surf_reads, n_reads * sizeof(notify_reads[0]));
		n_writes = cb->surf_write_count;
		if (n_writes)
			memcpy(notify_writes, cb->surf_writes, n_writes * sizeof(notify_writes[0]));
	}
out:
	LeaveCriticalSection(&cb->cb_lock);
	if (committed_cno) {
		for (unsigned i = 0; i < n_reads; i++)
			wm_kosm_notify_surface_commit(notify_reads[i], false, committed_cno);
		for (unsigned i = 0; i < n_writes; i++)
			wm_kosm_notify_surface_commit(notify_writes[i], true, committed_cno);
	}
	if (open_enc)
		NSObject_release(open_enc);
	NSObject_release(cmdbuf);
}

void wm_kosm_cb_wait(obj_handle_t cmdbuf)
{
	struct wm_kosm_cb *cb = NULL;
	uint64_t cno = 0;
	bool need = false;

	if (!wm_kosm_pin_cb(cmdbuf, &cb))
		return;
	EnterCriticalSection(&cb->cb_lock);
	if (cb->committed && cb->commit_no && wm_kosm_completed() < cb->commit_no) {
		cno = cb->commit_no;
		need = true;
	}
	LeaveCriticalSection(&cb->cb_lock);
	NSObject_release(cmdbuf);

	if (need && wm_kosm_wait_commit(cno)) {
		wm_gaps_lock();
		wm_kosm_reap();
		LeaveCriticalSection(&lock);
	}
}

enum WMTCommandBufferStatus wm_kosm_cb_status(obj_handle_t cmdbuf)
{
	struct wm_kosm_cb *cb = NULL;
	enum WMTCommandBufferStatus status;

	if (!wm_kosm_pin_cb(cmdbuf, &cb))
		return WMTCommandBufferStatusNotEnqueued;
	EnterCriticalSection(&cb->cb_lock);
	if (cb->failed || wm_kosm_has_error(NULL, 0))
		status = WMTCommandBufferStatusError;
	else if (!cb->committed)
		status = WMTCommandBufferStatusNotEnqueued;
	else if (!cb->commit_no || wm_kosm_completed() >= cb->commit_no)
		status = WMTCommandBufferStatusCompleted;
	else
		status = WMTCommandBufferStatusCommitted;
	LeaveCriticalSection(&cb->cb_lock);
	NSObject_release(cmdbuf);
	return status;
}

static obj_handle_t make_kosm_error(const char *msg)
{
	obj_handle_t h = new_string(msg);

	if (h)
		objects[h].kind = K_ERROR;
	return h;
}

obj_handle_t wm_kosm_cb_error(obj_handle_t cmdbuf)
{
	struct wm_kosm_cb *cb = NULL;
	char msg[256];
	bool has_msg = false;
	obj_handle_t h = 0;

	if (!wm_kosm_pin_cb(cmdbuf, &cb))
		return 0;
	EnterCriticalSection(&cb->cb_lock);
	if (cb->failed) {
		snprintf(msg, sizeof(msg), "%s", cb->why);
		has_msg = true;
	} else if (wm_kosm_has_error(msg, sizeof(msg))) {
		has_msg = true;
	}
	LeaveCriticalSection(&cb->cb_lock);
	NSObject_release(cmdbuf);
	if (has_msg) {
		EnterCriticalSection(&lock);
		h = make_kosm_error(msg);
		LeaveCriticalSection(&lock);
	}
	return h;
}
