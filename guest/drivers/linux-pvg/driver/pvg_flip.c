// SPDX-License-Identifier: GPL-2.0
/*
 * When a page flip ends: the commit's event, held until the device says it
 * has shown the frame, or left to the vblank timer (pvg_kms.c's flush hands
 * it here). The scanout path calls pvg_kms_frame_kicked() as it tells the
 * device of a frame and pvg_kms_frame_shown() when the device says so.
 */

#include <linux/jiffies.h>
#include <linux/ktime.h>
#include <linux/minmax.h>
#include <linux/moduleparam.h>
#include <linux/spinlock.h>
#include <linux/timer.h>

#include <drm/drm_crtc.h>
#include <drm/drm_vblank.h>

#include "pvg.h"

/*
 * What ends a page flip where the device reports its frames. The device has
 * no vblank: it shows a frame when it is told of one and says so at once.
 * Taken alone that word lets user space flip as fast as the device answers,
 * so the default holds the flip's event until the vblank timer's next tick,
 * which is the pace a program that flips in a loop expects. The frame counts
 * as taken at the first tick after the device was told of it, as a display
 * latches a commit at the next vblank: a word that comes after that tick
 * ends the flip at once, stamped with it, instead of waiting a whole period
 * more. A compositor commits a moment before the tick it aims at, and the
 * word takes about half a millisecond, so at 240 Hz a third of the flips
 * would otherwise slip a tick.
 */
enum {
	PVG_FLIP_TIMER,		/* the vblank timer, as if the device said nothing */
	PVG_FLIP_SHOWN,		/* the device's word that it has shown the frame */
	PVG_FLIP_SHOWN_PACED,	/* that word, and then the timer's next tick */
};

static unsigned int flip = PVG_FLIP_SHOWN_PACED;
module_param(flip, uint, 0644);
MODULE_PARM_DESC(flip,
		 "What ends a page flip: 0 the vblank timer, 1 the device's word that the frame is shown, 2 that word and then the timer's next tick (default)");

/*
 * With flip=2, a kick this soon after a tick that no flip has used counts as
 * taken at that tick. A compositor aims its commit a millisecond before the
 * tick (KWin's least margin; the modes have no blanking) and now and then
 * lands just after it. A display would have missed it; this one has no
 * scanout, so it need not.
 */
static unsigned int flip_grace_us = 1500;
module_param(flip_grace_us, uint, 0644);
MODULE_PARM_DESC(flip_grace_us,
		 "With flip=2, a kick at most this many microseconds (and a quarter period) after an unused tick is taken at that tick; 0 off");

/* How long the device's word is waited for before the flip ends without it. */
#define PVG_FLIP_TIMEOUT	msecs_to_jiffies(100)

/*
 * Ends the page flip that is waiting, if one is. With hold the event is left
 * to the vblank timer's next tick, else it goes out now. The caller holds
 * the event lock.
 */
static void pvg_flip_end(struct pvg_device *pvg, bool hold)
{
	struct drm_pending_vblank_event *event = pvg->flip_event;

	lockdep_assert_held(&pvg->drm.event_lock);
	if (!event)
		return;
	pvg->flip_event = NULL;
	pvg->flip_kicked = false;
	pvg->flip_end_seq = drm_crtc_accurate_vblank_count(&pvg->crtc) + (hold ? 1 : 0);
	/* The vblank reference was taken when the flip was set to wait. */
	if (hold) {
		drm_crtc_arm_vblank_event(&pvg->crtc, event);
	} else {
		drm_crtc_send_vblank_event(&pvg->crtc, event);
		drm_crtc_vblank_put(&pvg->crtc);
	}
}

/*
 * Called by the scanout path right before it tells the device of a frame,
 * after it has cleared away what the device said of earlier frames.
 */
void pvg_kms_frame_kicked(struct pvg_device *pvg)
{
	unsigned long flags;

	spin_lock_irqsave(&pvg->drm.event_lock, flags);
	if (pvg->flip_event) {
		struct drm_vblank_crtc *vblank = drm_crtc_vblank_crtc(&pvg->crtc);
		ktime_t tick;
		u64 seq = drm_crtc_vblank_count_and_time(&pvg->crtc, &tick);
		s64 since = ktime_us_delta(ktime_get(), tick);

		pvg->flip_kicked = true;
		pvg->flip_kick_seq = drm_crtc_accurate_vblank_count(&pvg->crtc);
		/*
		 * Just after a tick no flip has used: taken there. The word then
		 * finds the count past the kick's and ends the flip at once,
		 * stamped with that tick.
		 */
		if (flip == PVG_FLIP_SHOWN_PACED && flip_grace_us &&
		    pvg->flip_kick_seq == seq && seq > pvg->flip_end_seq && since >= 0 &&
		    since <= min_t(s64, flip_grace_us, vblank->framedur_ns / 4000)) {
			pvg->flip_kick_seq = seq - 1;
			pvg->flips.late_kick++;
		}
		mod_timer(&pvg->flip_timer, jiffies + PVG_FLIP_TIMEOUT);
	}
	spin_unlock_irqrestore(&pvg->drm.event_lock, flags);
}

/* Called when the device has said that it has shown a frame. */
void pvg_kms_frame_shown(struct pvg_device *pvg, bool from_irq)
{
	unsigned long flags;

	spin_lock_irqsave(&pvg->drm.event_lock, flags);
	if (pvg->flip_event && pvg->flip_kicked) {
		bool hold = flip == PVG_FLIP_SHOWN_PACED;

		if (from_irq)
			pvg->flips.by_irq++;
		else
			pvg->flips.by_look++;
		/* A tick since the kick: the frame was taken there. */
		if (hold && drm_crtc_accurate_vblank_count(&pvg->crtc) != pvg->flip_kick_seq) {
			pvg->flips.word_after_tick++;
			hold = false;
		}
		pvg_flip_end(pvg, hold);
	}
	spin_unlock_irqrestore(&pvg->drm.event_lock, flags);
}

static void pvg_flip_timeout(struct timer_list *timer)
{
	struct pvg_device *pvg = timer_container_of(pvg, timer, flip_timer);
	unsigned long flags;

	spin_lock_irqsave(&pvg->drm.event_lock, flags);
	if (pvg->flip_event) {
		pvg->flips.timed_out++;
		pvg_flip_end(pvg, false);
	}
	spin_unlock_irqrestore(&pvg->drm.event_lock, flags);
}

/*
 * Takes the commit's event to end with the device's word for its frame,
 * where the device reports its frames and flip asks for that word. An event
 * left in the state goes to the vblank timer.
 */
void pvg_flip_take(struct pvg_device *pvg, struct drm_crtc_state *state)
{
	if (!pvg->scanout.ops->reports_frames || flip == PVG_FLIP_TIMER)
		return;
	spin_lock_irq(&pvg->drm.event_lock);
	if (state->event && !pvg->flip_event && !drm_crtc_vblank_get(&pvg->crtc)) {
		pvg->flip_event = state->event;
		pvg->flip_kicked = false;
		state->event = NULL;
	}
	spin_unlock_irq(&pvg->drm.event_lock);
}

/* Ends the waiting flip now, as when no frame went out for it. */
void pvg_flip_cancel(struct pvg_device *pvg)
{
	spin_lock_irq(&pvg->drm.event_lock);
	pvg_flip_end(pvg, false);
	spin_unlock_irq(&pvg->drm.event_lock);
}

/*
 * Whether a commit waits for its flip to end rather than for the vblank
 * timer's next tick: where flips end by the device's word alone.
 */
bool pvg_flip_commit_waits(struct pvg_device *pvg, const struct drm_crtc_state *state)
{
	return pvg->scanout.ops->reports_frames && flip == PVG_FLIP_SHOWN;
}

void pvg_flip_init(struct pvg_device *pvg)
{
	timer_setup(&pvg->flip_timer, pvg_flip_timeout, 0);
}

void pvg_flip_exit(struct pvg_device *pvg)
{
	timer_delete_sync(&pvg->flip_timer);
	pvg_flip_cancel(pvg);
}
