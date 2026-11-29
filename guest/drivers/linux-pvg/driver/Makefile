# SPDX-License-Identifier: GPL-2.0
obj-m := pvg.o
pvg-y := pvg_pci.o pvg_ring.o pvg_debugfs.o pvg_kms.o pvg_efb.o \
	pvg_surface.o pvg_display.o pvg_mapper.o pvg_gem.o pvg_bo.o pvg_task.o pvg_child.o
# The interface for programs is beside the driver, and includes DRM's own as
# programs do.
ccflags-y += -I$(src)/../uapi -I$(srctree)/include/uapi/drm
# Newer kernels call DRM's atomic state struct drm_atomic_commit (pvg_kms.c).
ccflags-y += $(if $(shell grep -s "^struct drm_atomic_commit {" $(srctree)/include/drm/drm_atomic.h),-DPVG_DRM_ATOMIC_COMMIT)
# Newer kernels (Fedora's 7.3.6) declare drm_timeout_abs_to_jiffies in a
# header of its own, drm_timeout.h, not drm_utils.h (pvg.h includes it).
ccflags-y += $(if $(wildcard $(srctree)/include/drm/drm_timeout.h),-DPVG_DRM_TIMEOUT_H)
