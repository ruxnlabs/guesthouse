/* SPDX-License-Identifier: MIT */
/* Stand-ins for the Linux graphics driver's callbacks in resize-cases.c. */
#include <assert.h>
#include <stdbool.h>
#include <stddef.h>

struct pvg_mode { int unused; };
struct pvg_device;
struct work_struct { int unused; };
struct scanout_ops {
	bool surfaces;
	int (*enable)(struct pvg_device *, const struct pvg_mode *);
	void (*disable)(struct pvg_device *);
};
struct pvg_device {
	bool kms, gone, replug_hold, blank_pending;
	struct work_struct blank_work;
	struct { const struct scanout_ops *ops; } scanout;
};
struct drm_crtc { struct pvg_device *dev; };
struct drm_crtc_state { bool active, enable, event; };
struct pvg_atomic_state { struct drm_crtc_state next; };

#define READ_ONCE(v) (v)
#define to_pvg(dev) (dev)
#define drm_atomic_get_new_crtc_state(state, crtc) (&(state)->next)
#define drm_crtc_vblank_atomic_disable(crtc, state) ((void)0)
#define spin_lock_irq(lock) ((void)0)
#define spin_unlock_irq(lock) ((void)0)
#define drm_crtc_send_vblank_event(crtc, event) ((void)0)
#define mutex_lock(lock) ((void)0)
#define mutex_unlock(lock) ((void)0)
#define drm_dev_enter(dev, idx) (*(idx) = 0, true)
#define drm_dev_exit(idx) ((void)(idx))
#define delayed_work_pending(work) false
#define to_delayed_work(work) (work)
#define container_of(ptr, type, member) ((type *)((char *)(ptr) - offsetof(type, member)))
