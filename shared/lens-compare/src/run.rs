// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Extracting metrics, facts, and metadata from `guesthouse-vm exec --lens --json` output.

use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::fmt;

/// Upper bound on raw JSON bytes accepted for a single run (64 MiB).
pub const MAX_RUN_JSON_BYTES: usize = 64 * 1024 * 1024;
/// Upper bound on decoded LEB128 byte length per `frame.times` event (64 KiB).
const MAX_FRAME_TIMES_BYTES: usize = 64 * 1024;
/// Upper bound on decoded frame deltas per `frame.times` event.
const MAX_FRAME_DELTAS: usize = 1_000_000;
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
}

impl fmt::Display for ParseRunError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooLarge { label, bytes, limit } => {
                write!(f, "{label}: file is too large ({bytes} bytes, limit {limit})")
            }
            Self::InvalidJson { label, message } => write!(f, "{label}: invalid JSON: {message}"),
            Self::NotAnObject { label } => write!(f, "{label}: expected a JSON object from `exec --json`"),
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
    pub program: Option<String>,
    pub depth: LensDepth,
    pub has_host_lens: bool,
    pub vram_origin: Option<VramOrigin>,

    // Numeric metrics (None when not present in this run)
    pub frame_p50_ms: Option<f64>,
    pub frame_p95_ms: Option<f64>,
    pub frame_max_ms: Option<f64>,
    pub fps: Option<f64>,
    pub fps_from_frame_times: bool,
    pub slow_frames_per_min: Option<f64>,
    pub gpu_frame_ms: Option<f64>,
    pub busiest_thread_ms: Option<f64>,
    pub pipeline_wait_ms: Option<f64>,
    pub pipeline_build_ms: Option<f64>,
    pub peak_vram_mb: Option<f64>,
    pub duration_ms: Option<f64>,

    // Non-numeric facts
    pub signal: Option<String>,
    pub exit_code: Option<i64>,
    pub exec_error: Option<String>,
    pub faults_total: u64,
    pub fault_kinds: BTreeMap<String, u64>,
    pub refused_pipelines: Option<u64>,
    pub bound: Option<String>,
    pub hotspots: Vec<HotspotSample>,

    // Data loss / completeness indicators
    pub events_dropped: u64,
    pub status_incomplete: bool,
    pub guest_start_ns: Option<u64>,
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
        _ => 2, // "unknown" and future signals
    }
}

/// Whether a signal represents a hard failure (as opposed to `quiet`, `unknown`, or a single `frame_stall`).
pub fn is_failure_signal(signal: &str) -> bool {
    matches!(signal, "crash" | "gpu_stall" | "vram_cap" | "hang" | "render_fault" | "program_failed")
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

    let exit_code = obj.get("exit_code").and_then(Value::as_i64);
    let exec_error = obj.get("error").and_then(Value::as_str).map(str::to_owned);
    let duration_ms = obj.get("duration_ms").and_then(finite_nonneg);

    let clock_sync = obj.get("clock_sync").and_then(Value::as_object);
    let qpc_freq = clock_sync.and_then(|c| c.get("qpc_freq")).and_then(Value::as_u64).filter(|&f| f > 0);
    let guest_start_ns = clock_sync.and_then(|c| c.get("guest_start_ns")).and_then(Value::as_u64);
    let clock_duration_s = clock_sync.and_then(|c| {
        let start = c.get("guest_start_ns")?.as_u64()?;
        let end = c.get("guest_end_ns")?.as_u64()?;
        (end > start).then(|| (end - start) as f64 / 1e9)
    });

    let digest = obj.get("lens_digest").and_then(Value::as_object);
    let events: &[Value] = obj.get("lens_events").and_then(Value::as_array).map_or(&[], Vec::as_slice);

    let signal = digest.and_then(|d| d.get("signal")).and_then(Value::as_str).map(str::to_owned);

    // Events by kind.
    let mut frame_profile: Option<&serde_json::Map<String, Value>> = None;
    let mut gpu_pipelines: Option<&serde_json::Map<String, Value>> = None;
    let mut gpu_vram: Option<&serde_json::Map<String, Value>> = None;
    let mut vram_alloc: Option<&serde_json::Map<String, Value>> = None;
    let mut lens_status: Option<&serde_json::Map<String, Value>> = None;
    let mut frame_times_events: Vec<&serde_json::Map<String, Value>> = Vec::new();
    let mut frame_way_events: Vec<&serde_json::Map<String, Value>> = Vec::new();
    let mut has_host_lens = false;
    let mut has_deep_event = false;
    let mut explicit_depth: Option<LensDepth> = None;

    let mut fault_kinds: BTreeMap<String, u64> = BTreeMap::new();
    let mut fault_sum_from_events: u64 = 0;
    let mut refused_from_faults: u64 = 0;
    let mut events_dropped: u64 = obj.get("lens_events_dropped").and_then(Value::as_u64).unwrap_or(0);
    let mut extra_gpu_frame_ms: Option<f64> = None;
    let mut extra_bound: Option<String> = None;

    for ev in events {
        let Some(ev_obj) = ev.as_object() else { continue };
        if ev_obj.get("source").and_then(Value::as_str) == Some("host") {
            has_host_lens = true;
        }
        let kind = ev_obj.get("kind").and_then(Value::as_str).unwrap_or("");
        let data = ev_obj.get("data").and_then(Value::as_object);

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
                    // `lens_events_dropped` often already sums `lost + buf + cap`, so take max.
                    events_dropped = events_dropped.max(lost.saturating_add(buf).saturating_add(cap));
                }
            }
            "frame.times" => {
                if let Some(d) = data {
                    frame_times_events.push(d);
                }
            }
            "frame.way" => {
                has_deep_event = true;
                if let Some(d) = data {
                    frame_way_events.push(d);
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
                    lens_status = Some(d);
                }
            }
            "gpu.frames" | "gpu.summary" => {
                if let Some(d) = data {
                    extra_gpu_frame_ms =
                        extra_gpu_frame_ms.or_else(|| d.get("frame_ms").and_then(finite_nonneg));
                    extra_bound =
                        extra_bound.or_else(|| d.get("bound").and_then(Value::as_str).map(str::to_owned));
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
                    *fault_kinds.entry(what.to_owned()).or_insert(0) += count;
                    fault_sum_from_events = fault_sum_from_events.saturating_add(count);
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
                    *fault_kinds.entry(reason.to_owned()).or_insert(0) += times;
                    fault_sum_from_events = fault_sum_from_events.saturating_add(times);
                    if reason == "kosm_pipeline_refused" {
                        refused_from_faults = refused_from_faults.saturating_add(times);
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
                    *fault_kinds.entry(reason.to_owned()).or_insert(0) += times;
                    fault_sum_from_events = fault_sum_from_events.saturating_add(times);
                }
            }
            _ => {}
        }
    }

    // Check explicit depth on digest if present.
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

    // Frame summary (prefer `lens_digest.frames`, fallback to `frame.profile.data.frames`).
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

    // Active frame timing span & FPS from `frame.times` (or `frame.way`) when available and representative.
    let frame_times_info = extract_fps_from_frame_times(&frame_times_events, qpc_freq, frame_count)
        .or_else(|| extract_fps_from_frame_way(&frame_way_events, qpc_freq, frame_count));

    let run_duration_s = duration_ms
        .filter(|&ms| ms > 0.0)
        .map(|ms| ms / 1000.0)
        .or(clock_duration_s)
        .filter(|&s| s.is_finite() && s > 0.0);

    let (fps, fps_from_frame_times, active_span_s) = if let Some((ft_fps, span_s)) = frame_times_info {
        (Some(ft_fps), true, Some(span_s))
    } else if let (Some(count), Some(dur_s)) = (frame_count.filter(|&c| c > 0), run_duration_s) {
        (Some(count as f64 / dur_s), false, Some(dur_s))
    } else {
        (None, false, run_duration_s)
    };

    let slow_frames_per_min = match (frame_count, spikes, active_span_s) {
        (Some(c), Some(s), Some(span_s)) if c > 0 && span_s > 0.0 => Some(s as f64 / (span_s / 60.0)),
        _ => None,
    };

    // GPU metrics and bound.
    let digest_gpu = digest.and_then(|d| d.get("gpu")).and_then(Value::as_object);
    let gpu_frame_ms =
        digest_gpu.and_then(|g| g.get("frame_ms")).and_then(finite_nonneg).or(extra_gpu_frame_ms);
    let bound =
        digest_gpu.and_then(|g| g.get("bound")).and_then(Value::as_str).map(str::to_owned).or(extra_bound);

    // Busiest thread ms/frame (from `frame.profile.data.busiest_thread_ms`).
    let busiest_thread_ms = frame_profile
        .and_then(|fp| fp.get("busiest_thread_ms"))
        .and_then(finite_nonneg)
        .or_else(|| digest.and_then(|d| d.get("busiest_thread_ms")).and_then(finite_nonneg));

    // Pipeline wait / build / refused.
    let pipeline_wait_ms = gpu_pipelines.and_then(|p| p.get("wait_ms")).and_then(finite_nonneg);
    let pipeline_build_ms = gpu_pipelines.and_then(|p| p.get("build_ms")).and_then(finite_nonneg);
    let refused_pipelines = if let Some(p) = gpu_pipelines {
        let refused = p.get("refused").and_then(Value::as_u64).unwrap_or(0);
        let libs = p.get("libraries_refused").and_then(Value::as_u64).unwrap_or(0);
        Some(refused.saturating_add(libs))
    } else if refused_from_faults > 0 {
        Some(refused_from_faults)
    } else {
        None
    };

    // Faults total (reconcile event faults with `lens_digest.faults`).
    let digest_faults = digest.and_then(|d| d.get("faults")).and_then(Value::as_u64).unwrap_or(0);
    let faults_total = fault_sum_from_events.max(digest_faults);
    if digest_faults > fault_sum_from_events {
        *fault_kinds.entry("other".to_owned()).or_insert(0) += digest_faults - fault_sum_from_events;
    }

    // Peak VRAM & origin.
    let (peak_vram_mb, vram_origin) = extract_vram(digest, gpu_vram, vram_alloc);
    if vram_origin == Some(VramOrigin::HostMetal) {
        has_host_lens = true;
    }

    // Hotspots normalized per slow frame (or whole-run for non-rendering workloads).
    let hotspots = extract_hotspots(frame_profile, digest, spikes);

    // Program identity.
    let program = extract_program(obj, digest, events);

    let status_incomplete =
        lens_status.and_then(|s| s.get("complete")).and_then(Value::as_bool) == Some(false);

    Ok(RunRecord {
        label,
        program,
        depth,
        has_host_lens,
        vram_origin,
        frame_p50_ms,
        frame_p95_ms,
        frame_max_ms,
        fps,
        fps_from_frame_times,
        slow_frames_per_min,
        gpu_frame_ms,
        busiest_thread_ms,
        pipeline_wait_ms,
        pipeline_build_ms,
        peak_vram_mb,
        duration_ms,
        signal,
        exit_code,
        exec_error,
        faults_total,
        fault_kinds,
        refused_pipelines,
        bound,
        hotspots,
        events_dropped,
        status_incomplete,
        guest_start_ns,
    })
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

/// Decodes `frame.times` events (base64 of unsigned LEB128 deltas in `unit_ns`).
/// Returns `(fps, active_span_seconds)` when the windows span a representative portion of the run.
fn extract_fps_from_frame_times(
    events: &[&serde_json::Map<String, Value>],
    qpc_freq: Option<u64>,
    total_frame_count: Option<u64>,
) -> Option<(f64, f64)> {
    struct Window {
        pid: u64,
        first: u64,
        from_qpc: u64,
        intervals: u64,
        sum_ns: u128,
    }

    let mut by_pid: BTreeMap<u64, Vec<Window>> = BTreeMap::new();
    for ev in events {
        let pid = ev.get("pid").and_then(Value::as_u64).unwrap_or(0);
        let first = ev.get("first").and_then(Value::as_u64).unwrap_or(0);
        let from_qpc = ev.get("from_qpc").and_then(Value::as_u64).unwrap_or(0);
        let unit_ns = ev.get("unit_ns").and_then(Value::as_u64).filter(|&u| u > 0)?;
        let deltas_b64 = ev.get("deltas").and_then(Value::as_str)?;
        let raw = decode_base64_bounded(deltas_b64)?;
        let deltas = decode_uleb128_list(&raw)?;
        if deltas.is_empty() {
            continue;
        }
        let mut sum_ns: u128 = 0;
        for d in &deltas {
            sum_ns = sum_ns.checked_add(u128::from(*d).checked_mul(u128::from(unit_ns))?)?;
        }
        if sum_ns == 0 {
            continue;
        }
        by_pid.entry(pid).or_default().push(Window {
            pid,
            first,
            from_qpc,
            intervals: deltas.len() as u64,
            sum_ns,
        });
    }

    // Pick the PID with the largest total frame span (or most intervals).
    let (_, mut windows) = by_pid.into_iter().max_by_key(|(_, ws)| {
        let min_f = ws.iter().map(|w| w.first).min().unwrap_or(0);
        let max_f = ws.iter().map(|w| w.first.saturating_add(w.intervals)).max().unwrap_or(0);
        let total_i: u64 = ws.iter().map(|w| w.intervals).sum();
        (max_f.saturating_sub(min_f), total_i, ws[0].pid)
    })?;
    if windows.is_empty() {
        return None;
    }
    windows.sort_by_key(|w| (w.first, w.from_qpc));

    // If a single window covers the whole run (or >= 50% of reported frames), use its exact delta sum.
    let first_w = &windows[0];
    let last_w = windows.last()?;
    let span_frames = last_w.first.saturating_add(last_w.intervals).saturating_sub(first_w.first);

    // Reject a small biased window (e.g., only around a stall) when we know there were far more frames.
    if let Some(total) = total_frame_count
        && total >= 10
        && (span_frames as f64) < (total as f64) * 0.5
    {
        return None;
    }

    if windows.len() == 1 {
        let span_s = first_w.sum_ns as f64 / 1e9;
        if span_s > 0.0 && first_w.intervals > 0 {
            return Some((first_w.intervals as f64 / span_s, span_s));
        }
        return None;
    }

    // Multiple windows: use QPC span from earliest window start to latest window end when QPC is available.
    if let Some(freq) = qpc_freq
        && last_w.from_qpc >= first_w.from_qpc
        && span_frames > 0
    {
        let start_s = first_w.from_qpc as f64 / freq as f64;
        let end_s = (last_w.from_qpc as f64 / freq as f64) + (last_w.sum_ns as f64 / 1e9);
        let span_s = end_s - start_s;
        if span_s.is_finite() && span_s > 0.0 {
            return Some((span_frames as f64 / span_s, span_s));
        }
    }

    // Fallback when multiple windows are contiguous without QPC frequency.
    let total_intervals: u64 = windows.iter().map(|w| w.intervals).sum();
    let total_ns: u128 = windows.iter().map(|w| w.sum_ns).sum();
    if total_intervals == span_frames && total_ns > 0 {
        let span_s = total_ns as f64 / 1e9;
        return Some((total_intervals as f64 / span_s, span_s));
    }
    None
}

/// Extracts FPS and span from deep-mode `frame.way` events when `frame.times` is absent.
fn extract_fps_from_frame_way(
    events: &[&serde_json::Map<String, Value>],
    qpc_freq: Option<u64>,
    total_frame_count: Option<u64>,
) -> Option<(f64, f64)> {
    let freq = qpc_freq? as f64;
    let mut points: Vec<(u64, u64)> = Vec::new(); // (frame_index, present_start_qpc)

    for ev in events {
        if let (Some(frames), Some(qpcs)) =
            (ev.get("frame").and_then(Value::as_array), ev.get("present_start_qpc").and_then(Value::as_array))
        {
            for (f_val, q_val) in frames.iter().zip(qpcs.iter()) {
                if let (Some(fi), Some(q)) = (f_val.as_u64(), q_val.as_u64()) {
                    points.push((fi, q));
                }
            }
        } else if let Some(rows) = ev.get("rows").and_then(Value::as_array) {
            for row in rows {
                if let (Some(fi), Some(q)) = (
                    row.get("frame").and_then(Value::as_u64),
                    row.get("present_start_qpc").and_then(Value::as_u64),
                ) {
                    points.push((fi, q));
                }
            }
        }
    }
    if points.len() < 2 {
        return None;
    }
    points.sort_by_key(|&(fi, q)| (fi, q));
    let (f0, q0) = points[0];
    let (f1, q1) = *points.last()?;
    if q1 <= q0 || f1 <= f0 {
        return None;
    }
    let span_frames = f1 - f0;
    if let Some(total) = total_frame_count
        && total >= 10
        && (span_frames as f64) < (total as f64) * 0.5
    {
        return None;
    }
    let span_s = (q1 - q0) as f64 / freq;
    if span_s.is_finite() && span_s > 0.0 { Some((span_frames as f64 / span_s, span_s)) } else { None }
}

fn decode_base64_bounded(text: &str) -> Option<Vec<u8>> {
    // Base64 expands 3 bytes to 4 chars; cap encoded length before decoding.
    if text.len() > (MAX_FRAME_TIMES_BYTES * 4) / 3 + 8 {
        return None;
    }
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(text)
        .or_else(|_| base64::engine::general_purpose::STANDARD_NO_PAD.decode(text))
        .ok()?;
    (decoded.len() <= MAX_FRAME_TIMES_BYTES).then_some(decoded)
}

pub(crate) fn decode_uleb128_list(bytes: &[u8]) -> Option<Vec<u64>> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if out.len() >= MAX_FRAME_DELTAS {
            return None;
        }
        let mut value: u64 = 0;
        let mut shift: u32 = 0;
        loop {
            let byte = *bytes.get(i)?;
            i += 1;
            if shift == 63 && byte > 1 {
                return None;
            }
            value |= u64::from(byte & 0x7f) << shift;
            if (byte & 0x80) == 0 {
                break;
            }
            shift += 7;
            if shift >= 64 {
                return None;
            }
        }
        out.push(value);
    }
    Some(out)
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
        // Frames exist but 0 slow frames -> no slow-frame hotspots.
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
    // 1. Explicit `proc` on events or inside event threads.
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
    // 2. `lens_digest.own_frame` if it names an `.exe` module.
    if let Some(own) = digest.and_then(|d| d.get("own_frame")).and_then(Value::as_str)
        && let Some(exe) = exe_module_from_frame(own)
    {
        return Some(exe.to_owned());
    }
    // 3. First `.exe` module in `frame.profile` or `lens_digest` hotspots.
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
