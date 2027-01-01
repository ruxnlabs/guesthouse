// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Coverage, row-loss, and command-window overlap helpers for `lens-join`.

use crate::intervals::{merge_intervals, union_in_windows};
use crate::{MAX_GPU_INTERVAL_NS, MIN_VERDICT_COVERAGE_PCT};
use guesthouse_lens_l0::{
    ClockLine, KOSM_HOST_LENS_COMMIT, KOSM_HOST_LENS_PART, KOSM_HOST_LENS_PASS, KOSM_HOST_LENS_PIPE,
    KosmLensRow, ParsedGpuRing,
};
use std::collections::{BTreeMap, HashMap};

/// Grace window after the last active clock line of a live Commit-A helper (`last_clock_mach_ns > 0`)
/// before treating the tail as uncovered.
const LIVE_CLOCK_STALE_GRACE_NS: u64 = 500_000_000;

/// Builds the merged Mac `mach_ns` stretches during which the active helper epoch(s) were
/// actively recording GPU rows.
pub(crate) fn compute_coverage_windows(
    epoch_clocks: &BTreeMap<u32, Vec<ClockLine>>,
    rows: &[(u32, KosmLensRow)],
    active_epochs: &[u32],
    cmd_window: Option<(u64, u64)>,
    has_live_clock_header: bool,
) -> Vec<(u64, u64)> {
    let any_nonzero_depth = epoch_clocks.values().flatten().any(|c| c.depth != 0);
    let max_ring_epoch = epoch_clocks.keys().next_back().copied().unwrap_or(0);
    let cmd_end = cmd_window.map_or(0, |(_, e)| e);

    let mut last_row_by_epoch: HashMap<u32, u64> = HashMap::new();
    for &(epoch, row) in rows {
        if let Some(ts) = row_latest_ts(&row) {
            last_row_by_epoch.entry(epoch).and_modify(|cur| *cur = (*cur).max(ts)).or_insert(ts);
        }
    }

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
        if let Some(start) = active_start {
            let last_ev = last_active.max(last_row_by_epoch.get(&epoch).copied().unwrap_or(0));
            let end = if epoch == max_ring_epoch {
                if has_live_clock_header && cmd_end > last_ev.saturating_add(LIVE_CLOCK_STALE_GRACE_NS) {
                    last_ev.saturating_add(LIVE_CLOCK_STALE_GRACE_NS)
                } else {
                    last_ev.max(cmd_end)
                }
            } else {
                last_ev
            };
            if end > start {
                raw.push((start, end));
            }
        }
    }
    merge_intervals(raw)
}

pub(crate) fn compute_coverage(
    coverage_windows: &[(u64, u64)],
    target_windows: &[(u64, u64)],
    span_ns: u64,
    surviving_in_cmd: u64,
    total_lost: u64,
    rows_lost: u64,
    parts_lost: u64,
) -> (u8, Option<&'static str>) {
    if span_ns == 0 {
        return (0, Some("no_measured_span"));
    }
    let time_covered_ns = union_in_windows(coverage_windows, target_windows).min(span_ns);
    let time_pct = ((u128::from(time_covered_ns) * 100) / u128::from(span_ns)).min(100) as u8;

    let covered_pct = if total_lost == 0 {
        time_pct
    } else {
        let row_den = surviving_in_cmd.saturating_add(total_lost);
        if row_den == 0 {
            0
        } else {
            let num = u128::from(time_covered_ns).saturating_mul(u128::from(surviving_in_cmd));
            let den = u128::from(span_ns).saturating_mul(u128::from(row_den));
            ((num.saturating_mul(100)) / den).min(100) as u8
        }
    };

    if covered_pct >= MIN_VERDICT_COVERAGE_PCT {
        return (covered_pct, None);
    }
    let reason = if time_pct < MIN_VERDICT_COVERAGE_PCT && total_lost > 0 {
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

pub(crate) fn compute_dylib_lost(
    epoch_clocks: &BTreeMap<u32, Vec<ClockLine>>,
    window: Option<(u64, u64)>,
) -> u64 {
    let mut total = 0u64;
    for lines in epoch_clocks.values() {
        if lines.is_empty() {
            continue;
        }
        let Some((from, to)) = window else {
            let lo = lines.iter().map(|c| c.lost_total).min().unwrap_or(0);
            let hi = lines.iter().map(|c| c.lost_total).max().unwrap_or(0);
            total = total.saturating_add(hi.saturating_sub(lo));
            continue;
        };
        let end = to.saturating_add(200_000_000);
        let pre = lines.iter().filter(|c| c.mach_ns <= from).map(|c| c.lost_total).max();
        let in_win: Vec<u64> =
            lines.iter().filter(|c| c.mach_ns > from && c.mach_ns <= end).map(|c| c.lost_total).collect();
        if let Some(hi) = in_win.iter().copied().max() {
            // If this helper epoch existed before the command, subtract its pre-command baseline;
            // if the helper restarted mid-command, its fresh baseline was 0.
            let lo = pre.unwrap_or(0);
            total = total.saturating_add(hi.saturating_sub(lo));
        }
    }
    total
}

pub(crate) fn compute_ring_lost(
    ring: &ParsedGpuRing,
    clock_lines: &[ClockLine],
    window: Option<(u64, u64)>,
) -> u64 {
    if ring.ring_overwritten == 0 && ring.in_ring_missing == 0 {
        return 0;
    }
    let Some((from, _)) = window else {
        return ring.ring_overwritten;
    };
    let earliest_clock = clock_lines.iter().filter(|c| c.mach_ns > 0).map(|c| c.mach_ns).min();
    if earliest_clock.is_some_and(|t| t <= from) {
        // The ring still holds records from before this command started, so wrap-around happened earlier;
        // count only gaps inside the surviving ring window (torn slots, truncated tails, overwrites).
        ring.in_ring_missing
    } else {
        ring.ring_overwritten
    }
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
    let ts = [row.t[2], row.t[1], row.t[0]].into_iter().find(|&t| t > 0).unwrap_or(0);
    ts > 0 && (from..=to).contains(&ts)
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
    row.t[2] > 0 && (from..=to).contains(&row.t[2])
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
