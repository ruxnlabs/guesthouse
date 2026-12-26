// SPDX-License-Identifier: MIT
//
// Pure capability selection and raytracing prebuild sizing helpers for
// D3D12 Feature Level 12_2, Mesh Shader Tier 1, and DXR Tier 1.1.
// Kept self-contained (standard C11 types only) so both ruxnumd.dll and
// macOS host unit tests compile the exact same logic.

#ifndef UMD12_FL12_2_H
#define UMD12_FL12_2_H

#include <stdint.h>
#include "ruxnwddm_umd.h"

// Numeric values matching WDK d3d12umddi.h enums (static-asserted in umd12_adapter.c).
#define UMD12_PIPELINE_LEVEL_12_0	12u
#define UMD12_PIPELINE_LEVEL_12_1	13u
#define UMD12_PIPELINE_LEVEL_12_2	14u

#define UMD12_MESH_TIER_NONE		0u
#define UMD12_MESH_TIER_1		10u

#define UMD12_RT_TIER_NONE		0u
#define UMD12_RT_TIER_1_1		11u

// Matching kosm_records.h KOSM_AS_* shape constants (without pulling in kosm_records.h).
#define UMD12_KOSM_AS_TRIANGLES		0u
#define UMD12_KOSM_AS_INSTANCES		1u
#define UMD12_KOSM_AS_BOXES		2u
#define UMD12_KOSM_AS_MAX_COUNT		65535u

static inline int umd12_env_enabled(const char *val, uint32_t len)
{
	return val && len == 1u && val[0] == '1';
}

static inline int umd12_has_kosm_mesh(uint32_t kosm_version, uint32_t kosm_features)
{
	return kosm_version >= RUXNWDDM_UMD_KOSM_MESH_VERSION &&
	       (kosm_features & RUXNWDDM_UMD_KOSM_MESH) != 0u;
}

static inline int umd12_has_kosm_ray_query(uint32_t kosm_version, uint32_t kosm_features)
{
	return kosm_version >= RUXNWDDM_UMD_KOSM_RT_VERSION &&
	       (kosm_features & RUXNWDDM_UMD_KOSM_RAY_QUERY) != 0u;
}

// D3D12 mesh shaders and DXR are not yet implemented in DXMT/airconv
// (KOSM_FEATURE_MESH / KOSM_FEATURE_RAY_QUERY are used by Vulkan). Keep both
// disabled by default so UE5/D3D12 titles do not call unimplemented DXR
// CreateCommandSignature(DISPATCH_RAYS) / CreateStateObject / DispatchMesh
// paths, and allow opt-in via RUXN_MESH_SHADER=1 / RUXN_RAYTRACING=1.
static inline uint32_t umd12_select_mesh_tier(const char *env_val, uint32_t env_len,
					      uint32_t kosm_version, uint32_t kosm_features)
{
	if (!umd12_env_enabled(env_val, env_len))
		return UMD12_MESH_TIER_NONE;
	return umd12_has_kosm_mesh(kosm_version, kosm_features)
		? UMD12_MESH_TIER_1
		: UMD12_MESH_TIER_NONE;
}

static inline uint32_t umd12_select_raytracing_tier(const char *env_val, uint32_t env_len,
						    uint32_t kosm_version, uint32_t kosm_features)
{
	if (!umd12_env_enabled(env_val, env_len))
		return UMD12_RT_TIER_NONE;
	return umd12_has_kosm_ray_query(kosm_version, kosm_features)
		? UMD12_RT_TIER_1_1
		: UMD12_RT_TIER_NONE;
}

// Selects D3D12DDI_3DPIPELINELEVEL:
// - Explicit RUXNUMD_PIPELINE12=120|121|122 wins unconditionally.
// - Otherwise cap default auto-selection at 12_1 when KOSM_FEATURE_MESH is
//   present (keeping Mesh Shader Tier 1 and DXR Tier 1.1 active without
//   tripping Windows d3d12.dll mandatory FL 12_2 cap checks for VRS Tier 2,
//   Sampler Feedback Tier 0.9, Tiled Resources Tier 3, and Conservative
//   Rasterization Tier 3), else 12_0.
static inline uint32_t umd12_select_pipeline_level(const char *env_val, uint32_t env_len,
						   uint32_t kosm_version, uint32_t kosm_features,
						   uint32_t mesh_tier, uint32_t rt_tier)
{
	(void)mesh_tier;
	(void)rt_tier;
	if (env_val && env_len == 3u && env_val[0] == '1' && env_val[1] == '2') {
		if (env_val[2] == '0')
			return UMD12_PIPELINE_LEVEL_12_0;
		if (env_val[2] == '1')
			return UMD12_PIPELINE_LEVEL_12_1;
		if (env_val[2] == '2')
			return UMD12_PIPELINE_LEVEL_12_2;
	}
	if (umd12_has_kosm_mesh(kosm_version, kosm_features))
		return UMD12_PIPELINE_LEVEL_12_1;
	return UMD12_PIPELINE_LEVEL_12_0;
}

static inline uint64_t umd12_align_up_256(uint64_t v)
{
	return (v + 255ull) & ~255ull;
}

// Conservative 256-byte-aligned fallback prebuild sizing used if the host
// value query is unavailable (or when an application asks before winemetal
// has connected a Kosmodrom context).
static inline void umd12_rt_fallback_prebuild_sizes(uint32_t shape, uint64_t count,
						    uint64_t *result_out,
						    uint64_t *scratch_out,
						    uint64_t *update_scratch_out)
{
	uint64_t n = count ? count : 1ull;
	uint64_t per_item = (shape == UMD12_KOSM_AS_INSTANCES) ? 128ull :
			    (shape == UMD12_KOSM_AS_BOXES) ? 96ull : 160ull;
	uint64_t res = umd12_align_up_256(4096ull + n * per_item);
	uint64_t scratch = umd12_align_up_256(4096ull + n * (per_item / 2ull));
	uint64_t update = umd12_align_up_256(4096ull + n * 32ull);

	if (result_out)
		*result_out = res;
	if (scratch_out)
		*scratch_out = scratch;
	if (update_scratch_out)
		*update_scratch_out = update;
}

#endif
