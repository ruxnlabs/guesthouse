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
	uint32_t libraries, exports, bindings;
	uint32_t only; // the ray generation shader the kernel is for, 0: all of them
};

// Such a kernel writes 1 here, behind the D3D12_DISPATCH_RAYS_DESC it is given,
// when the record names another shader. It runs nothing then.
#define PVG_DXR_FOREIGN 104u

// In flags, beside Direct3D's: every TraceRay site with its own copy of the hit
// and miss shaders, or one copy for all sites of a depth. Neither: by size.
#define PVG_DXR_COPY 0x40000000u
#define PVG_DXR_SHARE 0x80000000u

// What a shader may run, by the flags of its rays. Bits by DXIL's shader kind.
#define PVG_DXR_KIND(stage) (1u << (stage))
enum pvg_dxr_stage {
	PVG_DXR_RAYGEN = 7, PVG_DXR_INTERSECTION, PVG_DXR_ANY_HIT, PVG_DXR_CLOSEST_HIT, PVG_DXR_MISS, PVG_DXR_CALLABLE
};

struct pvg_dxr_facts {
	uint32_t selector, stage, runs;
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
