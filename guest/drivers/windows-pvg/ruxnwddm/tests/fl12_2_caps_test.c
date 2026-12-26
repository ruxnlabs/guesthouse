// SPDX-License-Identifier: MIT
//
// Host C11 unit test for D3D12 Feature Level 12_2, Mesh Shader Tier 1,
// DXR Tier 1.1 gating, and fallback AS prebuild sizing (umd12_fl12_2.h).

#include <assert.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>

#include "../umd12_fl12_2.h"

static void test_auto_selection(void)
{
	const uint32_t v10 = RUXNWDDM_UMD_KOSM_MESH_VERSION;
	const uint32_t v12 = RUXNWDDM_UMD_KOSM_RT_VERSION;
	const uint32_t mesh_only = RUXNWDDM_UMD_KOSM_MESH;
	const uint32_t mesh_and_rt = RUXNWDDM_UMD_KOSM_MESH | RUXNWDDM_UMD_KOSM_RAY_QUERY;

	// Pre-1.10 host: FL 12_0, no mesh, no RT (even with opt-in).
	assert(umd12_select_mesh_tier(NULL, 0, ((1u << 16) | 9u), mesh_and_rt) == UMD12_MESH_TIER_NONE);
	assert(umd12_select_mesh_tier("1", 1, ((1u << 16) | 9u), mesh_and_rt) == UMD12_MESH_TIER_NONE);
	assert(umd12_select_raytracing_tier(NULL, 0, ((1u << 16) | 9u), mesh_and_rt) == UMD12_RT_TIER_NONE);
	assert(umd12_select_raytracing_tier("1", 1, ((1u << 16) | 9u), mesh_and_rt) == UMD12_RT_TIER_NONE);
	assert(umd12_select_pipeline_level(NULL, 0, ((1u << 16) | 9u), mesh_and_rt,
					   UMD12_MESH_TIER_NONE, UMD12_RT_TIER_NONE) == UMD12_PIPELINE_LEVEL_12_0);

	// 1.10 host with mesh only: default FL 12_1, mesh and RT default OFF.
	uint32_t m10 = umd12_select_mesh_tier(NULL, 0, v10, mesh_only);
	uint32_t r10 = umd12_select_raytracing_tier(NULL, 0, v10, mesh_only);
	assert(m10 == UMD12_MESH_TIER_NONE);
	assert(r10 == UMD12_RT_TIER_NONE);
	assert(umd12_select_mesh_tier("1", 1, v10, mesh_only) == UMD12_MESH_TIER_1);
	assert(umd12_select_raytracing_tier("1", 1, v10, mesh_only) == UMD12_RT_TIER_NONE);
	assert(umd12_select_pipeline_level(NULL, 0, v10, mesh_only, m10, r10) == UMD12_PIPELINE_LEVEL_12_1);

	// 1.12 host with mesh + ray_query: default FL 12_1, mesh and RT default OFF
	// until explicitly enabled via RUXN_MESH_SHADER=1 / RUXN_RAYTRACING=1.
	uint32_t m12 = umd12_select_mesh_tier(NULL, 0, v12, mesh_and_rt);
	uint32_t r12 = umd12_select_raytracing_tier(NULL, 0, v12, mesh_and_rt);
	assert(m12 == UMD12_MESH_TIER_NONE);
	assert(r12 == UMD12_RT_TIER_NONE);
	assert(umd12_select_mesh_tier("1", 1, v12, mesh_and_rt) == UMD12_MESH_TIER_1);
	assert(umd12_select_raytracing_tier("1", 1, v12, mesh_and_rt) == UMD12_RT_TIER_1_1);
	assert(umd12_select_pipeline_level(NULL, 0, v12, mesh_and_rt, m12, r12) == UMD12_PIPELINE_LEVEL_12_1);

	// Explicit =0 stays OFF and keeps FL 12_1.
	uint32_t r_off = umd12_select_raytracing_tier("0", 1, v12, mesh_and_rt);
	assert(r_off == UMD12_RT_TIER_NONE);
	assert(umd12_select_pipeline_level(NULL, 0, v12, mesh_and_rt, m12, r_off) == UMD12_PIPELINE_LEVEL_12_1);

	uint32_t m_off = umd12_select_mesh_tier("0", 1, v12, mesh_and_rt);
	assert(m_off == UMD12_MESH_TIER_NONE);
	assert(umd12_select_pipeline_level(NULL, 0, v12, mesh_and_rt, m_off, r12) == UMD12_PIPELINE_LEVEL_12_1);
}

static void test_env_overrides(void)
{
	const uint32_t v12 = RUXNWDDM_UMD_KOSM_RT_VERSION;
	const uint32_t all = RUXNWDDM_UMD_KOSM_MESH | RUXNWDDM_UMD_KOSM_RAY_QUERY;

	assert(umd12_select_pipeline_level("120", 3, v12, all, UMD12_MESH_TIER_1, UMD12_RT_TIER_1_1) ==
	       UMD12_PIPELINE_LEVEL_12_0);
	assert(umd12_select_pipeline_level("121", 3, v12, all, UMD12_MESH_TIER_1, UMD12_RT_TIER_1_1) ==
	       UMD12_PIPELINE_LEVEL_12_1);
	assert(umd12_select_pipeline_level("122", 3, 0, 0, UMD12_MESH_TIER_NONE, UMD12_RT_TIER_NONE) ==
	       UMD12_PIPELINE_LEVEL_12_2);
	// Malformed env string falls back to default auto selection (12_1).
	assert(umd12_select_pipeline_level("123", 3, v12, all, UMD12_MESH_TIER_1, UMD12_RT_TIER_1_1) ==
	       UMD12_PIPELINE_LEVEL_12_1);
}

static void test_prebuild_fallback(void)
{
	uint64_t res = 0, scratch = 0, update = 0;

	umd12_rt_fallback_prebuild_sizes(UMD12_KOSM_AS_TRIANGLES, 1000, &res, &scratch, &update);
	assert(res >= 4096 && (res & 255ull) == 0);
	assert(scratch >= 4096 && (scratch & 255ull) == 0);
	assert(update >= 4096 && (update & 255ull) == 0);

	uint64_t tlas_res = 0, tlas_scratch = 0, tlas_upd = 0;
	umd12_rt_fallback_prebuild_sizes(UMD12_KOSM_AS_INSTANCES, 0, &tlas_res, &tlas_scratch, &tlas_upd);
	assert(tlas_res >= 4096 && (tlas_res & 255ull) == 0);
	assert(tlas_scratch >= 4096 && (tlas_scratch & 255ull) == 0);
}

int main(void)
{
	test_auto_selection();
	test_env_overrides();
	test_prebuild_fallback();
	printf("fl12_2_caps_test: all assertions passed\n");
	return 0;
}
