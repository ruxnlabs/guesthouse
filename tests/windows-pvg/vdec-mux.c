// SPDX-License-Identifier: MIT
#include <assert.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include "../../guest/drivers/windows-pvg/ruxnwddm/vdec_mux.h"

struct host {
	uint32_t serial, count;
	int old, wrong, reject, large, prefix, av1_missing;
	struct vdec_msg_hdr reply;
};

static int simulate(void *ctx, int write, void *data, uint32_t n)
{
	struct host *h = ctx;
	struct vdec_msg_hdr *r = &h->reply;
	if (write && r->cmd == VDEC_CMD_DECODE) {
		assert(n == r->payload_len);
		if (!h->count || h->reject) {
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
			if (h->av1_missing && r->extra == VDEC_CODEC_AV1) {
				r->cmd = VDEC_RSP_ERR;
				return 1;
			}
			if (r->session_id & VDEC_OPEN_RESET) {
				assert(!h->count);
				r->extra = h->old ? 0 : VDEC_FEAT_RESET;
			} else r->extra = 0;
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
		} else assert(r->cmd == VDEC_CMD_DECODE);
	} else if (r->cmd == VDEC_RSP_FRAME && n == r->payload_len) {
		assert((data == NULL) == (h->large || h->wrong));
		if (data) memset(data, r->session_id, n);
		r->cmd = VDEC_RSP_DONE;
		r->payload_len = 0;
	} else {
		assert(n == sizeof(*r) && r->cmd);
		memcpy(data, r, n);
		if (r->cmd != VDEC_RSP_FRAME) r->cmd = 0;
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

int main(void)
{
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
