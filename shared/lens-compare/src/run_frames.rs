// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Decoding `frame.times` and `frame.way` events for active-frame FPS and timing span.

use base64::Engine;
use serde_json::Value;
use std::collections::BTreeMap;

/// Upper bound on decoded LEB128 byte length per `frame.times` event (64 KiB).
const MAX_FRAME_TIMES_BYTES: usize = 64 * 1024;
/// Upper bound on decoded frame deltas per `frame.times` event.
const MAX_FRAME_DELTAS: usize = 1_000_000;
/// Minimum fraction of reported `frames.count` that `frame.times`/`frame.way` must span to serve
/// as a representative active-frame denominator for whole-run FPS and slow-frame rate.
const MIN_FULL_COVERAGE_FRAC: f64 = 0.95;

/// Extracted full-coverage active frame timing from `frame.times` or `frame.way`.
#[derive(Debug, Clone, Default)]
pub(crate) struct FrameTimingResult {
    pub fps: Option<f64>,
    pub span_s: Option<f64>,
    pub rejected_reason: Option<String>,
}

pub(crate) fn extract_frame_timing(
    frame_times_events: &[&serde_json::Map<String, Value>],
    frame_way_events: &[&serde_json::Map<String, Value>],
    qpc_freq: Option<u64>,
    total_frame_count: Option<u64>,
) -> FrameTimingResult {
    let mut first_reason: Option<String> = None;

    if !frame_times_events.is_empty() {
        match extract_fps_from_frame_times(frame_times_events, qpc_freq, total_frame_count) {
            Ok((fps, span_s)) => {
                return FrameTimingResult { fps: Some(fps), span_s: Some(span_s), rejected_reason: None };
            }
            Err(reason) => first_reason = Some(reason),
        }
    }

    if !frame_way_events.is_empty() {
        match extract_fps_from_frame_way(frame_way_events, qpc_freq, total_frame_count) {
            Ok((fps, span_s)) => {
                return FrameTimingResult { fps: Some(fps), span_s: Some(span_s), rejected_reason: None };
            }
            Err(reason) => {
                if first_reason.is_none() {
                    first_reason = Some(reason);
                }
            }
        }
    }

    FrameTimingResult { fps: None, span_s: None, rejected_reason: first_reason }
}

/// Decodes `frame.times` events (base64 of unsigned LEB128 deltas in `unit_ns`).
/// Returns `(fps, active_span_seconds)` when the windows span at least 95% of the run's frames.
fn extract_fps_from_frame_times(
    events: &[&serde_json::Map<String, Value>],
    qpc_freq: Option<u64>,
    total_frame_count: Option<u64>,
) -> Result<(f64, f64), String> {
    struct Window {
        pid: u64,
        first: u64,
        from_qpc: u64,
        intervals: u64,
        sum_ns: u128,
    }

    let mut by_pid: BTreeMap<u64, Vec<Window>> = BTreeMap::new();
    let mut last_err: Option<String> = None;

    for ev in events {
        let pid = ev.get("pid").and_then(Value::as_u64).unwrap_or(0);
        let first = ev.get("first").and_then(Value::as_u64).unwrap_or(0);
        let from_qpc = ev.get("from_qpc").and_then(Value::as_u64).unwrap_or(0);
        let Some(unit_ns) = ev.get("unit_ns").and_then(Value::as_u64).filter(|&u| u > 0) else {
            last_err = Some("frame.times has invalid unit_ns".into());
            continue;
        };
        let Some(deltas_b64) = ev.get("deltas").and_then(Value::as_str) else {
            last_err = Some("frame.times is missing deltas".into());
            continue;
        };
        let Some(raw) = decode_base64_bounded(deltas_b64) else {
            last_err = Some("frame.times has invalid or oversized base64 deltas".into());
            continue;
        };
        let Some(deltas) = decode_uleb128_list(&raw) else {
            last_err = Some("frame.times has malformed ULEB128 deltas".into());
            continue;
        };
        let intervals = deltas.len() as u64;
        if let Some(count_val) = ev.get("count") {
            let Some(declared) = count_val.as_u64() else {
                last_err = Some("frame.times has non-integer count".into());
                continue;
            };
            // `count` is either the present count (`intervals + 1`) or the interval count (`intervals`).
            if declared != intervals && declared != intervals.saturating_add(1) {
                last_err = Some(format!(
                    "frame.times count ({declared}) does not match decoded deltas ({intervals})"
                ));
                continue;
            }
        }
        if deltas.is_empty() {
            continue;
        }
        let mut sum_ns: u128 = 0;
        let mut overflowed = false;
        for &d in &deltas {
            let Some(prod) = u128::from(d).checked_mul(u128::from(unit_ns)) else {
                overflowed = true;
                break;
            };
            let Some(next) = sum_ns.checked_add(prod) else {
                overflowed = true;
                break;
            };
            sum_ns = next;
        }
        if overflowed || sum_ns == 0 {
            last_err = Some("frame.times delta sum overflowed or was zero".into());
            continue;
        }
        by_pid.entry(pid).or_default().push(Window { pid, first, from_qpc, intervals, sum_ns });
    }

    // Pick the PID with the largest frame span (breaking ties by saturating total intervals).
    let Some((_, mut windows)) = by_pid.into_iter().max_by_key(|(_, ws)| {
        let min_f = ws.iter().map(|w| w.first).min().unwrap_or(0);
        let max_f = ws.iter().map(|w| w.first.saturating_add(w.intervals)).max().unwrap_or(0);
        let total_i = ws.iter().fold(0u64, |acc, w| acc.saturating_add(w.intervals));
        (max_f.saturating_sub(min_f), total_i, ws[0].pid)
    }) else {
        return Err(last_err.unwrap_or_else(|| "frame.times had no usable intervals".into()));
    };
    if windows.is_empty() {
        return Err("frame.times had no usable intervals".into());
    }
    windows.sort_by_key(|w| (w.first, w.from_qpc));

    let first_w = &windows[0];
    let last_w = windows.last().ok_or_else(|| "frame.times had no windows".to_owned())?;
    let span_frames = last_w.first.saturating_add(last_w.intervals).saturating_sub(first_w.first);
    if span_frames == 0 {
        return Err("frame.times spans zero frames".into());
    }

    if let Some(total) = total_frame_count
        && total > 0
    {
        if (span_frames as f64) < (total as f64) * MIN_FULL_COVERAGE_FRAC {
            return Err(format!("frame.times covers only {span_frames} of {total} frames"));
        }
        if span_frames > total.saturating_add(2) && (span_frames as f64) > (total as f64) * 1.05 {
            return Err(format!("frame.times spans {span_frames} frames vs reported {total}"));
        }
    }

    if windows.len() == 1 {
        let span_s = first_w.sum_ns as f64 / 1e9;
        if span_s.is_finite() && span_s > 0.0 && first_w.intervals > 0 {
            return Ok((first_w.intervals as f64 / span_s, span_s));
        }
        return Err("frame.times single window span is not positive".into());
    }

    // Multiple windows: use QPC span from earliest window start to latest window end when available.
    if let Some(freq) = qpc_freq
        && last_w.from_qpc >= first_w.from_qpc
    {
        let start_to_last_s = (last_w.from_qpc - first_w.from_qpc) as f64 / freq as f64;
        let span_s = start_to_last_s + (last_w.sum_ns as f64 / 1e9);
        if span_s.is_finite() && span_s > 0.0 {
            return Ok((span_frames as f64 / span_s, span_s));
        }
    }

    // Contiguous windows without QPC frequency: accumulate with checked arithmetic.
    let total_intervals = windows
        .iter()
        .try_fold(0u64, |acc, w| acc.checked_add(w.intervals))
        .ok_or_else(|| "frame.times interval count overflow".to_owned())?;
    let total_ns = windows
        .iter()
        .try_fold(0u128, |acc, w| acc.checked_add(w.sum_ns))
        .ok_or_else(|| "frame.times nanosecond sum overflow".to_owned())?;
    if total_intervals == span_frames && total_ns > 0 {
        let span_s = total_ns as f64 / 1e9;
        if span_s.is_finite() && span_s > 0.0 {
            return Ok((total_intervals as f64 / span_s, span_s));
        }
    }

    Err("frame.times windows are not contiguous and lack usable QPC timestamps".into())
}

/// Extracts FPS and span from deep-mode `frame.way` events when `frame.times` is absent.
/// Strictly groups points by PID so two processes are never merged into one timeline.
fn extract_fps_from_frame_way(
    events: &[&serde_json::Map<String, Value>],
    qpc_freq: Option<u64>,
    total_frame_count: Option<u64>,
) -> Result<(f64, f64), String> {
    let freq = qpc_freq.ok_or_else(|| "frame.way lacks qpc_freq in clock_sync".to_owned())? as f64;
    let mut by_pid: BTreeMap<u64, Vec<(u64, u64)>> = BTreeMap::new();

    for ev in events {
        let event_pid = ev.get("pid").and_then(Value::as_u64).unwrap_or(0);
        if let (Some(frames), Some(qpcs)) =
            (ev.get("frame").and_then(Value::as_array), ev.get("present_start_qpc").and_then(Value::as_array))
        {
            let pids = ev.get("pid").and_then(Value::as_array);
            for (idx, (f_val, q_val)) in frames.iter().zip(qpcs.iter()).enumerate() {
                if let (Some(fi), Some(q)) = (f_val.as_u64(), q_val.as_u64()) {
                    let pid = pids.and_then(|arr| arr.get(idx)).and_then(Value::as_u64).unwrap_or(event_pid);
                    by_pid.entry(pid).or_default().push((fi, q));
                }
            }
        } else if let Some(rows) = ev.get("rows").and_then(Value::as_array) {
            for row in rows {
                if let Some(arr) = row.as_array() {
                    // Tuple layout: [pid, frame, present_start_qpc, present_end_qpc, ...]
                    if arr.len() >= 3
                        && let (Some(pid), Some(fi), Some(q)) =
                            (arr[0].as_u64(), arr[1].as_u64(), arr[2].as_u64())
                    {
                        by_pid.entry(pid).or_default().push((fi, q));
                    }
                } else if let Some(obj) = row.as_object()
                    && let (Some(fi), Some(q)) = (
                        obj.get("frame").and_then(Value::as_u64),
                        obj.get("present_start_qpc").and_then(Value::as_u64),
                    )
                {
                    let pid = obj.get("pid").and_then(Value::as_u64).unwrap_or(event_pid);
                    by_pid.entry(pid).or_default().push((fi, q));
                }
            }
        }
    }

    let Some((_, mut points)) =
        by_pid.into_iter().filter(|(_, pts)| pts.len() >= 2).max_by_key(|(pid, pts)| {
            let min_f = pts.iter().map(|&(f, _)| f).min().unwrap_or(0);
            let max_f = pts.iter().map(|&(f, _)| f).max().unwrap_or(0);
            (max_f.saturating_sub(min_f), pts.len(), *pid)
        })
    else {
        return Err("frame.way has fewer than 2 timestamps for any single process".into());
    };

    points.sort_by_key(|&(fi, q)| (fi, q));
    let (f0, q0) = points[0];
    let (f1, q1) = *points.last().ok_or_else(|| "frame.way has no endpoints".to_owned())?;
    if q1 <= q0 || f1 <= f0 {
        return Err("frame.way timestamps do not advance".into());
    }
    let span_frames = f1 - f0;
    if let Some(total) = total_frame_count
        && total > 0
        && (span_frames as f64) < (total as f64) * MIN_FULL_COVERAGE_FRAC
    {
        return Err(format!("frame.way covers only {span_frames} of {total} frames"));
    }
    let span_s = (q1 - q0) as f64 / freq;
    if span_s.is_finite() && span_s > 0.0 {
        Ok((span_frames as f64 / span_s, span_s))
    } else {
        Err("frame.way span is not positive".into())
    }
}

fn decode_base64_bounded(text: &str) -> Option<Vec<u8>> {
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
