//! What a run's frames come to: the slow ones, and the places that took their time, ranked.
//!
//! [`FrameFolder`](crate::fold::FrameFolder) works it out of the events. Own-code hotspots come strictly ahead
//! of system/`<unknown>` frames, and each tier is ordered by slow-frame excess
//! (`(slow_share - normal_share).max(0.0)`), breaking ties by slow-frame total (`on_ms + off_ms`).
//! Without any frame, as in a program that draws off-screen, they go by how long they ran in the whole run, as
//! a thread that sleeps all along would come before all work otherwise.

use crate::frames::{UNKNOWN_FRAME, is_system_frame};
use guesthouse_guest_exec::{DigestFrames, DigestHotspot};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// Ranked hotspot combining slow-frame On-CPU and Off-CPU attribution with normal-frame contrast.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CorrelatedHotspot {
    pub frame: String,
    pub on_ms: f64,
    pub off_ms: f64,
    /// The part of `off_ms` in which the thread could have run on, but had no processor.
    pub ready_ms: f64,
    pub slow_share: f64,
    pub normal_share: f64,
}

#[derive(Debug, Clone, Default)]
pub struct FrameProfileReport {
    pub frames: Option<DigestFrames>,
    /// Presents beyond the per-run frame or process cap.
    pub presents_dropped: u64,
    /// Last present of the process that presented the most frames, in guest QPC ticks.
    pub last_present_qpc: Option<u64>,
    pub times: Vec<crate::frame_times::FrameTimes>,
    pub busiest_thread_ms: Option<f64>,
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
        let mut data = json!({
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
                "ready_ms": h.ready_ms,
                "slow_share": h.slow_share,
                "normal_share": h.normal_share,
            })).collect::<Vec<_>>(),
        });
        if self.presents_dropped > 0 {
            data["presents_dropped"] = json!(self.presents_dropped);
        }
        if let Some(ms) = self.busiest_thread_ms {
            data["busiest_thread_ms"] = json!(ms);
        }
        data
    }
}

/// Rounds the hotspots as they are said, and puts those first that say most about the slow frames.
pub(crate) fn rank(mut hotspots: Vec<CorrelatedHotspot>, has_frames: bool) -> Vec<CorrelatedHotspot> {
    for hotspot in &mut hotspots {
        for ms in [&mut hotspot.on_ms, &mut hotspot.off_ms, &mut hotspot.ready_ms] {
            *ms = round1(*ms);
        }
        for share in [&mut hotspot.slow_share, &mut hotspot.normal_share] {
            *share = round3(*share);
        }
    }
    hotspots.sort_by(|a, b| {
        let excess = |h: &CorrelatedHotspot| (h.slow_share - h.normal_share).max(0.0);
        let total = |h: &CorrelatedHotspot| h.on_ms + h.off_ms;
        let ran = |h: &CorrelatedHotspot| if has_frames { 0.0 } else { h.on_ms };
        is_own_hotspot(&b.frame)
            .cmp(&is_own_hotspot(&a.frame))
            .then_with(|| excess(b).total_cmp(&excess(a)))
            .then_with(|| ran(b).total_cmp(&ran(a)))
            .then_with(|| total(b).total_cmp(&total(a)))
            .then_with(|| a.frame.cmp(&b.frame))
    });
    hotspots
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
