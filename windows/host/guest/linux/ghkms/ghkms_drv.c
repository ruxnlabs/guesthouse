// SPDX-License-Identifier: GPL-2.0-or-later
/*
 * ghkms: the display of a Linux guest on Guesthouse's Windows host, for a compositor that draws on
 * the host's GPU through dxgkrnl. See ghkms_uapi.h for who uses it how. gpu.sh loads it only when
 * the guest has /dev/dxg; without a card the guest keeps Hyper-V's own display.
 */
#include <drm/drm_atomic_helper.h>
#include <drm/drm_drv.h>
#include <drm/drm_file.h>
#include <drm/drm_gem_shmem_helper.h>
#include <drm/drm_ioctl.h>
#include <linux/device/faux.h>
#include <linux/dma-mapping.h>
#include <linux/module.h>

#include "ghkms.h"

static struct faux_device *ghkms_faux;
static struct ghkms_device *ghkms_dev;

static void ghkms_postclose(struct drm_device *drm, struct drm_file *file)
{
	ghkms_present_release(to_ghkms(drm), file);
}

static const struct drm_ioctl_desc ghkms_ioctls[] = {
	DRM_IOCTL_DEF_DRV(GHKMS_IMPORT, ghkms_import_ioctl, DRM_RENDER_ALLOW),
	DRM_IOCTL_DEF_DRV(GHKMS_EXPORT, ghkms_export_ioctl, DRM_RENDER_ALLOW),
	DRM_IOCTL_DEF_DRV(GHKMS_PRESENTER, ghkms_presenter_ioctl, 0),
	DRM_IOCTL_DEF_DRV(GHKMS_SCANOUT, ghkms_scanout_ioctl, 0),
	DRM_IOCTL_DEF_DRV(GHKMS_MODE, ghkms_mode_ioctl, 0),
	DRM_IOCTL_DEF_DRV(GHKMS_INFO, ghkms_info_ioctl, DRM_RENDER_ALLOW),
	DRM_IOCTL_DEF_DRV(GHKMS_RELEASE, ghkms_release_ioctl, 0),
};

DEFINE_DRM_GEM_FOPS(ghkms_fops);

static const struct drm_driver ghkms_driver = {
	/* CURSOR_HOTSPOT: the host draws the cursor where the person's pointer is, so it needs the
	 * hotspot. As virtio-gpu and vmwgfx: DRM gives the cursor plane hotspot properties, a
	 * compositor that knows sets them, and one that doesn't gets no cursor plane and draws the
	 * cursor into its frames. */
	.driver_features = DRIVER_MODESET | DRIVER_ATOMIC | DRIVER_GEM | DRIVER_RENDER |
			   DRIVER_CURSOR_HOTSPOT,
	.fops = &ghkms_fops,
	.ioctls = ghkms_ioctls,
	.num_ioctls = ARRAY_SIZE(ghkms_ioctls),
	.postclose = ghkms_postclose,
	.gem_create_object = ghkms_create_object,
	DRM_GEM_SHMEM_DRIVER_OPS,
	.name = GHKMS_NAME,
	.desc = "Guesthouse display on the host's GPU",
	.major = 1,
	.minor = 0,
};

static int __init ghkms_init(void)
{
	struct ghkms_device *gh;
	int ret;

	ghkms_faux = faux_device_create(GHKMS_NAME, NULL, NULL);
	if (!ghkms_faux)
		return -ENODEV;
	ret = dma_coerce_mask_and_coherent(&ghkms_faux->dev, DMA_BIT_MASK(64));
	if (ret)
		goto fail;

	gh = devm_drm_dev_alloc(&ghkms_faux->dev, &ghkms_driver, struct ghkms_device, drm);
	if (IS_ERR(gh)) {
		ret = PTR_ERR(gh);
		goto fail;
	}
	mutex_init(&gh->lock);
	ghkms_present_init(gh);
	gh->mode_width = 1920;
	gh->mode_height = 1080;
	gh->mode_refresh = 60;

	ret = ghkms_kms_init(gh);
	if (ret)
		goto fail;
	ret = drm_dev_register(&gh->drm, 0);
	if (ret)
		goto fail_kms;
	ghkms_dev = gh;
	return 0;

fail_kms:
	ghkms_kms_fini(gh);
fail:
	faux_device_destroy(ghkms_faux);
	return ret;
}

static void __exit ghkms_exit(void)
{
	struct ghkms_device *gh = ghkms_dev;

	if (gh) {
		drm_dev_unregister(&gh->drm);
		drm_atomic_helper_shutdown(&gh->drm);
		ghkms_present_fini(gh);
		ghkms_kms_fini(gh);
	}
	faux_device_destroy(ghkms_faux);
}

module_init(ghkms_init);
module_exit(ghkms_exit);

MODULE_DESCRIPTION("Guesthouse display on the host's GPU");
MODULE_LICENSE("GPL");
