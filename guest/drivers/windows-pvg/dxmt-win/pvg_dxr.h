// SPDX-License-Identifier: MIT
// DXMT and winemetal share this private recording ABI. The geometry list is
// copied into the command allocator. Everything it references stays on GPU.
#pragma once

#include <stdint.h>

enum pvg_rt_operation {
	PVG_RT_BUILD,
	PVG_RT_CLONE,
	PVG_RT_COMPACT,
	PVG_RT_COMPACTED_SIZE,
	PVG_RT_CURRENT_SIZE,
	PVG_RT_TOOLS_SIZE,
	PVG_RT_SERIAL_SIZE,
	PVG_RT_TOOLS,
	PVG_RT_SERIALIZE,
	PVG_RT_DESERIALIZE,
};

// Format GUID and revision. The payload contains the inputs needed to
// rebuild the AS, with no Metal IDs, process addresses or driver objects.
#define PVG_RT_SERIAL_ID {0x4a13370d8e6e2b78ull, 0x5bad8bb094561d90ull, 0x3153415452584450ull, 1ull}

#define PVG_RT_PERFORM_UPDATE 32u
#define PVG_RT_MAX_GEOMETRIES 65536u
#define PVG_RT_MAX_INSTANCES  16777215u
#define PVG_RT_MAX_SOURCES    65536u

// DXGI format codes, checked against the Windows headers by DXMT.
enum pvg_rt_format {
	PVG_RT_R32G32B32A32_FLOAT = 2,
	PVG_RT_R32G32B32_FLOAT = 6,
	PVG_RT_R16G16B16A16_FLOAT = 10,
	PVG_RT_R16G16B16A16_UNORM = 11,
	PVG_RT_R16G16B16A16_SNORM = 13,
	PVG_RT_R32G32_FLOAT = 16,
	PVG_RT_R10G10B10A2_UNORM = 24,
	PVG_RT_R8G8B8A8_UNORM = 28,
	PVG_RT_R8G8B8A8_SNORM = 31,
	PVG_RT_R16G16_FLOAT = 34,
	PVG_RT_R16G16_UNORM = 35,
	PVG_RT_R16G16_SNORM = 37,
	PVG_RT_R32_UINT = 42,
	PVG_RT_R8G8_UNORM = 49,
	PVG_RT_R8G8_SNORM = 51,
	PVG_RT_R16_UINT = 57,
};

struct pvg_rt_geometry {
	uint64_t input, stride, transform, indices;
	uint32_t vertices, index_count;
	uint32_t format, index_format, flags, boxes;
};

struct pvg_rt_inputs {
	uint32_t top, flags, count, pointers;
	uint64_t instances;
	const struct pvg_rt_geometry *geometries;
};

struct pvg_rt_sizes {
	uint64_t result, build, update;
};

#ifdef WINEMETAL_API
// Private compute command, with the wmtcmd_base prefix.
#define PVG_RT_COMMAND 0x5254u
#define PVG_RT_PARALLEL 0x5255u
struct pvg_rt_command {
	uint16_t type, reserved[3];
	struct WMTMemoryPointer next;
	uint32_t operation;
	uint64_t src, dst, scratch;
	uint64_t src_buffer, dst_buffer;
	struct pvg_rt_inputs inputs;
};

#ifdef __cplusplus
extern "C" {
#endif
WINEMETAL_API bool RuxnKosmHasRaytracing(void);
WINEMETAL_API bool RuxnDXRLibraryExports(const void *, uint32_t, void *, bool (*)(void *, const char *));
struct pvg_dxr_facts;
WINEMETAL_API bool RuxnDXRLibraryFacts(const void *, uint32_t, void *, bool (*)(void *, const struct pvg_dxr_facts *));
// The device's work cannot go on as the program wants it: nothing more is handed
// over, and the driver reports the device removed.
WINEMETAL_API void RuxnKosmGiveUp(const char *why);
WINEMETAL_API bool RuxnKosmQueryAs2(const struct pvg_rt_inputs *, struct pvg_rt_sizes *);
#ifdef __cplusplus
}
#endif
#endif
