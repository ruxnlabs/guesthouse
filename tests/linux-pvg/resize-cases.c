/* SPDX-License-Identifier: MIT */
/* Compiled after the real callbacks by check-driver-sources.sh. */
static int blanks, enable_error;

static int enable(struct pvg_device *pvg, const struct pvg_mode *mode)
{
	return enable_error;
}

static void blank(struct pvg_device *pvg)
{
	blanks++;
}

int main(void)
{
	struct scanout_ops ops = { .surfaces = true, .enable = enable, .disable = blank };
	struct pvg_device pvg = { .kms = true, .scanout.ops = &ops };
	struct drm_crtc crtc = { .dev = &pvg };
	struct pvg_atomic_state commit = { .next = { .enable = true, .active = true } };

	pvg_crtc_atomic_disable(&crtc, &commit);
	assert(blanks == 0); /* Active-to-active modeset. */
	commit.next.active = false;
	pvg.replug_hold = true;
	pvg_crtc_atomic_disable(&crtc, &commit);
	assert(blanks == 1 && !pvg.blank_pending); /* DPMS during a reconnect. */
	commit.next.enable = false;
	pvg_crtc_atomic_disable(&crtc, &commit);
	assert(blanks == 2); /* Output disabled by its owner. */

	pvg.replug_hold = true;
	pvg_crtc_atomic_disable(&crtc, &commit);
	assert(blanks == 2 && pvg.blank_pending);
	assert(pvg_hotplug_enable(&pvg, NULL) == 0);
	pvg_end_replug(&pvg.blank_work);
	assert(blanks == 2 && !pvg.replug_hold); /* The output came back. */

	pvg.replug_hold = true;
	pvg_crtc_atomic_disable(&crtc, &commit);
	enable_error = -1;
	assert(pvg_hotplug_enable(&pvg, NULL) == -1);
	pvg_end_replug(&pvg.blank_work);
	assert(blanks == 3 && !pvg.blank_pending); /* Re-enable failed. */
	return 0;
}
