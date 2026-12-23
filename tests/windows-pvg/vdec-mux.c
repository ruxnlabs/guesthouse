// SPDX-License-Identifier: MIT
#include <assert.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include "../../guest/drivers/windows-pvg/ruxnwddm/vdec_mux.h"
#include "../../guest/drivers/windows-pvg/ruxnwddm/kosm_dxva.h"

struct host {
	uint32_t serial, count;
	int old, wrong, reject, large, prefix, av1_missing;
	struct vdec_msg_hdr reply;
	struct vdec_surface_meta meta;
	int protected, grant, surface, copied, reads, freed, stale, full;
	enum video_copy result;
};

static int simulate(void *ctx, int write, void *data, uint32_t n)
{
	struct host *h = ctx;
	struct vdec_msg_hdr *r = &h->reply;
	if (write && r->cmd == VDEC_CMD_DECODE) {
		assert(n == r->payload_len);
		if (h->full) {
			r->cmd = VDEC_RSP_ERR;
			r->extra = VDEC_ERR_BACKPRESSURE;
			r->payload_len = 0;
		} else if (h->surface) {
			r->cmd = VDEC_RSP_SURFACE;
			r->extra = VIDEO_SURFACE_BASE;
			r->w = 32;
			r->h = 16;
			r->payload_len = sizeof(h->meta);
			h->meta = (struct vdec_surface_meta){
				.frame_id = h->meta.frame_id + !h->stale, .surface_handle = r->extra,
				.pts = ((uint64_t)r->pts_hi << 32) | r->pts_lo, .fourcc = VDEC_FOURCC_NV12,
				.width = 32, .height = 16, .crop_w = 32, .crop_h = 16,
				.y_stride = 32, .uv_stride = 32, .iosurface_id = 12,
			};
		} else if (!h->count || h->reject) {
			r->cmd = VDEC_RSP_ERR;
			r->extra = h->count ? 3 : 2;
			r->payload_len = 0;
		} else {
			r->cmd = VDEC_RSP_FRAME;
			r->w = h->large ? 64 : 32;
			r->h = 16;
			r->payload_len = video_bytes(r->w, r->h);
			r->pts_lo += h->wrong;
		}
	} else if (write) {
		assert(!r->cmd && n == sizeof(*r));
		memcpy(r, data, n);
		if (r->cmd == VDEC_CMD_OPEN) {
			h->surface = (r->session_id & VDEC_OPEN_IOSURFACE) && h->grant;
			if (h->av1_missing && r->extra == VDEC_CODEC_AV1) {
				r->cmd = VDEC_RSP_ERR;
				return 1;
			}
			if (r->session_id & VDEC_OPEN_RESET) {
				assert(!h->count);
				r->extra = h->old ? 0 : VDEC_FEAT_RESET;
			} else r->extra = h->surface ? VDEC_FEAT_IOSURFACE : 0;
			r->session_id = ++h->serial;
			h->count++;
			r->cmd = VDEC_RSP_OK;
		} else if (r->cmd == VDEC_CMD_CLOSE) {
			if (!h->count) {
				r->cmd = VDEC_RSP_ERR;
				r->extra = 2;
				return 1;
			}
			h->count--;
			r->cmd = VDEC_RSP_DONE;
		} else if (r->cmd == VDEC_CMD_FREE_SURFACE) {
			assert(r->extra == h->meta.surface_handle && h->copied + h->reads > h->freed);
			h->freed++;
			r->cmd = VDEC_RSP_DONE;
		} else if (r->cmd == VDEC_CMD_READ_SURFACE) {
			assert(r->extra == h->meta.surface_handle);
			h->reads++;
			r->cmd = VDEC_RSP_FRAME;
			r->w = 32;
			r->h = 16;
			r->pts_lo = (uint32_t)h->meta.pts;
			r->pts_hi = h->meta.pts >> 32;
			r->payload_len = video_bytes(r->w, r->h);
		} else assert(r->cmd == VDEC_CMD_DECODE);
	} else if (r->cmd == VDEC_RSP_SURFACE && n == sizeof(h->meta)) {
		memcpy(data, &h->meta, n);
		r->cmd = VDEC_RSP_DONE;
		r->payload_len = 0;
	} else if (r->cmd == VDEC_RSP_FRAME && n == r->payload_len) {
		assert((data == NULL) == (h->large || h->wrong));
		if (data) memset(data, r->session_id, n);
		r->cmd = VDEC_RSP_DONE;
		r->payload_len = 0;
	} else {
		assert(n == sizeof(*r) && r->cmd);
		memcpy(data, r, n);
		if (r->cmd != VDEC_RSP_FRAME && r->cmd != VDEC_RSP_SURFACE) r->cmd = 0;
	}
	return 1;
}

static uint32_t receive(void *ctx, const uint8_t **data)
{
	static uint8_t bytes[128];
	struct host *h = ctx;
	*data = bytes;
	if (h->prefix == 2) {
		// Simulate a previous owner, then an ACK split across reads.
		memset(bytes, 0x7f, sizeof(bytes));
		memcpy(bytes + sizeof(bytes) - 7, &h->reply, 7);
		h->prefix--;
		return sizeof(bytes);
	}
	if (h->prefix) {
		memcpy(bytes, (uint8_t *)&h->reply + 7, sizeof(h->reply) - 7);
		h->prefix--;
		h->reply.cmd = 0;
		return sizeof(h->reply) - 7;
	}
	assert(simulate(ctx, 0, bytes, sizeof(h->reply)));
	return sizeof(h->reply);
}

static void *allocate(uint32_t n) { return malloc(n); }

static int protected_import(void *io) { return ((struct host *)io)->protected; }

static enum video_copy copy(void *io, const struct video_target *target, const struct vdec_surface_meta *meta)
{
	struct host *h = io;
	assert(h->protected && h->grant && target->address[0] == 128 && target->address[1] == 2048);
	assert(meta->surface_handle == h->meta.surface_handle && h->reply.cmd == 0);
	if (h->result == VIDEO_COPIED) h->copied++;
	return h->result;
}

static void test_surface_metadata(void)
{
	struct video_session s = { .width = 32, .height = 16, .frame_id = 17, .surface = 1 };
	struct vdec_msg_hdr r = { .w = 31, .h = 15, .extra = VIDEO_SURFACE_BASE + VIDEO_SURFACE_SLOTS - 1 };
	struct vdec_surface_meta v = { .frame_id = 18, .pts = 44, .iosurface_id = 7, .surface_handle = r.extra,
		.width = 31, .height = 15, .fourcc = VDEC_FOURCC_NV12, .flags = 1,
		.crop_w = 31, .crop_h = 15, .y_stride = 31, .uv_stride = 32 };
	assert(video_surface_valid(&s, &r, &v, 44));
	assert(!video_surface_valid(&s, &r, &v, 45));
	for (int i = 0; i < 10; ++i) {
		struct vdec_surface_meta bad = v;
		switch (i) {
		case 0: bad.uv_stride--; break;
		case 1: bad.y_stride = UINT32_MAX; break;
		case 2: bad.flags = 2; break;
		case 3: bad.fourcc = VDEC_FOURCC_P010; break;
		case 4: bad.frame_id = s.frame_id; break;
		case 5: bad.crop_h++; break;
		case 6: bad.iosurface_id = 0; break;
		case 7: bad.surface_handle--; break;
		case 8: bad.reserved = 1; break;
		case 9: bad.status = 1; break;
		}
		assert(!video_surface_valid(&s, &r, &bad, 44));
	}
	v.surface_handle = ++r.extra;
	assert(!video_surface_valid(&s, &r, &v, 44));
	v.surface_handle = r.extra = VIDEO_SURFACE_BASE - 1;
	assert(!video_surface_valid(&s, &r, &v, 44));
}

static void test_import(void)
{
	struct host h = {0};
	struct video_mux m = { .io = &h, .transfer = simulate, .receive = receive, .alloc = allocate, .release = free,
			       .protected_import = protected_import, .copy = copy };
	int device = 0, process = 0, other = 0;
	struct video_request open = { .op = VIDEO_OPEN, .codec = VDEC_CODEC_AV1, .width = 32, .height = 16,
				     .offset = VIDEO_GPU };
	struct video_target planes = { .address = {128, 2048}, .pitch = {32, 32} };
	uint8_t bytes[768] = {0};
	assert(kosm_dxva_fits(1024, 512, 32, 32, 16, 0));
	assert(kosm_dxva_fits(1u << 22, 256, 16384, 64, 32, 0));
	assert(!kosm_dxva_fits(1u << 22, 256, 16388, 64, 32, 0));
	assert(!kosm_dxva_fits(1u << 22, 256, 65536, 64, 32, 1));
	assert(!kosm_dxva_fits(1023, 512, 32, 32, 16, 0));
	assert(!kosm_dxva_fits(1024, UINT32_MAX, UINT32_MAX, 32, 16, 0));
	assert(!kosm_dxva_fits(1024, 0, 32, 33, 15, 1));
	assert(video_probe(&m) == VIDEO_OK);
	// Old graphics host, old decoder, then both supporting the copy.
	for (int i = 0; i < 3; i++) {
		h.protected = i != 0;
		h.grant = i != 1;
		assert(video_call(&m, &device, &process, &open, NULL, 0) == VIDEO_OK);
		assert(open.total == (i == 2 ? VIDEO_GPU : 0));
		if (i < 2) assert(video_exit(&m, &device) == VIDEO_OK);
	}
	struct video_request target = { .op = VIDEO_TARGET, .token = open.token };
	assert(video_call(&m, &device, &other, &target, (void *)&planes, sizeof(planes)) == VIDEO_INVALID);
	assert(video_call(&m, &other, &process, &target, (void *)&planes, sizeof(planes)) == VIDEO_INVALID);
	assert(video_call(&m, &device, &process, &target, (void *)&planes, sizeof(planes)-1) == VIDEO_INVALID);
	for (int i = 0; i < 4; ++i) {
		struct video_request q = { .op = VIDEO_PUT, .total = 1, .token = open.token };
		if (i != 1)
			assert(video_call(&m, &device, &process, &target, (void *)&planes, sizeof(planes)) == VIDEO_OK);
		h.result = i == 2 ? VIDEO_NO_COPY : VIDEO_COPIED;
		h.stale = i == 3;
		assert(video_call(&m, &device, &process, &q, bytes, 1) == (i == 3 ? VIDEO_REJECTED : VIDEO_OK));
		if (i == 0) assert(!q.total && q.width == 32 && q.height == 16);
		if (i == 1 || i == 2) {
			assert(q.total == sizeof(bytes));
			q.op = VIDEO_GET;
			assert(video_call(&m, &device, &process, &q, bytes, sizeof(bytes)) == VIDEO_OK);
		}
	}
	assert(!h.count && h.copied == 1 && h.reads == 2 && h.freed == 3);
	h.stale = 0;
	for (int full = 1; full >= 0; --full) {
		h.full = full;
		assert(video_call(&m, &device, &process, &open, NULL, 0) == VIDEO_OK);
		target.token = open.token;
		assert(video_call(&m, &device, &process, &target, (void *)&planes, sizeof(planes)) == VIDEO_OK);
		struct video_request q = { .op = VIDEO_PUT, .total = 1, .token = open.token };
		h.result = VIDEO_FAILED;
		assert(video_call(&m, &device, &process, &q, bytes, 1) == (full ? VIDEO_REJECTED : VIDEO_LOST));
		assert(h.freed == 3); // Never FREE a copy with unknown completion.
	}
	video_reset(&m);
}

int main(void)
{
	test_surface_metadata();
	test_import();
	struct host h = { .old = 1 };
	struct video_mux m = { .io = &h, .transfer = simulate, .receive = receive, .alloc = allocate, .release = free };
	struct video_request open = { .op = VIDEO_OPEN, .codec = VDEC_CODEC_VP9, .width = 32, .height = 16 };
	int devices[17], procs[5];
	uint32_t tokens[16];
	uint8_t bytes[768] = {0};

	m.stamp = INT64_MAX - 1;
	assert(video_stamp(&m) == INT64_MAX && video_stamp(&m) == 1);
	m.stamp = UINT64_MAX;
	assert(video_stamp(&m) == 1);
	assert(video_probe(&m) == VIDEO_LOST && !m.profiles && !h.count);
	h.old = 0;
	h.prefix = 2;
	h.av1_missing = 1;
	assert(video_probe(&m) == VIDEO_OK && !h.count);
	assert(m.profiles == (VIDEO_BIT(VDEC_CODEC_VP9) | VIDEO_BIT(VDEC_CODEC_H264) | VIDEO_BIT(VDEC_CODEC_HEVC)));
	uint32_t initial = h.serial;
	for (int i = 0; i < 17; ++i) {
		struct video_request probe = { .op = VIDEO_PROBE };
		assert(video_call(&m, devices + i, procs, &probe, NULL, 0) == VIDEO_OK);
		assert(probe.codec == m.profiles && h.serial == initial);
	}
	// Reacquiring the exclusive handle still resets the previous owner.
	h.av1_missing = 0;
	assert(video_probe(&m) == VIDEO_OK && !h.count && h.serial == initial + 4);
	assert(m.profiles & VIDEO_BIT(VDEC_CODEC_AV1));
	video_reset(&m);
	assert(!m.profiles);
	assert(video_probe(&m) == VIDEO_OK && !h.count && (m.profiles & VIDEO_BIT(VDEC_CODEC_AV1)));
	assert(video_size(8192, 4352) && !video_size(8192, 4353) && !video_size(UINT32_MAX, 1));
	for (int i = 0; i < 16; ++i) {
		assert(video_call(&m, devices + i, procs + i/4, &open, NULL, 0) == VIDEO_OK);
		tokens[i] = open.token;
		if (!i) {
			h.av1_missing = 1;
			assert(video_probe(&m) == VIDEO_OK && h.count == 1 && !(m.profiles & VIDEO_BIT(VDEC_CODEC_AV1)));
			h.av1_missing = 0;
			assert(video_probe(&m) == VIDEO_OK && h.count == 1 && (m.profiles & VIDEO_BIT(VDEC_CODEC_AV1)));
			m.serial = UINT32_MAX;
		}
		else assert(tokens[i] != tokens[0]);
		if (i == 3) assert(video_call(&m, devices + 4, procs, &open, NULL, 0) == VIDEO_BUSY);
	}
	assert(video_probe(&m) == VIDEO_BUSY);
	assert(h.count == 16 && video_call(&m, devices + 16, procs + 4, &open, NULL, 0) == VIDEO_BUSY);
	struct video_request q = { .op = VIDEO_PUT, .total = 15, .token = tokens[0] };
	assert(video_call(&m, devices + 1, procs, &q, bytes, 8) == VIDEO_INVALID);
	assert(video_call(&m, devices, procs + 1, &q, bytes, 8) == VIDEO_INVALID);
	assert(video_call(&m, devices, procs, &q, bytes, 8) == VIDEO_OK);
	q.offset = UINT32_MAX;
	assert(video_call(&m, devices, procs, &q, bytes, 7) == VIDEO_INVALID);
	q.offset = 8;
	assert(video_call(&m, devices, procs, &q, bytes, 8) == VIDEO_INVALID);
	assert(video_call(&m, devices, procs, &q, bytes, 7) == VIDEO_OK);
	q.op = VIDEO_GET;
	q.offset = 0;
	assert(q.total == sizeof(bytes));
	assert(video_call(&m, devices, procs, &q, bytes, 7) == VIDEO_OK);
	assert(video_call(&m, devices, procs, &q, bytes, 7) == VIDEO_INVALID);
	q.offset = 7;
	assert(video_call(&m, devices, procs, &q, bytes + 7, sizeof(bytes)-7) == VIDEO_OK);
	assert(bytes[0] && bytes[0] == bytes[767]);
	for (int i = 1; i <= 3; i++) {
		h.wrong = i == 1;
		h.reject = i == 2;
		h.large = i == 3;
		q = (struct video_request){ .op = VIDEO_PUT, .total = 1, .token = tokens[i] };
		assert(video_call(&m, devices + i, procs, &q, bytes, 1) == VIDEO_REJECTED);
		assert(h.count == 16u - i);
	}
	q.total = 128;
	q.token = tokens[0];
	assert(video_call(&m, devices, procs, &q, bytes, 1) == VIDEO_OK);
	assert(video_exit(&m, devices) == VIDEO_OK && h.count == 12);
	assert(video_call(&m, devices, procs, &q, bytes, 1) == VIDEO_INVALID);
	for (int i = 4; i < 16; ++i) assert(video_exit(&m, devices+i) == VIDEO_OK);
	assert(!h.count && !video_active(&m));
	for (int closing = 0; closing < 2; closing++) {
		h.serial = 0;
		for (int i = 0; i < 2; i++) {
			assert(video_call(&m, devices + i, procs, &open, NULL, 0) == VIDEO_OK);
			tokens[i] = open.token;
		}
		// One partial unit is still charged to the other session.
		q = (struct video_request){ .op = VIDEO_PUT, .total = 2, .token = tokens[1] };
		assert(video_call(&m, devices + 1, procs, &q, bytes, 1) == VIDEO_OK);
		h.count = h.serial = 0;
		q = (struct video_request){ .op = closing ? VIDEO_CLOSE : VIDEO_PUT, .total = 1, .token = tokens[0] };
		assert(video_call(&m, devices, procs, &q, bytes, !closing) == VIDEO_LOST);
		video_reset(&m); // disconnect on VIDEO_LOST
		assert(!video_active(&m) && video_probe(&m) == VIDEO_OK);
		h.serial = 0;
		assert(video_call(&m, devices, procs, &open, NULL, 0) == VIDEO_OK);
		assert(open.token != tokens[0] && open.token != tokens[1]);
		q = (struct video_request){ .op = VIDEO_GET, .token = tokens[1] };
		assert(video_call(&m, devices + 1, procs, &q, bytes, 1) == VIDEO_INVALID);
		assert(video_exit(&m, devices) == VIDEO_OK && !h.count);
	}
	// The new helper allocates id 1 while the old session is idle.
	assert(video_call(&m, devices, procs, &open, NULL, 0) == VIDEO_OK && h.serial > 1);
	h.count = h.serial = 0;
	assert(video_call(&m, devices + 1, procs, &open, NULL, 0) == VIDEO_LOST);
	video_reset(&m);
	h.count = 0;
	assert(video_probe(&m) == VIDEO_OK && !video_active(&m));
	video_reset(&m);
	puts("Video sessions, ownership, limits, short transfers and cleanup passed");
}
