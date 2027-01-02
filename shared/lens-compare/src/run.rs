// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Extracting metrics, facts, and metadata from `guesthouse-vm exec --lens --json` output.

use crate::run_frames::{ClockWindow, extract_frame_timing};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::fmt;

/// How the note of a guest begins whose processor can't sample.
const NO_SAMPLING: &str = "this guest's processor can't sample";

/// Minimum `gpu.frames` coverage percentage required before a run's GPU values may be compared.
pub const MIN_GPU_COVERAGE_PCT: f64 = 95.0;

/// Upper bound on raw JSON bytes accepted for a single run (64 MiB).
pub const MAX_RUN_JSON_BYTES: usize = 64 * 1024 * 1024;
const MIB_F64: f64 = 1024.0 * 1024.0;

/// Raw JSON text and caller-chosen label (typically filename) for one `exec --lens --json` run.
#[derive(Debug, Clone)]
pub struct RunInput {
    pub label: String,
    pub json: String,
}

impl RunInput {
    pub fn new(label: impl Into<String>, json: impl Into<String>) -> Self {
        Self { label: label.into(), json: json.into() }
    }
}

/// Errors returned when parsing a run JSON document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParseRunError {
    TooLarge { label: String, bytes: usize, limit: usize },
    InvalidJson { label: String, message: String },
    NotAnObject { label: String },
    NotExecResult { label: String, reason: String },
}

impl fmt::Display for ParseRunError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooLarge { label, bytes, limit } => {
                write!(f, "{label}: file is too large ({bytes} bytes, limit {limit})")
            }
            Self::InvalidJson { label, message } => write!(f, "{label}: invalid JSON: {message}"),
            Self::NotAnObject { label } => write!(f, "{label}: expected a JSON object from `exec --json`"),
            Self::NotExecResult { label, reason } => {
                write!(f, "{label}: not a valid `exec --json` result: {reason}")
            }
        }
    }
}

impl std::error::Error for ParseRunError {}

/// Detected Lens capture depth of a run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LensDepth {
    /// No `lens_digest` and no `lens_events` were present.
    None,
    /// Standard light capture (`--lens` without deep timestamps/frame way).
    Light,
    /// Deep capture (`--lens-depth deep`, with `frame.way` or GPU pass timestamps).
    Deep,
}

impl LensDepth {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Light => "light",
            Self::Deep => "deep",
        }
    }
}

impl fmt::Display for LensDepth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Where peak video memory came from in a run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VramOrigin {
    HostMetal,
    Guest,
}

/// Hotspot attribution for one function in a run, normalized per slow frame when frames exist.
#[derive(Debug, Clone, PartialEq)]
pub struct HotspotSample {
    pub frame: String,
    pub on_ms_per_slow_frame: f64,
    pub off_ms_per_slow_frame: f64,
    pub total_ms_per_slow_frame: f64,
    pub per_slow_frame: bool,
}

/// Extracted numeric metrics and categorical facts from one `exec --lens --json` run.
#[derive(Debug, Clone)]
pub struct RunRecord {
    pub label: String,
    pub run_id: Option<String>,
    pub program: Option<String>,
    pub depth: LensDepth,
    pub has_host_lens: bool,
    pub vram_origin: Option<VramOrigin>,

    // Frame presence and time basis components (used by `compare_runs` for a common denominator)
    pub has_frames: bool,
    pub frame_count: Option<u64>,
    pub spikes: Option<u64>,
    pub slow_frame_ms: Option<f64>,
    pub frame_times_fps: Option<f64>,
    pub frame_times_span_s: Option<f64>,
    pub interval_slow_count: Option<u64>,
    pub interval_slow_span_s: Option<f64>,
    pub run_duration_s: Option<f64>,
    pub frame_times_rejected_reason: Option<String>,

    // Numeric metrics (None when not present or excluded for low coverage)
    pub frame_p50_ms: Option<f64>,
    pub frame_p95_ms: Option<f64>,
    pub frame_max_ms: Option<f64>,
    pub fps: Option<f64>,
    pub fps_from_frame_times: bool,
    pub slow_frames_per_min: Option<f64>,
    pub slow_frames_from_intervals: bool,
    pub gpu_frame_ms: Option<f64>,
    pub busiest_thread_ms: Option<f64>,
    pub pipeline_wait_ms: Option<f64>,
    pub pipeline_build_ms: Option<f64>,
    pub peak_vram_mb: Option<f64>,
    pub duration_ms: Option<f64>,

    // Host `gpu.frames` metadata
    pub gpu_coverage_pct: Option<f64>,
    pub gpu_excluded_low_coverage: bool,
    pub gpu_incomplete_reason: Option<String>,
    pub gpu_bound_frames: Option<u64>,
    pub gpu_frames_total: Option<u64>,
    pub gpu_starts_estimated: u64,

    // Non-numeric facts
    pub signal: Option<String>,
    pub exit_code: Option<i64>,
    pub exec_error: Option<String>,
    pub faults_total: u64,
    pub fault_kinds: BTreeMap<String, u64>,
    pub unclear_faults_total: u64,
    pub unclear_fault_kinds: BTreeMap<String, u64>,
    pub benign_queue_stalls: BTreeMap<String, u64>,
    pub refused_pipelines: Option<u64>,
    pub bound: Option<String>,
    pub hotspots: Vec<HotspotSample>,

    // Data loss / completeness indicators
    pub events_dropped: u64,
    pub status_incomplete: bool,
    pub status_notes: Vec<String>,
    pub guest_start_ns: Option<u64>,
}

impl RunRecord {
    /// Returns `true` when this run contains frame-timing metrics (either from JSON or direct struct setup).
    pub fn has_rendering_frames(&self) -> bool {
        self.has_frames || self.frame_p50_ms.is_some() || self.frame_count.is_some_and(|c| c > 0)
    }
}

/// Signal diagnostic precedence matching `shared/guest-exec/src/lens.rs`.
pub fn signal_precedence(signal: &str) -> u8 {
    match signal {
        "crash" => 9,
        "gpu_stall" => 8,
        "vram_cap" => 7,
        "hang" => 6,
        "render_fault" => 5,
        "frame_stall" => 4,
        "program_failed" => 3,
        "quiet" => 1,
        _ => 2,
    }
}

/// Whether a signal represents a hard failure that a good run never has.
pub fn is_failure_signal(signal: &str) -> bool {
    matches!(signal, "crash" | "hang" | "gpu_stall" | "render_fault" | "program_failed")
}

struct ParsedGpuFrames {
    frames: u64,
    gpu_total_ms: f64,
    covered_pct: Option<f64>,
    incomplete_reason: Option<String>,
    gpu_ms_p50: Option<f64>,
    bound: Option<String>,
    gpu_bound_frames: Option<u64>,
    starts_estimated: u64,
}

/// Parses one `exec --lens --json` output document into a [`RunRecord`].
pub fn parse_run_json(label: impl Into<String>, json_text: &str) -> Result<RunRecord, ParseRunError> {
    let label = label.into();
    if json_text.len() > MAX_RUN_JSON_BYTES {
        return Err(ParseRunError::TooLarge { label, bytes: json_text.len(), limit: MAX_RUN_JSON_BYTES });
    }
    let root: Value = serde_json::from_str(json_text)
        .map_err(|err| ParseRunError::InvalidJson { label: label.clone(), message: err.to_string() })?;
    let Some(obj) = root.as_object() else {
        return Err(ParseRunError::NotAnObject { label });
    };

    validate_exec_envelope(&label, obj)?;

    let exit_code = obj.get("exit_code").and_then(Value::as_i64);
    let exec_error = obj.get("error").and_then(Value::as_str).map(str::to_owned);
    let duration_ms = obj.get("duration_ms").and_then(finite_nonneg);

    let clock_sync = obj.get("clock_sync").and_then(Value::as_object);
    let qpc_freq = clock_sync.and_then(|c| c.get("qpc_freq")).and_then(Value::as_u64).filter(|&f| f > 0);
    let qpc_start = clock_sync.and_then(|c| c.get("qpc_start")).and_then(Value::as_u64);
    let qpc_end = clock_sync.and_then(|c| c.get("qpc_end")).and_then(Value::as_u64);
    let clock_window = ClockWindow { qpc_freq, qpc_start, qpc_end };
    let guest_start_ns = clock_sync.and_then(|c| c.get("guest_start_ns")).and_then(Value::as_u64);
    let clock_duration_s = clock_sync.and_then(|c| {
        let start = c.get("guest_start_ns")?.as_u64()?;
        let end = c.get("guest_end_ns")?.as_u64()?;
        (end > start).then(|| (end - start) as f64 / 1e9)
    });

    let digest = obj.get("lens_digest").and_then(Value::as_object);
    let events: &[Value] = obj.get("lens_events").and_then(Value::as_array).map_or(&[], Vec::as_slice);

    let run_id = digest
        .and_then(|d| d.get("run_id"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let signal = digest.and_then(|d| d.get("signal")).and_then(Value::as_str).map(str::to_owned);

    let mut frame_profile: Option<&serde_json::Map<String, Value>> = None;
    let mut gpu_pipelines: Option<&serde_json::Map<String, Value>> = None;
    let mut gpu_vram: Option<&serde_json::Map<String, Value>> = None;
    let mut vram_alloc: Option<&serde_json::Map<String, Value>> = None;
    let mut frame_times_events: Vec<&serde_json::Map<String, Value>> = Vec::new();
    let mut frame_way_events: Vec<(&serde_json::Map<String, Value>, Option<u64>)> = Vec::new();
    let mut gpu_frames_candidates: Vec<ParsedGpuFrames> = Vec::new();
    let mut has_host_lens = false;
    let mut has_deep_event = false;
    let mut explicit_depth: Option<LensDepth> = None;

    let mut fault_kinds: BTreeMap<String, u64> = BTreeMap::new();
    let mut unclear_fault_kinds: BTreeMap<String, u64> = BTreeMap::new();
    let mut benign_queue_stalls: BTreeMap<String, u64> = BTreeMap::new();
    let mut fault_sum_from_events: u64 = 0;
    let mut unclear_faults_total: u64 = 0;
    let mut refused_from_faults: u64 = 0;
    let mut events_dropped: u64 = obj.get("lens_events_dropped").and_then(Value::as_u64).unwrap_or(0);
    let mut ring_rows_lost: u64 = 0;
    let mut ring_parts_lost: u64 = 0;
    let mut extra_gpu_summary_ms: Option<f64> = None;
    let mut extra_gpu_summary_bound: Option<String> = None;
    let mut status_incomplete = false;
    let mut status_notes: Vec<String> = Vec::new();

    for ev in events {
        let Some(ev_obj) = ev.as_object() else { continue };
        let is_host = ev_obj.get("source").and_then(Value::as_str) == Some("host");
        if is_host {
            has_host_lens = true;
        }
        let kind = ev_obj.get("kind").and_then(Value::as_str).unwrap_or("");
        let data = ev_obj.get("data").and_then(Value::as_object);
        let outer_pid = ev_obj.get("pid").and_then(Value::as_u64);

        if let Some(d) = data {
            if let Some(lost) = d.get("lost").and_then(Value::as_u64) {
                events_dropped = events_dropped.saturating_add(lost);
            }
            if let Some(depth_str) = d.get("depth").and_then(Value::as_str) {
                explicit_depth = parse_depth_word(depth_str).or(explicit_depth);
            }
        }

        match kind {
            "frame.profile" => {
                if let Some(d) = data {
                    frame_profile = Some(d);
                    let lost = d.get("events_lost").and_then(Value::as_u64).unwrap_or(0);
                    let buf = d.get("dropped_buffers").and_then(Value::as_u64).unwrap_or(0);
                    let cap = d.get("cap_drops").and_then(Value::as_u64).unwrap_or(0);
                    events_dropped = events_dropped.max(lost.saturating_add(buf).saturating_add(cap));
                }
            }
            "frame.times" => {
                if !is_host && let Some(d) = data {
                    frame_times_events.push(d);
                }
            }
            "frame.way" => {
                has_deep_event = true;
                if !is_host && let Some(d) = data {
                    frame_way_events.push((d, outer_pid));
                }
            }
            k if k.starts_with("gpu.pass") || k.starts_with("frame.pass") => {
                has_deep_event = true;
            }
            "gpu.pipelines" => {
                if let Some(d) = data {
                    gpu_pipelines = Some(d);
                }
            }
            "gpu.vram" => {
                if let Some(d) = data {
                    gpu_vram = Some(d);
                }
            }
            "vram.alloc" => {
                if let Some(d) = data {
                    vram_alloc = Some(d);
                }
            }
            "lens.status" => {
                if let Some(d) = data {
                    accumulate_lens_status(
                        d,
                        &mut status_incomplete,
                        &mut status_notes,
                        &mut ring_rows_lost,
                        &mut ring_parts_lost,
                    );
                }
            }
            "gpu.frames" => {
                if let Some(d) = data {
                    ring_rows_lost =
                        ring_rows_lost.max(d.get("rows_lost").and_then(Value::as_u64).unwrap_or(0));
                    ring_parts_lost =
                        ring_parts_lost.max(d.get("parts_lost").and_then(Value::as_u64).unwrap_or(0));
                    if d.get("scope").and_then(Value::as_str) != Some("machine") {
                        gpu_frames_candidates.push(parse_gpu_frames(d));
                    }
                }
            }
            "gpu.summary" => {
                if let Some(d) = data {
                    extra_gpu_summary_ms =
                        extra_gpu_summary_ms.or_else(|| d.get("frame_ms").and_then(finite_nonneg));
                    extra_gpu_summary_bound = extra_gpu_summary_bound
                        .or_else(|| d.get("bound").and_then(Value::as_str).map(str::to_owned));
                }
            }
            "render.fault" => {
                if let Some(d) = data {
                    let what = d
                        .get("what")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .unwrap_or("render_fault");
                    let count = d.get("count").and_then(Value::as_u64).unwrap_or(1).max(1);
                    if d.get("effect").and_then(Value::as_str) == Some("unclear") {
                        let entry = unclear_fault_kinds.entry(what.to_owned()).or_insert(0);
                        *entry = entry.saturating_add(count);
                        unclear_faults_total = unclear_faults_total.saturating_add(count);
                    } else {
                        let entry = fault_kinds.entry(what.to_owned()).or_insert(0);
                        *entry = entry.saturating_add(count);
                        fault_sum_from_events = fault_sum_from_events.saturating_add(count);
                    }
                }
            }
            "gpu.fault" => {
                if let Some(d) = data {
                    let reason = d
                        .get("reason")
                        .and_then(Value::as_str)
                        .or_else(|| d.get("what").and_then(Value::as_str))
                        .filter(|s| !s.is_empty())
                        .unwrap_or("gpu_fault");
                    let times = d.get("times").and_then(Value::as_u64).unwrap_or(1).max(1);
                    if reason == "kosm_pipeline_refused" {
                        refused_from_faults = refused_from_faults.saturating_add(times);
                    } else {
                        let entry = fault_kinds.entry(reason.to_owned()).or_insert(0);
                        *entry = entry.saturating_add(times);
                        fault_sum_from_events = fault_sum_from_events.saturating_add(times);
                    }
                }
            }
            "gpu.queue_stall" => {
                if let Some(d) = data {
                    let reason = d
                        .get("reason")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .unwrap_or("gpu_queue_stall");
                    let times = d.get("times").and_then(Value::as_u64).unwrap_or(1).max(1);
                    // Matches `mac/host/src/guest_exec/host_lens.rs::is_halt`: close/reader timeouts
                    // happen on normal program exit or slow host windows and are not GPU halts.
                    if matches!(reason, "kosm_close_timeout" | "reader_fence_timeout") {
                        let entry = benign_queue_stalls.entry(reason.to_owned()).or_insert(0);
                        *entry = entry.saturating_add(times);
                    } else {
                        let entry = fault_kinds.entry(reason.to_owned()).or_insert(0);
                        *entry = entry.saturating_add(times);
                        fault_sum_from_events = fault_sum_from_events.saturating_add(times);
                    }
                }
            }
            _ => {}
        }
    }

    events_dropped = events_dropped.saturating_add(ring_rows_lost).saturating_add(ring_parts_lost);

    if let Some(d) = digest.and_then(|d| d.get("depth")).and_then(Value::as_str) {
        explicit_depth = parse_depth_word(d).or(explicit_depth);
    }

    let depth = if let Some(d) = explicit_depth {
        d
    } else if has_deep_event {
        LensDepth::Deep
    } else if digest.is_some() || !events.is_empty() {
        LensDepth::Light
    } else {
        LensDepth::None
    };

    let frames_obj = digest
        .and_then(|d| d.get("frames"))
        .and_then(Value::as_object)
        .or_else(|| frame_profile.and_then(|fp| fp.get("frames")).and_then(Value::as_object));

    let frame_count = frames_obj.and_then(|f| f.get("count")).and_then(Value::as_u64);
    let frame_p50_ms = frames_obj.and_then(|f| f.get("p50_ms")).and_then(finite_pos);
    let frame_p95_ms = frames_obj.and_then(|f| f.get("p95_ms")).and_then(finite_pos);
    let frame_max_ms = frames_obj.and_then(|f| f.get("max_ms")).and_then(finite_pos);
    let spikes = frames_obj
        .and_then(|f| f.get("spikes"))
        .and_then(Value::as_u64)
        .or_else(|| frame_profile.and_then(|fp| fp.get("slow_frames")).and_then(Value::as_u64));
    let slow_frame_ms = frame_profile.and_then(|fp| fp.get("slow_frame_ms")).and_then(finite_pos);
    let has_frames = frame_count.is_some_and(|c| c > 0) || frame_p50_ms.is_some();

    let timing = extract_frame_timing(
        &frame_times_events,
        &frame_way_events,
        clock_window,
        frame_count,
        slow_frame_ms,
    );

    let run_duration_s = duration_ms
        .filter(|&ms| ms > 0.0)
        .map(|ms| ms / 1000.0)
        .or(clock_duration_s)
        .filter(|&s| s.is_finite() && s > 0.0);

    let (fps, fps_from_frame_times) = match (timing.fps, timing.span_s) {
        (Some(ft_fps), Some(_)) => (Some(ft_fps), true),
        _ => match (frame_count.filter(|&c| c > 0), run_duration_s) {
            (Some(count), Some(dur_s)) => (Some(count as f64 / dur_s), false),
            _ => (None, false),
        },
    };

    // Slow frames/min MUST count slow frames and time over the exact same stretch: either
    // interval-counted from contiguous `frame.times` (using `slow_frame_ms`) or whole-run
    // `spikes / run_duration_s`. Never divide whole-run `spikes` by a `frame.times`/`frame.way` span.
    let (slow_frames_per_min, slow_frames_from_intervals) =
        match (timing.interval_slow_count, timing.interval_slow_span_s) {
            (Some(cnt), Some(span_s)) if span_s > 0.0 => (Some(cnt as f64 / (span_s / 60.0)), true),
            _ => match (frame_count, spikes, run_duration_s) {
                (Some(c), Some(s), Some(dur_s)) if c > 0 && dur_s > 0.0 => {
                    (Some(s as f64 / (dur_s / 60.0)), false)
                }
                _ => (None, false),
            },
        };

    // Pick primary per-process `gpu.frames` matching `lens-join` priority (presenting processes
    // first, then highest total GPU time and frame count).
    let primary_gf = gpu_frames_candidates.into_iter().max_by(|a, b| {
        (a.frames > 0)
            .cmp(&(b.frames > 0))
            .then_with(|| a.gpu_total_ms.total_cmp(&b.gpu_total_ms))
            .then_with(|| a.frames.cmp(&b.frames))
    });

    let digest_gpu = digest.and_then(|d| d.get("gpu")).and_then(Value::as_object);
    let digest_cov = digest_gpu.and_then(parse_covered_pct);
    let gpu_coverage_pct = primary_gf.as_ref().and_then(|g| g.covered_pct).or(digest_cov);
    let gpu_incomplete_reason = primary_gf.as_ref().and_then(|g| g.incomplete_reason.clone());
    let gpu_excluded_low_coverage = gpu_coverage_pct.is_some_and(|pct| pct < MIN_GPU_COVERAGE_PCT);

    let (gpu_frame_ms, bound, gpu_bound_frames, gpu_frames_total, gpu_starts_estimated) =
        if gpu_excluded_low_coverage {
            (None, None, None, None, 0)
        } else {
            let ms = digest_gpu
                .and_then(|g| g.get("frame_ms"))
                .and_then(finite_nonneg)
                .or_else(|| primary_gf.as_ref().and_then(|g| g.gpu_ms_p50))
                .or(extra_gpu_summary_ms);
            let b = digest_gpu
                .and_then(|g| g.get("bound"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .or_else(|| primary_gf.as_ref().and_then(|g| g.bound.clone()))
                .or(extra_gpu_summary_bound);
            let gbf = primary_gf.as_ref().and_then(|g| g.gpu_bound_frames);
            let gft = primary_gf.as_ref().and_then(|g| (g.frames > 0).then_some(g.frames));
            let est = primary_gf.as_ref().map_or(0, |g| g.starts_estimated);
            (ms, b, gbf, gft, est)
        };

    let busiest_thread_ms = frame_profile
        .and_then(|fp| fp.get("busiest_thread_ms"))
        .and_then(finite_nonneg)
        .or_else(|| digest.and_then(|d| d.get("busiest_thread_ms")).and_then(finite_nonneg));

    let pipeline_wait_ms = gpu_pipelines.and_then(|p| p.get("wait_ms")).and_then(finite_nonneg);
    let pipeline_build_ms = gpu_pipelines.and_then(|p| p.get("build_ms")).and_then(finite_nonneg);
    let refused_pipelines = if let Some(p) = gpu_pipelines {
        let refused = p.get("refused").and_then(Value::as_u64).unwrap_or(0);
        let libs = p.get("libraries_refused").and_then(Value::as_u64).unwrap_or(0);
        Some(refused.saturating_add(libs).max(refused_from_faults))
    } else if refused_from_faults > 0 {
        Some(refused_from_faults)
    } else {
        None
    };

    let digest_faults = digest.and_then(|d| d.get("faults")).and_then(Value::as_u64).unwrap_or(0);
    let faults_total = fault_sum_from_events.max(digest_faults);
    if digest_faults > fault_sum_from_events {
        let extra = digest_faults.saturating_sub(fault_sum_from_events);
        let entry = fault_kinds.entry("other".to_owned()).or_insert(0);
        *entry = entry.saturating_add(extra);
    }

    let (peak_vram_mb, vram_origin) = extract_vram(digest, gpu_vram, vram_alloc);
    if vram_origin == Some(VramOrigin::HostMetal) {
        has_host_lens = true;
    }

    let hotspots = extract_hotspots(frame_profile, digest, spikes);
    let program = extract_program(obj, digest, events);

    Ok(RunRecord {
        label,
        run_id,
        program,
        depth,
        has_host_lens,
        vram_origin,
        has_frames,
        frame_count,
        spikes,
        slow_frame_ms,
        frame_times_fps: timing.fps,
        frame_times_span_s: timing.span_s,
        interval_slow_count: timing.interval_slow_count,
        interval_slow_span_s: timing.interval_slow_span_s,
        run_duration_s,
        frame_times_rejected_reason: timing.rejected_reason,
        frame_p50_ms,
        frame_p95_ms,
        frame_max_ms,
        fps,
        fps_from_frame_times,
        slow_frames_per_min,
        slow_frames_from_intervals,
        gpu_frame_ms,
        busiest_thread_ms,
        pipeline_wait_ms,
        pipeline_build_ms,
        peak_vram_mb,
        duration_ms,
        gpu_coverage_pct,
        gpu_excluded_low_coverage,
        gpu_incomplete_reason,
        gpu_bound_frames,
        gpu_frames_total,
        gpu_starts_estimated,
        signal,
        exit_code,
        exec_error,
        faults_total,
        fault_kinds,
        unclear_faults_total,
        unclear_fault_kinds,
        benign_queue_stalls,
        refused_pipelines,
        bound,
        hotspots,
        events_dropped,
        status_incomplete,
        status_notes,
        guest_start_ns,
    })
}

fn accumulate_lens_status(
    d: &serde_json::Map<String, Value>,
    status_incomplete: &mut bool,
    status_notes: &mut Vec<String>,
    ring_rows_lost: &mut u64,
    ring_parts_lost: &mut u64,
) {
    *ring_rows_lost = (*ring_rows_lost).max(d.get("rows_lost").and_then(Value::as_u64).unwrap_or(0));
    *ring_parts_lost = (*ring_parts_lost).max(d.get("parts_lost").and_then(Value::as_u64).unwrap_or(0));

    let ev_notes: Vec<String> = d
        .get("notes")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter().filter_map(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned).collect()
        })
        .unwrap_or_default();

    // Every guest on a Mac reports `NO_SAMPLING` on every run; only a real gap marks incomplete.
    let only_no_sampling = ev_notes.len() == 1 && ev_notes[0].starts_with(NO_SAMPLING);
    if d.get("complete").and_then(Value::as_bool) == Some(false) && !only_no_sampling {
        *status_incomplete = true;
    }

    let reason = d.get("reason").and_then(Value::as_str).filter(|s| !s.is_empty());
    let detail = d.get("detail").and_then(Value::as_str).filter(|s| !s.is_empty());
    if reason == Some("clock_offset_changed") {
        *status_incomplete = true;
    }

    let mut push_unique = |note: &str| {
        if !status_notes.iter().any(|existing| existing == note) {
            status_notes.push(note.to_owned());
        }
    };
    if !ev_notes.is_empty() {
        for n in &ev_notes {
            push_unique(n);
        }
    } else if let Some(det) = detail {
        push_unique(det);
    } else if let Some(r) = reason {
        push_unique(r);
    }
}

fn parse_covered_pct(d: &serde_json::Map<String, Value>) -> Option<f64> {
    let val = d.get("covered_pct")?;
    if val.is_null() {
        return None;
    }
    // Fail closed if `covered_pct` is present but invalid/negative.
    Some(finite_nonneg(val).unwrap_or(0.0))
}

fn parse_gpu_frames(d: &serde_json::Map<String, Value>) -> ParsedGpuFrames {
    let frames = d.get("frames").and_then(Value::as_u64).unwrap_or(0);
    let gpu_total_ms = d.get("gpu_total_ms").and_then(finite_nonneg).unwrap_or(0.0);
    let covered_pct = parse_covered_pct(d);
    let incomplete_reason =
        d.get("incomplete_reason").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned);
    let gpu_ms_p50 = d
        .get("gpu_ms")
        .and_then(Value::as_object)
        .and_then(|m| m.get("p50"))
        .and_then(finite_nonneg)
        .or_else(|| d.get("frame_ms").and_then(finite_nonneg));
    let bound = d.get("bound").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned);
    let gpu_bound_frames = d.get("gpu_bound_frames").and_then(Value::as_u64);
    let starts_estimated = d.get("starts_estimated").and_then(Value::as_u64).unwrap_or(0);

    ParsedGpuFrames {
        frames,
        gpu_total_ms,
        covered_pct,
        incomplete_reason,
        gpu_ms_p50,
        bound,
        gpu_bound_frames,
        starts_estimated,
    }
}

fn validate_exec_envelope(label: &str, obj: &serde_json::Map<String, Value>) -> Result<(), ParseRunError> {
    const ENVELOPE_KEYS: [&str; 5] = ["exit_code", "error", "duration_ms", "lens_digest", "lens_events"];
    let has_any = ENVELOPE_KEYS.iter().any(|k| obj.contains_key(*k));
    if !has_any {
        return Err(ParseRunError::NotExecResult {
            label: label.to_owned(),
            reason: "missing exec --json fields (expected exit_code, error, duration_ms, lens_digest, or lens_events)".into(),
        });
    }
    if let Some(v) = obj.get("exit_code")
        && !v.is_null()
        && !v.is_i64()
    {
        return Err(ParseRunError::NotExecResult {
            label: label.to_owned(),
            reason: "exit_code must be an integer or null".into(),
        });
    }
    if let Some(v) = obj.get("error")
        && !v.is_null()
        && !v.is_string()
    {
        return Err(ParseRunError::NotExecResult {
            label: label.to_owned(),
            reason: "error must be a string or null".into(),
        });
    }
    if let Some(v) = obj.get("duration_ms")
        && !v.is_null()
        && finite_nonneg(v).is_none()
    {
        return Err(ParseRunError::NotExecResult {
            label: label.to_owned(),
            reason: "duration_ms must be a non-negative finite number or null".into(),
        });
    }
    if let Some(v) = obj.get("lens_digest")
        && !v.is_null()
        && !v.is_object()
    {
        return Err(ParseRunError::NotExecResult {
            label: label.to_owned(),
            reason: "lens_digest must be a JSON object or null".into(),
        });
    }
    if let Some(v) = obj.get("lens_events")
        && !v.is_null()
        && !v.is_array()
    {
        return Err(ParseRunError::NotExecResult {
            label: label.to_owned(),
            reason: "lens_events must be a JSON array or null".into(),
        });
    }
    Ok(())
}

fn parse_depth_word(word: &str) -> Option<LensDepth> {
    match word.to_ascii_lowercase().as_str() {
        "deep" => Some(LensDepth::Deep),
        "light" => Some(LensDepth::Light),
        "off" | "none" => Some(LensDepth::None),
        _ => None,
    }
}

fn finite_nonneg(value: &Value) -> Option<f64> {
    value.as_f64().filter(|v| v.is_finite() && *v >= 0.0)
}

fn finite_pos(value: &Value) -> Option<f64> {
    value.as_f64().filter(|v| v.is_finite() && *v > 0.0)
}

fn extract_vram(
    digest: Option<&serde_json::Map<String, Value>>,
    gpu_vram: Option<&serde_json::Map<String, Value>>,
    vram_alloc: Option<&serde_json::Map<String, Value>>,
) -> (Option<f64>, Option<VramOrigin>) {
    if let Some(vram) = digest.and_then(|d| d.get("vram")).and_then(Value::as_object)
        && let Some(peak_mb) = vram.get("peak_mb").and_then(finite_nonneg)
    {
        let origin = match vram.get("source").and_then(Value::as_str) {
            Some("host_metal") => VramOrigin::HostMetal,
            _ => VramOrigin::Guest,
        };
        return (Some(peak_mb), Some(origin));
    }
    if let Some(gv) = gpu_vram
        && let Some(bytes) = gv
            .get("peak_used_bytes")
            .and_then(finite_nonneg)
            .or_else(|| gv.get("used_bytes").and_then(finite_nonneg))
    {
        return (Some(bytes / MIB_F64), Some(VramOrigin::HostMetal));
    }
    if let Some(va) = vram_alloc
        && let Some(bytes) = va.get("peak_bytes").and_then(finite_nonneg)
    {
        return (Some(bytes / MIB_F64), Some(VramOrigin::Guest));
    }
    (None, None)
}

fn extract_hotspots(
    frame_profile: Option<&serde_json::Map<String, Value>>,
    digest: Option<&serde_json::Map<String, Value>>,
    spikes: Option<u64>,
) -> Vec<HotspotSample> {
    let raw_list = frame_profile
        .and_then(|fp| fp.get("hotspots"))
        .and_then(Value::as_array)
        .or_else(|| digest.and_then(|d| d.get("hotspots")).and_then(Value::as_array));
    let Some(list) = raw_list else { return Vec::new() };

    let has_frames = frame_profile.and_then(|fp| fp.get("frames")).is_some_and(|f| !f.is_null())
        || digest.and_then(|d| d.get("frames")).is_some_and(|f| !f.is_null());
    let slow_frames = spikes.unwrap_or(0);
    let (denom, per_slow_frame) = if has_frames && slow_frames > 0 {
        (slow_frames as f64, true)
    } else if !has_frames {
        (1.0, false)
    } else {
        return Vec::new();
    };

    let mut out = Vec::new();
    for item in list {
        let Some(obj) = item.as_object() else { continue };
        let Some(frame) = obj.get("frame").and_then(Value::as_str).filter(|s| !s.is_empty()) else {
            continue;
        };
        let on_ms = obj.get("on_ms").and_then(finite_nonneg).unwrap_or(0.0);
        let off_ms = obj.get("off_ms").and_then(finite_nonneg).unwrap_or(0.0);
        let on_per = on_ms / denom;
        let off_per = off_ms / denom;
        out.push(HotspotSample {
            frame: frame.to_owned(),
            on_ms_per_slow_frame: on_per,
            off_ms_per_slow_frame: off_per,
            total_ms_per_slow_frame: on_per + off_per,
            per_slow_frame,
        });
    }
    out
}

fn extract_program(
    root: &serde_json::Map<String, Value>,
    digest: Option<&serde_json::Map<String, Value>>,
    events: &[Value],
) -> Option<String> {
    if let Some(cmd) = root.get("command").and_then(Value::as_str).filter(|s| !s.is_empty()) {
        return Some(basename(cmd).to_owned());
    }
    for ev in events {
        if let Some(proc_name) = ev.get("proc").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            return Some(basename(proc_name).to_owned());
        }
        if let Some(data) = ev.get("data").and_then(Value::as_object) {
            if let Some(proc_name) = data.get("proc").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                return Some(basename(proc_name).to_owned());
            }
            if let Some(threads) = data.get("threads").and_then(Value::as_array) {
                for t in threads {
                    if let Some(proc_name) = t.get("proc").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                        return Some(basename(proc_name).to_owned());
                    }
                }
            }
        }
    }
    if let Some(own) = digest.and_then(|d| d.get("own_frame")).and_then(Value::as_str)
        && let Some(exe) = exe_module_from_frame(own)
    {
        return Some(exe.to_owned());
    }
    for ev in events {
        if ev.get("kind").and_then(Value::as_str) == Some("frame.profile")
            && let Some(hotspots) = ev.get("data").and_then(|d| d.get("hotspots")).and_then(Value::as_array)
        {
            for h in hotspots {
                if let Some(frame) = h.get("frame").and_then(Value::as_str)
                    && let Some(exe) = exe_module_from_frame(frame)
                {
                    return Some(exe.to_owned());
                }
            }
        }
    }
    if let Some(hotspots) = digest.and_then(|d| d.get("hotspots")).and_then(Value::as_array) {
        for h in hotspots {
            if let Some(frame) = h.get("frame").and_then(Value::as_str)
                && let Some(exe) = exe_module_from_frame(frame)
            {
                return Some(exe.to_owned());
            }
        }
    }
    None
}

fn basename(path: &str) -> &str {
    path.rsplit(['/', '\\']).next().unwrap_or(path)
}

fn exe_module_from_frame(frame: &str) -> Option<&str> {
    let module = frame.split(['!', '+']).next()?.trim();
    let lower = module.to_ascii_lowercase();
    (lower.ends_with(".exe") && lower != "conhost.exe").then_some(module)
}
