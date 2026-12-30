//! 1-second `gpu.present` rollup aggregator with immediate spike pass-through and pause reset.
//!
//! Emits compact integer fixed-1-decimal JSON rows:
//! `{"layer":"rollup","window_ms":1000,"count":60,"min_ms":16.4,"p95_ms":16.9,"p99_ms":17.1,"max_ms":17.4,"spikes":0,"dropped":0}`

use crate::format::format_tenths_ms;

/// Default rollup aggregation window (1 second).
pub const ROLLUP_WINDOW_NS: u64 = 1_000_000_000;
/// Default slow-frame spike threshold: 40 ms, as a steady 30 fps has a frame every 33.3 ms, give or take a few.
pub const DEFAULT_SPIKE_THRESHOLD_NS: u64 = 40_000_000;
/// Cap on per-window delta samples kept in memory before counting excess frames as dropped.
pub const MAX_SAMPLES_PER_WINDOW: usize = 4096;

/// One completed 1-second `gpu.present` rollup summary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RollupRow {
    pub ts_ns: u64,
    pub window_ms: u64,
    pub count: u64,
    pub min_ns: u64,
    pub p95_ns: u64,
    pub p99_ns: u64,
    pub max_ns: u64,
    pub spikes: u32,
    pub dropped: u32,
}

impl RollupRow {
    /// Serializes `data` for a V1 `gpu.present` rollup row using exact fixed-1-decimal formatting.
    pub fn to_data_json(&self) -> String {
        format!(
            "{{\"layer\":\"rollup\",\"window_ms\":{},\"count\":{},\"min_ms\":{},\"p95_ms\":{},\
             \"p99_ms\":{},\"max_ms\":{},\"spikes\":{},\"dropped\":{}}}",
            self.window_ms,
            self.count,
            format_tenths_ms(self.min_ns),
            format_tenths_ms(self.p95_ns),
            format_tenths_ms(self.p99_ns),
            format_tenths_ms(self.max_ns),
            self.spikes,
            self.dropped,
        )
    }
}

/// Action returned for each incoming `gpu.present` frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PresentOutcome {
    /// Completed 1-second rollup ready to be written, if the window just rolled over.
    pub completed_rollup: Option<RollupRow>,
    /// `true` when this frame's monotonic delta exceeded `spike_threshold_ns` (`> 40 ms`)
    /// and the caller must pass through the raw `gpu.present` row immediately.
    pub is_spike: bool,
}

/// Stateful 1-second `gpu.present` aggregator anchored on a monotonic clock.
#[derive(Debug, Clone)]
pub struct PresentRollup {
    window_ns: u64,
    spike_threshold_ns: u64,
    prev_frame_mono_ns: Option<u64>,
    window_start_mono_ns: Option<u64>,
    last_ts_ns: u64,
    deltas_ns: Vec<u64>,
    count: u64,
    spikes: u32,
    dropped: u32,
}

impl Default for PresentRollup {
    fn default() -> Self {
        Self::new()
    }
}

impl PresentRollup {
    pub fn new() -> Self {
        Self::with_params(ROLLUP_WINDOW_NS, DEFAULT_SPIKE_THRESHOLD_NS)
    }

    pub fn with_params(window_ns: u64, spike_threshold_ns: u64) -> Self {
        Self {
            window_ns: window_ns.max(1_000_000),
            spike_threshold_ns,
            prev_frame_mono_ns: None,
            window_start_mono_ns: None,
            last_ts_ns: 0,
            deltas_ns: Vec::new(),
            count: 0,
            spikes: 0,
            dropped: 0,
        }
    }

    /// Records one completed present at wall-clock `ts_ns` and monotonic `mono_ns`.
    pub fn on_present(&mut self, ts_ns: u64, mono_ns: u64) -> PresentOutcome {
        let mut completed_rollup = None;
        let Some(prev_mono) = self.prev_frame_mono_ns else {
            self.prev_frame_mono_ns = Some(mono_ns);
            self.window_start_mono_ns = Some(mono_ns);
            self.last_ts_ns = ts_ns;
            return PresentOutcome { completed_rollup: None, is_spike: false };
        };

        let delta_ns = mono_ns.saturating_sub(prev_mono);
        let is_spike = delta_ns > self.spike_threshold_ns;

        // If a large stall gap carried us well past the active window, flush the prior window first
        // so the stall spike is accounted in the new window cleanly.
        let elapsed = self.window_start_mono_ns.map_or(0, |start| mono_ns.saturating_sub(start));
        if elapsed > self.window_ns.saturating_add(self.spike_threshold_ns) && self.count > 0 {
            completed_rollup = self.take_window(self.window_ns / 1_000_000);
            self.window_start_mono_ns = Some(prev_mono);
        }

        self.record_delta(delta_ns, is_spike, ts_ns);
        self.prev_frame_mono_ns = Some(mono_ns);

        if completed_rollup.is_none()
            && self.window_start_mono_ns.is_some_and(|start| mono_ns.saturating_sub(start) >= self.window_ns)
        {
            completed_rollup = self.take_window(self.window_ns / 1_000_000);
            self.window_start_mono_ns = Some(mono_ns);
        }

        PresentOutcome { completed_rollup, is_spike }
    }

    /// Resets `prev_frame_mono_ns` on VM pause so paused wall time never manifests as a false spike
    /// upon resume, returning any partial accumulated window before the pause.
    pub fn on_pause(&mut self) -> Option<RollupRow> {
        let flushed = self.flush();
        self.prev_frame_mono_ns = None;
        self.window_start_mono_ns = None;
        flushed
    }

    /// Ensures `prev_frame_mono_ns` stays clear on VM resume.
    pub fn on_resume(&mut self) {
        self.prev_frame_mono_ns = None;
        self.window_start_mono_ns = None;
    }

    /// Flushes any accumulated frames in the current partial window, as on a clean exit or before a fault, whose
    /// row is to come after those of the frames before it. The next window starts at the last of them.
    pub fn flush(&mut self) -> Option<RollupRow> {
        if self.count == 0 {
            return None;
        }
        self.window_start_mono_ns = self.prev_frame_mono_ns;
        let window_ms = (self.window_ns / 1_000_000).max(1);
        self.take_window(window_ms)
    }

    /// Flushes a window that is over and that no frame came to end, as when the guest stopped drawing.
    /// `now_mono_ns` is on the clock of the frames.
    pub fn flush_if_over(&mut self, now_mono_ns: u64) -> Option<RollupRow> {
        let start = self.window_start_mono_ns?;
        // A frame that is merely due still ends the window itself.
        let over = self.window_ns.saturating_add(self.spike_threshold_ns);
        if self.count == 0 || now_mono_ns.saturating_sub(start) <= over {
            return None;
        }
        let row = self.flush();
        self.window_start_mono_ns = Some(now_mono_ns);
        row
    }

    /// Whether frames wait here for their window to end.
    pub fn has_frames(&self) -> bool {
        self.count != 0
    }

    /// Records a frame dropped upstream before reaching the rollup.
    pub fn note_dropped(&mut self, count: u32) {
        self.dropped = self.dropped.saturating_add(count);
    }

    fn record_delta(&mut self, delta_ns: u64, is_spike: bool, ts_ns: u64) {
        self.last_ts_ns = ts_ns;
        self.count = self.count.saturating_add(1);
        if is_spike {
            self.spikes = self.spikes.saturating_add(1);
        }
        if self.deltas_ns.len() < MAX_SAMPLES_PER_WINDOW {
            self.deltas_ns.push(delta_ns);
        } else {
            self.dropped = self.dropped.saturating_add(1);
        }
    }

    fn take_window(&mut self, window_ms: u64) -> Option<RollupRow> {
        if self.count == 0 || self.deltas_ns.is_empty() {
            self.deltas_ns.clear();
            self.count = 0;
            self.spikes = 0;
            self.dropped = 0;
            return None;
        }
        self.deltas_ns.sort_unstable();
        let min_ns = *self.deltas_ns.first().unwrap_or(&0);
        let max_ns = *self.deltas_ns.last().unwrap_or(&0);
        let p95_ns = percentile_sorted(&self.deltas_ns, 95);
        let p99_ns = percentile_sorted(&self.deltas_ns, 99);
        let row = RollupRow {
            ts_ns: self.last_ts_ns,
            window_ms,
            count: self.count,
            min_ns,
            p95_ns,
            p99_ns,
            max_ns,
            spikes: self.spikes,
            dropped: self.dropped,
        };
        self.deltas_ns.clear();
        self.count = 0;
        self.spikes = 0;
        self.dropped = 0;
        Some(row)
    }
}

fn percentile_sorted(sorted: &[u64], pct: usize) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    let idx = (sorted.len().saturating_mul(pct).div_ceil(100)).saturating_sub(1);
    sorted[idx.min(sorted.len() - 1)]
}
