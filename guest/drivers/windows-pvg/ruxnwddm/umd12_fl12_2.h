// SPDX-License-Identifier: MIT
//
// Pure capability selection helpers for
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

static inline int umd12_env_enabled(const char *val, uint32_t len)
{
	return val && len == 1u && val[0] == '1';
}

static inline int umd12_has_kosm_mesh(uint32_t kosm_version, uint32_t kosm_features)
{
	return kosm_version >= RUXNWDDM_UMD_KOSM_MESH_VERSION &&
	       (kosm_features & RUXNWDDM_UMD_KOSM_MESH) != 0u;
}

// Mesh shaders remain opt-in for driver tests.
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
	// This is the kernel caps filter. The adapter additionally checks
	// RT v2 storage and render-stage queries through winemetal before
	// exposing the experimental tier to the requesting process.
	if (umd12_env_enabled(env_val, env_len) &&
	    kosm_version >= RUXNWDDM_UMD_KOSM_RT_VERSION &&
	    (kosm_features & RUXNWDDM_UMD_KOSM_RAY_QUERY))
		return UMD12_RT_TIER_1_1;
	return UMD12_RT_TIER_NONE;
}

// Selects D3D12DDI_3DPIPELINELEVEL:
// - Explicit RUXNUMD_PIPELINE12=120|121|122 wins unconditionally.
// - Otherwise cap default auto-selection at 12_1 when KOSM_FEATURE_MESH is
//   present (avoids Windows d3d12.dll mandatory FL 12_2 cap checks for VRS Tier 2,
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

#endif
