// SPDX-License-Identifier: GPL-2.0
/*
 * Kosmodrom's display (PROTOCOL.md section 7, protocol 1.7): a frame whose
 * buffer is a surface is told to the Mac's helper by a record in the kernel
 * ring, not by the device's swap command. The swap command waits for the
 * device, and the device's interrupt reads registers: each is a round trip
 * through QEMU to the helper while the processor stands still. The record
 * is a write into memory the helper reads, with the doorbell only when the
 * helper sleeps, and its answer is a word in the kernel block with vector 2.
 *
 * What stays the device's: the boot screen and the console (frames that are
 * copied), the mode list, a change of size and the cursor. The scanout path
 * (pvg_mapper.c) decides frame by frame and keeps the device's display at
 * hand: with pvg.kosm_display 0, a helper without KOSM_FEATURE_DISPLAY, a
 * helper that has gone or a record it did not show, the frame goes through
 * the device as it always did.
 *
 * What the kernel reads of what the helper writes: shown_seq, compared for
 * equality with the last seq sent, and show_refused, compared with the count
 * last seen. Neither is an index or a size.
 */

#include <linux/moduleparam.h>
#include <linux/mutex.h>
#include <linux/seq_file.h>

#include "pvg_kosm.h"

/* The device the switch below acts on, while it has a display. */
static DEFINE_MUTEX(kosm_display_lock);
static struct pvg_device *kosm_display_dev;

static bool kosm_display;

/*
 * Turned off while a surface is on show through Kosmodrom, the device's
 * display is swapped to that surface at once: its own picture is the one
 * before Kosmodrom took over, and nothing else would bring it up to date
 * while the desktop stands still.
 */
static int kosm_display_set(const char *val, const struct kernel_param *kp)
{
	bool was = kosm_display;
	int ret = param_set_bool(val, kp);

	if (ret || !was || kosm_display)
		return ret;
	mutex_lock(&kosm_display_lock);
	if (kosm_display_dev)
		pvg_mapper_scanout_resume(kosm_display_dev);
	mutex_unlock(&kosm_display_lock);
	return 0;
}

static const struct kernel_param_ops kosm_display_ops = {
	.set = kosm_display_set,
	.get = param_get_bool,
};
module_param_cb(kosm_display, &kosm_display_ops, &kosm_display, 0644);
MODULE_PARM_DESC(kosm_display,
		 "Show a frame whose buffer is a surface through Kosmodrom's kernel ring, where the helper can, not through the device's swap command: 1 on, 0 off (default)");

/* The display is up: the switch may act on this device. */
void pvg_kosm_display_attach(struct pvg_device *pvg)
{
	mutex_lock(&kosm_display_lock);
	kosm_display_dev = pvg;
	mutex_unlock(&kosm_display_lock);
}

void pvg_kosm_display_detach(struct pvg_device *pvg)
{
	mutex_lock(&kosm_display_lock);
	if (kosm_display_dev == pvg)
		kosm_display_dev = NULL;
	mutex_unlock(&kosm_display_lock);
}

/*
 * Tells the helper to show the surface, which has its mapping id. Calls
 * pvg_kms_frame_kicked() first, as the scanout path does before it tells the
 * device. An error means nothing was sent and the frame is the device's to
 * show: the switch is off, the helper cannot or has gone, the ring had no
 * room, or the helper did not show the frame before this one.
 */
int pvg_kosm_display_show(struct pvg_device *pvg, const struct pvg_surface *surface)
{
	struct pvg_kosm *kosm = pvg->kosm;
	struct kosm_k_show record = {
		.hdr = KOSM_HDR(KOSM_OP_K_SHOW, KOSM_WORDS(struct kosm_k_show), 0),
		.mapping_id = surface->id,
		.width = surface->width,
		.height = surface->height,
		.pitch = surface->pitch,
		.format = KOSM_SURFACE_FORMAT,
	};
	u64 refused, seq;
	int ret;

	if (!READ_ONCE(kosm_display) || !kosm || !kosm->display)
		return -EOPNOTSUPP;
	if (kosm_helper_gone(kosm))
		return -ENODEV;
	/* A frame the helper did not show: the device shows this one, and tells
	 * the helper the picture's size on the way. */
	refused = READ_ONCE(kosm->kb->show_refused);
	if (refused != kosm->show_refused) {
		kosm->show_refused = refused;
		kosm->shows_refused++;
		return -EAGAIN;
	}

	seq = kosm->show_seq + 1;
	record.seq = kosm_u64_make(seq);
	/* Before the record: the answer is compared with it. */
	WRITE_ONCE(kosm->show_seq, seq);
	pvg_kms_frame_kicked(pvg);
	ret = kosm_kring_put(kosm, &record, sizeof(record), NULL);
	if (ret) {
		kosm->shows_failed++;
		return ret;
	}
	kosm->shows++;
	return 0;
}

/*
 * Vector 2: the helper's answer to the last record ends the flip that waits
 * for it, as the device's own word does. An answer to an older record is
 * nobody's: its flip was ended by a later frame's kick or by the time limit.
 */
void pvg_kosm_display_irq(struct pvg_kosm *kosm)
{
	u64 shown;

	if (!kosm->display)
		return;
	shown = READ_ONCE(kosm->kb->shown_seq);
	if (shown == kosm->show_done || shown != READ_ONCE(kosm->show_seq))
		return;
	kosm->show_done = shown;
	kosm->shown++;
	pvg_kms_frame_shown(kosm->pvg, true);
}

/* debugfs' line (the file kosm). */
void pvg_kosm_display_debug(struct seq_file *m, struct pvg_kosm *kosm)
{
	seq_printf(m, "kosm: display %s (kosm_display %d, the helper %s), shows %llu answered %llu, not sent %llu, refused by the helper %llu, seq %llu answered to %llu\n",
		   READ_ONCE(kosm_display) && kosm->display ? "on" : "off",
		   READ_ONCE(kosm_display), kosm->display ? "can" : "cannot",
		   kosm->shows, kosm->shown, kosm->shows_failed, kosm->shows_refused,
		   READ_ONCE(kosm->show_seq), READ_ONCE(kosm->kb->shown_seq));
}
