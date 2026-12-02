// SPDX-License-Identifier: GPL-2.0
/*
 * The driver's ioctls, in the order of ../uapi/pvg_drm.h and
 * ../uapi/kosm_drm.h: the device's own (pvg_bo.c, pvg_task.c, pvg_object.c)
 * and Kosmodrom's (pvg_kosm*.c).
 */

#include <drm/drm_drv.h>
#include <drm/drm_ioctl.h>

#include "pvg.h"
#include "pvg_task.h"

const struct drm_ioctl_desc pvg_ioctls[PVG_IOCTL_COUNT] = {
	DRM_IOCTL_DEF_DRV(PVG_GET_PARAM, pvg_get_param_ioctl, DRM_RENDER_ALLOW),
	DRM_IOCTL_DEF_DRV(PVG_BO_CREATE, pvg_bo_create_ioctl, DRM_RENDER_ALLOW),
	DRM_IOCTL_DEF_DRV(PVG_OBJECT_CREATE, pvg_object_create_ioctl, DRM_RENDER_ALLOW),
	DRM_IOCTL_DEF_DRV(PVG_OBJECT_DESTROY, pvg_object_destroy_ioctl, DRM_RENDER_ALLOW),
	DRM_IOCTL_DEF_DRV(PVG_OBJECT_PLACEMENT, pvg_object_placement_ioctl, DRM_RENDER_ALLOW),
	DRM_IOCTL_DEF_DRV(PVG_SUBMIT, pvg_submit_ioctl, DRM_RENDER_ALLOW),
	DRM_IOCTL_DEF_DRV(PVG_SYNC, pvg_sync_ioctl, DRM_RENDER_ALLOW),
	DRM_IOCTL_DEF_DRV(PVG_QUEUE, pvg_queue_ioctl, DRM_RENDER_ALLOW),
	DRM_IOCTL_DEF_DRV(PVG_WAIT, pvg_wait_ioctl, DRM_RENDER_ALLOW),
	DRM_IOCTL_DEF_DRV(PVG_BO_INFO, pvg_bo_info_ioctl, DRM_RENDER_ALLOW),
	DRM_IOCTL_DEF_DRV(PVG_BYPASS_OPEN, pvg_kosm_open_ioctl, DRM_RENDER_ALLOW),
	DRM_IOCTL_DEF_DRV(PVG_BYPASS_REGION, pvg_kosm_region_ioctl, DRM_RENDER_ALLOW),
	DRM_IOCTL_DEF_DRV(PVG_BYPASS_REGION_FREE, pvg_kosm_region_free_ioctl, DRM_RENDER_ALLOW),
	DRM_IOCTL_DEF_DRV(PVG_BYPASS_WAIT, pvg_kosm_wait_ioctl, DRM_RENDER_ALLOW),
	DRM_IOCTL_DEF_DRV(PVG_BYPASS_FENCE, pvg_kosm_fence_ioctl, DRM_RENDER_ALLOW),
	DRM_IOCTL_DEF_DRV(PVG_BYPASS_GATE, pvg_kosm_gate_ioctl, DRM_RENDER_ALLOW),
};
