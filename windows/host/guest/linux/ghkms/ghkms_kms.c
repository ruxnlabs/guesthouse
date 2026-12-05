// SPDX-License-Identifier: GPL-2.0-or-later
/*
 * ghkms's display: one CRTC with a primary and a cursor plane, one encoder, one virtual connector.
 * Nothing scans out in the guest; vblank comes from DRM's timer at the mode's refresh so compositors
 * pace as on real hardware, and each commit is handed to the presenter (ghkms_present.c).
 */
#include <drm/drm_atomic.h>
#include <drm/drm_atomic_helper.h>
#include <drm/drm_edid.h>
#include <drm/drm_fourcc.h>
#include <drm/drm_gem_atomic_helper.h>
#include <drm/drm_gem_framebuffer_helper.h>
#include <drm/drm_modes.h>
#include <drm/drm_probe_helper.h>
#include <drm/drm_vblank.h>
#include <drm/drm_vblank_helper.h>

#include "ghkms.h"

static const u32 ghkms_formats[] = {
	DRM_FORMAT_XRGB8888,
	DRM_FORMAT_ARGB8888,
	DRM_FORMAT_XBGR8888,
	DRM_FORMAT_ABGR8888,
};

static const u64 ghkms_primary_modifiers[] = {
	GHKMS_FORMAT_MOD_D3D12,
	DRM_FORMAT_MOD_LINEAR,
	DRM_FORMAT_MOD_INVALID,
};

static const u64 ghkms_cursor_modifiers[] = {
	DRM_FORMAT_MOD_LINEAR,
	DRM_FORMAT_MOD_INVALID,
};

/* The crtc: vblank from DRM's own timer at the mode's refresh, with its timestamps. */

/*
 * A commit the presenter holds hands its flip event to ghkms_present_hold, which sends it once the
 * replaced buffer is released (or the hold times out); any other goes to the next vblank.
 */
static void ghkms_crtc_flush(struct drm_crtc *crtc, ghkms_atomic *state)
{
	struct ghkms_device *gh = to_ghkms(crtc->dev);

	if (ghkms_present_commit(gh, state) && crtc->state->event) {
		struct drm_pending_vblank_event *event = crtc->state->event;

		crtc->state->event = NULL;
		ghkms_present_hold(gh, event);
	}
	drm_crtc_vblank_atomic_flush(crtc, state);
}

/*
 * While a viewer's window has asked for a mode, that one alone, listed or not: KWin sets a mode it
 * saved for this screen even when it isn't offered (seen: 3200x2400@120, saved for another virtual
 * screen, while the window asked for 2587x1590), and takes the offered one only once its own is
 * refused. CVT's timings put the refresh a hertz either side of the one asked for.
 */
static enum drm_mode_status ghkms_crtc_mode_valid(struct drm_crtc *crtc,
						  const struct drm_display_mode *mode)
{
	struct ghkms_device *gh = to_ghkms(crtc->dev);
	enum drm_mode_status status = MODE_OK;

	mutex_lock(&gh->lock);
	if (gh->mode_asked &&
	    (mode->hdisplay != gh->mode_width || mode->vdisplay != gh->mode_height ||
	     abs(drm_mode_vrefresh(mode) - (int)gh->mode_refresh) > 1))
		status = MODE_BAD;
	mutex_unlock(&gh->lock);
	return status;
}

static const struct drm_crtc_helper_funcs ghkms_crtc_helpers = {
	.mode_valid = ghkms_crtc_mode_valid,
	.atomic_enable = drm_crtc_vblank_atomic_enable,
	.atomic_disable = drm_crtc_vblank_atomic_disable,
	.atomic_flush = ghkms_crtc_flush,
};

static const struct drm_crtc_funcs ghkms_crtc_funcs = {
	.reset = drm_atomic_helper_crtc_reset,
	.destroy = drm_crtc_cleanup,
	.set_config = drm_atomic_helper_set_config,
	.page_flip = drm_atomic_helper_page_flip,
	.atomic_duplicate_state = drm_atomic_helper_crtc_duplicate_state,
	.atomic_destroy_state = drm_atomic_helper_crtc_destroy_state,
	DRM_CRTC_VBLANK_TIMER_FUNCS,
};

/* Planes: nothing to program, only checked. */

static int ghkms_plane_check(struct drm_plane *plane, ghkms_atomic *state)
{
	struct drm_plane_state *new = drm_atomic_get_new_plane_state(state, plane);
	struct drm_crtc_state *crtc_state;
	bool cursor = plane->type == DRM_PLANE_TYPE_CURSOR;

	if (!new->crtc)
		return 0;
	crtc_state = drm_atomic_get_new_crtc_state(state, new->crtc);
	return drm_atomic_helper_check_plane_state(new, crtc_state, DRM_PLANE_NO_SCALING,
						   DRM_PLANE_NO_SCALING, cursor, true);
}

static bool ghkms_primary_takes(struct drm_plane *plane, u32 format, u64 modifier)
{
	return modifier == GHKMS_FORMAT_MOD_D3D12 || modifier == DRM_FORMAT_MOD_LINEAR;
}

static bool ghkms_cursor_takes(struct drm_plane *plane, u32 format, u64 modifier)
{
	return modifier == DRM_FORMAT_MOD_LINEAR;
}

/* The commit helpers call this for every plane; what a plane shows is read in the crtc's flush. */
static void ghkms_plane_update(struct drm_plane *plane, ghkms_atomic *state)
{
}

static const struct drm_plane_helper_funcs ghkms_plane_helpers = {
	.atomic_check = ghkms_plane_check,
	.atomic_update = ghkms_plane_update,
};

static const struct drm_plane_funcs ghkms_primary_funcs = {
	.update_plane = drm_atomic_helper_update_plane,
	.disable_plane = drm_atomic_helper_disable_plane,
	.destroy = drm_plane_cleanup,
	.reset = drm_atomic_helper_plane_reset,
	.atomic_duplicate_state = drm_atomic_helper_plane_duplicate_state,
	.atomic_destroy_state = drm_atomic_helper_plane_destroy_state,
	.format_mod_supported = ghkms_primary_takes,
};

static const struct drm_plane_funcs ghkms_cursor_funcs = {
	.update_plane = drm_atomic_helper_update_plane,
	.disable_plane = drm_atomic_helper_disable_plane,
	.destroy = drm_plane_cleanup,
	.reset = drm_atomic_helper_plane_reset,
	.atomic_duplicate_state = drm_atomic_helper_plane_duplicate_state,
	.atomic_destroy_state = drm_atomic_helper_plane_destroy_state,
	.format_mod_supported = ghkms_cursor_takes,
};

/*
 * The connector: always connected. While a viewer's window has asked for a size, that mode alone:
 * mutter re-applies its current mode on a hotplug while the mode is still listed, and takes the
 * preferred one only once it isn't (seen: GNOME kept 1920x1440 while the window asked for others).
 * Without a viewer, the preferred size first, then the usual ones.
 */

/*
 * Its EDID: an identity of its own, "GHS" "Guesthouse", so a compositor keeps this screen's settings
 * apart from every other screen with no EDID (seen: KWin gave it the 3200x2400@120 it had saved for
 * a remote desktop's virtual screen). Only identity: no size, so no scale is guessed from it, and its
 * one timing isn't offered, as the modes are the window's. Unchanging, so the screen stays the same
 * screen whatever size the window is.
 */
static u8 ghkms_edid[EDID_LENGTH] = {
	0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x00,
	0x1d, 0x13,		/* "GHS" */
	0x01, 0x00,		/* product 1 */
	0x01, 0x00, 0x00, 0x00,	/* serial 1 */
	0x01, 0x24,		/* week 1 of 2026 */
	0x01, 0x04,		/* EDID 1.4 */
	0xa0,			/* digital, 8 bits a colour */
	0x00, 0x00,		/* no size */
	0x78,			/* gamma 2.2 */
	0x06,			/* sRGB, the first timing preferred */
	0xee, 0x91, 0xa3, 0x54, 0x4c, 0x99, 0x26, 0x0f, 0x50, 0x54,	/* sRGB's primaries */
	0x00, 0x00, 0x00,
	0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01,
	0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01,
	/* 1920x1080@60, with no size */
	0x02, 0x3a, 0x80, 0x18, 0x71, 0x38, 0x2d, 0x40, 0x58, 0x2c, 0x45, 0x00,
	0x00, 0x00, 0x00, 0x00, 0x00, 0x1e,
	/* its name */
	0x00, 0x00, 0x00, 0xfc, 0x00,
	'G', 'u', 'e', 's', 't', 'h', 'o', 'u', 's', 'e', 0x0a, 0x20, 0x20,
	/* two unused descriptors */
	0x00, 0x00, 0x00, 0x10, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
	0x00, 0x00, 0x00, 0x00, 0x00,
	0x00, 0x00, 0x00, 0x10, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
	0x00, 0x00, 0x00, 0x00, 0x00,
	0x00,			/* no extensions */
	0x00,			/* checksum, set at the first probe */
};

static void ghkms_set_edid(struct drm_connector *connector)
{
	const struct drm_edid *edid;
	u8 sum = 0;
	int i;

	for (i = 0; i < EDID_LENGTH - 1; i++)
		sum += ghkms_edid[i];
	ghkms_edid[EDID_LENGTH - 1] = (u8)(0x100 - sum);
	edid = drm_edid_alloc(ghkms_edid, sizeof(ghkms_edid));
	drm_edid_connector_update(connector, edid);
	drm_edid_free(edid);
}

static int ghkms_get_modes(struct drm_connector *connector)
{
	struct ghkms_device *gh = to_ghkms(connector->dev);
	struct drm_display_mode *mode;
	u32 width, height, refresh;
	bool asked;
	int count = 0;

	ghkms_set_edid(connector);

	mutex_lock(&gh->lock);
	width = gh->mode_width;
	height = gh->mode_height;
	refresh = gh->mode_refresh;
	asked = gh->mode_asked;
	mutex_unlock(&gh->lock);

	if (!asked)
		count = drm_add_modes_noedid(connector, GHKMS_MAX_SIZE, GHKMS_MAX_SIZE);
	mode = drm_cvt_mode(connector->dev, width, height, refresh, true, false, false);
	if (mode) {
		/* CVT rounds the width down to a multiple of 8; the window is the width it is. The
		 * front porch keeps the sync after it. */
		mode->hdisplay = width;
		drm_mode_set_name(mode);
		mode->type |= DRM_MODE_TYPE_DRIVER | DRM_MODE_TYPE_PREFERRED;
		drm_mode_probed_add(connector, mode);
		count++;
	} else {
		if (asked)
			count = drm_add_modes_noedid(connector, GHKMS_MAX_SIZE, GHKMS_MAX_SIZE);
		drm_set_preferred_mode(connector, width, height);
	}
	return count;
}

/*
 * The mode the host's window offers is the one to use, over a size the compositor saved for this
 * screen: mutter reads the connector property "hotplug_mode_update" by name (seen keeping a saved
 * 1920x1440 without it). DRM made it for qxl and vmwgfx; 7.0 has no such property of its own, so
 * ghkms makes it as DRM did, an immutable range of 0 to 1, set.
 */
static int ghkms_hotplug_mode_update(struct drm_device *drm, struct drm_connector *connector)
{
	struct drm_property *property;

	property = drm_property_create_range(drm, DRM_MODE_PROP_IMMUTABLE, "hotplug_mode_update", 0, 1);
	if (!property)
		return -ENOMEM;
	drm_object_attach_property(&connector->base, property, 1);
	return 0;
}

static const struct drm_connector_helper_funcs ghkms_connector_helpers = {
	.get_modes = ghkms_get_modes,
};

static const struct drm_connector_funcs ghkms_connector_funcs = {
	.fill_modes = drm_helper_probe_single_connector_modes,
	.destroy = drm_connector_cleanup,
	.reset = drm_atomic_helper_connector_reset,
	.atomic_duplicate_state = drm_atomic_helper_connector_duplicate_state,
	.atomic_destroy_state = drm_atomic_helper_connector_destroy_state,
};

static const struct drm_encoder_funcs ghkms_encoder_funcs = {
	.destroy = drm_encoder_cleanup,
};

static const struct drm_mode_config_funcs ghkms_mode_config_funcs = {
	.fb_create = drm_gem_fb_create,
	.atomic_check = drm_atomic_helper_check,
	.atomic_commit = drm_atomic_helper_commit,
};

int ghkms_kms_init(struct ghkms_device *gh)
{
	struct drm_device *drm = &gh->drm;
	int ret;

	ret = drmm_mode_config_init(drm);
	if (ret)
		return ret;
	drm->mode_config.min_width = 64;
	drm->mode_config.min_height = 64;
	drm->mode_config.max_width = GHKMS_MAX_SIZE;
	drm->mode_config.max_height = GHKMS_MAX_SIZE;
	drm->mode_config.cursor_width = GHKMS_CURSOR_SIZE;
	drm->mode_config.cursor_height = GHKMS_CURSOR_SIZE;
	drm->mode_config.preferred_depth = 24;
	drm->mode_config.funcs = &ghkms_mode_config_funcs;

	ret = drm_universal_plane_init(drm, &gh->primary, 0, &ghkms_primary_funcs, ghkms_formats,
				       ARRAY_SIZE(ghkms_formats), ghkms_primary_modifiers,
				       DRM_PLANE_TYPE_PRIMARY, NULL);
	if (ret)
		return ret;
	drm_plane_helper_add(&gh->primary, &ghkms_plane_helpers);
	ret = drm_universal_plane_init(drm, &gh->cursor, 0, &ghkms_cursor_funcs, ghkms_formats,
				       ARRAY_SIZE(ghkms_formats), ghkms_cursor_modifiers,
				       DRM_PLANE_TYPE_CURSOR, NULL);
	if (ret)
		return ret;
	drm_plane_helper_add(&gh->cursor, &ghkms_plane_helpers);

	ret = drm_crtc_init_with_planes(drm, &gh->crtc, &gh->primary, &gh->cursor,
					&ghkms_crtc_funcs, NULL);
	if (ret)
		return ret;
	drm_crtc_helper_add(&gh->crtc, &ghkms_crtc_helpers);

	ret = drm_encoder_init(drm, &gh->encoder, &ghkms_encoder_funcs, DRM_MODE_ENCODER_VIRTUAL, NULL);
	if (ret)
		return ret;
	gh->encoder.possible_crtcs = drm_crtc_mask(&gh->crtc);

	ret = drm_connector_init(drm, &gh->connector, &ghkms_connector_funcs,
				 DRM_MODE_CONNECTOR_VIRTUAL);
	if (ret)
		return ret;
	drm_connector_helper_add(&gh->connector, &ghkms_connector_helpers);
	/* The core gives a virtual connector no EDID property; ghkms has an EDID (ghkms_set_edid). */
	drm_connector_attach_edid_property(&gh->connector);
	ret = ghkms_hotplug_mode_update(drm, &gh->connector);
	if (ret)
		return ret;
	ret = drm_connector_attach_encoder(&gh->connector, &gh->encoder);
	if (ret)
		return ret;

	ret = drm_vblank_init(drm, 1);
	if (ret)
		return ret;
	drm_mode_config_reset(drm);
	return 0;
}

void ghkms_kms_fini(struct ghkms_device *gh)
{
}
