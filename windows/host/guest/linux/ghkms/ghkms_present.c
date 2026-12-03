// SPDX-License-Identifier: GPL-2.0-or-later
/*
 * The presenter's side of ghkms. After each commit it learns, through an eventfd, that the screen
 * changed, and asks what is on it: for each plane the buffer, a stable id and a new handle in its
 * own file. A D3D12 buffer it exports as a dxg fd and shares with the host once; afterwards a
 * commit only says which buffer to show. The presenter also sets the size the compositor is
 * offered, from the viewer's window.
 */
#include <drm/drm_atomic.h>
#include <drm/drm_drv.h>
#include <drm/drm_file.h>
#include <drm/drm_fourcc.h>
#include <drm/drm_framebuffer.h>
#include <drm/drm_gem_framebuffer_helper.h>
#include <drm/drm_probe_helper.h>
#include <linux/capability.h>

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
}

void ghkms_present_commit(struct ghkms_device *gh, struct drm_atomic_state *state)
{
	struct drm_crtc_state *crtc = drm_atomic_get_new_crtc_state(state, &gh->crtc);

	mutex_lock(&gh->lock);
	ghkms_note_plane(state, &gh->primary, &gh->primary_shown);
	ghkms_note_plane(state, &gh->cursor, &gh->cursor_shown);
	if (crtc) {
		gh->shown_width = crtc->active ? crtc->mode.hdisplay : 0;
		gh->shown_height = crtc->active ? crtc->mode.vdisplay : 0;
	}
	gh->sequence++;
	if (gh->presenter)
		eventfd_signal(gh->presenter);
	mutex_unlock(&gh->lock);
}

static void ghkms_detach(struct ghkms_device *gh)
{
	if (gh->presenter)
		eventfd_ctx_put(gh->presenter);
	gh->presenter = NULL;
	gh->presenter_file = NULL;
	gh->adapter_luid = 0;
}

void ghkms_present_release(struct ghkms_device *gh, struct drm_file *file)
{
	mutex_lock(&gh->lock);
	if (gh->presenter_file == file)
		ghkms_detach(gh);
	mutex_unlock(&gh->lock);
}

void ghkms_present_fini(struct ghkms_device *gh)
{
	mutex_lock(&gh->lock);
	ghkms_detach(gh);
	ghkms_forget(&gh->primary_shown);
	ghkms_forget(&gh->cursor_shown);
	mutex_unlock(&gh->lock);
}

int ghkms_presenter_ioctl(struct drm_device *drm, void *data, struct drm_file *file)
{
	struct drm_ghkms_presenter *args = data;
	struct ghkms_device *gh = to_ghkms(drm);
	struct eventfd_ctx *event;
	int ret = 0;

	if (!capable(CAP_SYS_ADMIN))
		return -EACCES;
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
