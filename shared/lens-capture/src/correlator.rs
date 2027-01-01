//! Frame spike correlator combining On-CPU (`SampleProfile`) and Off-CPU (`CSwitch`) stacks.
//!
//! Attributes sampled CPU time and switched-out wait spans overlapping slow frame windows
//! (`duration_ms > slow_frame_ms`, default `33.3 ms`) vs normal frames, ranking own-code hotspots
//! strictly ahead of system/`<unknown>` frames and ordering each tier by slow-frame excess
//! (`(slow_share - normal_share).max(0.0)`), breaking ties by slow-frame total (`on_ms + off_ms`).
//! Without any frame, as in a program that draws off-screen, they go by their time in the whole run.

use crate::frames::{FrameName, UNKNOWN_FRAME, is_system_frame};
use guesthouse_guest_exec::{DigestFrames, DigestHotspot};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashMap;

pub const DEFAULT_SLOW_FRAME_MS: f64 = 33.3;
/// The most hotspots that are kept of a program that drew no frames.
const MAX_HOTSPOTS_WITHOUT_FRAMES: usize = 10;

/// One completed frame interval in guest QPC-normalized nanoseconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameWindow {
    pub frame_id: u64,
    pub start_ns: u64,
    pub end_ns: u64,
}

impl FrameWindow {
    pub fn duration_ns(self) -> u64 {
        self.end_ns.saturating_sub(self.start_ns)
    }

    pub fn duration_ms(self) -> f64 {
        self.duration_ns() as f64 / 1_000_000.0
    }
}

/// One On-CPU sampling event (`PerfInfo/SampleProfile` + `StackWalk`).
#[derive(Debug, Clone, PartialEq)]
pub struct CpuSample {
    pub ts_ns: u64,
    pub pid: u32,
    pub tid: u32,
    /// Sample interval weight in milliseconds (typically `1.0` ms at 1 kHz).
    pub weight_ms: f64,
    /// The [representative frame](crate::representative_frame) of its callstack.
    pub frame: FrameName,
}

/// One Off-CPU wait interval (`CSwitch` out -> `CSwitch` in) for a tracked thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OffCpuSpan {
    pub start_ns: u64,
    pub end_ns: u64,
    pub pid: u32,
    pub tid: u32,
    /// The representative frame of the callstack that the thread switched out or resumed with.
    pub frame: FrameName,
}

/// Raw context switch record fed into [`CSwitchTracker`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CSwitchRecord {
    pub ts_ns: u64,
    pub old_pid: u32,
    pub old_tid: u32,
    pub new_pid: u32,
    pub new_tid: u32,
}

#[derive(Debug)]
struct SwitchedOut {
    ts_ns: u64,
    pid: u32,
    /// `None` as long as no callstack came with it.
    frame: Option<FrameName>,
}

/// Pairs thread switch-out and switch-in events into bounded [`OffCpuSpan`]s.
#[derive(Debug, Default)]
pub struct CSwitchTracker {
    pending: HashMap<u32, SwitchedOut>,
    spans: Vec<OffCpuSpan>,
    max_spans: usize,
}

impl CSwitchTracker {
    pub fn new(max_spans: usize) -> Self {
        Self { pending: HashMap::new(), spans: Vec::new(), max_spans: max_spans.max(1) }
    }

    /// Records a context switch; only threads whose PID passes `is_tracked_pid` are recorded.
    pub fn on_cswitch(
        &mut self,
        record: CSwitchRecord,
        is_tracked_pid: impl Fn(u32) -> bool,
        old_frame: Option<FrameName>,
    ) {
        if record.old_tid != 0 && is_tracked_pid(record.old_pid) {
            self.pending.insert(
                record.old_tid,
                SwitchedOut { ts_ns: record.ts_ns, pid: record.old_pid, frame: old_frame },
            );
        }
        if record.new_tid != 0
            && is_tracked_pid(record.new_pid)
            && let Some(out) = self.pending.remove(&record.new_tid)
            && record.ts_ns > out.ts_ns
            && self.spans.len() < self.max_spans
        {
            self.spans.push(OffCpuSpan {
                start_ns: out.ts_ns,
                end_ns: record.ts_ns,
                pid: out.pid,
                tid: record.new_tid,
                frame: out.frame.unwrap_or_else(|| UNKNOWN_FRAME.into()),
            });
        }
    }

    /// Attaches the frame of a `StackWalk` event that arrived immediately after the thread switched out.
    pub fn attach_frame(&mut self, tid: u32, ts_ns: u64, frame: FrameName) {
        if let Some(pending) = self.pending.get_mut(&tid)
            && pending.frame.is_none()
            && ts_ns.abs_diff(pending.ts_ns) <= 2_000_000
        {
            pending.frame = Some(frame);
        }
    }

    pub fn into_spans(self) -> Vec<OffCpuSpan> {
        self.spans
    }
}

/// Ranked hotspot combining slow-frame On-CPU and Off-CPU attribution with normal-frame contrast.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CorrelatedHotspot {
    pub frame: String,
    pub on_ms: f64,
    pub off_ms: f64,
    pub slow_share: f64,
    pub normal_share: f64,
}

#[derive(Debug, Clone, Default)]
pub struct FrameProfileReport {
    pub frames: Option<DigestFrames>,
    pub hotspots: Vec<CorrelatedHotspot>,
    pub slow_frame_count: u64,
    pub normal_frame_count: u64,
}

impl FrameProfileReport {
    pub fn to_digest_hotspots(&self, limit: usize) -> Vec<DigestHotspot> {
        self.hotspots
            .iter()
            .take(limit)
            .map(|h| DigestHotspot { frame: h.frame.clone(), on_ms: Some(h.on_ms), off_ms: Some(h.off_ms) })
            .collect()
    }

    pub fn to_event_data(&self, slow_frame_ms: f64) -> Value {
        json!({
            "slow_frame_ms": round1(slow_frame_ms),
            "frames": self.frames.as_ref().map(|f| json!({
                "count": f.count,
                "p50_ms": f.p50_ms,
                "p95_ms": f.p95_ms,
                "max_ms": f.max_ms,
                "spikes": f.spikes,
            })),
            "slow_frames": self.slow_frame_count,
            "normal_frames": self.normal_frame_count,
            "hotspots": self.hotspots.iter().take(10).map(|h| json!({
                "frame": h.frame,
                "on_ms": h.on_ms,
                "off_ms": h.off_ms,
                "slow_share": h.slow_share,
                "normal_share": h.normal_share,
            })).collect::<Vec<_>>(),
        })
    }
}

#[derive(Default)]
struct FrameBucket {
    slow_on_ms: f64,
    slow_off_ms: f64,
    normal_total_ms: f64,
}

/// Correlates frame windows against On-CPU samples and Off-CPU wait spans.
pub struct FrameCorrelator {
    slow_frame_ms: f64,
    frames: Vec<FrameWindow>,
    samples: Vec<CpuSample>,
    off_cpu: Vec<OffCpuSpan>,
}

impl FrameCorrelator {
    pub fn new(slow_frame_ms: f64) -> Self {
        let slow = if slow_frame_ms.is_finite() && slow_frame_ms > 0.0 {
            slow_frame_ms
        } else {
            DEFAULT_SLOW_FRAME_MS
        };
        Self { slow_frame_ms: slow, frames: Vec::new(), samples: Vec::new(), off_cpu: Vec::new() }
    }

    pub fn slow_frame_ms(&self) -> f64 {
        self.slow_frame_ms
    }

    pub fn add_frame(&mut self, frame: FrameWindow) {
        if frame.end_ns >= frame.start_ns {
            self.frames.push(frame);
        }
    }

    pub fn add_sample(&mut self, sample: CpuSample) {
        if sample.weight_ms.is_finite() && sample.weight_ms > 0.0 {
            self.samples.push(sample);
        }
    }

    pub fn add_off_cpu(&mut self, span: OffCpuSpan) {
        if span.end_ns > span.start_ns {
            self.off_cpu.push(span);
        }
    }

    pub fn analyze(&self) -> FrameProfileReport {
        if self.frames.is_empty() {
            return self.analyze_without_frames();
        }
        let mut durations_ms: Vec<f64> = self.frames.iter().map(|f| f.duration_ms()).collect();
        durations_ms.sort_by(f64::total_cmp);
        let count = durations_ms.len() as u64;
        let max_ms = round1(*durations_ms.last().unwrap_or(&0.0));
        let p50_ms = round1(nearest_rank(&durations_ms, 50));
        let p95_ms = round1(nearest_rank(&durations_ms, 95));

        let mut slow_windows = Vec::new();
        let mut normal_windows = Vec::new();
        for &frame in &self.frames {
            if frame.duration_ms() > self.slow_frame_ms {
                slow_windows.push(frame);
            } else {
                normal_windows.push(frame);
            }
        }
        let spikes = slow_windows.len() as u64;
        let normal_count = normal_windows.len() as u64;
        let frames_summary =
            DigestFrames { count, p50_ms: Some(p50_ms), p95_ms: Some(p95_ms), max_ms: Some(max_ms), spikes };

        let slow_index = WindowIndex::new(slow_windows);
        let normal_index = WindowIndex::new(normal_windows);

        let mut buckets: HashMap<&str, FrameBucket> = HashMap::new();
        let mut total_slow_ms = 0.0f64;
        let mut total_normal_ms = 0.0f64;

        for sample in &self.samples {
            let symbol = &*sample.frame;
            if slow_index.contains(sample.ts_ns) {
                buckets.entry(symbol).or_default().slow_on_ms += sample.weight_ms;
                total_slow_ms += sample.weight_ms;
            } else if normal_index.contains(sample.ts_ns) {
                buckets.entry(symbol).or_default().normal_total_ms += sample.weight_ms;
                total_normal_ms += sample.weight_ms;
            }
        }

        for span in &self.off_cpu {
            let symbol = &*span.frame;
            let slow_overlap_ms = slow_index.overlap_ms(span.start_ns, span.end_ns);
            if slow_overlap_ms > 0.0 {
                buckets.entry(symbol).or_default().slow_off_ms += slow_overlap_ms;
                total_slow_ms += slow_overlap_ms;
            }
            let normal_overlap_ms = normal_index.overlap_ms(span.start_ns, span.end_ns);
            if normal_overlap_ms > 0.0 {
                buckets.entry(symbol).or_default().normal_total_ms += normal_overlap_ms;
                total_normal_ms += normal_overlap_ms;
            }
        }

        let mut hotspots: Vec<CorrelatedHotspot> = buckets
            .into_iter()
            .filter_map(|(frame, bucket)| {
                let slow_total = bucket.slow_on_ms + bucket.slow_off_ms;
                if slow_total <= 0.0 {
                    return None;
                }
                let slow_share = if total_slow_ms > 0.0 { round3(slow_total / total_slow_ms) } else { 0.0 };
                let normal_share = if total_normal_ms > 0.0 {
                    round3(bucket.normal_total_ms / total_normal_ms)
                } else {
                    0.0
                };
                Some(CorrelatedHotspot {
                    frame: frame.to_owned(),
                    on_ms: round1(bucket.slow_on_ms),
                    off_ms: round1(bucket.slow_off_ms),
                    slow_share,
                    normal_share,
                })
            })
            .collect();

        hotspots.sort_by(|a, b| {
            let own_a = is_own_hotspot(&a.frame);
            let own_b = is_own_hotspot(&b.frame);
            let excess_a = (a.slow_share - a.normal_share).max(0.0);
            let excess_b = (b.slow_share - b.normal_share).max(0.0);
            let total_a = a.on_ms + a.off_ms;
            let total_b = b.on_ms + b.off_ms;
            own_b
                .cmp(&own_a)
                .then_with(|| excess_b.total_cmp(&excess_a))
                .then_with(|| total_b.total_cmp(&total_a))
                .then_with(|| a.frame.cmp(&b.frame))
        });

        FrameProfileReport {
            frames: Some(frames_summary),
            hotspots,
            slow_frame_count: spikes,
            normal_frame_count: normal_count,
        }
    }

    /// A program that drew nothing has no slow frames to tell apart, so this is what took the most time in all.
    /// All of that time counts as normal: `slow_share` is `0` and `normal_share` the part of the whole.
    fn analyze_without_frames(&self) -> FrameProfileReport {
        let mut buckets: HashMap<&str, (f64, f64)> = HashMap::new();
        for sample in &self.samples {
            buckets.entry(&*sample.frame).or_default().0 += sample.weight_ms;
        }
        for span in &self.off_cpu {
            buckets.entry(&*span.frame).or_default().1 += (span.end_ns - span.start_ns) as f64 / 1_000_000.0;
        }
        let total_ms: f64 = buckets.values().map(|(on_ms, off_ms)| on_ms + off_ms).sum();
        let mut hotspots: Vec<CorrelatedHotspot> = buckets
            .into_iter()
            .map(|(frame, (on_ms, off_ms))| CorrelatedHotspot {
                frame: frame.to_owned(),
                on_ms: round1(on_ms),
                off_ms: round1(off_ms),
                slow_share: 0.0,
                normal_share: if total_ms > 0.0 { round3((on_ms + off_ms) / total_ms) } else { 0.0 },
            })
            .filter(|hotspot| hotspot.on_ms + hotspot.off_ms > 0.0)
            .collect();
        hotspots.sort_by(|a, b| {
            is_own_hotspot(&b.frame)
                .cmp(&is_own_hotspot(&a.frame))
                .then_with(|| (b.on_ms + b.off_ms).total_cmp(&(a.on_ms + a.off_ms)))
                .then_with(|| a.frame.cmp(&b.frame))
        });
        hotspots.truncate(MAX_HOTSPOTS_WITHOUT_FRAMES);
        FrameProfileReport { hotspots, ..FrameProfileReport::default() }
    }
}

/// The value at this percentile of `sorted`, which has at least one.
fn nearest_rank(sorted: &[f64], percent: usize) -> f64 {
    let rank = (sorted.len() * percent).div_ceil(100).max(1);
    sorted[rank.min(sorted.len()) - 1]
}

/// Sorted frame-window index with prefix-maximum `end_ns` enabling `O(log W)` point queries and
/// `O(log W + k)` interval overlap queries (even if input windows overlap or arrive unsorted).
struct WindowIndex {
    windows: Vec<FrameWindow>,
    prefix_max_end: Vec<u64>,
}

impl WindowIndex {
    fn new(mut windows: Vec<FrameWindow>) -> Self {
        windows.sort_unstable_by_key(|w| (w.start_ns, w.end_ns));
        let mut prefix_max_end = Vec::with_capacity(windows.len());
        let mut max_end = 0u64;
        for w in &windows {
            max_end = max_end.max(w.end_ns);
            prefix_max_end.push(max_end);
        }
        Self { windows, prefix_max_end }
    }

    fn contains(&self, ts_ns: u64) -> bool {
        let upper = self.windows.partition_point(|w| w.start_ns <= ts_ns);
        upper > 0 && self.prefix_max_end[upper - 1] >= ts_ns
    }

    fn overlap_ms(&self, start_ns: u64, end_ns: u64) -> f64 {
        if end_ns <= start_ns || self.windows.is_empty() {
            return 0.0;
        }
        let first = self.prefix_max_end.partition_point(|&max_end| max_end <= start_ns);
        let last = self.windows.partition_point(|w| w.start_ns < end_ns);
        if first >= last {
            return 0.0;
        }
        let mut total_ns = 0u64;
        for w in &self.windows[first..last] {
            let lo = w.start_ns.max(start_ns);
            let hi = w.end_ns.min(end_ns);
            if hi > lo {
                total_ns = total_ns.saturating_add(hi - lo);
            }
        }
        total_ns as f64 / 1_000_000.0
    }
}

fn is_own_hotspot(frame: &str) -> bool {
    !is_system_frame(frame) && frame != UNKNOWN_FRAME
}

fn round1(value: f64) -> f64 {
    (value * 10.0).round() / 10.0
}

fn round3(value: f64) -> f64 {
    (value * 1000.0).round() / 1000.0
}

#[cfg(test)]
#[path = "correlator_tests.rs"]
mod tests;
