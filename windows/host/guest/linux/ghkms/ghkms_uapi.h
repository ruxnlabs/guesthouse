/* SPDX-License-Identifier: MIT */
/*
 * ghkms: the display of a Linux guest on Guesthouse's Windows host. Its buffers are D3D12
 * resources shared through dxgkrnl (each one a "dxgresource" file), so a compositor draws on the
 * host's GPU and the presenter hands the same buffers to the host, with nothing copied.
 *
 * Who uses what:
 *   Mesa (any process, render node too): IMPORT a dxg resource fd as a GEM handle, EXPORT it back.
 *   The presenter (root, one at a time): PRESENTER to be told of each commit, SCANOUT to read
 *   what is on the screen, RELEASE when the host is done with a buffer, MODE to set the screen's
 *   size from the viewer's window.
 *   Anyone: INFO.
 */
#ifndef GHKMS_UAPI_H
#define GHKMS_UAPI_H

#include "drm.h"

#if defined(__cplusplus)
extern "C" {
#endif

#define GHKMS_VERSION 1

/*
 * A buffer that lives on the GPU as a D3D12 resource, laid out as D3D12 chose: the CPU can't read
 * it, and only another D3D12 user of the same adapter can. Vendor 0xf7 is not one the kernel
 * assigns; this modifier never leaves the guest.
 */
#define GHKMS_FORMAT_MOD_D3D12 ((((__u64)0xf7) << 56) | 1)

/* IMPORT: a dxg resource fd (D3D12 CreateSharedHandle) -> a GEM handle. The fd stays the caller's. */
struct drm_ghkms_import {
	__s32 fd;
	__u32 width;
	__u32 height;
	__u32 format;		/* DRM_FORMAT_* */
	__u32 pitch;		/* bytes a row, as the CPU would see it; used for the object's size */
	__u32 handle;		/* out */
	__u64 modifier;		/* GHKMS_FORMAT_MOD_D3D12 */
};

/* EXPORT: a GEM handle made by IMPORT -> a new fd to the same dxg resource. */
struct drm_ghkms_export {
	__u32 handle;
	__s32 fd;		/* out, close-on-exec */
};

#define GHKMS_PRESENTER_DETACH (-1)

/*
 * With HOLD, a commit that replaces the primary plane's buffer completes (its page-flip event)
 * only once the presenter has RELEASEd the buffer it replaces, or GHKMS_HOLD_MS have passed, and
 * never before the next vblank: the compositor can't draw into a buffer the host still reads.
 */
#define GHKMS_PRESENTER_HOLD (1 << 0)
#define GHKMS_HOLD_MS 100

/* PRESENTER: an eventfd signalled after each commit and each mode change; -1 lets go. */
struct drm_ghkms_presenter {
	__s32 event_fd;
	__u32 flags;		/* GHKMS_PRESENTER_* */
	__u64 adapter_luid;	/* the adapter the host shows, reported by INFO */
};

/* RELEASE: the host is done with this buffer (a plane's buffer_id from SCANOUT). */
struct drm_ghkms_release {
	__u64 buffer_id;
};

#define GHKMS_BUFFER_NONE 0
#define GHKMS_BUFFER_D3D12 1	/* EXPORT gives its dxg fd */
#define GHKMS_BUFFER_MEMORY 2	/* a dumb buffer: PRIME gives a dma-buf the CPU can map */

struct drm_ghkms_plane {
	__u64 buffer_id;	/* the same buffer has the same id for as long as it lives */
	__u32 kind;		/* GHKMS_BUFFER_* */
	__u32 handle;		/* a new GEM handle in the caller's file, or 0; the caller closes it */
	__u32 width;
	__u32 height;
	__u32 format;
	__u32 pitch;
	__u64 modifier;
	__s32 x;		/* where it is on the screen */
	__s32 y;
	__s32 hot_x;		/* the cursor's hotspot in its picture, as the compositor set it */
	__s32 hot_y;
};

/* SCANOUT: what the last commit put on the screen. */
struct drm_ghkms_scanout {
	__u64 sequence;		/* counts commits */
	__u32 width;		/* the mode's */
	__u32 height;
	struct drm_ghkms_plane primary;
	struct drm_ghkms_plane cursor;
};

/* MODE: the size and refresh the compositor is offered first. A hotplug event follows. */
struct drm_ghkms_mode {
	__u32 width;
	__u32 height;
	__u32 refresh;		/* Hz */
	__u32 pad;
};

#define GHKMS_INFO_PRESENTER (1 << 0)

struct drm_ghkms_info {
	__u32 version;		/* GHKMS_VERSION */
	__u32 flags;		/* GHKMS_INFO_* */
	__u64 adapter_luid;	/* 0 until a presenter says */
};

#define DRM_GHKMS_IMPORT	0x00
#define DRM_GHKMS_EXPORT	0x01
#define DRM_GHKMS_PRESENTER	0x02
#define DRM_GHKMS_SCANOUT	0x03
#define DRM_GHKMS_MODE		0x04
#define DRM_GHKMS_INFO		0x05
#define DRM_GHKMS_RELEASE	0x06

#define DRM_IOCTL_GHKMS_IMPORT \
	DRM_IOWR(DRM_COMMAND_BASE + DRM_GHKMS_IMPORT, struct drm_ghkms_import)
#define DRM_IOCTL_GHKMS_EXPORT \
	DRM_IOWR(DRM_COMMAND_BASE + DRM_GHKMS_EXPORT, struct drm_ghkms_export)
#define DRM_IOCTL_GHKMS_PRESENTER \
	DRM_IOW(DRM_COMMAND_BASE + DRM_GHKMS_PRESENTER, struct drm_ghkms_presenter)
#define DRM_IOCTL_GHKMS_SCANOUT \
	DRM_IOR(DRM_COMMAND_BASE + DRM_GHKMS_SCANOUT, struct drm_ghkms_scanout)
#define DRM_IOCTL_GHKMS_MODE \
	DRM_IOW(DRM_COMMAND_BASE + DRM_GHKMS_MODE, struct drm_ghkms_mode)
#define DRM_IOCTL_GHKMS_INFO \
	DRM_IOR(DRM_COMMAND_BASE + DRM_GHKMS_INFO, struct drm_ghkms_info)
#define DRM_IOCTL_GHKMS_RELEASE \
	DRM_IOW(DRM_COMMAND_BASE + DRM_GHKMS_RELEASE, struct drm_ghkms_release)

#if defined(__cplusplus)
}
#endif

#endif
