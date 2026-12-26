// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Adaptive ProMotion VRR frame pacing estimator for Metal presentation.
//!
//! Tracks live guest frame intervals and outputs a smooth target refresh rate for
//! `CADisplayLink.preferredFrameRateRange` together with a minimum presentation
//! duration for `[MTLCommandBuffer presentDrawable:afterMinimumDuration:]`.

use crate::pipeline::Timebase;

/// Minimum refresh rate floor (Hz) for adaptive VRR cadence.
pub const MIN_VRR_HZ: f32 = 30.0;
/// Maximum supported display refresh rate (Hz).
pub const MAX_VRR_HZ: f32 = 240.0;
/// Minimum host display refresh rate (Hz) to auto-enable ProMotion VRR.
pub const PROMOTION_AUTO_MIN_HZ: f32 = 90.0;
/// Gaps longer than this indicate an idle/sporadic desktop, dropping back to immediate present.
const IDLE_GAP_SECS: f64 = 0.25;
/// Intervals shorter than this are burst duplicates and ignored by the cadence filter.
const MIN_SAMPLE_SECS: f64 = 0.002;
/// Number of consecutive valid intervals required before applying a non-zero min-duration floor.
const WARMUP_SAMPLES: usize = 3;
/// Sliding window size for median interval filtering.
const WINDOW_LEN: usize = 12;
/// Headroom multiplier on the smoothed interval for `afterMinimumDuration:` so VRR smooths
/// steady sub-refresh rates (30/40/48/60/72 Hz on 120 Hz) without stalling ramp-ups.
const MIN_DURATION_HEADROOM: f64 = 0.85;
/// High-FPS streams (>= 90 Hz) present immediately with zero artificial hold-back floor so
/// uncapped or high-refresh gaming never suffers amplified jitter from `afterMinimumDuration:`.
const HIGH_RATE_NO_FLOOR_HZ: f32 = 90.0;
/// Near full display refresh (within 4%), present immediately with zero floor.
const FULL_RATE_THRESHOLD: f32 = 0.96;
/// Minimum change in `min_duration_secs` before updating the ObjC presenter.
const MIN_DURATION_EPSILON_SECS: f64 = 0.00025;
/// Minimum change in Hz for an immediate `CADisplayLink` rate update.
const RATE_HYSTERESIS_HZ: f32 = 3.0;
/// Minimum time between finer `CADisplayLink` rate updates.
const RATE_UPDATE_INTERVAL_SECS: f64 = 0.25;

/// Common refresh buckets to snap within 1.5% so ProMotion locks cleanly onto integer divisors.
const SNAP_BUCKETS_HZ: [f32; 12] =
    [30.0, 40.0, 48.0, 50.0, 60.0, 72.0, 80.0, 90.0, 120.0, 144.0, 165.0, 240.0];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VrrMode {
    Auto,
    ForceOn,
    ForceOff,
}

impl VrrMode {
    pub fn from_env_value(val: Option<&str>) -> Self {
        match val.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
            Some("0" | "false" | "off" | "no") => Self::ForceOff,
            Some("1" | "true" | "on" | "yes") => Self::ForceOn,
            _ => Self::Auto,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VrrTarget {
    pub active: bool,
    pub min_duration_secs: f64,
    pub preferred_hz: f32,
    pub display_max_hz: f32,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VrrUpdate {
    pub target: VrrTarget,
    pub min_duration_changed: bool,
    pub display_link_changed: bool,
}

#[derive(Debug)]
pub struct AdaptivePacer {
    mode: VrrMode,
    pref_enabled: bool,
    display_max_hz: f32,
    last_frame_secs: Option<f64>,
    window: [f64; WINDOW_LEN],
    window_len: usize,
    window_idx: usize,
    smoothed_interval: Option<f64>,
    last_sent_min_duration: f64,
    last_sent_hz: f32,
    last_sent_adaptive: bool,
    last_rate_update_secs: f64,
}

impl AdaptivePacer {
    pub fn new(mode: VrrMode, pref_enabled: bool, display_max_hz: f32) -> Self {
        let clamped_max = clamp_display_hz(display_max_hz);
        Self {
            mode,
            pref_enabled,
            display_max_hz: clamped_max,
            last_frame_secs: None,
            window: [0.0; WINDOW_LEN],
            window_len: 0,
            window_idx: 0,
            smoothed_interval: None,
            last_sent_min_duration: 0.0,
            last_sent_hz: clamped_max,
            last_sent_adaptive: false,
            last_rate_update_secs: 0.0,
        }
    }

    pub fn is_enabled(&self) -> bool {
        match self.mode {
            VrrMode::ForceOff => false,
            VrrMode::ForceOn => self.display_max_hz >= MIN_VRR_HZ,
            VrrMode::Auto => self.pref_enabled && self.display_max_hz >= PROMOTION_AUTO_MIN_HZ,
        }
    }

    pub fn set_display_max_hz(&mut self, max_hz: f32) -> VrrUpdate {
        let clamped = clamp_display_hz(max_hz);
        let changed = (clamped - self.display_max_hz).abs() >= 0.5;
        self.display_max_hz = clamped;
        let now = self.last_frame_secs.unwrap_or(0.0);
        self.emit_update(now, changed)
    }

    pub fn set_pref_enabled(&mut self, enabled: bool) -> VrrUpdate {
        let changed = self.pref_enabled != enabled;
        self.pref_enabled = enabled;
        if !self.is_enabled() {
            self.reset_cadence();
        }
        let now = self.last_frame_secs.unwrap_or(0.0);
        self.emit_update(now, changed)
    }

    pub fn reset_cadence(&mut self) {
        self.last_frame_secs = None;
        self.window_len = 0;
        self.window_idx = 0;
        self.smoothed_interval = None;
    }

    /// Feeds a guest frame timestamp (`mach_absolute_time` ticks) and computes updated VRR targets.
    pub fn record_frame_ticks(&mut self, host_ticks: u64, tb: Timebase) -> VrrUpdate {
        let Some(secs) = ticks_to_secs(host_ticks, tb) else {
            return self.emit_update(self.last_frame_secs.unwrap_or(0.0), false);
        };
        self.record_frame_secs(secs)
    }

    /// Feeds a monotonic frame timestamp in seconds and computes updated VRR targets.
    pub fn record_frame_secs(&mut self, now_secs: f64) -> VrrUpdate {
        if !now_secs.is_finite() || now_secs <= 0.0 {
            return self.emit_update(self.last_frame_secs.unwrap_or(0.0), false);
        }
        if !self.is_enabled() {
            self.last_frame_secs = Some(now_secs);
            self.window_len = 0;
            self.smoothed_interval = None;
            return self.emit_update(now_secs, false);
        }

        if let Some(prev) = self.last_frame_secs {
            let dt = now_secs - prev;
            if dt > IDLE_GAP_SECS || dt < 0.0 {
                // Idle pause or clock reset: drop back to immediate presentation until steady again.
                self.window_len = 0;
                self.window_idx = 0;
                self.smoothed_interval = None;
                self.last_frame_secs = Some(now_secs);
                return self.emit_update(now_secs, false);
            }
            if dt < MIN_SAMPLE_SECS {
                // Burst duplicate: keep previous cadence estimate intact.
                return self.emit_update(now_secs, false);
            }
            self.push_interval(dt);
        }
        self.last_frame_secs = Some(now_secs);
        self.emit_update(now_secs, false)
    }

    /// Checks whether the guest has gone idle since the last frame, relaxing pacing back to 0.
    pub fn check_idle_ticks(&mut self, now_ticks: u64, tb: Timebase) -> VrrUpdate {
        let Some(now_secs) = ticks_to_secs(now_ticks, tb) else {
            return self.emit_update(self.last_frame_secs.unwrap_or(0.0), false);
        };
        self.check_idle_secs(now_secs)
    }

    pub fn check_idle_secs(&mut self, now_secs: f64) -> VrrUpdate {
        if let Some(prev) = self.last_frame_secs
            && now_secs - prev > IDLE_GAP_SECS
            && self.smoothed_interval.is_some()
        {
            self.window_len = 0;
            self.window_idx = 0;
            self.smoothed_interval = None;
            return self.emit_update(now_secs, true);
        }
        self.emit_update(now_secs, false)
    }

    pub fn current_target(&self) -> VrrTarget {
        if !self.is_enabled() {
            return VrrTarget {
                active: false,
                min_duration_secs: 0.0,
                preferred_hz: self.display_max_hz,
                display_max_hz: self.display_max_hz,
            };
        }
        let Some(interval) = self.smoothed_interval.filter(|_| self.window_len >= WARMUP_SAMPLES) else {
            return VrrTarget {
                active: true,
                min_duration_secs: 0.0,
                preferred_hz: self.display_max_hz,
                display_max_hz: self.display_max_hz,
            };
        };

        let raw_hz = (1.0 / interval) as f32;
        let clamped_hz = raw_hz.clamp(MIN_VRR_HZ.min(self.display_max_hz), self.display_max_hz);
        let preferred_hz = snap_refresh_hz(clamped_hz, self.display_max_hz);

        let min_duration_secs =
            if raw_hz >= HIGH_RATE_NO_FLOOR_HZ || raw_hz >= self.display_max_hz * FULL_RATE_THRESHOLD {
                0.0
            } else {
                (interval * MIN_DURATION_HEADROOM).clamp(0.0, 1.0 / f64::from(MIN_VRR_HZ))
            };

        VrrTarget { active: true, min_duration_secs, preferred_hz, display_max_hz: self.display_max_hz }
    }

    fn push_interval(&mut self, dt: f64) {
        self.window[self.window_idx] = dt;
        self.window_idx = (self.window_idx + 1) % WINDOW_LEN;
        if self.window_len < WINDOW_LEN {
            self.window_len += 1;
        }
        let median = self.window_median();
        self.smoothed_interval = Some(match self.smoothed_interval {
            Some(prev) if self.window_len > WARMUP_SAMPLES => prev * 0.65 + median * 0.35,
            _ => median,
        });
    }

    fn window_median(&self) -> f64 {
        let mut sorted = [0.0; WINDOW_LEN];
        sorted[..self.window_len].copy_from_slice(&self.window[..self.window_len]);
        sorted[..self.window_len].sort_by(|a, b| a.total_cmp(b));
        let mid = self.window_len / 2;
        if self.window_len.is_multiple_of(2) { (sorted[mid - 1] + sorted[mid]) * 0.5 } else { sorted[mid] }
    }

    fn emit_update(&mut self, now_secs: f64, force_rate: bool) -> VrrUpdate {
        let target = self.current_target();
        let min_duration_changed = (target.min_duration_secs - self.last_sent_min_duration).abs()
            >= MIN_DURATION_EPSILON_SECS
            || ((target.min_duration_secs == 0.0) != (self.last_sent_min_duration == 0.0));
        if min_duration_changed {
            self.last_sent_min_duration = target.min_duration_secs;
        }

        let hz_diff = (target.preferred_hz - self.last_sent_hz).abs();
        let adaptive_changed = target.active != self.last_sent_adaptive;
        let elapsed = (now_secs - self.last_rate_update_secs).abs();
        let display_link_changed = force_rate
            || adaptive_changed
            || hz_diff >= RATE_HYSTERESIS_HZ
            || (hz_diff >= 1.5 && elapsed >= RATE_UPDATE_INTERVAL_SECS);
        if display_link_changed {
            self.last_sent_hz = target.preferred_hz;
            self.last_sent_adaptive = target.active;
            self.last_rate_update_secs = now_secs;
        }

        VrrUpdate { target, min_duration_changed, display_link_changed }
    }
}

fn clamp_display_hz(hz: f32) -> f32 {
    if !hz.is_finite() || hz <= 0.0 { 60.0 } else { hz.clamp(MIN_VRR_HZ, MAX_VRR_HZ) }
}

fn snap_refresh_hz(hz: f32, max_hz: f32) -> f32 {
    for bucket in SNAP_BUCKETS_HZ {
        if bucket <= max_hz && (hz - bucket).abs() <= bucket * 0.015 {
            return bucket;
        }
    }
    hz.round().clamp(MIN_VRR_HZ.min(max_hz), max_hz)
}

fn ticks_to_secs(ticks: u64, tb: Timebase) -> Option<f64> {
    if ticks == 0 || tb.denom == 0 {
        return None;
    }
    let ratio = f64::from(tb.numer) / f64::from(tb.denom);
    Some((ticks as f64 * ratio) / 1_000_000_000.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feed_stream(pacer: &mut AdaptivePacer, start: f64, fps: f64, frames: usize) -> (f64, VrrUpdate) {
        let dt = 1.0 / fps;
        let mut t = start;
        let mut last = pacer.record_frame_secs(t);
        for _ in 1..frames {
            t += dt;
            last = pacer.record_frame_secs(t);
        }
        (t, last)
    }

    #[test]
    fn env_mode_parses_auto_on_and_off() {
        assert_eq!(VrrMode::from_env_value(None), VrrMode::Auto);
        assert_eq!(VrrMode::from_env_value(Some("auto")), VrrMode::Auto);
        assert_eq!(VrrMode::from_env_value(Some("1")), VrrMode::ForceOn);
        assert_eq!(VrrMode::from_env_value(Some("TRUE")), VrrMode::ForceOn);
        assert_eq!(VrrMode::from_env_value(Some("0")), VrrMode::ForceOff);
        assert_eq!(VrrMode::from_env_value(Some("off")), VrrMode::ForceOff);
    }

    #[test]
    fn auto_activates_only_on_promotion_displays_and_honors_pref() {
        let sixty = AdaptivePacer::new(VrrMode::Auto, true, 60.0);
        assert!(!sixty.is_enabled());
        assert_eq!(sixty.current_target().min_duration_secs, 0.0);

        let promotion = AdaptivePacer::new(VrrMode::Auto, true, 120.0);
        assert!(promotion.is_enabled());

        let pref_off = AdaptivePacer::new(VrrMode::Auto, false, 120.0);
        assert!(!pref_off.is_enabled());

        let forced_on_60 = AdaptivePacer::new(VrrMode::ForceOn, false, 60.0);
        assert!(forced_on_60.is_enabled());

        let forced_off_120 = AdaptivePacer::new(VrrMode::ForceOff, true, 120.0);
        assert!(!forced_off_120.is_enabled());
    }

    #[test]
    fn steady_sub_refresh_streams_pace_smoothly_on_120hz_and_240hz() {
        for &(max_hz, fps, expected_hz) in &[
            (120.0f32, 30.0f64, 30.0f32),
            (120.0, 40.0, 40.0),
            (120.0, 48.0, 48.0),
            (120.0, 60.0, 60.0),
            (120.0, 72.0, 72.0),
            (240.0, 60.0, 60.0),
        ] {
            let mut pacer = AdaptivePacer::new(VrrMode::Auto, true, max_hz);
            let (_, upd) = feed_stream(&mut pacer, 10.0, fps, 24);
            assert!(upd.target.active, "fps={fps}");
            assert_eq!(upd.target.preferred_hz, expected_hz, "fps={fps} max={max_hz}");
            let expected_dur = (1.0 / fps) * MIN_DURATION_HEADROOM;
            assert!(
                (upd.target.min_duration_secs - expected_dur).abs() < 0.0005,
                "fps={fps} got {} want {expected_dur}",
                upd.target.min_duration_secs
            );
        }
    }

    #[test]
    fn high_fps_streams_drop_min_duration_to_zero_while_tracking_rate() {
        for &(max_hz, fps, expected_hz) in &[
            (120.0f32, 90.0f64, 90.0f32),
            (120.0, 99.0, 99.0),
            (120.0, 120.0, 120.0),
            (240.0, 90.0, 90.0),
            (240.0, 120.0, 120.0),
            (240.0, 144.0, 144.0),
            (240.0, 240.0, 240.0),
        ] {
            let mut pacer = AdaptivePacer::new(VrrMode::Auto, true, max_hz);
            let (_, upd) = feed_stream(&mut pacer, 1.0, fps, 24);
            assert!(upd.target.active, "fps={fps}");
            assert_eq!(upd.target.preferred_hz, expected_hz, "fps={fps} max={max_hz}");
            assert_eq!(
                upd.target.min_duration_secs, 0.0,
                "high-FPS stream ({fps} Hz on {max_hz} Hz) must not hold back presentation"
            );
        }

        // Transitioning 60 Hz -> 99 Hz -> 60 Hz relaxes floor at 99 Hz and restores it at 60 Hz.
        let mut pacer = AdaptivePacer::new(VrrMode::Auto, true, 120.0);
        let (t, upd60) = feed_stream(&mut pacer, 1.0, 60.0, 20);
        assert!(upd60.target.min_duration_secs > 0.01);
        let (t, upd99) = feed_stream(&mut pacer, t + (1.0 / 99.0), 99.0, 20);
        assert_eq!(upd99.target.min_duration_secs, 0.0);
        let (_, back60) = feed_stream(&mut pacer, t + (1.0 / 60.0), 60.0, 24);
        assert!(back60.target.min_duration_secs > 0.01);
    }

    #[test]
    fn dynamic_ramp_and_single_frame_hitch_immunity() {
        let mut pacer = AdaptivePacer::new(VrrMode::Auto, true, 120.0);
        let (t, upd40) = feed_stream(&mut pacer, 5.0, 40.0, 16);
        assert_eq!(upd40.target.preferred_hz, 40.0);

        // A single 80 ms hitch must not knock the median off 40 Hz.
        let t = t + 0.080;
        let hitch = pacer.record_frame_secs(t);
        assert_eq!(hitch.target.preferred_hz, 40.0);

        // Ramp to 90 Hz: should converge cleanly within ~15 frames.
        let (_, upd90) = feed_stream(&mut pacer, t + (1.0 / 90.0), 90.0, 18);
        assert_eq!(upd90.target.preferred_hz, 90.0);
    }

    #[test]
    fn idle_gap_and_burst_duplicates_behave_cleanly() {
        let mut pacer = AdaptivePacer::new(VrrMode::Auto, true, 120.0);
        let (t, upd) = feed_stream(&mut pacer, 2.0, 48.0, 15);
        assert_eq!(upd.target.preferred_hz, 48.0);
        assert!(upd.target.min_duration_secs > 0.01);

        // Burst duplicate (< 2 ms) leaves 48 Hz intact.
        let burst = pacer.record_frame_secs(t + 0.0005);
        assert_eq!(burst.target.preferred_hz, 48.0);

        // Idle pause (> 250 ms) drops min_duration immediately to 0 for snappy desktop resume.
        let resume = pacer.record_frame_secs(t + 0.5);
        assert_eq!(resume.target.min_duration_secs, 0.0);
        assert_eq!(resume.target.preferred_hz, 120.0);

        // Periodic idle check also relaxes pacing if frames stop arriving.
        let (t2, upd2) = feed_stream(&mut pacer, t + 0.6, 60.0, 15);
        assert_eq!(upd2.target.preferred_hz, 60.0);
        let idle = pacer.check_idle_secs(t2 + 0.5);
        assert_eq!(idle.target.min_duration_secs, 0.0);
        assert_eq!(idle.target.preferred_hz, 120.0);
    }

    #[test]
    fn pref_toggle_and_tick_conversion() {
        let mut pacer = AdaptivePacer::new(VrrMode::Auto, true, 120.0);
        let tb = Timebase::identity();
        let step_ns = 16_666_667u64;
        for i in 1..=16u64 {
            pacer.record_frame_ticks(1_000_000_000 + i * step_ns, tb);
        }
        assert_eq!(pacer.current_target().preferred_hz, 60.0);

        let off = pacer.set_pref_enabled(false);
        assert!(!off.target.active);
        assert_eq!(off.target.min_duration_secs, 0.0);
        assert!(off.display_link_changed);
        assert!(off.min_duration_changed);

        // Repeated calls with unchanged pref or display Hz must not churn CADisplayLink.
        let repeat_off = pacer.set_pref_enabled(false);
        assert!(!repeat_off.display_link_changed);
        assert!(!repeat_off.min_duration_changed);
        let repeat_hz = pacer.set_display_max_hz(120.0);
        assert!(!repeat_hz.display_link_changed);
        assert!(!repeat_hz.min_duration_changed);

        // Same on an active ProMotion pacer: repeated pref=true does not churn.
        let on = pacer.set_pref_enabled(true);
        assert!(on.target.active);
        assert!(on.display_link_changed);
        let repeat_on = pacer.set_pref_enabled(true);
        assert!(!repeat_on.display_link_changed);
        assert!(!repeat_on.min_duration_changed);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn native_vrr_pacing_bounds_and_frame_rate_range_pass() {
        unsafe extern "C" {
            fn gh_screen_test_vrr_pacing() -> libc::c_int;
        }
        assert_eq!(unsafe { gh_screen_test_vrr_pacing() }, 0);
    }
}
