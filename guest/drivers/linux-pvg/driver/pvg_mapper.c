// SPDX-License-Identifier: GPL-2.0
/*
 * Scanout through the IOSurface mapper.
 *
 * The picture is a surface of device pages that need not lie together, so
 * its size is not bound by what the page allocator gives in one piece. The
 * mapper's device gives the surface a mapping id, and a display command
 * swaps the display to that id. There is no command that sets a mode: the
 * display takes the size of the surface it is swapped to.
 *
 * A frame is either a buffer's own surface, shown as it is, or the path's
 * own surface, into which the DRM side has copied. The path's own is made
 * when a picture is first copied in a mode and given up when a buffer's is
 * shown, so that it costs no memory while it is of no use.
 *
 * Observed, and what the order of things below follows from: the device
 * does not unmap the mapping a display shows, and no command blanks a
 * display.
 *
 * A buffer's surface may be shown through Kosmodrom instead (pvg.kosm_display,
 * pvg_kosm_display.c): no swap is sent, and the device's display stays on
 * the surface it was last swapped to. That goes only for a surface of that
 * one's size, and only while the path holds no surface of its own, so the
 * first frame of a mode and the first buffer after a copied picture are the
 * device's: the mode, the path's own surface and what the device still held
 * are seen to as before, and the helper learns the picture's size from the
 * device. A surface the device's display was left on is unmapped, if its
 * owner frees it, at the next swap. No swap is sent for a frame that goes
 * this way, so nothing here looks after the other surfaces the device would
 * not unmap when they were given up: the mapper asks again for those in its
 * own time, and one that stays refused has one frame go through the device
 * (pvg_surface.c).
 *
 * With pvg.kosm_display 2 and a helper that can be all of the display, every
 * frame is shown through Kosmodrom: the path's own surface with the copied
 * picture too, and a surface of any size. The device's display is then never
 * swapped: it stays on whatever it showed when Kosmodrom took over, which is
 * nothing if that was before the first frame. A surface of the path's own
 * that the device's display is on is kept until the device is swapped again.
 */

#include <linux/mutex.h>
#include <linux/slab.h>

#include <drm/drm_drv.h>

#include "pvg.h"

struct pvg_mapper_scanout {
	struct mutex lock;		/* a flush, and the way back from Kosmodrom's display */
	struct pvg_mode mode;		/* what the display was last turned to */
	struct pvg_surface *copy;	/* the path's own surface, if there is one */
	struct pvg_surface *old;	/* one of the path's that is still on show */
	u32 shown;			/* the mapping id the display was last swapped to */
	u32 shown_width;		/* and that surface's size */
	u32 shown_height;
	u32 kosm_width;			/* the size of the surface Kosmodrom's display shows */
	u32 kosm_height;
};

static int pvg_mapper_scanout_init(struct pvg_device *pvg)
{
	struct pvg_mapper_scanout *backend;
	int ret;

	backend = kzalloc(sizeof(*backend), GFP_KERNEL);
	if (!backend)
		return -ENOMEM;
	mutex_init(&backend->lock);

	ret = pvg_mapper_init(pvg);
	if (ret)
		goto err;
	ret = pvg_display_init(pvg);
	if (ret)
		goto err_mapper;
	pvg->scanout.backend = backend;
	return 0;

err_mapper:
	pvg_mapper_fini(pvg);
err:
	kfree(backend);
	return ret;
}

static void pvg_mapper_scanout_fini(struct pvg_device *pvg)
{
	struct pvg_mapper_scanout *backend = pvg->scanout.backend;

	/* Letting the display go is what lets every surface be unmapped. */
	pvg_display_fini(pvg);
	pvg_surface_destroy(pvg, backend->copy);
	pvg_surface_destroy(pvg, backend->old);
	pvg_mapper_fini(pvg);
	kfree(backend);
	pvg->scanout.backend = NULL;
	pvg->scanout.pixels = NULL;
}

/* Gives up the path's own surface, now or once the display has left it. */
static void pvg_mapper_scanout_drop_copy(struct pvg_device *pvg)
{
	struct pvg_mapper_scanout *backend = pvg->scanout.backend;
	struct pvg_surface *copy = backend->copy;

	if (!copy)
		return;
	backend->copy = NULL;
	pvg->scanout.pixels = NULL;
	if (copy->id == backend->shown) {
		/* Only one surface is on show, so an older one is not. */
		pvg_surface_destroy(pvg, backend->old);
		backend->old = copy;
	} else {
		pvg_surface_destroy(pvg, copy);
	}
}

/* A swap to a surface of another size is the mode set, so nothing is sent. */
static int pvg_mapper_scanout_enable(struct pvg_device *pvg,
				     const struct pvg_mode *mode)
{
	struct pvg_mapper_scanout *backend = pvg->scanout.backend;

	backend->mode = *mode;
	return 0;
}

static int pvg_mapper_scanout_pixels(struct pvg_device *pvg)
{
	struct pvg_scanout *scanout = &pvg->scanout;
	struct pvg_mapper_scanout *backend = scanout->backend;
	struct pvg_surface *surface = backend->copy;
	int ret;

	if (surface && surface->width == backend->mode.width &&
	    surface->height == backend->mode.height)
		return 0;
	pvg_mapper_scanout_drop_copy(pvg);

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

static int pvg_mapper_scanout_flush_locked(struct pvg_device *pvg,
					   struct pvg_surface *surface)
{
	struct pvg_mapper_scanout *backend = pvg->scanout.backend;
	struct pvg_surface *target = surface ?: backend->copy;
	int ret;

	if (!target || !target->id)
		return -ENODEV;
	/* All of the display is Kosmodrom's: this frame too, whatever it is. */
	if (pvg_kosm_display_all(pvg) && !pvg_kosm_display_show(pvg, target, true)) {
		WRITE_ONCE(pvg->kosm_shown, target->id);
		backend->kosm_width = target->width;
		backend->kosm_height = target->height;
		if (surface)
			pvg_mapper_scanout_drop_copy(pvg);
		return 0;
	}
	/*
	 * Through Kosmodrom, if the device's display would have nothing to do
	 * for this frame but show it. Anything that keeps the frame from going
	 * that way leaves it to the swap below: so does a surface given up
	 * that the device keeps mapped until its display is swapped.
	 */
	if (surface && !backend->copy && !backend->old &&
	    surface->width == backend->shown_width &&
	    surface->height == backend->shown_height &&
	    !pvg_surface_wants_swap(pvg) &&
	    !pvg_kosm_display_show(pvg, surface, false)) {
		WRITE_ONCE(pvg->kosm_shown, surface->id);
		backend->kosm_width = surface->width;
		backend->kosm_height = surface->height;
		return 0;
	}
	/*
	 * The device's display was never told of a surface the helper keeps
	 * itself: such a frame is left out, and the next is a record again.
	 */
	if (target->id & PVG_SURFACE_OWN)
		return -EIO;
	ret = pvg_display_swap(pvg, target->id);
	if (ret)
		return ret;
	backend->shown = target->id;
	backend->shown_width = target->width;
	backend->shown_height = target->height;
	WRITE_ONCE(pvg->kosm_shown, 0);

	/* What the display has left can be unmapped now. */
	if (backend->old && backend->old->id != backend->shown) {
		pvg_surface_destroy(pvg, backend->old);
		backend->old = NULL;
	}
	if (surface)
		pvg_mapper_scanout_drop_copy(pvg);
	pvg_surface_reap(pvg);
	return 0;
}

static int pvg_mapper_scanout_flush(struct pvg_device *pvg,
				    struct pvg_surface *surface)
{
	struct pvg_mapper_scanout *backend = pvg->scanout.backend;
	int ret;

	mutex_lock(&backend->lock);
	ret = pvg_mapper_scanout_flush_locked(pvg, surface);
	mutex_unlock(&backend->lock);
	return ret;
}

/*
 * Kosmodrom's display is no longer to be used: the device's display, still
 * on the surface it was last swapped to, is swapped to the one on show. A
 * surface freed a moment ago is an id the device refuses, and the next
 * frame's swap then does it.
 */
void pvg_mapper_scanout_resume(struct pvg_device *pvg)
{
	struct pvg_mapper_scanout *backend;
	u32 id;
	int idx;

	if (!pvg->kms || pvg->scanout.ops != &pvg_mapper_ops ||
	    !drm_dev_enter(&pvg->drm, &idx))
		return;
	backend = pvg->scanout.backend;
	mutex_lock(&backend->lock);
	id = READ_ONCE(pvg->kosm_shown);
	if (id && !(id & PVG_SURFACE_OWN) && !pvg_display_swap(pvg, id)) {
		backend->shown = id;
		backend->shown_width = backend->kosm_width;
		backend->shown_height = backend->kosm_height;
		cmpxchg(&pvg->kosm_shown, id, 0);
		/* What the display has left can be unmapped now. */
		if (backend->old && backend->old->id != id) {
			pvg_surface_destroy(pvg, backend->old);
			backend->old = NULL;
		}
		pvg_surface_reap(pvg);
	}
	mutex_unlock(&backend->lock);
	drm_dev_exit(idx);
}

/*
 * The nearest thing to a display turned off: a black picture of the path's
 * own. It also takes the display off a buffer's surface, which the buffer's
 * owner may be about to free.
 */
static void pvg_mapper_scanout_disable(struct pvg_device *pvg)
{
	struct pvg_mapper_scanout *backend = pvg->scanout.backend;

	if (pvg_mapper_scanout_pixels(pvg)) {
		pvg_report(pvg, 0, PVG_PICTURE_MEMORY, 1, -ENOMEM, 0,
			   "no memory for a black picture\n");
		return;
	}
	memset(backend->copy->vaddr, 0, backend->copy->bytes);
	pvg->scanout.pixels_fresh = true;
	pvg_mapper_scanout_flush(pvg, NULL);
}

const struct pvg_scanout_ops pvg_mapper_ops = {
	.name = "IOSurface mapper",
	.key = "mapper",
	.any_size = true,
	.reports_frames = true,
	.surfaces = true,
	.cursor = true,
	.init = pvg_mapper_scanout_init,
	.fini = pvg_mapper_scanout_fini,
	.enable = pvg_mapper_scanout_enable,
	.disable = pvg_mapper_scanout_disable,
	.pixels = pvg_mapper_scanout_pixels,
	.flush = pvg_mapper_scanout_flush,
};
