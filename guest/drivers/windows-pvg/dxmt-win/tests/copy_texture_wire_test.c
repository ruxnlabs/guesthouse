// SPDX-License-Identifier: MIT
// CopyResource: runs winemetal's own blit encoder and carries out its records
// under the rules of the Mac's side. Built by check-copy-texture.py.
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#include "winemetal.h"
#include "kosm_records.h"

// As much of winemetal as the blit encoder takes.
enum wm_kosm_barrier_mode { WM_BARRIER_MODE_OFF = 0, WM_BARRIER_MODE_LEGACY = 1, WM_BARRIER_MODE_OPT = 2 };
enum { KOSM_MTL_STAGE_BLIT = 1, KOSM_MTL_STAGE_DISPATCH = 2, KOSM_MTL_STAGE_ALL = 3 };
enum { K_FENCE, WK_FENCE, K_COUNTER_HEAP, WK_COUNTER_HEAP };
struct wm_kosm_cb { uint32_t pending_for_render, pending_for_dispatch, pending_for_blit; uint8_t barrier_mode; };
struct wm_kosm_enc {
	struct wm_kosm_cb *cb;
	uint32_t sub_ops, gpu_ops, multi_ops, bound_pso_id;
	bool compute_had_barrier, has_stage_work, as_barrier, cs_dirty, has_pipeline, persistent_compute, concurrent, ended;
	uint32_t waited_fence_id, waited_fence_stages;
	uint32_t flushed_pending_stages, flushed_pending_after;
	uint32_t flushed_fence_stages, flushed_fence_after;
	uint32_t trailing_fence_id, trailing_fence_stages;
	bool promoted_fence;
};

#define SIDE 64
#define LEVELS 7
#define SLICES 12
struct texture {
	struct WMTTextureInfo info;
	uint32_t block;				// texels a side of a block
	uint8_t plane[2][LEVELS][SLICES][SIDE][SIDE];	// a byte a block, the stencil apart
};
static struct texture src, dst, want;
static uint8_t stream[1 << 20];
static uint32_t left_out;
#define LENS_FAULT(kind, text) (++left_out)
static uint32_t used, failed, refused, fail_after = ~0u;

static void *wm_kosm_stream_emit_fixed(struct wm_kosm_cb *cb, uint32_t bytes)
{
	void *p = stream + used;

	if (used + bytes > sizeof(stream) || used + bytes > fail_after)
		return NULL;
	used += bytes;
	return memset(p, 0, bytes);
}
static void *wm_kosm_stream_emit(struct wm_kosm_cb *cb, uint32_t bytes) { return wm_kosm_stream_emit_fixed(cb, bytes); }
static bool wm_kosm_lookup_tex_meta(obj_handle_t h, uint32_t *id, uint32_t *levels, struct WMTTextureInfo *info)
{
	const struct texture *t = h == 1 ? &src : &dst;

	*id = (uint32_t)h;
	if (levels)
		*levels = t->info.mipmap_level_count;
	if (info)
		*info = t->info;
	return true;
}
static bool wm_kosm_buf_info(obj_handle_t h, uint64_t offset, struct kosm_ref *ref, uint64_t *gpu, uint64_t *avail, bool *fresh)
{
	ref->region = (uint32_t)h;
	ref->offset = (uint32_t)offset;
	return true;
}
static uint32_t wm_kosm_bc_bytes(uint32_t f) { return f == WMTPixelFormatBC1_RGBA ? 8 : f == WMTPixelFormatBC7_RGBAUnorm ? 16 : 0; }
static uint32_t wm_kosm_bpp(uint32_t f) { return 4; }
static void wm_kosm_emit_barrier(struct wm_kosm_cb *cb, uint32_t arg, uint32_t after, uint32_t before)
{
	struct kosm_s_barrier *b = wm_kosm_stream_emit_fixed(cb, sizeof(*b));

	if (b)
		*b = (struct kosm_s_barrier){KOSM_HDR(KOSM_OP_S_BARRIER, KOSM_WORDS(*b), arg), after, before};
}
static void wm_kosm_cb_note_surface(struct wm_kosm_cb *cb, uint64_t token, bool write) { }
static uint64_t wm_kosm_tex_surface_token(obj_handle_t h) { return h; }
static void wm_rt_track_copy(obj_handle_t s, uint64_t so, obj_handle_t d, uint64_t dof, uint32_t size) { }
// No copy comes here.
static bool wm_kosm_alloc_temp_ref(struct wm_kosm_cb *cb, uint32_t n, struct kosm_ref *r) { abort(); }
static bool wm_kosm_lookup_id_size(obj_handle_t h, int kind, int sub, uint32_t *id, uint64_t *size) { abort(); }
static void wm_kosm_stream_emit_obj(struct wm_kosm_cb *cb, uint32_t op, uint32_t id) { abort(); }
static void wm_kosm_stream_emit_hdr(struct wm_kosm_cb *cb, uint32_t op, uint32_t arg) { abort(); }
static uint32_t wm_kosm_resolve_fence(void) { abort(); }
static enum wm_kosm_barrier_mode wm_kosm_pass_barriers_mode(void) { return WM_BARRIER_MODE_OPT; }
static void wm_kosm_barrier_before_op(struct wm_kosm_enc *e) { e->gpu_ops++; }
static void wm_kosm_barrier_split_blit(struct wm_kosm_enc *e, bool for_resolve) { abort(); }
static void wm_kosm_barrier_note_wait_fence(struct wm_kosm_enc *e, uint32_t f, uint32_t s) { abort(); }
static void wm_kosm_barrier_before_update_fence(struct wm_kosm_enc *e, uint32_t f) { abort(); }
static void wm_kosm_barrier_note_update_fence(struct wm_kosm_enc *e, uint32_t f, uint32_t s) { abort(); }
static void wm_kosm_fail_cb(struct wm_kosm_cb *cb, const char *why) { abort(); }
#include "slices.inc"
#include "blit.inc"

static bool volume(const struct texture *t) { return t->info.type == WMTTextureType3D; }
static uint32_t side(uint32_t n, uint32_t level) { return n >> level ? n >> level : 1; }
static uint32_t blocks(uint32_t n, uint32_t level, uint32_t b) { return (side(n, level) + b - 1) / b; }
static uint32_t slices(const struct texture *t)
{
	// What send_create_texture asks the Mac for: a plain cube has 6 faces and a
	// plain texture 1 slice, whatever its array_length says.
	switch (t->info.type) {
	case WMTTextureTypeCube: return 6;
	case WMTTextureTypeCubeArray: return t->info.array_length * 6;
	case WMTTextureType1DArray: case WMTTextureType2DArray: return t->info.array_length;
	default: return 1;
	}
}
static bool planar(const struct texture *t) { return t->info.pixel_format == WMTPixelFormatDepth32Float_Stencil8; }

static void rule(bool ok, const char *what)
{
	if (!ok && !refused++)
		printf("  refused: %s\n", what);
}

// One record, as kosm_host_decode.c takes it.
static void copy_texture(const struct kosm_s_copy_texture *c)
{
	uint32_t b = src.block;

	rule(c->src == 1 && c->dst == 2, "the textures");
	rule(src.info.sample_count == 1 && dst.info.sample_count == 1, "several samples");
	rule(c->src_level < src.info.mipmap_level_count && c->dst_level < dst.info.mipmap_level_count, "the level");
	rule(c->src_slice < slices(&src) && c->dst_slice < slices(&dst), "the slice");
	if (refused)
		return;
	uint32_t w = blocks(src.info.width, c->src_level, b), h = blocks(src.info.height, c->src_level, b);
	uint32_t d = volume(&src) ? side(src.info.depth, c->src_level) : 1;
	rule(c->size[0] && c->size[1] && c->size[2] && c->size[0] <= w * b && c->size[1] <= h * b && c->size[2] <= d, "the size");
	for (unsigned i = 0; i < 3; i++)
		rule(!c->src_origin[i] && !c->dst_origin[i], "the origin");
	if (refused)
		return;
	for (unsigned p = 0; p <= planar(&src); p++)
		for (uint32_t z = 0; z < c->size[2]; z++)
			for (uint32_t y = 0; y < (c->size[1] + b - 1) / b; y++)
				memcpy(dst.plane[p][c->dst_level][volume(&dst) ? z : c->dst_slice][y],
				       src.plane[p][c->src_level][volume(&src) ? z : c->src_slice][y], (c->size[0] + b - 1) / b);
}

static void result(const char *what, bool ok)
{
	ok = ok && !refused;
	printf("%s %s\n", ok ? "ok  " : "FAIL", what);
	failed += !ok;
	refused = 0;
}

static unsigned encode(const void *cmd)
{
	struct wm_kosm_cb cb = {.barrier_mode = WM_BARRIER_MODE_OPT};
	struct wm_kosm_enc e = {.cb = &cb};
	unsigned records = 0;

	used = 0;
	if (handle_blit_cmd(&e, cmd) != cmd)
		rule(false, "a command that is passed over");
	for (uint32_t at = 0; at < used; records++) {
		const uint32_t *r = (const void *)(stream + at);

		if (kosm_hdr_op(*r) == KOSM_OP_S_COPY_TEXTURE)
			copy_texture((const void *)r);
		at += kosm_hdr_words(*r) * 4;
	}
	rule(e.sub_ops == records, "the count of operations");
	return records;
}

static void check(const char *what, enum WMTPixelFormat format, enum WMTTextureType type, uint32_t w, uint32_t h,
		  uint32_t d, uint32_t layers, uint32_t levels)
{
	uint32_t seed = 1;

	memset(&src, 0, sizeof(src));
	src.info = (struct WMTTextureInfo){.pixel_format = format, .width = w, .height = h, .depth = d, .array_length = layers,
		.type = type, .mipmap_level_count = levels, .sample_count = 1};
	src.block = wm_kosm_bc_bytes(format) ? 4 : 1;
	dst = src;
	// A byte outside the texture stays 0 on both sides.
	for (unsigned p = 0; p <= planar(&src); p++)
		for (uint32_t l = 0; l < levels; l++)
			for (uint32_t s = 0; s < (volume(&src) ? side(d, l) : slices(&src)); s++)
				for (uint32_t y = 0; y < blocks(h, l, src.block); y++)
					for (uint32_t x = 0; x < blocks(w, l, src.block); x++)
						src.plane[p][l][s][y][x] = (seed = seed * 1664525 + 1013904223) >> 24 | 1;
	want = src;
	struct wmtcmd_blit_copy_texture c = {.type = WMTBlitCommandCopyTexture, .src = 1, .dst = 2};
	encode(&c);
	result(what, !memcmp(&want, &dst, sizeof(dst)));
}

int main(void)
{
	const enum WMTPixelFormat rgba = WMTPixelFormatRGBA8Unorm;

	check("one slice, 7 levels", rgba, WMTTextureType2D, 64, 33, 1, 1, 7);
	check("5 slices of 7 levels", rgba, WMTTextureType2DArray, 64, 33, 1, 5, 7);
	check("a cube", rgba, WMTTextureTypeCube, 32, 32, 1, 1, 6);
	check("a cube of 6 slices, as its view says it", rgba, WMTTextureTypeCube, 32, 32, 1, 6, 6);
	check("a plain texture with an array length", rgba, WMTTextureType2D, 32, 32, 1, 3, 2);
	check("two cubes", rgba, WMTTextureTypeCubeArray, 32, 32, 1, 2, 6);
	check("a volume, 12 deep, 6 levels", rgba, WMTTextureType3D, 37, 21, 12, 1, 6);
	check("a volume deeper than wide", rgba, WMTTextureType3D, 2, 3, 12, 1, 4);
	check("BC1, 3 slices down to a texel", WMTPixelFormatBC1_RGBA, WMTTextureType2DArray, 64, 32, 1, 3, 7);
	check("BC7, a volume", WMTPixelFormatBC7_RGBAUnorm, WMTTextureType3D, 32, 32, 8, 1, 6);
	check("depth with stencil, 4 slices", WMTPixelFormatDepth32Float_Stencil8, WMTTextureType2DArray, 48, 48, 1, 4, 3);
	check("depth, 4 slices", WMTPixelFormatDepth32Float, WMTTextureType2DArray, 48, 48, 1, 4, 1);

	struct wmtcmd_blit_copy_texture c = {.type = WMTBlitCommandCopyTexture, .src = 1, .dst = 2};
	src.info.sample_count = dst.info.sample_count = 4;
	result("several samples send nothing", !encode(&c));

	src.info.sample_count = dst.info.sample_count = 1;
	dst.info.width /= 2;
	result("a narrower destination sends nothing", !encode(&c));
	dst.info.width = src.info.width, dst.info.height /= 2;
	result("a lower destination sends nothing", !encode(&c));
	dst.info.height = src.info.height;
	c.dst = 1;
	result("a copy onto itself sends nothing", !encode(&c));
	result("Lens counts each of those four copies", left_out == 4);
	c.dst = 2;
	fail_after = 2 * sizeof(struct kosm_s_copy_texture);
	result("a full stream ends the copy", encode(&c) == 2);
	fail_after = ~0u;

	struct wmtcmd_blit_copy_from_buffer_to_buffer b = {.type = WMTBlitCommandCopyFromBufferToBuffer, .src = 5, .src_offset = 64,
		.dst = 6, .dst_offset = 128, .copy_length = 4096};
	unsigned n = encode(&b);
	const struct kosm_s_copy_buffer *r = (const void *)stream;
	result("a buffer is one record as before", n == 1 && kosm_hdr_op(r->hdr) == KOSM_OP_S_COPY_BUFFER && r->src.region == 5 &&
	       r->src.offset == 64 && r->dst.region == 6 && r->dst.offset == 128 && r->size == 4096);
	printf("copy_texture_wire_test: %s\n", failed ? "FAIL" : "PASS");
	return failed != 0;
}
