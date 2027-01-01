// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Decoding `frame.times` and `frame.way` events for active-frame FPS and interval slow-frame rate.
//!
//! Uses `guesthouse_lens_capture::frame_times::FrameTimes` directly so base64, LEB128, present
//! count (`deltas.len() == count - 1`), and 1-based frame indexing (`first >= 1`) follow the exact
//! same validation rules as the guest producer and Mac join.

use guesthouse_lens_capture::frame_times::FrameTimes;
use serde_json::Value;
use std::collections::{BTreeMap, HashSet};

/// Caps matching `shared/lens-join/src/guest_events.rs` and `way_decode.rs`.
const MAX_FRAME_TIMES_EVENTS: usize = 16;
const MAX_TOTAL_FRAMES: usize = 65_536;
const MAX_UNIT_NS: u64 = 1_000_000_000;
const MAX_FRAME_DUR_NS: u64 = 3_600_000_000_000;
const MAX_FRAME_WAY_EVENTS: usize = 64;
const MAX_FRAME_WAY_ROWS_PER_EVENT: usize = 2048;
const MAX_TOTAL_FRAME_WAY_ROWS: usize = 16_384;

/// Minimum fraction of reported `frames.count` that `frame.times`/`frame.way` must span to serve
/// as a representative active-frame denominator.
const MIN_FULL_COVERAGE_FRAC: f64 = 0.95;

/// Optional command clock bounds from `clock_sync`.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct ClockWindow {
    pub qpc_freq: Option<u64>,
    pub qpc_start: Option<u64>,
    pub qpc_end: Option<u64>,
}

/// Extracted full-coverage active frame timing from `frame.times` or `frame.way`.
#[derive(Debug, Clone, Default)]
pub(crate) struct FrameTimingResult {
    pub fps: Option<f64>,
    pub span_s: Option<f64>,
    /// Slow frames counted directly from contiguous decoded `frame.times` intervals when
    /// `slow_frame_ms` is present. Never derived from whole-run `spikes`.
    pub interval_slow_count: Option<u64>,
    /// Exact summed duration (seconds) of the contiguous intervals in which `interval_slow_count`
    /// was counted.
    pub interval_slow_span_s: Option<f64>,
    pub rejected_reason: Option<String>,
}

pub(crate) fn extract_frame_timing(
    frame_times_events: &[&serde_json::Map<String, Value>],
    frame_way_events: &[(&serde_json::Map<String, Value>, Option<u64>)],
    clock: ClockWindow,
    total_frame_count: Option<u64>,
    slow_frame_ms: Option<f64>,
) -> FrameTimingResult {
    let mut first_reason: Option<String> = None;

    if !frame_times_events.is_empty() {
        match extract_from_frame_times(frame_times_events, clock, total_frame_count, slow_frame_ms) {
            Ok(res) => return res,
            Err(reason) => first_reason = Some(reason),
        }
    }

    if !frame_way_events.is_empty() {
        match extract_from_frame_way(frame_way_events, clock, total_frame_count) {
            Ok((fps, span_s)) => {
                return FrameTimingResult {
                    fps: Some(fps),
                    span_s: Some(span_s),
                    interval_slow_count: None,
                    interval_slow_span_s: None,
                    rejected_reason: None,
                };
            }
            Err(reason) => {
                if first_reason.is_none() {
                    first_reason = Some(reason);
                }
            }
        }
    }

    FrameTimingResult { rejected_reason: first_reason, ..FrameTimingResult::default() }
}

fn check_span_bounds(span_frames: u64, total_frame_count: Option<u64>, label: &str) -> Result<(), String> {
    if let Some(total) = total_frame_count
        && total > 0
    {
        if (span_frames as f64) < (total as f64) * MIN_FULL_COVERAGE_FRAC {
            return Err(format!("{label} covers only {span_frames} of {total} frames"));
        }
        if span_frames > total.saturating_add(2) && (span_frames as f64) > (total as f64) * 1.05 {
            return Err(format!("{label} spans {span_frames} frames vs reported {total}"));
        }
    }
    Ok(())
}

/// Decodes `frame.times` events using [`FrameTimes::offsets_ns`] with strict Mac-join rules:
/// `pid > 0`, `first >= 1`, `count >= 2` (present count = `deltas.len() + 1`), bounded `unit_ns`
/// and per-frame duration, canonical base64 + ULEB128, and all intervals within `clock_sync`.
fn extract_from_frame_times(
    events: &[&serde_json::Map<String, Value>],
    clock: ClockWindow,
    total_frame_count: Option<u64>,
    slow_frame_ms: Option<f64>,
) -> Result<FrameTimingResult, String> {
    struct Window {
        pid: u32,
        first: u64,
        from_qpc: u64,
        intervals: u64,
        sum_ns: u64,
        slow_count: Option<u64>,
    }

    if let (Some(qs), Some(qe)) = (clock.qpc_start, clock.qpc_end)
        && qe <= qs
    {
        return Err("clock_sync has qpc_end <= qpc_start".into());
    }

    let slow_thresh_ns: Option<f64> =
        slow_frame_ms.filter(|ms| ms.is_finite() && *ms > 0.0).map(|ms| ms * 1_000_000.0);

    let mut by_pid: BTreeMap<u32, Vec<Window>> = BTreeMap::new();
    let mut last_err: Option<String> = None;
    let mut total_decoded_frames = 0usize;

    for ev in events.iter().take(MAX_FRAME_TIMES_EVENTS) {
        if total_decoded_frames >= MAX_TOTAL_FRAMES {
            last_err = Some("frame.times exceeds total frame cap".into());
            break;
        }
        let Some(pid) =
            ev.get("pid").and_then(Value::as_u64).and_then(|p| u32::try_from(p).ok()).filter(|&p| p > 0)
        else {
            last_err = Some("frame.times has missing or zero pid".into());
            continue;
        };
        let Some(from_qpc) = ev.get("from_qpc").and_then(Value::as_u64) else {
            last_err = Some("frame.times is missing from_qpc".into());
            continue;
        };
        let Some(first) = ev.get("first").and_then(Value::as_u64).filter(|&f| f >= 1) else {
            last_err = Some("frame.times requires 1-based first >= 1".into());
            continue;
        };
        let Some(count) = ev.get("count").and_then(Value::as_u64).filter(|&c| c >= 2) else {
            last_err = Some("frame.times requires present count >= 2".into());
            continue;
        };
        let Some(unit_ns) =
            ev.get("unit_ns").and_then(Value::as_u64).filter(|&u| (1..=MAX_UNIT_NS).contains(&u))
        else {
            last_err = Some("frame.times has invalid unit_ns".into());
            continue;
        };
        let Some(deltas_b64) = ev.get("deltas").and_then(Value::as_str) else {
            last_err = Some("frame.times is missing deltas".into());
            continue;
        };

        let ft = FrameTimes { pid, from_qpc, first, count, unit_ns, deltas: deltas_b64.to_owned() };
        let Some(offsets) = ft.offsets_ns() else {
            last_err = Some("frame.times failed canonical decode or count != deltas + 1".into());
            continue;
        };
        let intervals_usize = offsets.len().saturating_sub(1);
        if intervals_usize == 0
            || total_decoded_frames.saturating_add(intervals_usize) > MAX_TOTAL_FRAMES
            || first.checked_add(intervals_usize as u64).is_none()
        {
            last_err = Some("frame.times interval count out of bounds".into());
            continue;
        }

        let mut dur_out_of_range = false;
        let mut slow_count = 0u64;
        for pair in offsets.windows(2) {
            let dur_ns = pair[1].saturating_sub(pair[0]);
            if dur_ns > MAX_FRAME_DUR_NS {
                dur_out_of_range = true;
                break;
            }
            if let Some(thresh) = slow_thresh_ns
                && (dur_ns as f64) > thresh
            {
                slow_count = slow_count.saturating_add(1);
            }
        }
        if dur_out_of_range {
            last_err = Some("frame.times contains a frame duration exceeding 1 hour".into());
            continue;
        }

        let sum_ns = *offsets.last().unwrap_or(&0);
        if sum_ns == 0 {
            last_err = Some("frame.times window duration is zero".into());
            continue;
        }

        if let (Some(qs), Some(qe)) = (clock.qpc_start, clock.qpc_end) {
            if from_qpc < qs || from_qpc > qe {
                last_err = Some("frame.times starts outside command clock_sync window".into());
                continue;
            }
            if let Some(freq) = clock.qpc_freq {
                let rem_ticks = u128::from(qe - from_qpc);
                let span_scaled = u128::from(sum_ns).saturating_mul(u128::from(freq));
                // Allow at most 1 unit (capped at 100 us) for integer offset rounding in `frame.times`.
                let slack_ns = unit_ns.min(100_000);
                let rem_scaled = rem_ticks
                    .saturating_mul(1_000_000_000u128)
                    .saturating_add(u128::from(slack_ns).saturating_mul(u128::from(freq)));
                if span_scaled > rem_scaled {
                    last_err = Some("frame.times extends past command clock_sync end".into());
                    continue;
                }
            }
        }

        total_decoded_frames = total_decoded_frames.saturating_add(intervals_usize);
        by_pid.entry(pid).or_default().push(Window {
            pid,
            first,
            from_qpc,
            intervals: intervals_usize as u64,
            sum_ns,
            slow_count: slow_thresh_ns.map(|_| slow_count),
        });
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

    for pair in windows.windows(2) {
        let prev_end = pair[0].first.saturating_add(pair[0].intervals);
        if pair[1].first < prev_end {
            return Err("frame.times windows overlap".into());
        }
        if pair[1].from_qpc < pair[0].from_qpc {
            return Err("frame.times window timestamps moved backwards".into());
        }
    }

    let first_w = &windows[0];
    let last_w = windows.last().ok_or_else(|| "frame.times had no windows".to_owned())?;
    let span_frames = last_w.first.saturating_add(last_w.intervals).saturating_sub(first_w.first);
    if span_frames == 0 {
        return Err("frame.times spans zero frames".into());
    }
    check_span_bounds(span_frames, total_frame_count, "frame.times")?;

    let contiguous = windows.windows(2).all(|p| p[1].first == p[0].first.saturating_add(p[0].intervals));

    if contiguous {
        let total_intervals = windows
            .iter()
            .try_fold(0u64, |acc, w| acc.checked_add(w.intervals))
            .ok_or_else(|| "frame.times interval count overflow".to_owned())?;
        let total_ns = windows
            .iter()
            .try_fold(0u128, |acc, w| acc.checked_add(u128::from(w.sum_ns)))
            .ok_or_else(|| "frame.times nanosecond sum overflow".to_owned())?;
        if total_intervals == span_frames && total_ns > 0 {
            let span_s = total_ns as f64 / 1e9;
            if span_s.is_finite() && span_s > 0.0 {
                let interval_slow_count = if windows.iter().all(|w| w.slow_count.is_some()) {
                    Some(windows.iter().fold(0u64, |acc, w| acc.saturating_add(w.slow_count.unwrap_or(0))))
                } else {
                    None
                };
                let interval_slow_span_s = interval_slow_count.map(|_| span_s);
                return Ok(FrameTimingResult {
                    fps: Some(total_intervals as f64 / span_s),
                    span_s: Some(span_s),
                    interval_slow_count,
                    interval_slow_span_s,
                    rejected_reason: None,
                });
            }
        }
        return Err("frame.times contiguous span is not positive".into());
    }

    // Multiple non-contiguous windows: compute FPS across the full QPC span, but do NOT count
    // slow frames from partial windows because gaps make the interval subset unrepresentative.
    if let Some(freq) = clock.qpc_freq
        && last_w.from_qpc >= first_w.from_qpc
    {
        let start_to_last_s = (last_w.from_qpc - first_w.from_qpc) as f64 / freq as f64;
        let span_s = start_to_last_s + (last_w.sum_ns as f64 / 1e9);
        if span_s.is_finite() && span_s > 0.0 {
            return Ok(FrameTimingResult {
                fps: Some(span_frames as f64 / span_s),
                span_s: Some(span_s),
                interval_slow_count: None,
                interval_slow_span_s: None,
                rejected_reason: None,
            });
        }
    }

    Err("frame.times windows are not contiguous and lack usable QPC timestamps".into())
}

/// Extracts FPS and span from deep-mode `frame.way` events when `frame.times` is absent.
/// Enforces 1-based frame numbers, non-zero PID, command clock bounds, and both lower and upper
/// bounds against reported `frames.count`.
fn extract_from_frame_way(
    events: &[(&serde_json::Map<String, Value>, Option<u64>)],
    clock: ClockWindow,
    total_frame_count: Option<u64>,
) -> Result<(f64, f64), String> {
    let freq = clock.qpc_freq.ok_or_else(|| "frame.way lacks qpc_freq in clock_sync".to_owned())? as f64;
    if let (Some(qs), Some(qe)) = (clock.qpc_start, clock.qpc_end)
        && qe <= qs
    {
        return Err("clock_sync has qpc_end <= qpc_start".into());
    }

    let mut by_pid: BTreeMap<u32, Vec<(u64, u64)>> = BTreeMap::new();
    let mut seen: HashSet<(u32, u64)> = HashSet::new();
    let mut total_rows = 0usize;
    let mut saw_rejected_row = false;

    let mut push_row = |pid_opt: Option<u64>,
                        frame_opt: Option<u64>,
                        start_opt: Option<u64>,
                        end_opt: Option<u64>|
     -> bool {
        if total_rows >= MAX_TOTAL_FRAME_WAY_ROWS {
            return false;
        }
        let Some(pid) = pid_opt.and_then(|p| u32::try_from(p).ok()).filter(|&p| p > 0) else {
            saw_rejected_row = true;
            return true;
        };
        let Some(fi) = frame_opt.filter(|&f| f >= 1) else {
            saw_rejected_row = true;
            return true;
        };
        let Some(q_start) = start_opt else {
            saw_rejected_row = true;
            return true;
        };
        if let Some(q_end) = end_opt
            && q_end > 0
            && q_end < q_start
        {
            saw_rejected_row = true;
            return true;
        }
        if let (Some(qs), Some(qe)) = (clock.qpc_start, clock.qpc_end) {
            if q_start < qs || q_start > qe {
                saw_rejected_row = true;
                return true;
            }
            if let Some(q_end) = end_opt
                && q_end > 0
                && q_end > qe
            {
                saw_rejected_row = true;
                return true;
            }
        }
        if seen.insert((pid, fi)) {
            by_pid.entry(pid).or_default().push((fi, q_start));
            total_rows = total_rows.saturating_add(1);
        }
        total_rows < MAX_TOTAL_FRAME_WAY_ROWS
    };

    'events: for &(ev, outer_pid) in events.iter().take(MAX_FRAME_WAY_EVENTS) {
        let event_pid = ev.get("pid").and_then(Value::as_u64).or(outer_pid);
        if let (Some(frames), Some(qpcs)) =
            (ev.get("frame").and_then(Value::as_array), ev.get("present_start_qpc").and_then(Value::as_array))
        {
            let pids = ev.get("pid").and_then(Value::as_array);
            let ends = ev.get("present_end_qpc").and_then(Value::as_array);
            let len = frames.len().min(qpcs.len()).min(MAX_FRAME_WAY_ROWS_PER_EVENT);
            for idx in 0..len {
                let pid_opt = pids.and_then(|arr| arr.get(idx)).and_then(Value::as_u64).or(event_pid);
                let end_opt = ends.and_then(|arr| arr.get(idx)).and_then(Value::as_u64);
                if !push_row(pid_opt, frames[idx].as_u64(), qpcs[idx].as_u64(), end_opt) {
                    break 'events;
                }
            }
        } else if let Some(rows) = ev.get("rows").and_then(Value::as_array) {
            for row in rows.iter().take(MAX_FRAME_WAY_ROWS_PER_EVENT) {
                if let Some(arr) = row.as_array() {
                    // Tuple layout: [pid, frame, present_start_qpc, present_end_qpc, ...]
                    if arr.len() >= 3 {
                        let end_opt = arr.get(3).and_then(Value::as_u64);
                        if !push_row(arr[0].as_u64(), arr[1].as_u64(), arr[2].as_u64(), end_opt) {
                            break 'events;
                        }
                    }
                } else if let Some(obj) = row.as_object() {
                    let pid_opt = obj.get("pid").and_then(Value::as_u64).or(event_pid);
                    if !push_row(
                        pid_opt,
                        obj.get("frame").and_then(Value::as_u64),
                        obj.get("present_start_qpc").and_then(Value::as_u64),
                        obj.get("present_end_qpc").and_then(Value::as_u64),
                    ) {
                        break 'events;
                    }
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
        return Err(if saw_rejected_row {
            "frame.way rows failed validation (pid, 1-based frame, or command clock window)".into()
        } else {
            "frame.way has fewer than 2 timestamps for any single process".into()
        });
    };

    points.sort_by_key(|&(fi, q)| (fi, q));
    if !points.windows(2).all(|p| p[1].1 >= p[0].1) {
        return Err("frame.way timestamps moved backwards".into());
    }
    let (f0, q0) = points[0];
    let (f1, q1) = *points.last().ok_or_else(|| "frame.way has no endpoints".to_owned())?;
    if q1 <= q0 || f1 <= f0 {
        return Err("frame.way timestamps do not advance".into());
    }
    let span_frames = f1 - f0;
    check_span_bounds(span_frames, total_frame_count, "frame.way")?;

    let span_s = (q1 - q0) as f64 / freq;
    if span_s.is_finite() && span_s > 0.0 {
        Ok((span_frames as f64 / span_s, span_s))
    } else {
        Err("frame.way span is not positive".into())
    }
}
