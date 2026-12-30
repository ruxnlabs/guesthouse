// SPDX-License-Identifier: MIT
// clang -std=c11 -I. -I../ruxnwddm tests/dxr_plan_test.c -o dxr-plan
#include "../wm_kosm_rt_plan.h"
#include <assert.h>
#include <stdio.h>

static struct kosm_rt_caps caps = {
	.max_geometries = KOSM_AS2_GEOMETRIES_MOST,
	.max_instances = KOSM_AS2_INSTANCES_MOST,
	.max_primitives = KOSM_AS2_PRIMITIVES_MOST,
	.vertex_formats = UINT64_MAX,
};

static void formats(void)
{
	static const uint32_t formats[][3] = {
		{2, 31, 16}, {6, 30, 12}, {16, 29, 8}, {10, 27, 8}, {34, 25, 4},
		{13, 24, 8}, {37, 22, 4}, {11, 21, 8}, {35, 19, 4}, {31, 12, 4},
		{51, 10, 2}, {28, 9, 4}, {49, 7, 2}, {24, 41, 4},
	};
	struct pvg_rt_geometry desc = {
		.input = 0x100000008ull, .stride = 32, .vertices = 6, .transform = 0x1000, .flags = 3,
	};
	struct pvg_rt_inputs in = {.count = 1, .geometries = &desc};
	struct wm_rt_plan p;
	struct kosm_as_geometry g;
	for (size_t i = 0; i < sizeof(formats) / sizeof(*formats); ++i) {
		desc.format = formats[i][0];
		assert(wm_rt_plan(&caps, &in, &g, true, 0, &p));
		assert(!kosm_u64_get(g.input) && !kosm_u64_get(g.transform) && !kosm_u64_get(g.input_bytes));
		assert(g.vertex_format == formats[i][1] && g.flags == 7 && g.primitives == 2);
		assert(wm_rt_plan(&caps, &in, &g, false, 0, &p));
		assert(p.preparation == 0 && kosm_u64_get(g.input) == desc.input);
		assert(kosm_u64_get(g.input_bytes) == 5 * 32 + formats[i][2]);
		assert(kosm_u64_get(g.transform) == desc.transform);
		caps.vertex_formats &= ~(1ull << g.vertex_format);
		assert(!wm_rt_plan(&caps, &in, &g, true, 0, &p));
		caps.vertex_formats = UINT64_MAX;
	}
	desc.format = 99;
	assert(!wm_rt_plan(&caps, &in, &g, true, 0, &p));
}

static void bottom(void)
{
	struct pvg_rt_geometry d[2] = {
		{.input = 0x1002, .stride = 8, .vertices = 8, .format = PVG_RT_R16G16_FLOAT,
		 .indices = 0x2002, .index_count = 3, .index_format = PVG_RT_R16_UINT},
		{.input = 0x1008, .stride = 0, .vertices = 3, .format = PVG_RT_R32G32B32_FLOAT},
	};
	struct pvg_rt_inputs in = {.count = 2, .geometries = d};
	struct wm_rt_plan p;
	struct kosm_as_geometry g[2];
	assert(wm_rt_plan(&caps, &in, g, true, 0, &p) && p.preparation == 512);
	assert(!wm_rt_plan(&caps, &in, g, false, 0, &p));
	assert(wm_rt_plan(&caps, &in, g, false, 0x5000, &p));
	assert(p.type == KOSM_AS2_BOTTOM && p.preparation == 512);
	assert(kosm_u64_get(g[0].input) == 0x5000 && g[0].stride == 4 && g[0].primitives == 1);
	assert(g[0].index_type == KOSM_AS_INDEX_UINT16 && kosm_u64_get(g[0].indices) == 0x2002);
	assert(kosm_u64_get(g[1].input) == 0x5100 && g[1].stride == 12);
	d[0].index_format = PVG_RT_R32_UINT;
	assert(!wm_rt_plan(&caps, &in, g, false, 0x5000, &p));
	d[0].indices = 0x2000;
	assert(wm_rt_plan(&caps, &in, g, false, 0x5000, &p) && g[0].index_type == KOSM_AS_INDEX_UINT32);
	d[1].boxes = 1;
	d[1].stride = 24;
	assert(!wm_rt_plan(&caps, &in, g, true, 0, &p));
	d[0] = d[1];
	assert(wm_rt_plan(&caps, &in, g, false, 0, &p) && g[1].type == KOSM_AS_BOXES);
	assert(!g[1].vertex_format && !kosm_u64_get(g[0].input_bytes));
	d[0].vertices = KOSM_AS2_PRIMITIVES_MOST;
	assert(!wm_rt_plan(&caps, &in, g, true, 0, &p));
	d[0].vertices = 0;
	assert(wm_rt_plan(&caps, &in, g, false, 0, &p) && !kosm_u64_get(g[0].input));
	in.count = 0;
	assert(wm_rt_plan(&caps, &in, NULL, false, 0, &p));
	in.count = PVG_RT_MAX_GEOMETRIES + 1;
	assert(!wm_rt_plan(&caps, &in, NULL, true, 0, &p));
}

static void top(void)
{
	struct pvg_rt_inputs in = {.top = 1, .flags = PVG_RT_PERFORM_UPDATE, .count = 4, .instances = 0x1000};
	struct wm_rt_plan p;
	struct pvg_rt_sizes result;
	uint64_t sizes[] = {17, 257, 0};
	assert(wm_rt_plan(&caps, &in, NULL, false, 0x5000, &p));
	assert(p.type == KOSM_AS2_TOP && p.preparation == 512 && p.header == 336);
	assert(p.flags == KOSM_AS2_ALLOW_UPDATE && wm_rt_sizes(&p, sizes, &result));
	assert(result.result == 512 && result.build == 1024 && result.update == 512);
	in.flags = 0;
	assert(wm_rt_plan(&caps, &in, NULL, true, 0, &p));
	assert(wm_rt_sizes(&p, sizes, &result) && !result.update);
	sizes[1] = UINT64_MAX;
	assert(!wm_rt_sizes(&p, sizes, &result));
	in.flags = KOSM_AS2_PREFER_FAST_BUILD | KOSM_AS2_PREFER_FAST_TRACE;
	assert(!wm_rt_plan(&caps, &in, NULL, true, 0, &p));
	in.flags = 0;
	in.count = KOSM_AS2_INSTANCES_MOST + 1;
	assert(!wm_rt_plan(&caps, &in, NULL, true, 0, &p));
	in.count = 1;
	assert(!wm_rt_plan(&caps, &in, NULL, false, UINT64_MAX - 255, &p));
}

int main(void)
{
	formats();
	bottom();
	top();
	puts("DXR prebuild, update scratch and 14 geometry formats passed");
	return 0;
}
