// SPDX-License-Identifier: MIT
// A socket in place of KosmVdec. Exercise the same session table, frame
// assembly, wire requests, reply checks and download chunks as Windows.
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
#include "dxva-types.h"
#include "../../guest/drivers/windows-pvg/ruxnwddm/vdec_mux.h"
#include "../../guest/drivers/windows-pvg/ruxnwddm/dxva_vp9.h"
#include "../../guest/drivers/windows-pvg/ruxnwddm/dxva_av1.h"
static struct dxva_av1 a;

static int transfer(void *ctx, int writing, void *data, uint32_t len)
{
	int fd = *(int *)ctx;
	while (len) {
		uint8_t discard[4096];
		uint32_t n = len > sizeof(discard) ? sizeof(discard) : len;
		ssize_t done = writing ? write(fd, data, n) : read(fd, data ? data : discard, n);
		if (done <= 0) return 0;
		len -= done;
		if (data) data = (uint8_t *)data + done;
	}
	return 1;
}

static uint32_t receive(void *ctx, const uint8_t **data)
{
	static uint8_t reply[4096];
	*data = reply;
	ssize_t n = read(*(int *)ctx, reply, sizeof(reply));
	return n > 0 ? (uint32_t)n : 0;
}

static void *allocate(uint32_t n) { return malloc(n); }
static int fd;
static struct video_mux m = { .io = &fd, .transfer = transfer, .receive = receive, .alloc = allocate, .release = free };
static uint32_t w, h, token;

int begin(int socket, uint32_t codec, uint32_t width, uint32_t height)
{
	fd = socket;
	w = width;
	h = height;
	m.stamp = 0x7123456789abcdefull;
	struct video_request q = { .op = VIDEO_OPEN, .codec = codec, .width = w, .height = h };
	if (video_probe(&m) || video_call(&m, &fd, &m, &q, NULL, 0)) return 0;
	token = q.token;
	return video_active(&m);
}

int finish(void)
{
	int ok = video_exit(&m, &fd) == VIDEO_OK && !video_active(&m);
	av1_forget(&a.state);
	video_reset(&m);
	return ok;
}

static int picture(const uint8_t *unit, uint32_t len, uint8_t *nv12)
{
	struct video_request q = { .op = VIDEO_PUT, .total = len, .token = token };
	for (uint32_t at = 0; at < len;) {
		uint32_t n = len - at < VIDEO_CHUNK ? len - at : VIDEO_CHUNK;
		q.offset = at;
		if (video_call(&m, &fd, &m, &q, (uint8_t *)unit + at, n)) return 0;
		at += n;
	}
	if (q.width != w || q.height != h || q.total != video_bytes(w, h)) return 0;
	q.op = VIDEO_GET;
	for (uint32_t at = 0; at < q.total;) {
		uint32_t n = q.total - at < VIDEO_CHUNK ? q.total - at : VIDEO_CHUNK;
		q.offset = at;
		if (video_call(&m, &fd, &m, &q, nv12 + at, n)) return 0;
		at += n;
	}
	return 1;
}

int vp9(const uint8_t *bits, uint32_t size, uint8_t *nv12)
{
	DXVA_PicParams_VP9 p = { .width = w, .height = h };
	DXVA_Slice_VPx_Short s = { .SliceBytesInBuffer = size };
	const uint8_t *au;
	uint32_t len;
	return dxva_vp9(&p, &s, bits, size, w, h, &au, &len) && picture(au, len, nv12);
}

int av1(const DXVA_PicParams_AV1 *p, const DXVA_Tile_AV1 *tiles, uint32_t count,
	const uint8_t *bits, uint32_t size, uint8_t *nv12)
{
	struct bs_writer au = {0};
	int ok = dxva_av1_build(&a, &au, p, tiles, count, bits, size, w, h) && picture(au.buf, au.len, nv12);
	bs_free(&au);
	return ok;
}

// Hash only the active NV12 bytes, in the same order as d3d11vdec.
uint64_t reference_hash(const uint8_t *bytes, uint32_t len)
{
	uint64_t hash = 14695981039346656037ull;
	for (uint32_t i = 0; i < len; ++i) hash = (hash ^ bytes[i]) * 1099511628211ull;
	return hash;
}

#include "../../guest/drivers/windows-pvg/ruxnwddm/dxva_nal.h"
// SPS and PPS of the progressive High test stream made in dxva-nal.py.
int h264(const DXVA_Slice_H264_Short *s, uint32_t count, const uint8_t *bits, uint32_t size, uint8_t *nv12)
{
	DXVA_PicParams_H264 d = {0};
	DXVA_Qmatrix_H264 q;
	memset(&q, 16, sizeof(q));
	d.wFrameWidthInMbsMinus1 = w / 16 - 1;
	d.wFrameHeightInMbsMinus1 = h / 16 - 1;
	d.chroma_format_idc = d.frame_mbs_only_flag = d.direct_8x8_inference_flag = 1;
	d.num_ref_frames = 4;
	d.log2_max_pic_order_cnt_lsb_minus4 = 2;
	d.entropy_coding_mode_flag = d.weighted_pred_flag = d.transform_8x8_mode_flag = 1;
	d.num_ref_idx_l0_active_minus1 = 3;
	d.weighted_bipred_idc = 2;
	d.pic_init_qp_minus26 = -3;
	d.chroma_qp_index_offset = d.second_chroma_qp_index_offset = -2;
	d.deblocking_filter_control_present_flag = 1;
	struct bs_writer au = {0};
	int ok = dxva_h264_build(&au, &d, &q, s, count, bits, size, w, h) && picture(au.buf, au.len, nv12);
	bs_free(&au);
	return ok;
}
