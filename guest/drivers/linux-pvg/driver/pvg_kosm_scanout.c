// SPDX-License-Identifier: GPL-2.0
/*
 * Scanout on the device that has Kosmodrom's part alone.
 *
 * There is no mapper and no display of the device's here, so nothing is
 * swapped and nothing falls back: a surface is one the Mac's helper keeps
 * itself (pvg_kosm_surface.c), every frame is a K_SHOW record in Kosmodrom's
 * kernel ring, the cursor is K_CURSOR and the mode list is the kernel
 * block's (pvg_kosm_display.c, with the display taken for good). The path
 * needs a helper that can be all of the display and keeps surfaces
 * (protocol 1.9).
 *
 * A frame is a buffer's own surface, shown as it is, or the path's own, into
 * which the DRM side has copied (the console). The path's own is made when a
 * picture is first copied in a mode and given up when a buffer's is shown;
 * the helper keeps its pages until nothing of it is in use.
 *
 * A frame the helper would not show, or that found no room in the ring, is
 * left out: the next one is a record again.
 */

#include <linux/delay.h>
#include <linux/jiffies.h>
#include <linux/mutex.h>
#include <linux/slab.h>

#include "pvg_kosm.h"

/* How long the path waits at its start for the helper's first mode list. */
#define KOSM_SCANOUT_MODES_MS	500
/* What the display is until the helper's list is there. */
#define KOSM_SCANOUT_WIDTH	1280
#define KOSM_SCANOUT_HEIGHT	800

struct pvg_kosm_scanout {
	struct mutex lock;		/* a flush */
	struct pvg_mode mode;		/* what the display was last turned to */
	struct pvg_surface *copy;	/* the path's own surface, if there is one */
};

static int pvg_kosm_scanout_init(struct pvg_device *pvg)
{
	struct pvg_scanout *scanout = &pvg->scanout;
	struct pvg_kosm *kosm = pvg->kosm;
	struct pvg_kosm_scanout *backend;
	unsigned long until;

	if (!pvg->kosm_only)
		return -ENODEV;
	if (!kosm || !kosm->display_all || !kosm->surfaces) {
		dev_err(&pvg->pdev->dev,
			"kosm: the helper cannot be the whole display and keep surfaces: no picture\n");
		return -ENODEV;
	}
	backend = kzalloc(sizeof(*backend), GFP_KERNEL);
	if (!backend)
		return -ENOMEM;
	mutex_init(&backend->lock);
	scanout->backend = backend;

	/*
	 * The display is Kosmodrom's from here on, and the helper writes its
	 * mode list when it hears that: the list is waited for a moment, so
	 * that the console starts at the window's size.
	 */
	pvg_kosm_display_attach(pvg);
	until = jiffies + msecs_to_jiffies(KOSM_SCANOUT_MODES_MS);
	while (!READ_ONCE(kosm->mode_lists) && time_before(jiffies, until))
		usleep_range(1000, 2000);
	mutex_lock(&scanout->modes_lock);
	if (!scanout->mode_count) {
		scanout->modes[0] = (struct pvg_mode){
			.width = KOSM_SCANOUT_WIDTH,
			.height = KOSM_SCANOUT_HEIGHT,
			.refresh = 60,
		};
		scanout->mode_count = 1;
	}
	mutex_unlock(&scanout->modes_lock);
	return 0;
}

static void pvg_kosm_scanout_fini(struct pvg_device *pvg)
{
	struct pvg_kosm_scanout *backend = pvg->scanout.backend;

	pvg_kosm_display_detach(pvg);
	pvg_surface_destroy(pvg, backend->copy);
	kfree(backend);
	pvg->scanout.backend = NULL;
	pvg->scanout.pixels = NULL;
}

static void pvg_kosm_scanout_drop_copy(struct pvg_device *pvg)
{
	struct pvg_kosm_scanout *backend = pvg->scanout.backend;

	pvg_surface_destroy(pvg, backend->copy);
	backend->copy = NULL;
	pvg->scanout.pixels = NULL;
}

/* A frame of another size is the mode set, so nothing is sent. */
static int pvg_kosm_scanout_enable(struct pvg_device *pvg, const struct pvg_mode *mode)
{
	struct pvg_kosm_scanout *backend = pvg->scanout.backend;

	backend->mode = *mode;
	return 0;
}

static int pvg_kosm_scanout_pixels(struct pvg_device *pvg)
{
	struct pvg_scanout *scanout = &pvg->scanout;
	struct pvg_kosm_scanout *backend = scanout->backend;
	struct pvg_surface *surface = backend->copy;
	int ret;

	if (surface && surface->width == backend->mode.width &&
	    surface->height == backend->mode.height)
		return 0;
	pvg_kosm_scanout_drop_copy(pvg);

	surface = pvg_surface_create(pvg, backend->mode.width, backend->mode.height);
	if (IS_ERR(surface))
		return PTR_ERR(surface);
	ret = pvg_surface_map(pvg, surface);
	if (ret) {
		pvg_surface_destroy(pvg, surface);
		return ret;
	}
	backend->copy = surface;
	scanout->pixels = surface->vaddr;
	scanout->pitch = surface->pitch;
	scanout->pixels_fresh = true;
	return 0;
}

static int pvg_kosm_scanout_flush(struct pvg_device *pvg, struct pvg_surface *surface)
{
	struct pvg_kosm_scanout *backend = pvg->scanout.backend;
	struct pvg_surface *target;
	int ret;

	mutex_lock(&backend->lock);
	target = surface ?: backend->copy;
	if (!target || !target->id) {
		mutex_unlock(&backend->lock);
		return -ENODEV;
	}
	ret = pvg_kosm_display_show(pvg, target, true);
	if (!ret) {
		WRITE_ONCE(pvg->kosm_shown, target->id);
		/* The path's own is of no use while a buffer's is shown. */
		if (surface)
			pvg_kosm_scanout_drop_copy(pvg);
	}
	mutex_unlock(&backend->lock);
	return ret;
}

/* The nearest thing to a display turned off: a black picture of the path's own. */
static void pvg_kosm_scanout_disable(struct pvg_device *pvg)
{
	struct pvg_kosm_scanout *backend = pvg->scanout.backend;

	if (pvg_kosm_scanout_pixels(pvg)) {
		pvg_report(pvg, 0, PVG_PICTURE_MEMORY, 1, -ENOMEM, 0,
			   "no memory for a black picture\n");
		return;
	}
	memset(backend->copy->vaddr, 0, backend->copy->bytes);
	pvg->scanout.pixels_fresh = true;
	pvg_kosm_scanout_flush(pvg, NULL);
}

/*
 * Another helper has taken the place of the one that showed the frames: it
 * is shown the last one again, a buffer's or the path's own.
 */
void pvg_kosm_scanout_again(struct pvg_device *pvg)
{
	struct pvg_kosm_scanout *backend = pvg->scanout.backend;

	if (pvg->scanout.ops != &pvg_kosm_scanout_ops || !backend)
		return;
	mutex_lock(&backend->lock);
	pvg_kosm_surface_show_again(pvg);
	mutex_unlock(&backend->lock);
}

const struct pvg_scanout_ops pvg_kosm_scanout_ops = {
	.name = "Kosmodrom alone",
	.key = "kosm",
	.any_size = true,
	.reports_frames = true,
	.surfaces = true,
	.cursor = true,
	.init = pvg_kosm_scanout_init,
	.fini = pvg_kosm_scanout_fini,
	.enable = pvg_kosm_scanout_enable,
	.disable = pvg_kosm_scanout_disable,
	.pixels = pvg_kosm_scanout_pixels,
	.flush = pvg_kosm_scanout_flush,
};
