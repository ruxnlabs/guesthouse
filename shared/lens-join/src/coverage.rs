// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Coverage, row-loss, and command-window overlap helpers for `lens-join`.

use crate::guest_events::GuestFrame;
use crate::intervals::{merge_intervals, subtract_intervals, union_in_windows};
use crate::{MAX_GPU_INTERVAL_NS, MIN_VERDICT_COVERAGE_PCT};
use guesthouse_lens_l0::{
    ClockLine, KOSM_HOST_LENS_COMMIT, KOSM_HOST_LENS_PART, KOSM_HOST_LENS_PASS, KOSM_HOST_LENS_PIPE,
    KOSM_HOST_LENS_START_ESTIMATED, KosmLensRow, ParsedGpuRing,
};
use std::collections::{BTreeMap, HashMap};

type QueueKey = (u32, u32, u16, u16, u32);

/// One `COMMIT` or `PART` row overlapping the command window that lacked a valid GPU interval
/// (`t[3]` / `t[4]`), even after valid-submit start estimation.
#[derive(Debug, Clone, Copy)]
pub(crate) struct UnstampedCommit {
    /// When `t[3] == 0 && t[4] > 0` without a valid submit (`t[2] == 0`), the unknown GPU work
    /// could span `[prev_end_on_queue_or_cmd_start, t[4])`.
    pub end_only_span: Option<(u64, u64)>,
    /// Earliest/latest non-zero host timestamps (`t[0..=2]`) when neither GPU start nor end exists.
    pub ts_range: Option<(u64, u64)>,
}

/// Estimates missing GPU start timestamps (`t[3] == 0 && t[4] > 0`) ONLY when a valid submit
/// timestamp (`t[2] > 0`) is present, using the previous completed submission's end on the same
/// `(epoch, pid, ctx, queue, open_serial)` in `(commit_no, part_ord)` submission order (never
/// borrowing a later commit's end when rows arrive out of order, and never fabricating a start
/// when `t[2] == 0`). Also returns a lookup of the latest prior GPU end for any unstamped
/// end-only row.
pub(crate) fn estimate_missing_starts(
    rows: &mut [(u32, KosmLensRow)],
) -> HashMap<QueueKey, BTreeMap<(u64, u32), u64>> {
    let mut queue_ends: HashMap<QueueKey, BTreeMap<(u64, u32), u64>> = HashMap::new();
    for &(epoch, row) in rows.iter() {
        if matches!(row.kind, KOSM_HOST_LENS_COMMIT | KOSM_HOST_LENS_PART) && row.t[4] > 0 {
            let qkey = (epoch, row.pid, row.ctx, row.queue, row.open_serial);
            let ord = submission_ord(&row);
            queue_ends
                .entry(qkey)
                .or_default()
                .entry((row.commit_no, ord))
                .and_modify(|e| *e = (*e).max(row.t[4]))
                .or_insert(row.t[4]);
        }
    }

    for &mut (epoch, ref mut row) in rows.iter_mut() {
        if matches!(row.kind, KOSM_HOST_LENS_COMMIT | KOSM_HOST_LENS_PART)
            && row.t[3] == 0
            && row.t[4] > 0
            && row.t[2] > 0
        {
            let qkey = (epoch, row.pid, row.ctx, row.queue, row.open_serial);
            let prev_end = prev_queue_end(&queue_ends, qkey, row.commit_no, submission_ord(row), row.t[4]);
            let cand = row.t[2].max(prev_end);
            let est = if is_valid_gpu_interval(cand, row.t[4]) {
                Some(cand)
            } else if is_valid_gpu_interval(row.t[2], row.t[4]) {
                Some(row.t[2])
            } else {
                None
            };
            if let Some(start) = est {
                row.t[3] = start;
                row.what |= KOSM_HOST_LENS_START_ESTIMATED;
            }
        }
    }
    queue_ends
}

fn submission_ord(row: &KosmLensRow) -> u32 {
    if row.kind == KOSM_HOST_LENS_PART { row.what & !KOSM_HOST_LENS_START_ESTIMATED } else { u32::MAX }
}

pub(crate) fn prev_queue_end(
    queue_ends: &HashMap<QueueKey, BTreeMap<(u64, u32), u64>>,
    qkey: QueueKey,
    commit_no: u64,
    part_ord: u32,
    before_end: u64,
) -> u64 {
    let Some(map) = queue_ends.get(&qkey) else {
        return 0;
    };
    map.range(..(commit_no, part_ord))
        .rev()
        .find_map(|(_, &end)| (end <= before_end).then_some(end))
        .unwrap_or(0)
}

pub(crate) fn build_unstamped_record(
    epoch: u32,
    row: &KosmLensRow,
    queue_ends: &HashMap<QueueKey, BTreeMap<(u64, u32), u64>>,
    cmd_window: Option<(u64, u64)>,
) -> UnstampedCommit {
    if row.t[3] == 0 && row.t[4] > 0 {
        let qkey = (epoch, row.pid, row.ctx, row.queue, row.open_serial);
        let prev = prev_queue_end(queue_ends, qkey, row.commit_no, submission_ord(row), row.t[4]);
        let start = if prev > 0 { prev } else { cmd_window.map_or(0, |(s, _)| s) };
        let span = (row.t[4] > start).then_some((start, row.t[4]));
        return UnstampedCommit { end_only_span: span, ts_range: Some((row.t[4], row.t[4])) };
    }
    let mut lo = u64::MAX;
    let mut hi = 0u64;
    for &t in &row.t {
        if t > 0 {
            lo = lo.min(t);
            hi = hi.max(t);
        }
    }
    let ts_range = (hi > 0).then_some((lo, hi));
    UnstampedCommit { end_only_span: None, ts_range }
}

/// Computes merged uncovered stretches caused by unstamped commits for a presenting PID, and
/// returns `(effective_coverage_windows, unstamped_count_in_frames)`.
pub(crate) fn apply_unstamped_to_coverage(
    base_coverage: &[(u64, u64)],
    unstamped: &[UnstampedCommit],
    frames: &[GuestFrame],
) -> (Vec<(u64, u64)>, u64) {
    if unstamped.is_empty() {
        return (base_coverage.to_vec(), 0);
    }
    let frames_lo = frames.first().map_or(0, |f| f.start_mach_ns);
    let frames_hi = frames.last().map_or(0, |f| f.end_mach_ns);
    let mut uncovered = Vec::new();
    let mut count_in_frames = 0u64;
    for u in unstamped {
        if let Some((s, e)) = u.end_only_span {
            if e > frames_lo && s < frames_hi {
                uncovered.push((s, e));
                count_in_frames = count_in_frames.saturating_add(1);
            }
            continue;
        }
        let Some((lo, hi)) = u.ts_range else {
            // Commit has literally zero timestamps: cannot prove which frame it fell in.
            uncovered.push((0, u64::MAX));
            count_in_frames = count_in_frames.saturating_add(1);
            continue;
        };
        if hi < frames_lo || lo > frames_hi {
            continue;
        }
        let mut matched_frame = false;
        for f in frames {
            let touches = if lo == hi {
                (f.start_mach_ns <= lo && lo < f.end_mach_ns)
                    || (lo == frames_hi && f.end_mach_ns == frames_hi)
            } else {
                f.start_mach_ns <= hi && f.end_mach_ns > lo
            };
            if touches {
                uncovered.push((f.start_mach_ns, f.end_mach_ns));
                matched_frame = true;
            }
        }
        if matched_frame {
            count_in_frames = count_in_frames.saturating_add(1);
        }
    }
    if uncovered.is_empty() {
        return (base_coverage.to_vec(), 0);
    }
    let merged_uncovered = merge_intervals(uncovered);
    (subtract_intervals(base_coverage, &merged_uncovered), count_in_frames)
}

/// Builds the merged Mac `mach_ns` stretches during which the active helper epoch(s) were
/// actively recording GPU rows.
///
/// Coverage strictly begins with the first live `ClockLine` of an active stretch and ends with
/// the last live `ClockLine` (or closing `OFF` `ClockLine`) — never before the first clock line,
/// never extended past the last clock line, and never inferred from header metadata without rows.
pub(crate) fn compute_coverage_windows(
    epoch_clocks: &BTreeMap<u32, Vec<ClockLine>>,
    active_epochs: &[u32],
) -> Vec<(u64, u64)> {
    let any_nonzero_depth = epoch_clocks.values().flatten().any(|c| c.depth != 0);

    let epochs_to_check: Vec<u32> = if active_epochs.is_empty() {
        epoch_clocks.keys().copied().collect()
    } else {
        active_epochs.to_vec()
    };

    let mut raw = Vec::new();
    for epoch in epochs_to_check {
        let Some(lines) = epoch_clocks.get(&epoch) else {
            continue;
        };
        let mut sorted: Vec<ClockLine> = lines.iter().copied().filter(|c| c.mach_ns > 0).collect();
        sorted.sort_by_key(|c| c.mach_ns);
        if sorted.is_empty() {
            continue;
        }
        let mut active_start: Option<u64> = None;
        let mut last_active = 0u64;
        for c in &sorted {
            let is_active = !any_nonzero_depth || c.depth != 0;
            if is_active {
                if active_start.is_none() {
                    active_start = Some(c.mach_ns);
                }
                last_active = last_active.max(c.mach_ns);
            } else if let Some(start) = active_start.take() {
                let end = c.mach_ns.max(last_active);
                if end > start {
                    raw.push((start, end));
                }
            }
        }
        if let Some(start) = active_start
            && last_active > start
        {
            raw.push((start, last_active));
        }
    }
    merge_intervals(raw)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn compute_coverage(
    base_coverage_windows: &[(u64, u64)],
    effective_coverage_windows: &[(u64, u64)],
    target_windows: &[(u64, u64)],
    span_ns: u64,
    surviving_in_target: u64,
    rows_lost: u64,
    parts_lost: u64,
    unstamped_extra_loss: u64,
) -> (u8, Option<&'static str>) {
    if span_ns == 0 {
        return (0, Some("no_measured_span"));
    }
    let base_time_ns = union_in_windows(base_coverage_windows, target_windows).min(span_ns);
    let base_time_pct = ((u128::from(base_time_ns) * 100) / u128::from(span_ns)).min(100) as u8;
    let time_covered_ns = union_in_windows(effective_coverage_windows, target_windows).min(span_ns);
    let time_pct = ((u128::from(time_covered_ns) * 100) / u128::from(span_ns)).min(100) as u8;

    // A torn slot holding a known missing PART is counted once (`max(rows_lost, parts_lost)`),
    // never summed twice.
    let row_loss = rows_lost.max(parts_lost).saturating_add(unstamped_extra_loss);
    let covered_pct = if row_loss == 0 {
        time_pct
    } else {
        let row_den = surviving_in_target.saturating_add(row_loss);
        if row_den == 0 {
            0
        } else {
            let num = u128::from(time_covered_ns).saturating_mul(u128::from(surviving_in_target));
            let den = u128::from(span_ns).saturating_mul(u128::from(row_den));
            ((num.saturating_mul(100)) / den).min(100) as u8
        }
    };

    if covered_pct >= MIN_VERDICT_COVERAGE_PCT {
        return (covered_pct, None);
    }
    let unstamped_dropped = (base_time_pct >= MIN_VERDICT_COVERAGE_PCT
        && time_pct < MIN_VERDICT_COVERAGE_PCT)
        || (unstamped_extra_loss > 0 && rows_lost == 0 && parts_lost == 0);
    let reason = if unstamped_dropped {
        "unstamped_commits"
    } else if time_pct < MIN_VERDICT_COVERAGE_PCT && row_loss > 0 {
        "partial_time_coverage_and_rows_lost"
    } else if rows_lost > 0 {
        "rows_lost"
    } else if parts_lost > 0 {
        "parts_lost"
    } else {
        "partial_time_coverage"
    };
    (covered_pct, Some(reason))
}

/// Computes dylib-reported lost rows strictly between the pre-window baseline clock line
/// (`mach_ns <= win_start`) and the first post-window clock line (`mach_ns >= win_end`), ignoring
/// losses reported only on later clock lines after the window has already been closed.
pub(crate) fn compute_dylib_lost(
    epoch_clocks_seq: &BTreeMap<u32, Vec<(u64, ClockLine)>>,
    window: Option<(u64, u64)>,
) -> u64 {
    let mut total = 0u64;
    let first_post_global_seq = window.and_then(|(_, to)| {
        epoch_clocks_seq.values().flatten().filter(|(_, c)| c.mach_ns >= to).map(|&(seq, _)| seq).min()
    });
    for lines in epoch_clocks_seq.values() {
        let valid: Vec<(u64, ClockLine)> = lines.iter().copied().filter(|(_, c)| c.mach_ns > 0).collect();
        if valid.is_empty() {
            continue;
        }
        let Some((from, to)) = window else {
            let lo = valid.iter().map(|(_, c)| c.lost_total).min().unwrap_or(0);
            let hi = valid.iter().map(|(_, c)| c.lost_total).max().unwrap_or(0);
            total = total.saturating_add(hi.saturating_sub(lo));
            continue;
        };
        if let Some(first_post) = first_post_global_seq
            && valid[0].0 > first_post
        {
            continue;
        }
        let pre = valid.iter().filter(|(_, c)| c.mach_ns <= from).map(|(_, c)| c.lost_total).max();
        let post_idx = valid.iter().position(|(_, c)| c.mach_ns >= to).unwrap_or(valid.len() - 1);
        let hi = valid[..=post_idx].iter().filter(|(_, c)| c.mach_ns > from).map(|(_, c)| c.lost_total).max();
        if let Some(hi) = hi {
            // If this helper epoch existed before the window, subtract its pre-window baseline;
            // if the helper restarted mid-window, its fresh baseline was 0.
            let lo = pre.unwrap_or(0);
            total = total.saturating_add(hi.saturating_sub(lo));
        }
    }
    total
}

/// Counts ring-level missing slots (overwritten prefix and in-ring gaps/tears) ONLY where their
/// sequence position can lie within `window = [win_start, win_end]`.
///
/// Any missing sequence strictly before a surviving clock with `mach_ns <= win_start` happened
/// strictly before the window; any missing sequence strictly after a second surviving clock with
/// `mach_ns >= win_end` belongs to a batch drained strictly after the window.
pub(crate) fn compute_ring_lost(
    ring: &ParsedGpuRing,
    clocks_with_seq: &[(u64, ClockLine)],
    window: Option<(u64, u64)>,
) -> u64 {
    if ring.header.write_seq == 0 || (ring.ring_overwritten == 0 && ring.in_ring_missing == 0) {
        return 0;
    }
    let Some((from, to)) = window else {
        return ring.ring_overwritten;
    };

    let before_seq =
        clocks_with_seq.iter().filter(|(_, c)| c.mach_ns > 0 && c.mach_ns <= from).map(|&(seq, _)| seq).max();
    let min_seq = before_seq.map_or(1, |s| s.saturating_add(1));

    let first_end_seq = clocks_with_seq.iter().filter(|(_, c)| c.mach_ns >= to).map(|&(seq, _)| seq).min();
    let second_end_seq = first_end_seq.and_then(|s1| {
        clocks_with_seq.iter().filter(|&(seq, c)| *seq > s1 && c.mach_ns >= to).map(|&(seq, _)| seq).min()
    });
    let max_seq = second_end_seq.map_or(u64::MAX, |s| s.saturating_sub(1));
    if min_seq > max_seq {
        return 0;
    }

    let first_expected = ring.header.write_seq.saturating_sub(ring.header.capacity).saturating_add(1);
    let mut lost = 0u64;
    if first_expected > 1 {
        let a = 1u64.max(min_seq);
        let b = (first_expected - 1).min(max_seq);
        if b >= a {
            lost = lost.saturating_add(b - a + 1);
        }
    }

    if !ring.missing_seq_ranges.is_empty() {
        for &(lo, hi) in &ring.missing_seq_ranges {
            let a = lo.max(min_seq);
            let b = hi.min(max_seq);
            if b >= a {
                lost = lost.saturating_add(b - a + 1);
            }
        }
    } else if ring.in_ring_missing > 0 {
        // Fallback for hand-built `ParsedGpuRing` structs in tests that set `in_ring_missing`
        // directly without populating `missing_seq_ranges`.
        let mut cursor = first_expected;
        for rec in &ring.records {
            if rec.seq < first_expected || rec.seq > ring.header.write_seq {
                continue;
            }
            if rec.seq > cursor {
                let a = cursor.max(min_seq);
                let b = (rec.seq - 1).min(max_seq);
                if b >= a {
                    lost = lost.saturating_add(b - a + 1);
                }
            }
            cursor = rec.seq.saturating_add(1);
        }
        if cursor <= ring.header.write_seq {
            let a = cursor.max(min_seq);
            let b = ring.header.write_seq.min(max_seq);
            if b >= a {
                lost = lost.saturating_add(b - a + 1);
            }
        }
    }

    lost
}

pub(crate) fn is_valid_gpu_interval(start: u64, end: u64) -> bool {
    start > 0 && end > start && (end - start) <= MAX_GPU_INTERVAL_NS
}

pub(crate) fn strict_interval_overlaps_window(start: u64, end: u64, window: Option<(u64, u64)>) -> bool {
    let Some((from, to)) = window else {
        return true;
    };
    start < to && end > from
}

pub(crate) fn commit_overlaps_window(row: &KosmLensRow, window: Option<(u64, u64)>) -> bool {
    let Some((from, to)) = window else {
        return true;
    };
    let start = row.t[3];
    let end = row.t[4];
    if is_valid_gpu_interval(start, end) {
        return start < to && end > from;
    }
    let mut lo = u64::MAX;
    let mut hi = 0u64;
    for &t in &row.t {
        if t > 0 {
            lo = lo.min(t);
            hi = hi.max(t);
        }
    }
    // Commits with literally zero timestamps are retained so callers treat them as unstamped.
    if hi == 0 {
        return true;
    }
    lo <= to && hi >= from
}

pub(crate) fn part_overlaps_window(row: &KosmLensRow, window: Option<(u64, u64)>) -> bool {
    let Some((from, to)) = window else {
        return true;
    };
    let start = row.t[3];
    let end = row.t[4];
    if is_valid_gpu_interval(start, end) {
        return start < to && end > from;
    }
    let mut lo = u64::MAX;
    let mut hi = 0u64;
    for &t in &row.t {
        if t > 0 {
            lo = lo.min(t);
            hi = hi.max(t);
        }
    }
    hi > 0 && lo <= to && hi >= from
}

/// Minimum frame count required to judge a clean trailing stretch when the start of the run was overwritten.
pub(crate) const MIN_STRETCH_FRAMES: usize = 300;
/// Minimum span duration (5 seconds) required to judge a clean trailing stretch.
pub(crate) const MIN_STRETCH_NS: u64 = 5_000_000_000;

/// Clean lossless trailing stretch eligible for a verdict when the start of the ring wrapped.
#[derive(Debug, Clone)]
pub(crate) struct TrailingStretch {
    pub first_idx: usize,
    pub start_mach_ns: u64,
    pub end_mach_ns: u64,
    pub windows: Vec<(u64, u64)>,
    pub span_ns: u64,
}

/// Checks whether the start of `frames` was overwritten by ring wrap-around (`first_expected > 1`)
/// while the surviving tail up to the end of `frames` is one continuous, lossless stretch of at
/// least [`MIN_STRETCH_NS`] (5 s) and [`MIN_STRETCH_FRAMES`] (300 frames). Any row loss, missing
/// `PART`, coverage gap, or unstamped commit inside the stretch disqualifies it.
#[allow(clippy::too_many_arguments)]
pub(crate) fn find_clean_trailing_stretch(
    ring: &ParsedGpuRing,
    coverage_windows: &[(u64, u64)],
    frames: &[GuestFrame],
    pid: u32,
    pid_rows_lost: u64,
    pid_unstamped: &[UnstampedCommit],
    missing_part_commits: &[(u32, u64, u64)],
    loss_for_window: &impl Fn(Option<(u64, u64)>) -> u64,
) -> Option<TrailingStretch> {
    let first_expected = ring.header.write_seq.saturating_sub(ring.header.capacity).saturating_add(1);
    if first_expected <= 1 || pid_rows_lost == 0 || frames.len() < MIN_STRETCH_FRAMES {
        return None;
    }
    let last_frame_end = frames.last()?.end_mach_ns;
    let &(cov_start, cov_end) = coverage_windows.last()?;
    if cov_end < last_frame_end {
        return None;
    }
    let first_idx = frames.partition_point(|f| f.start_mach_ns < cov_start);
    let stretch_frames = &frames[first_idx..];
    if stretch_frames.len() < MIN_STRETCH_FRAMES {
        return None;
    }
    let start_mach_ns = stretch_frames.first()?.start_mach_ns;
    let end_mach_ns = stretch_frames.last()?.end_mach_ns;
    let windows = merge_intervals(stretch_frames.iter().map(|f| (f.start_mach_ns, f.end_mach_ns)).collect());
    let span_ns: u64 = windows.iter().map(|&(s, e)| e - s).sum();
    if span_ns < MIN_STRETCH_NS {
        return None;
    }
    // Require 100% lossless coverage inside the stretch: zero unstamped commits, zero time gaps,
    // zero sequence-local row loss, and zero missing PARTs overlapping the stretch.
    let (eff_cov, unstamped_in_stretch) =
        apply_unstamped_to_coverage(coverage_windows, pid_unstamped, stretch_frames);
    if unstamped_in_stretch > 0 || union_in_windows(&eff_cov, &windows) != span_ns {
        return None;
    }
    if loss_for_window(Some((start_mach_ns, end_mach_ns))) > 0 {
        return None;
    }
    let parts_lost_in_stretch =
        missing_part_commits.iter().any(|&(p, s, e)| p == pid && s < end_mach_ns && e > start_mach_ns);
    if parts_lost_in_stretch {
        return None;
    }
    Some(TrailingStretch { first_idx, start_mach_ns, end_mach_ns, windows, span_ns })
}

fn row_latest_ts(row: &KosmLensRow) -> Option<u64> {
    row.t.iter().copied().filter(|&t| t > 0).max()
}

pub(crate) fn row_touches_command_window(row: &KosmLensRow, window: Option<(u64, u64)>) -> bool {
    let Some((from, to)) = window else {
        return true;
    };
    match row.kind {
        KOSM_HOST_LENS_COMMIT => commit_overlaps_window(row, window),
        KOSM_HOST_LENS_PART => part_overlaps_window(row, window),
        KOSM_HOST_LENS_PIPE => {
            if row.t[1] > 0 && row.t[2] > row.t[1] && row.t[1] < to && row.t[2] > from {
                return true;
            }
            if row.t[3] > 0 && row.t[4] > row.t[3] && row.t[3] < to && row.t[4] > from {
                return true;
            }
            row_latest_ts(row).is_some_and(|t| (from..=to).contains(&t))
        }
        KOSM_HOST_LENS_PASS => {
            if row.t[0] > 0 && row.t[2] >= row.t[0] {
                row.t[0] <= to && row.t[2] >= from
            } else {
                false
            }
        }
        _ => row.t[0] > 0 && (from..=to).contains(&row.t[0]),
    }
}
