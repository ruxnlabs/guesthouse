/* SPDX-License-Identifier: GPL-2.0-or-later */
#ifndef GHKMS_H
#define GHKMS_H

#include <drm/drm_connector.h>
#include <drm/drm_crtc.h>
#include <drm/drm_device.h>
#include <drm/drm_encoder.h>
#include <drm/drm_gem.h>
#include <drm/drm_gem_shmem_helper.h>
#include <drm/drm_plane.h>
#include <linux/eventfd.h>
#include <linux/mutex.h>
#include <linux/workqueue.h>

/* Linux 7.2 calls the atomic state a commit (struct drm_atomic_commit); Kbuild says which this
 * kernel's headers have, by GHKMS_ATOMIC_COMMIT. */
#ifdef GHKMS_ATOMIC_COMMIT
#define ghkms_atomic struct drm_atomic_commit
#else
#define ghkms_atomic struct drm_atomic_state
#endif

#include "ghkms_uapi.h"

#define GHKMS_NAME "ghkms"
#define GHKMS_MAX_SIZE 8192
#define GHKMS_CURSOR_SIZE 256

/* A buffer whose memory is a D3D12 resource: all it holds is dxgkrnl's file for it. */
struct ghkms_d3d12 {
	struct drm_gem_object base;
	struct file *resource;
	u64 id;
	u32 width, height, format, pitch;
	u64 modifier;
};

/* A dumb buffer in guest memory (cursors, software rendering), with an id like the others. */
struct ghkms_memory {
	struct drm_gem_shmem_object shmem;
	u64 id;
};

/* What a plane showed at the last commit. The object holds a reference while it's here. */
struct ghkms_shown {
	struct drm_gem_object *object;
	u32 width, height, format, pitch;
	u64 modifier;
	s32 x, y;
};

struct ghkms_device {
	struct drm_device drm;
	struct drm_plane primary, cursor;
	struct drm_crtc crtc;
	struct drm_encoder encoder;
	struct drm_connector connector;

	atomic64_t next_id;

	/* The presenter, the mode it asked for and what the screen shows; under lock. */
	struct mutex lock;
	struct eventfd_ctx *presenter;
	struct drm_file *presenter_file;
	u64 adapter_luid;
	u32 mode_width, mode_height, mode_refresh;
	/* The presenter asked for the mode (its viewer's window): offer it alone. */
	bool mode_asked;
	u64 sequence;
	u32 shown_width, shown_height;
	struct ghkms_shown primary_shown, cursor_shown;

	/* HOLD: the flip event waiting for the release of buffer wait_id, and its timeout. */
	bool hold;
	struct drm_pending_vblank_event *held_event;
	u64 wait_id, released_id;
	u64 holds, timeouts;
	struct delayed_work hold_timeout;
};

static inline struct ghkms_device *to_ghkms(struct drm_device *drm)
{
	return container_of(drm, struct ghkms_device, drm);
}

/* ghkms_gem.c */
extern const struct drm_gem_object_funcs ghkms_d3d12_funcs;
struct drm_gem_object *ghkms_create_object(struct drm_device *drm, size_t size);
u64 ghkms_buffer_id(struct drm_gem_object *object);
u32 ghkms_buffer_kind(struct drm_gem_object *object);
int ghkms_import_ioctl(struct drm_device *drm, void *data, struct drm_file *file);
int ghkms_export_ioctl(struct drm_device *drm, void *data, struct drm_file *file);

/* ghkms_kms.c */
int ghkms_kms_init(struct ghkms_device *gh);
void ghkms_kms_fini(struct ghkms_device *gh);

/* ghkms_present.c */
bool ghkms_present_commit(struct ghkms_device *gh, ghkms_atomic *state);
void ghkms_present_hold(struct ghkms_device *gh, struct drm_pending_vblank_event *event);
void ghkms_present_init(struct ghkms_device *gh);
void ghkms_present_release(struct ghkms_device *gh, struct drm_file *file);
void ghkms_present_fini(struct ghkms_device *gh);
int ghkms_presenter_ioctl(struct drm_device *drm, void *data, struct drm_file *file);
int ghkms_scanout_ioctl(struct drm_device *drm, void *data, struct drm_file *file);
int ghkms_mode_ioctl(struct drm_device *drm, void *data, struct drm_file *file);
int ghkms_info_ioctl(struct drm_device *drm, void *data, struct drm_file *file);
int ghkms_release_ioctl(struct drm_device *drm, void *data, struct drm_file *file);

#endif
