// SPDX-License-Identifier: MIT
//
// The throwaway colour target of a pass that has a size and no attachment
// (translate.c). The device fails a command buffer holding such a pass
// bare, and an engine's passes that only write UAVs (Unreal's shadow maps)
// must run, so the pass draws into this R8 texture with nothing loaded,
// stored or written (its pipelines mask it, wm_pipelines.c).
//
// One texture serves every such pass, made at the first and kept: D3D12
// passes of this kind are 16384 x 16384 (DXMT's size for a pass with no
// target), 256 MiB of R8. A larger pass makes a larger one; the old one
// goes when the last command buffer that named it is done, since a command
// buffer holds what its passes name (wm_hold).

#include "wm_internal.h"

// The largest 2D texture the device makes (Metal's on these GPUs).
#define MOST_TARGET_SIDE 16384u

static obj_handle_t target;
static uint32_t target_width, target_height;

// Under winemetal's lock (encoders are begun under it; the lock is the
// same thread's to take again in newTexture).
obj_handle_t wm_no_attachment_target(void *context, uint32_t width, uint32_t height, const char **why)
{
	struct WMTTextureInfo info;
	obj_handle_t h;

	(void)context;
	if (width > MOST_TARGET_SIDE || height > MOST_TARGET_SIDE) {
		*why = "a pass with no attachment larger than the device's largest texture";
		return 0;
	}
	if (target && width <= target_width && height <= target_height)
		return target;
	memset(&info, 0, sizeof(info));
	info.pixel_format = WMTPixelFormatR8Unorm;
	info.width = width > target_width ? width : target_width;
	info.height = height > target_height ? height : target_height;
	info.depth = 1;
	info.array_length = 1;
	info.type = WMTTextureType2D;
	info.mipmap_level_count = 1;
	info.sample_count = 1;
	info.usage = WMTTextureUsageRenderTarget;
	info.options = WMTResourceStorageModePrivate;
	h = MTLDevice_newTexture(0, &info);
	if (!h) {
		*why = "a pass with no attachment, and no throwaway target could be made for it";
		return 0;
	}
	pvg_log("a %ux%u R8 target made for passes with no attachment (handle %llu)", info.width, info.height,
		(unsigned long long)h);
	if (target)
		wm_release(target);
	target = h;
	target_width = info.width;
	target_height = info.height;
	return target;
}
