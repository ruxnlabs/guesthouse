// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Zero-frame GPU summary builder for older guests without `frame.times` or non-presenting runs.

use crate::clock::ClockModel;
use crate::coverage::{UnstampedCommit, compute_coverage, row_touches_command_window};
use crate::intervals::{busy_pct, round_tenths_ms, union_in_window};
use crate::{HandshakeInfo, MIN_VERDICT_COVERAGE_PCT, make_host_event, merge_other_pids};
use guesthouse_guest_exec::lens::DigestGpu;
use guesthouse_lens_l0::KosmLensRow;
use serde_json::{Map, Value, json};
use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap};

/// Picks the command PID that a run without `frame.times` has its GPU work reported under.
///
/// A shell or launcher is often the first PID the guest names and does no GPU work itself. So the
/// PID with the most GPU time in `cmd_window` wins, then the one with more valid commits, then the
/// one with more commits at all, then the guest's order. A PID from `frame.profile` with GPU work
/// of its own is always kept. Only PIDs the guest named can be picked, never another busy process:
/// if none of them has a commit, it is the first one.
pub(crate) fn select_fallback_pid(
    profile_pid: Option<u32>,
    guest_pids: &[u32],
    cmd_window: Option<(u64, u64)>,
    merged_by_pid: &BTreeMap<u32, Vec<(u64, u64)>>,
    valid_gpu_commits_by_pid: &BTreeMap<u32, u64>,
    commit_count_by_pid: &BTreeMap<u32, u64>,
) -> Option<u32> {
    let first = profile_pid.or_else(|| guest_pids.first().copied());
    let Some((win_start, win_end)) = cmd_window else {
        return first;
    };
    let work_of = |pid: u32| {
        (
            merged_by_pid.get(&pid).map_or(0, |merged| union_in_window(merged, win_start, win_end)),
            valid_gpu_commits_by_pid.get(&pid).copied().unwrap_or(0),
            commit_count_by_pid.get(&pid).copied().unwrap_or(0),
        )
    };
    if let Some(pid) = profile_pid {
        let (gpu_ns, valid_commits, _) = work_of(pid);
        if gpu_ns > 0 || valid_commits > 0 {
            return Some(pid);
        }
    }
    profile_pid
        .into_iter()
        .chain(guest_pids.iter().copied())
        .enumerate()
        .map(|(order, pid)| (work_of(pid), Reverse(order), pid))
        .filter(|&(work, _, _)| work != (0, 0, 0))
        .max()
        .map(|(_, _, pid)| pid)
        .or(first)
}

pub(crate) struct NoFramesContext<'a> {
    pub vm_name: &'a str,
    pub clock: &'a ClockModel,
    pub fallback_wall_ns: u64,
    pub fallback_pid: Option<u32>,
    pub win_start: u64,
    pub win_end: u64,
    pub rows: &'a [(u32, KosmLensRow)],
    pub rows_lost: u64,
    pub parts_lost: u64,
    pub parts_lost_by_pid: &'a HashMap<u32, u64>,
    pub unstamped_by_pid: &'a BTreeMap<u32, Vec<UnstampedCommit>>,
    pub coverage_windows: &'a [(u64, u64)],
    pub end_incomplete_reason: Option<&'static str>,
    pub merged_by_pid: &'a BTreeMap<u32, Vec<(u64, u64)>>,
    pub commit_count_by_pid: &'a BTreeMap<u32, u64>,
    pub valid_gpu_commits_by_pid: &'a BTreeMap<u32, u64>,
    pub starts_estimated_by_pid: &'a BTreeMap<u32, u64>,
    pub handshake: Option<HandshakeInfo>,
}

/// Emits a zero-frame `gpu.frames` or `lens.status` event and optional `DigestGpu` when no
/// `frame.times` events were produced by the guest. Never substitutes whole-machine GPU activity
/// when a specific guest PID is known.
pub(crate) fn build_no_frames_summary(
    ctx: &NoFramesContext<'_>,
    next_id: &mut impl FnMut(&str) -> String,
    events: &mut Vec<Value>,
) -> Option<DigestGpu> {
    let span_ns = ctx.win_end - ctx.win_start;
    let cmd_window = Some((ctx.win_start, ctx.win_end));
    let cmd_windows = [(ctx.win_start, ctx.win_end)];
    let ts_wall = ctx.clock.mach_to_wall_ns(ctx.win_end).unwrap_or(ctx.fallback_wall_ns);

    if let Some(pid) = ctx.fallback_pid {
        let pid_parts_lost = ctx.parts_lost_by_pid.get(&pid).copied().unwrap_or(0);
        let pid_surviving: u64 = ctx
            .rows
            .iter()
            .filter(|(_, r)| r.pid == pid && row_touches_command_window(r, cmd_window))
            .count() as u64;
        let pid_unstamped_count = ctx.unstamped_by_pid.get(&pid).map_or(0, |v| v.len() as u64);
        let (covered_pct, coverage_incomplete) = compute_coverage(
            ctx.coverage_windows,
            ctx.coverage_windows,
            &cmd_windows,
            span_ns,
            pid_surviving,
            ctx.rows_lost,
            pid_parts_lost,
            pid_unstamped_count,
        );
        let incomplete_reason = coverage_incomplete.or(ctx.end_incomplete_reason);
        let has_full_coverage =
            covered_pct >= MIN_VERDICT_COVERAGE_PCT && ctx.end_incomplete_reason.is_none();
        let pid_intervals = ctx.merged_by_pid.get(&pid).map(Vec::as_slice).unwrap_or(&[]);
        let pid_commits = ctx.commit_count_by_pid.get(&pid).copied().unwrap_or(0);
        let pid_valid_commits = ctx.valid_gpu_commits_by_pid.get(&pid).copied().unwrap_or(0);
        let gpu_ns = union_in_window(pid_intervals, ctx.win_start, ctx.win_end);

        if pid_valid_commits > 0 || gpu_ns > 0 {
            let others_intervals = merge_other_pids(ctx.merged_by_pid, Some(pid));
            let pct = busy_pct(gpu_ns, span_ns);
            let others_pct =
                busy_pct(union_in_window(&others_intervals, ctx.win_start, ctx.win_end), span_ns);
            let mut data = Map::new();
            data.insert("pid".into(), json!(pid));
            data.insert("scope".into(), json!("process"));
            data.insert("frames".into(), json!(0));
            data.insert("covered_pct".into(), json!(covered_pct));
            if let Some(why) = incomplete_reason {
                data.insert("incomplete_reason".into(), json!(why));
            }
            data.insert("busy_pct".into(), json!(pct));
            data.insert("others_busy_pct".into(), json!(others_pct));
            data.insert("commits".into(), json!(pid_commits));
            if let Some(&est) = ctx.starts_estimated_by_pid.get(&pid).filter(|&&n| n > 0) {
                data.insert("starts_estimated".into(), json!(est));
            }
            if pid_unstamped_count > 0 {
                data.insert("unstamped_commits".into(), json!(pid_unstamped_count));
            }
            data.insert("gpu_total_ms".into(), json!(round_tenths_ms(gpu_ns)));
            if let Some(hs) = ctx.handshake {
                data.insert("handshake".into(), json!({ "start": hs.start, "end": hs.end }));
            }
            if ctx.rows_lost > 0 {
                data.insert("rows_lost".into(), json!(ctx.rows_lost));
            }
            if pid_parts_lost > 0 {
                data.insert("parts_lost".into(), json!(pid_parts_lost));
            }
            events.push(make_host_event(
                next_id("gf"),
                ts_wall,
                ctx.clock.host_wall_to_guest_ns(ts_wall),
                ctx.vm_name,
                "gpu.frames",
                Some(pid),
                Value::Object(data),
            ));
            if has_full_coverage {
                return Some(DigestGpu { frame_ms: None, busy_pct: Some(pct), bound: None });
            }
        } else if ctx.clock.has_clock_lines() {
            let (reason, detail) = if pid_commits > 0 {
                (
                    "no_gpu_timestamps",
                    "Kosmodrom commits were recorded for this process, but none carried valid Metal GPU timestamps; GPU time is not known.",
                )
            } else {
                (
                    "no_kosm_commits",
                    "No Kosmodrom Metal commits were recorded for this process; machine-wide GPU activity is not attributed to it.",
                )
            };
            events.push(make_host_event(
                next_id("st"),
                ts_wall,
                ctx.clock.host_wall_to_guest_ns(ts_wall),
                ctx.vm_name,
                "lens.status",
                Some(pid),
                json!({
                    "gpu_times": "none",
                    "reason": reason,
                    "detail": detail,
                }),
            ));
        }
        return None;
    }

    // No guest PID is known at all: emit an explicit machine-wide summary and keep it out of
    // per-command `digest.gpu`.
    let all_surviving: u64 =
        ctx.rows.iter().filter(|(_, r)| row_touches_command_window(r, cmd_window)).count() as u64;
    let all_unstamped: u64 = ctx.unstamped_by_pid.values().map(|v| v.len() as u64).sum();
    let (covered_pct, coverage_incomplete) = compute_coverage(
        ctx.coverage_windows,
        ctx.coverage_windows,
        &cmd_windows,
        span_ns,
        all_surviving,
        ctx.rows_lost,
        ctx.parts_lost,
        all_unstamped,
    );
    let incomplete_reason = coverage_incomplete.or(ctx.end_incomplete_reason);
    let all_intervals = merge_other_pids(ctx.merged_by_pid, None);
    let total_commits: u64 = ctx.commit_count_by_pid.values().copied().sum();
    let total_valid: u64 = ctx.valid_gpu_commits_by_pid.values().copied().sum();
    let gpu_ns = union_in_window(&all_intervals, ctx.win_start, ctx.win_end);
    if total_valid > 0 || gpu_ns > 0 {
        let pct = busy_pct(gpu_ns, span_ns);
        let mut data = Map::new();
        data.insert("pid".into(), Value::Null);
        data.insert("scope".into(), json!("machine"));
        data.insert("frames".into(), json!(0));
        data.insert("covered_pct".into(), json!(covered_pct));
        if let Some(why) = incomplete_reason {
            data.insert("incomplete_reason".into(), json!(why));
        }
        data.insert("busy_pct".into(), json!(pct));
        data.insert("others_busy_pct".into(), json!(0));
        data.insert("commits".into(), json!(total_commits));
        let total_est: u64 = ctx.starts_estimated_by_pid.values().copied().sum();
        if total_est > 0 {
            data.insert("starts_estimated".into(), json!(total_est));
        }
        if all_unstamped > 0 {
            data.insert("unstamped_commits".into(), json!(all_unstamped));
        }
        data.insert("gpu_total_ms".into(), json!(round_tenths_ms(gpu_ns)));
        if let Some(hs) = ctx.handshake {
            data.insert("handshake".into(), json!({ "start": hs.start, "end": hs.end }));
        }
        if ctx.rows_lost > 0 {
            data.insert("rows_lost".into(), json!(ctx.rows_lost));
        }
        if ctx.parts_lost > 0 {
            data.insert("parts_lost".into(), json!(ctx.parts_lost));
        }
        events.push(make_host_event(
            next_id("gf"),
            ts_wall,
            ctx.clock.host_wall_to_guest_ns(ts_wall),
            ctx.vm_name,
            "gpu.frames",
            None,
            Value::Object(data),
        ));
    }
    None
}
