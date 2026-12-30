// SPDX-License-Identifier: MIT
// Stands in for the libraries build.sh packs.
static const unsigned char helper_0[200000];
#define HELPER_COUNT 11
static const char *const helper_names[HELPER_COUNT] = {
	"dxmt_clear_buffer", "dxmt_clear_texture_2d", "dxmt_copy_texture", "dxmt_resolve_region",
	"ruxn_rt_prepare", "ruxn_rt_repack", "ruxn_rt_size", "ruxn_rt_capture",
	"ruxn_rt_copy", "ruxn_rt_export", "ruxn_rt_capture_batch",
};
static const unsigned char *const helper_bytes[HELPER_COUNT] = {
	helper_0, helper_0, helper_0, helper_0,
	helper_0, helper_0, helper_0, helper_0,
	helper_0, helper_0, helper_0,
};
static const unsigned long helper_sizes[HELPER_COUNT] = {
	sizeof(helper_0), sizeof(helper_0), sizeof(helper_0), sizeof(helper_0),
	sizeof(helper_0), sizeof(helper_0), sizeof(helper_0), sizeof(helper_0),
	sizeof(helper_0), sizeof(helper_0), sizeof(helper_0),
};
