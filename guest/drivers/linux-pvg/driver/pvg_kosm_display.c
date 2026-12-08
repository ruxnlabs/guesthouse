// SPDX-License-Identifier: GPL-2.0
/*
 * Kosmodrom's display (PROTOCOL.md section 7, protocols 1.7 and 1.8): what
 * the display has to say goes to the Mac's helper as records in the kernel
 * ring, not as commands of the device. A command waits for the device, and
 * the device's interrupt reads registers: each is a round trip through QEMU
 * to the helper while the processor stands still. A record is a write into
 * memory the helper reads, with the doorbell only when the helper sleeps,
 * and what comes back is a word in the kernel block with vector 2.
 *
 * pvg.kosm_display says how much goes this way, where the helper can. It is
 * 2 unless someone says otherwise, and each level is only what the helper
 * says it takes: one that keeps the flips alone (1.7) gets those, and one
 * that knows neither gets nothing, as before there was the switch.
 *
 *   0  nothing: every frame is the device's swap command.
 *   1  a frame whose buffer is a surface, of the size the device's display
 *      was last swapped to (1.7, K_SHOW). The boot screen and the console
 *      (frames that are copied), the first frame of a size, the mode list
 *      and the cursor stay the device's.
 *   2  all of it (1.8), where the helper can: every frame whatever its
 *      surface and size, the cursor (K_CURSOR), the mode list (read from the
 *      kernel block) and the word that a surface is given up (K_UNSHOW), so
 *      that no surface waits for a frame of the device's to be unmapped.
 *      The helper is told with K_DISPLAY. Once the display is up no command
 *      goes to the device for it; what is left there is the mapper, which
 *      maps a surface when it is made and unmaps it when it is freed.
 *
 * The scanout path (pvg_mapper.c) decides frame by frame and keeps the
 * device's display at hand: with a helper that cannot, one that has gone, a
 * ring with no room or records the helper would not show, the frame goes
 * through the device as it always did. The switch may be written while the
 * machine runs.
 *
 * What the kernel reads of what the helper writes: shown_seq, compared for
 * equality with the last seq sent; show_refused, compared with the count
 * last seen; and the mode list, of which every number is checked before it
 * is used. None is an index or a size of the kernel's own memory.
 */

#include <linux/delay.h>
#include <linux/io.h>
#include <linux/mm.h>
#include <linux/moduleparam.h>
#include <linux/mutex.h>
#include <linux/seq_file.h>
#include <linux/workqueue.h>

#include "pvg_kosm.h"

/* Refusals in a row after which one frame is left to the device (level 2). */
#define KOSM_REFUSED_RUN	3

/* The device the switch below acts on, while it has a display. */
static DEFINE_MUTEX(kosm_display_lock);
static struct pvg_device *kosm_display_dev;

static unsigned int kosm_display = 2;

/* Whether the helper is to be all of the display now. */
static bool kosm_display_wants_all(struct pvg_kosm *kosm)
{
	/* The device with Kosmodrom alone has no other display to leave it to. */
	return kosm && (READ_ONCE(kosm_display) >= 2 || kosm->pvg->kosm_only) &&
	       kosm->display && kosm->display_all && !kosm_helper_gone(kosm);
}

/*
 * Whether the display is all Kosmodrom's: the switch says so, the helper can
 * and has been told. The cursor, the mode list and the scanout path ask.
 */
bool pvg_kosm_display_all(struct pvg_device *pvg)
{
	struct pvg_kosm *kosm = pvg->kosm;

	return kosm_display_wants_all(kosm) && READ_ONCE(kosm->taken);
}

/*
 * Tells the helper whose the display is, if that is not what it was last
 * told; a display that is going down (up false) is the device's. Taken, the
 * mode list is the kernel block's: it is read at once, since the helper may
 * have written it before anyone here looked. The caller holds
 * kosm_display_lock.
 */
static void kosm_display_tell(struct pvg_device *pvg, bool up)
{
	struct pvg_kosm *kosm = pvg->kosm;
	struct kosm_k_display record = {
		.hdr = KOSM_HDR(KOSM_OP_K_DISPLAY, KOSM_WORDS(struct kosm_k_display), 0),
	};
	bool take;

	lockdep_assert_held(&kosm_display_lock);
	if (!kosm || !kosm->display_all || kosm_helper_gone(kosm))
		return;
	take = up && kosm_display_wants_all(kosm);
	if (take == kosm->taken)
		return;
	record.take = take;
	if (kosm_kring_put(kosm, &record, sizeof(record), NULL))
		return;
	WRITE_ONCE(kosm->taken, take);
	dev_info(&pvg->pdev->dev, "kosm: the display is %s\n",
		 take ? "all Kosmodrom's: frames, cursor and modes" : "the device's again");
	if (take)
		schedule_work(&kosm->modes_work);
}

/*
 * The switch. Turned to 0 while a surface is on show through Kosmodrom, the
 * device's display is swapped to that surface at once: its own picture is
 * the one before Kosmodrom took over, and nothing else would bring it up to
 * date while the desktop stands still. Into or out of 2 the helper is told.
 */
static int kosm_display_set(const char *val, const struct kernel_param *kp)
{
	unsigned int was = kosm_display, now;
	int ret;

	/* 1.7's switch was a bool: its words still mean what they did. */
	if (val && (val[0] == 'y' || val[0] == 'Y'))
		val = "1";
	else if (val && (val[0] == 'n' || val[0] == 'N'))
		val = "0";
	ret = param_set_uint_minmax(val, kp, 0, 2);
	if (ret)
		return ret;
	now = kosm_display;
	if (now == was)
		return 0;
	mutex_lock(&kosm_display_lock);
	if (kosm_display_dev) {
		kosm_display_tell(kosm_display_dev, true);
		if (!now)
			pvg_mapper_scanout_resume(kosm_display_dev);
	}
	mutex_unlock(&kosm_display_lock);
	return 0;
}

static const struct kernel_param_ops kosm_display_ops = {
	.set = kosm_display_set,
	.get = param_get_uint,
};
module_param_cb(kosm_display, &kosm_display_ops, &kosm_display, 0644);
MODULE_PARM_DESC(kosm_display,
		 "What of the display goes through Kosmodrom's kernel ring, where the helper can, and not through the device: 0 nothing, 1 a frame whose buffer is a surface, 2 all of it: every frame, the cursor and the mode list (default)");

/* The display is up: the switch may act on this device. */
void pvg_kosm_display_attach(struct pvg_device *pvg)
{
	mutex_lock(&kosm_display_lock);
	kosm_display_dev = pvg;
	kosm_display_tell(pvg, true);
	mutex_unlock(&kosm_display_lock);
}

void pvg_kosm_display_detach(struct pvg_device *pvg)
{
	mutex_lock(&kosm_display_lock);
	if (kosm_display_dev == pvg) {
		kosm_display_tell(pvg, false);
		kosm_display_dev = NULL;
	}
	mutex_unlock(&kosm_display_lock);
}

/*
 * Tells the helper to show the surface, which has its mapping id. Calls
 * pvg_kms_frame_kicked() first, as the scanout path does before it tells the
 * device. An error means nothing was sent and the frame is the device's to
 * show: the switch is off, the helper cannot or has gone, the ring had no
 * room, or the helper did not show what it was sent before. With any, the
 * display is all Kosmodrom's: a frame the helper did not show is followed by
 * the next as a record again, and only KOSM_REFUSED_RUN of them in a row
 * leave one frame to the device.
 */
int pvg_kosm_display_show(struct pvg_device *pvg, struct pvg_surface *surface, bool any)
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

	if (!kosm || !kosm->display || (!READ_ONCE(kosm_display) && !pvg->kosm_only))
		return -EOPNOTSUPP;
	if (kosm_helper_gone(kosm))
		return -ENODEV;
	refused = READ_ONCE(kosm->kb->show_refused);
	if (refused != kosm->show_refused) {
		kosm->show_refused = refused;
		kosm->shows_refused++;
		/* The device shows this one, and tells the helper the picture's
		 * size on the way. */
		if (!pvg->kosm_only && (!any || ++kosm->refused_run >= KOSM_REFUSED_RUN)) {
			kosm->refused_run = 0;
			kosm->shows_device++;
			return -EAGAIN;
		}
	} else {
		kosm->refused_run = 0;
	}

	seq = kosm->show_seq + 1;
	record.seq = kosm_u64_make(seq);
	/* Before the record: the answer is compared with it. */
	WRITE_ONCE(kosm->show_seq, seq);
	/* And before the record: the helper may keep a use of the surface. */
	WRITE_ONCE(surface->kosm_shown, true);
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
 * The cursor, while the display is all Kosmodrom's: where its hot spot is,
 * whether it shows, and with pixels its new picture, copied into the page
 * the helper reads it from. An error means the helper was not told.
 */
int pvg_kosm_display_cursor(struct pvg_device *pvg, bool shown, s32 x, s32 y,
			    const void *pixels, unsigned int pitch, u32 width,
			    u32 height, u32 hot_x, u32 hot_y)
{
	struct pvg_kosm *kosm = pvg->kosm;
	struct kosm_k_cursor record = {
		.hdr = KOSM_HDR(KOSM_OP_K_CURSOR, KOSM_WORDS(struct kosm_k_cursor), 0),
		.flags = shown ? KOSM_CURSOR_SHOWN : 0,
		.x = x,
		.y = y,
	};
	int ret;

	if (!pvg_kosm_display_all(pvg) || !kosm->cursor_page)
		return -EOPNOTSUPP;
	mutex_lock(&kosm->cursor_lock);
	if (pixels) {
		u8 *glyph = page_address(kosm->cursor_page);
		u32 stride = width * 4, i;

		if (!width || !height || width > KOSM_CURSOR_MOST_SIDE ||
		    height > KOSM_CURSOR_MOST_SIDE) {
			mutex_unlock(&kosm->cursor_lock);
			return -EINVAL;
		}
		/* The rows lie one behind the other with no gap. */
		for (i = 0; i < height; i++)
			memcpy(glyph + i * stride, pixels + i * pitch, stride);
		record.flags |= KOSM_CURSOR_GLYPH;
		record.width = width;
		record.height = height;
		record.hot_x = min(hot_x, width - 1);
		record.hot_y = min(hot_y, height - 1);
		record.glyph = kosm_u64_make(page_to_phys(kosm->cursor_page));
		kosm->cursor_glyphs++;
	}
	ret = kosm_kring_put(kosm, &record, sizeof(record), NULL);
	if (!ret)
		kosm->cursor_records++;
	mutex_unlock(&kosm->cursor_lock);
	return ret;
}

/*
 * A surface that was shown through Kosmodrom is given up: the helper lets go
 * of the texture it keeps over it, so that the mapper can unmap it. Before
 * the mapper is asked; the mapper asks again if the word came too late.
 */
void pvg_kosm_display_unshow(struct pvg_device *pvg, const struct pvg_surface *surface)
{
	struct pvg_kosm *kosm = pvg->kosm;
	struct kosm_k_unshow record = {
		.hdr = KOSM_HDR(KOSM_OP_K_UNSHOW, KOSM_WORDS(struct kosm_k_unshow), 0),
		.mapping_id = surface->id,
	};

	/* One the helper keeps itself is told given up by its free. */
	if (!kosm || !kosm->display_all || !surface->id ||
	    (surface->id & PVG_SURFACE_OWN) || kosm_helper_gone(kosm))
		return;
	if (!kosm_kring_put(kosm, &record, sizeof(record), NULL))
		WRITE_ONCE(kosm->unshows, kosm->unshows + 1);
}

/*
 * The helper's mode list in the kernel block, while the display is all
 * Kosmodrom's: read under its seq, every mode checked, and handed to the DRM
 * side as the device's list is. A list of no usable mode changes nothing.
 */
static void kosm_display_modes_work(struct work_struct *work)
{
	struct pvg_kosm *kosm = container_of(work, struct pvg_kosm, modes_work);
	struct pvg_device *pvg = kosm->pvg;
	struct pvg_scanout *scanout = &pvg->scanout;
	struct pvg_mode modes[KOSM_MODES_MOST];
	unsigned int tries, count, i, taken = 0;
	u32 seq;

	if (!pvg_kosm_display_all(pvg))
		return;
	for (tries = 0; ; tries++) {
		seq = smp_load_acquire(&kosm->kb->modes_seq);
		if (!seq || seq == kosm->modes_seq)
			return;
		count = min(READ_ONCE(kosm->kb->modes_count), KOSM_MODES_MOST);
		taken = 0;
		for (i = 0; i < count; i++) {
			u64 word = READ_ONCE(kosm->kb->modes[i]);
			struct pvg_mode mode = {
				.width = word & 0xffff,
				.height = word >> 16 & 0xffff,
				.refresh = word >> 32 & 0xffff,
			};

			if (!mode.width || !mode.height || mode.width > RUXNPVG_MAX_SIDE ||
			    mode.height > RUXNPVG_MAX_SIDE || mode.refresh > 1000)
				continue;
			modes[taken++] = mode;
		}
		if (!(seq & 1) && smp_load_acquire(&kosm->kb->modes_seq) == seq)
			break;
		/* Being written: the helper raises the vector when it is done. */
		if (tries >= 3)
			return;
		usleep_range(100, 200);
	}
	kosm->modes_seq = seq;
	if (!taken)
		return;
	mutex_lock(&scanout->modes_lock);
	memcpy(scanout->modes, modes, taken * sizeof(modes[0]));
	scanout->mode_count = taken;
	mutex_unlock(&scanout->modes_lock);
	kosm->mode_lists++;
	dev_info(&pvg->pdev->dev, "kosm: mode list %u has %u modes, the first %ux%u at %u Hz\n",
		 seq / 2, taken, modes[0].width, modes[0].height, modes[0].refresh);
	pvg_kms_modes_changed(pvg);
}

/*
 * Vector 2: the helper's answer to the last record ends the flip that waits
 * for it, as the device's own word does. An answer to an older record is
 * nobody's: its flip was ended by a later frame's kick or by the time limit.
 * A mode list that is not the one last read is read by the work.
 */
void pvg_kosm_display_irq(struct pvg_kosm *kosm)
{
	u64 shown;

	if (!kosm->display)
		return;
	if (kosm->display_all && READ_ONCE(kosm->taken) &&
	    READ_ONCE(kosm->kb->modes_seq) != READ_ONCE(kosm->modes_seq))
		schedule_work(&kosm->modes_work);
	shown = READ_ONCE(kosm->kb->shown_seq);
	if (shown == kosm->show_done || shown != READ_ONCE(kosm->show_seq))
		return;
	kosm->show_done = shown;
	kosm->shown++;
	pvg_kms_frame_shown(kosm->pvg, true);
}

/*
 * Another helper has taken the place of the one that had the display
 * (kosm_restart, which holds the kernel ring): it has been told and has
 * answered nothing yet.
 */
void pvg_kosm_display_reset(struct pvg_kosm *kosm)
{
	WRITE_ONCE(kosm->taken, false);
	WRITE_ONCE(kosm->show_seq, 0);
	kosm->show_done = 0;
	kosm->show_refused = 0;
	kosm->refused_run = 0;
	WRITE_ONCE(kosm->modes_seq, 0);
}

/*
 * And is told whose the display is, which brings its mode list, and shown
 * the frame that was shown last: the picture is there again before the
 * compositor draws its next.
 */
void pvg_kosm_display_again(struct pvg_kosm *kosm)
{
	struct pvg_device *pvg = kosm->pvg;

	mutex_lock(&kosm_display_lock);
	if (kosm_display_dev == pvg)
		kosm_display_tell(pvg, true);
	mutex_unlock(&kosm_display_lock);
	pvg_kosm_scanout_again(pvg);
}

/* At probe, once the helper has said what it can. */
void pvg_kosm_display_init(struct pvg_kosm *kosm)
{
	u32 features = READ_ONCE(kosm->dev->caps.features);

	mutex_init(&kosm->cursor_lock);
	INIT_WORK(&kosm->modes_work, kosm_display_modes_work);
	kosm->display = features & KOSM_FEATURE_DISPLAY;
	kosm->display_all = kosm->display && (features & KOSM_FEATURE_DISPLAY_ALL);
	kosm->show_refused = READ_ONCE(kosm->kb->show_refused);
	if (kosm->display_all) {
		BUILD_BUG_ON(KOSM_CURSOR_MOST_SIDE * KOSM_CURSOR_MOST_SIDE * 4 >
			     RUXNPVG_GLYPH_MOST_BYTES);
		/* Without it the cursor stays the device's. */
		kosm->cursor_page = pvg_alloc_pages(kosm->pvg, RUXNPVG_GLYPH_MOST_BYTES);
	}
}

void pvg_kosm_display_exit(struct pvg_kosm *kosm)
{
	cancel_work_sync(&kosm->modes_work);
	/* The helper may still read the cursor's page: it is kept, as the blocks are. */
}

/* debugfs' lines (the file kosm). */
void pvg_kosm_display_debug(struct seq_file *m, struct pvg_kosm *kosm)
{
	unsigned int level = READ_ONCE(kosm_display);

	seq_printf(m, "kosm: display %s (kosm_display %u, the helper %s), shows %llu answered %llu, not sent %llu, refused by the helper %llu, seq %llu answered to %llu\n",
		   level && kosm->display ? "on" : "off", level,
		   kosm->display_all ? "can be all of it" : kosm->display ? "can" : "cannot",
		   kosm->shows, kosm->shown, kosm->shows_failed, kosm->shows_refused,
		   READ_ONCE(kosm->show_seq), READ_ONCE(kosm->kb->shown_seq));
	seq_printf(m, "kosm: display all %s: frames left to the device after refusals %llu, cursor records %llu with a picture %llu, surfaces told given up %llu, mode lists read %llu (seq %u, the helper's %u)\n",
		   READ_ONCE(kosm->taken) ? "taken" : "not taken", kosm->shows_device,
		   kosm->cursor_records, kosm->cursor_glyphs, READ_ONCE(kosm->unshows),
		   kosm->mode_lists, kosm->modes_seq, READ_ONCE(kosm->kb->modes_seq));
}
