//! Compact [`LensDigest`] builder with strict signal precedence and `<= 600` UTF-8 byte guarantee.
//!
//! Precedence: `crash > gpu_stall > vram_cap > hang > render_fault > frame_stall > program_failed > unknown > quiet`.
//! Contains zero `possible_causes` heuristics.

use crate::scrub::scrub_str;
use guesthouse_guest_exec::{DigestAlloc, DigestFrames, DigestHotspot, DigestVram, LensDigest, LensSignal};

/// Hard serialized compact JSON byte ceiling for `lens_digest`.
pub const MAX_DIGEST_BYTES: usize = 600;

#[derive(Debug, Clone, Default)]
pub struct DigestInput {
    pub run_id: String,
    pub crash: bool,
    pub gpu_stall: bool,
    pub vram_cap: bool,
    pub hang: bool,
    /// How many faults of the graphics the events tell of. One is enough for the signal.
    pub faults: u64,
    pub frame_stall: bool,
    /// The program's exit code says that it failed.
    pub program_failed: bool,
    /// Nothing or not all was captured, so that nothing was seen doesn't mean that it was quiet.
    pub is_blind: bool,
    pub primary_id: Option<String>,
    pub exception: Option<String>,
    pub own_frame: Option<String>,
    pub threads: Option<u32>,
    pub frames: Option<DigestFrames>,
    pub hotspots: Vec<DigestHotspot>,
    pub vram: Option<DigestVram>,
    pub alloc_hotspots: Vec<DigestAlloc>,
    pub next: Option<String>,
}

/// Determines the primary diagnostic signal using strict precedence:
/// `crash > gpu_stall > vram_cap > hang > render_fault > frame_stall > program_failed > unknown > quiet`.
pub fn classify_signal(input: &DigestInput) -> LensSignal {
    if input.crash {
        LensSignal::Crash
    } else if input.gpu_stall {
        LensSignal::GpuStall
    } else if input.vram_cap {
        LensSignal::VramCap
    } else if input.hang {
        LensSignal::Hang
    } else if input.faults > 0 {
        LensSignal::RenderFault
    } else if input.frame_stall || input.frames.as_ref().is_some_and(|f| f.spikes > 0) {
        LensSignal::FrameStall
    } else if input.program_failed {
        LensSignal::ProgramFailed
    } else if input.is_blind {
        LensSignal::Unknown
    } else {
        LensSignal::Quiet
    }
}

/// Builds a scrubbed [`LensDigest`] guaranteed to serialize to `<= 600` UTF-8 bytes compact JSON.
pub fn build_digest(input: DigestInput) -> LensDigest {
    let signal = classify_signal(&input);
    let frames = input.frames.map(|mut f| {
        f.p50_ms = sanitize_opt_ms(f.p50_ms);
        f.p95_ms = sanitize_opt_ms(f.p95_ms);
        f.max_ms = sanitize_opt_ms(f.max_ms);
        f
    });
    let mut digest = LensDigest {
        signal,
        run_id: scrub_str(&input.run_id),
        primary_id: input.primary_id.map(|s| scrub_str(&s)),
        exception: input.exception.map(|s| scrub_str(&s)),
        own_frame: input.own_frame.map(|s| scrub_str(&s)),
        threads: input.threads,
        frames,
        gpu: None,
        faults: (input.faults > 0).then_some(input.faults),
        hotspots: input
            .hotspots
            .into_iter()
            .take(5)
            .map(|mut h| {
                h.frame = scrub_str(&h.frame);
                h.on_ms = sanitize_opt_ms(h.on_ms);
                h.off_ms = sanitize_opt_ms(h.off_ms);
                h
            })
            .collect(),
        vram: input.vram,
        alloc_hotspots: input
            .alloc_hotspots
            .into_iter()
            .take(5)
            .map(|mut a| {
                a.frame = scrub_str(&a.frame);
                a
            })
            .collect(),
        next: input.next.map(|s| scrub_str(&s)),
    };
    trim_to_budget(&mut digest, MAX_DIGEST_BYTES);
    digest
}

/// Shortens a digest that was added to until it is within its limit again.
pub fn fit_digest(digest: &mut LensDigest) {
    trim_to_budget(digest, MAX_DIGEST_BYTES);
}

fn sanitize_opt_ms(value: Option<f64>) -> Option<f64> {
    value.and_then(|v| if v.is_finite() && v >= 0.0 { Some(if v == 0.0 { 0.0 } else { v }) } else { None })
}

pub fn serialized_len(digest: &LensDigest) -> usize {
    serde_json::to_vec(digest).map_or(usize::MAX, |bytes| bytes.len())
}

fn cap_hotspot_frames(digest: &mut LensDigest, max_frame: usize) {
    for h in &mut digest.hotspots {
        truncate_utf8(&mut h.frame, max_frame);
    }
    for a in &mut digest.alloc_hotspots {
        truncate_utf8(&mut a.frame, max_frame);
    }
}

fn trim_hotspot_lists(digest: &mut LensDigest, limit: usize, prefer_alloc: bool, keeps: &[usize]) -> bool {
    for &keep in keeps {
        if prefer_alloc {
            digest.hotspots.truncate(keep);
            if serialized_len(digest) <= limit {
                return true;
            }
            digest.alloc_hotspots.truncate(keep);
            if serialized_len(digest) <= limit {
                return true;
            }
        } else {
            digest.alloc_hotspots.truncate(keep);
            if serialized_len(digest) <= limit {
                return true;
            }
            digest.hotspots.truncate(keep);
            if serialized_len(digest) <= limit {
                return true;
            }
        }
    }
    false
}

fn trim_to_budget(digest: &mut LensDigest, limit: usize) {
    if serialized_len(digest) <= limit {
        return;
    }
    let prefer_alloc = digest.signal == LensSignal::VramCap || digest.hotspots.is_empty();
    // 1. First cap frame strings at 80 bytes without chopping readable symbol + file:line names.
    cap_hotspot_frames(digest, 80);
    if serialized_len(digest) <= limit {
        return;
    }
    // 2. Drop lower-ranked hotspot/alloc entries (`keep` in [3, 2]), prioritizing the primary list.
    if trim_hotspot_lists(digest, limit, prefer_alloc, &[3, 2]) {
        return;
    }
    // 2b. Drop remaining secondary-list entries before shortening primary frame names below 80 B.
    for keep in [1usize, 0] {
        if prefer_alloc {
            digest.hotspots.truncate(keep);
        } else {
            digest.alloc_hotspots.truncate(keep);
        }
        if serialized_len(digest) <= limit {
            return;
        }
    }
    // 3. Only if still over budget, shorten frame strings and then trim remaining entries to [1, 0].
    for max_frame in [64usize, 48, 32, 24] {
        cap_hotspot_frames(digest, max_frame);
        if serialized_len(digest) <= limit {
            return;
        }
    }
    if trim_hotspot_lists(digest, limit, prefer_alloc, &[1, 0]) {
        return;
    }
    // 3. Trim or drop `next`.
    if let Some(next) = digest.next.as_mut() {
        truncate_utf8(next, 64);
        if serialized_len(digest) <= limit {
            return;
        }
    }
    digest.next = None;
    if serialized_len(digest) <= limit {
        return;
    }
    // 4. Shorten `own_frame` and `exception`.
    for max_len in [64usize, 32] {
        if let Some(frame) = digest.own_frame.as_mut() {
            truncate_utf8(frame, max_len);
        }
        if let Some(exc) = digest.exception.as_mut() {
            truncate_utf8(exc, max_len);
        }
        if serialized_len(digest) <= limit {
            return;
        }
    }
    // 5. Drop secondary optional fields in reverse importance order.
    for clear in [
        (|d: &mut LensDigest| d.vram = None) as fn(&mut LensDigest),
        |d| d.frames = None,
        |d| d.gpu = None,
        |d| d.threads = None,
        |d| d.own_frame = None,
        |d| d.exception = None,
        |d| d.primary_id = None,
    ] {
        clear(digest);
        if serialized_len(digest) <= limit {
            return;
        }
    }
    // 6. Ultimate hard guarantee even with an adversarial run_id.
    let mut cap = digest.run_id.len().min(64);
    while serialized_len(digest) > limit && cap > 0 {
        truncate_utf8(&mut digest.run_id, cap);
        cap /= 2;
    }
    if serialized_len(digest) > limit {
        digest.run_id.clear();
    }
}

fn truncate_utf8(text: &mut String, max_bytes: usize) {
    if text.len() <= max_bytes {
        return;
    }
    let cut = text.floor_char_boundary(max_bytes);
    text.truncate(cut);
}

#[cfg(test)]
#[path = "digest_tests.rs"]
mod tests;
