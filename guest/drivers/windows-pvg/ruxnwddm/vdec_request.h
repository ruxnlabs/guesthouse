// SPDX-License-Identifier: MIT
// The same layout in the miniport, ARM64, ARM64EC and WoW64. Each call
// carries its bytes inline, after the escape header and this request.
#ifndef RUXN_VDEC_REQUEST_H
#define RUXN_VDEC_REQUEST_H

#include "../ruxnmft/vdec_proto.h"

#define VIDEO_CHUNK (60u << 10)
#define VIDEO_BIT(codec) (1u << (codec))

enum video_op { VIDEO_PROBE = 1, VIDEO_OPEN, VIDEO_PUT, VIDEO_GET, VIDEO_CLOSE, VIDEO_TARGET, VIDEO_IDLE };

// OPEN.offset requests GPU output, OPEN.total confirms it. Keep the
// original request size so old drivers continue to return packed bytes.
// GPU2 pairs the UMD's staging lifetime with VIDEO_IDLE in the miniport.
#define VIDEO_GPU 0x32555047u

struct video_target {
	uint64_t address[2]; // lookup keys in the caller's GPU mappings
	uint32_t pitch[2];
};

struct video_request {
	uint32_t op, token;
	uint32_t codec, width, height; // PROBE returns a mask in codec
	uint32_t total, offset;       // PUT: unit, GET: packed picture
};

static inline int video_size(uint32_t w, uint32_t h)
{
	return w && h && w <= VDEC_MAX_SIDE && h <= VDEC_MAX_SIDE && w * h <= 8192u * 4352;
}

static inline uint32_t video_bytes(uint32_t w, uint32_t h)
{
	return w * h + ((w + 1) & ~1u) * ((h + 1) / 2);
}

#endif
