// SPDX-License-Identifier: GPL-2.0-or-later
/*
 * The presenter's side of ghkms. After each commit it learns, through an eventfd, that the screen
 * changed, and asks what is on it: for each plane the buffer, a stable id and a new handle in its
 * own file. A D3D12 buffer it exports as a dxg fd and shares with the host once; afterwards a
 * commit only says which buffer to show. The presenter also sets the size the compositor is
 * offered, from the viewer's window.
 *
 * With HOLD, the compositor gets its flip event for a new buffer only once the presenter has
 * RELEASEd the one it replaces (or GHKMS_HOLD_MS have passed), so it never draws into a buffer the
 * host is still reading; the event still waits for the next vblank, so pacing is unchanged.
 */
#include <drm/drm_atomic.h>
#include <drm/drm_drv.h>
#include <drm/drm_file.h>
#include <drm/drm_fourcc.h>
#include <drm/drm_framebuffer.h>
#include <drm/drm_gem_framebuffer_helper.h>
#include <drm/drm_probe_helper.h>
#include <drm/drm_vblank.h>
#include <linux/capability.h>
#include <linux/jiffies.h>

#include "ghkms.h"

static void ghkms_forget(struct ghkms_shown *shown)
{
	if (shown->object)
		drm_gem_object_put(shown->object);
	memset(shown, 0, sizeof(*shown));
}

/* What a plane in this commit shows now; a plane not in it keeps what it showed. */
static void ghkms_note_plane(struct drm_atomic_state *state, struct drm_plane *plane,
			     struct ghkms_shown *shown)
{
	struct drm_plane_state *new = drm_atomic_get_new_plane_state(state, plane);
	struct drm_framebuffer *fb;

	if (!new)
		return;
	ghkms_forget(shown);
	fb = new->fb;
	if (!fb || !new->crtc || !new->visible)
		return;
	shown->object = drm_gem_fb_get_obj(fb, 0);
	if (!shown->object)
		return;
	drm_gem_object_get(shown->object);
	shown->width = fb->width;
	shown->height = fb->height;
	shown->format = fb->format->format;
	shown->pitch = fb->pitches[0];
	shown->modifier = fb->modifier;
	shown->x = new->crtc_x;
	shown->y = new->crtc_y;
	shown->hot_x = new->hotspot_x;
	shown->hot_y = new->hotspot_y;
}

/* The flip event goes out at the next vblank, or now if the crtc has none to give. */
static void ghkms_deliver(struct ghkms_device *gh, struct drm_pending_vblank_event *event)
{
	if (!event)
		return;
	spin_lock_irq(&gh->drm.event_lock);
	if (drm_crtc_vblank_get(&gh->crtc) == 0)
		drm_crtc_arm_vblank_event(&gh->crtc, event);
	else
		drm_crtc_send_vblank_event(&gh->crtc, event);
	spin_unlock_irq(&gh->drm.event_lock);
}

/* Under lock: the held event, if any, no longer held. */
static struct drm_pending_vblank_event *ghkms_unhold(struct ghkms_device *gh)
{
	struct drm_pending_vblank_event *event = gh->held_event;

	gh->held_event = NULL;
	return event;
}

static void ghkms_hold_timeout(struct work_struct *work)
{
	struct ghkms_device *gh = container_of(to_delayed_work(work), struct ghkms_device, hold_timeout);
	struct drm_pending_vblank_event *event;

	mutex_lock(&gh->lock);
	event = ghkms_unhold(gh);
	if (event)
		gh->timeouts++;
	mutex_unlock(&gh->lock);
	if (event)
		pr_info_ratelimited("ghkms: buffer %llu not released in %d ms, flip completed anyway\n",
				    gh->wait_id, GHKMS_HOLD_MS);
	ghkms_deliver(gh, event);
}

void ghkms_present_init(struct ghkms_device *gh)
{
	INIT_DELAYED_WORK(&gh->hold_timeout, ghkms_hold_timeout);
}

void ghkms_present_hold(struct ghkms_device *gh, struct drm_pending_vblank_event *event)
{
	struct drm_pending_vblank_event *earlier;

	mutex_lock(&gh->lock);
	earlier = ghkms_unhold(gh);
	gh->held_event = event;
	gh->holds++;
	mod_delayed_work(system_wq, &gh->hold_timeout, msecs_to_jiffies(GHKMS_HOLD_MS));
	mutex_unlock(&gh->lock);
	ghkms_deliver(gh, earlier);
}

/* Whether this commit's flip event must wait for the presenter to release the replaced buffer. */
bool ghkms_present_commit(struct ghkms_device *gh, struct drm_atomic_state *state)
{
	struct drm_crtc_state *crtc = drm_atomic_get_new_crtc_state(state, &gh->crtc);
	u64 replaced, shown;
	bool wait;

	mutex_lock(&gh->lock);
	replaced = gh->primary_shown.object ? ghkms_buffer_id(gh->primary_shown.object) : 0;
	ghkms_note_plane(state, &gh->primary, &gh->primary_shown);
	ghkms_note_plane(state, &gh->cursor, &gh->cursor_shown);
	if (crtc) {
		gh->shown_width = crtc->active ? crtc->mode.hdisplay : 0;
		gh->shown_height = crtc->active ? crtc->mode.vdisplay : 0;
	}
	gh->sequence++;
	shown = gh->primary_shown.object ? ghkms_buffer_id(gh->primary_shown.object) : 0;
	wait = gh->presenter && gh->hold && replaced && replaced != shown && gh->released_id != replaced;
	if (wait)
		gh->wait_id = replaced;
	if (gh->presenter)
		eventfd_signal(gh->presenter);
	mutex_unlock(&gh->lock);
	return wait;
}

/* Under lock. A held flip event is handed back, for the caller to send once the lock is let go. */
static struct drm_pending_vblank_event *ghkms_detach(struct ghkms_device *gh)
{
	if (gh->presenter)
		eventfd_ctx_put(gh->presenter);
	gh->presenter = NULL;
	gh->presenter_file = NULL;
	gh->adapter_luid = 0;
	gh->hold = false;
	return ghkms_unhold(gh);
}

void ghkms_present_release(struct ghkms_device *gh, struct drm_file *file)
{
	struct drm_pending_vblank_event *event = NULL;

	mutex_lock(&gh->lock);
	if (gh->presenter_file == file)
		event = ghkms_detach(gh);
	mutex_unlock(&gh->lock);
	ghkms_deliver(gh, event);
}

void ghkms_present_fini(struct ghkms_device *gh)
{
	struct drm_pending_vblank_event *event;

	cancel_delayed_work_sync(&gh->hold_timeout);
	mutex_lock(&gh->lock);
	event = ghkms_detach(gh);
	ghkms_forget(&gh->primary_shown);
	ghkms_forget(&gh->cursor_shown);
	mutex_unlock(&gh->lock);
	ghkms_deliver(gh, event);
}

int ghkms_presenter_ioctl(struct drm_device *drm, void *data, struct drm_file *file)
{
	struct drm_ghkms_presenter *args = data;
	struct ghkms_device *gh = to_ghkms(drm);
	struct eventfd_ctx *event;
	int ret = 0;

	if (!capable(CAP_SYS_ADMIN))
		return -EACCES;
	if (args->flags & ~GHKMS_PRESENTER_HOLD)
		return -EINVAL;
	if (args->event_fd == GHKMS_PRESENTER_DETACH) {
		ghkms_present_release(gh, file);
		return 0;
	}
	event = eventfd_ctx_fdget(args->event_fd);
	if (IS_ERR(event))
		return PTR_ERR(event);
	mutex_lock(&gh->lock);
	if (gh->presenter && gh->presenter_file != file) {
		ret = -EBUSY;
		eventfd_ctx_put(event);
	} else {
		if (gh->presenter)
			eventfd_ctx_put(gh->presenter);
		gh->presenter = event;
		gh->presenter_file = file;
		gh->adapter_luid = args->adapter_luid;
		gh->hold = args->flags & GHKMS_PRESENTER_HOLD;
		eventfd_signal(event);
	}
	mutex_unlock(&gh->lock);
	return ret;
}

static int ghkms_tell_plane(struct drm_file *file, const struct ghkms_shown *shown,
			    struct drm_ghkms_plane *plane)
{
	memset(plane, 0, sizeof(*plane));
	if (!shown->object)
		return 0;
	plane->buffer_id = ghkms_buffer_id(shown->object);
	plane->kind = ghkms_buffer_kind(shown->object);
	plane->width = shown->width;
	plane->height = shown->height;
	plane->format = shown->format;
	plane->pitch = shown->pitch;
	plane->modifier = shown->modifier;
	plane->x = shown->x;
	plane->y = shown->y;
	plane->hot_x = shown->hot_x;
	plane->hot_y = shown->hot_y;
	return drm_gem_handle_create(file, shown->object, &plane->handle);
}

int ghkms_scanout_ioctl(struct drm_device *drm, void *data, struct drm_file *file)
{
	struct drm_ghkms_scanout *args = data;
	struct ghkms_device *gh = to_ghkms(drm);
	int ret;

	if (!capable(CAP_SYS_ADMIN))
		return -EACCES;
	mutex_lock(&gh->lock);
	args->sequence = gh->sequence;
	args->width = gh->shown_width;
	args->height = gh->shown_height;
	ret = ghkms_tell_plane(file, &gh->primary_shown, &args->primary);
	if (!ret)
		ret = ghkms_tell_plane(file, &gh->cursor_shown, &args->cursor);
	mutex_unlock(&gh->lock);
	if (ret && args->primary.handle)
		drm_gem_handle_delete(file, args->primary.handle);
	return ret;
}

int ghkms_mode_ioctl(struct drm_device *drm, void *data, struct drm_file *file)
{
	struct drm_ghkms_mode *args = data;
	struct ghkms_device *gh = to_ghkms(drm);
	u32 refresh = args->refresh ? args->refresh : 60;

	if (!capable(CAP_SYS_ADMIN))
		return -EACCES;
	if (args->width < 64 || args->height < 64 || args->width > GHKMS_MAX_SIZE ||
	    args->height > GHKMS_MAX_SIZE || refresh > 1000)
		return -EINVAL;
	mutex_lock(&gh->lock);
	gh->mode_width = args->width;
	gh->mode_height = args->height;
	gh->mode_refresh = refresh;
	mutex_unlock(&gh->lock);
	drm_kms_helper_hotplug_event(drm);
	return 0;
}

int ghkms_info_ioctl(struct drm_device *drm, void *data, struct drm_file *file)
{
	struct drm_ghkms_info *args = data;
	struct ghkms_device *gh = to_ghkms(drm);

	mutex_lock(&gh->lock);
	args->version = GHKMS_VERSION;
	args->flags = gh->presenter ? GHKMS_INFO_PRESENTER : 0;
	args->adapter_luid = gh->adapter_luid;
	mutex_unlock(&gh->lock);
	return 0;
}

int ghkms_release_ioctl(struct drm_device *drm, void *data, struct drm_file *file)
{
	struct drm_ghkms_release *args = data;
	struct ghkms_device *gh = to_ghkms(drm);
	struct drm_pending_vblank_event *event = NULL;

	if (!capable(CAP_SYS_ADMIN))
		return -EACCES;
	mutex_lock(&gh->lock);
	if (gh->presenter_file != file) {
		mutex_unlock(&gh->lock);
		return -EPERM;
	}
	gh->released_id = args->buffer_id;
	if (gh->held_event && gh->wait_id == args->buffer_id) {
		event = ghkms_unhold(gh);
		cancel_delayed_work(&gh->hold_timeout);
	}
	mutex_unlock(&gh->lock);
	ghkms_deliver(gh, event);
	return 0;
}
