// SPDX-License-Identifier: MIT
// Private state-object input to airconv. The header is followed by exports,
// local bindings, then count-prefixed DXBC libraries, each padded to 4 bytes.
#pragma once
#include <stdint.h>

#define PVG_DXR_LIBRARY 0x52585650u
#define PVG_DXR_VERSION 1u
#define PVG_DXR_DISPATCH_SRV 0xfffffffeu
#define PVG_DXR_LOCAL_BUFFER 0xfffffffdu
#define PVG_DXR_MAX_EXPORTS 4096u
#define PVG_DXR_MAX_LIBRARIES PVG_DXR_MAX_EXPORTS
#define PVG_DXR_MAX_DEPTH 31u

struct pvg_dxr_pipeline {
	uint32_t magic, version, depth, flags;
	uint32_t libraries, exports, bindings, reserved;
};

struct pvg_dxr_export {
	uint32_t library, source, selector;
};

// Root bindings use D3D12_ROOT_PARAMETER_TYPE. A descriptor range uses
// (heap slot << 8) | 0x10 | range type, count descriptors at the table VA.
struct pvg_dxr_binding {
	uint32_t selector, space, reg, kind, offset, count;
};

struct pvg_dxr_identifier {
	uint32_t shader, any_hit, intersection, group;
	uint32_t family, reserved[3];
};

// The state object rejects collisions before exposing its identifiers.
static inline uint32_t pvg_dxr_selector(const char *p, uint32_t length)
{
	uint32_t v = 2166136261u;
	for (uint32_t i = 0; i < length; ++i)
		v = (v ^ (unsigned char)p[i]) * 16777619u;
	return v ? v : 1;
}
