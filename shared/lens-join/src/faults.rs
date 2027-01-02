//! GPU fault aggregation for the command's PIDs: SKIP rows, failed PIPE rows, and Metal errors on
//! COMMIT/PART rows become one `render.fault` event per kind (source `host`), adding to
//! `digest.faults` and raising the signal to `render_fault`.

use crate::clock::{ClockAlignment, ClockModel};
use guesthouse_lens_l0::{
    KOSM_HOST_LENS_COMMIT, KOSM_HOST_LENS_COMPUTE, KOSM_HOST_LENS_MESH, KOSM_HOST_LENS_PART,
    KOSM_HOST_LENS_PIPE, KOSM_HOST_LENS_PIPE_FAILED, KOSM_HOST_LENS_PIPE_WAIT, KOSM_HOST_LENS_RENDER,
    KOSM_HOST_LENS_SKIP, KOSM_HOST_LENS_SKIP_GROUP, KOSM_HOST_LENS_SKIP_INSTANCE,
    KOSM_HOST_LENS_SKIP_LIBRARY, KOSM_HOST_LENS_SKIP_MULTI, KOSM_HOST_LENS_SKIP_PIPELINE,
    KOSM_HOST_LENS_SKIP_RENDER, KosmLensRow,
};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashSet};

/// Maximum timestamp skew when matching a `kosm_pipeline_refused` log row to a failed `PIPE` row.
const REFUSED_MATCH_WINDOW_NS: u64 = 2_000_000_000;
/// Under estimated (wall-clock) alignment, exclude the final 250 ms before command end so
/// teardown/timeout faults caused by ending the program are never blamed on it.
const ESTIMATED_FAULT_END_MARGIN_NS: u64 = 250_000_000;
const MAX_DETAIL_BYTES: usize = 200;

/// Metadata of a `gpu.fault` (`reason == "kosm_pipeline_refused"`) row read from `lens-events.jsonl`
/// so we can attach Metal's own refusal text when a failed `PIPE` row ties it to the command's PID.
#[derive(Debug, Clone)]
pub struct RefusedPipelineLog {
    pub id: String,
    pub pid: Option<u32>,
    pub ts_ns: u64,
    pub what: String,
    pub detail: String,
}

#[derive(Debug, Clone)]
pub struct HostFaultSummary {
    pub events: Vec<Value>,
    pub total_faults: u64,
    pub matched_refused_ids: HashSet<String>,
}

struct Acc {
    count: u64,
    first_mach_ns: u64,
    first_wall_ns: u64,
    first_pid: u32,
    detail: String,
}

pub fn pipe_kind_name(what: u32) -> &'static str {
    match what & 0xff {
        KOSM_HOST_LENS_RENDER => "render",
        KOSM_HOST_LENS_COMPUTE => "compute",
        KOSM_HOST_LENS_MESH => "mesh",
        _ => "pipeline",
    }
}

fn skip_kind_name(what: u32) -> &'static str {
    match what {
        KOSM_HOST_LENS_SKIP_PIPELINE => "skip_pipeline",
        KOSM_HOST_LENS_SKIP_LIBRARY => "skip_library",
        KOSM_HOST_LENS_SKIP_GROUP => "skip_group",
        KOSM_HOST_LENS_SKIP_RENDER => "skip_render",
        KOSM_HOST_LENS_SKIP_MULTI => "skip_multi",
        KOSM_HOST_LENS_SKIP_INSTANCE => "skip_instance",
        _ => "skip_other",
    }
}

/// Completion timestamp of a fault row: for `SKIP` its own timestamp (`t[0]`), for `PIPE` the
/// build end (`t[2]`) or wait end (`t[4]`), and for `COMMIT`/`PART` the GPU end (`t[4]`, falling
/// back to the latest non-zero timestamp only if Metal produced no GPU end).
fn fault_end_mach_ns(row: &KosmLensRow) -> u64 {
    match row.kind {
        KOSM_HOST_LENS_SKIP => row.t[0],
        KOSM_HOST_LENS_PIPE => {
            if (row.what & KOSM_HOST_LENS_PIPE_WAIT) != 0 {
                [row.t[4], row.t[2], row.t[0]].into_iter().find(|&t| t > 0).unwrap_or(0)
            } else {
                [row.t[2], row.t[4], row.t[0]].into_iter().find(|&t| t > 0).unwrap_or(0)
            }
        }
        KOSM_HOST_LENS_COMMIT | KOSM_HOST_LENS_PART => {
            [row.t[4], row.t[3], row.t[2], row.t[1], row.t[0]].into_iter().find(|&t| t > 0).unwrap_or(0)
        }
        _ => row.t[0],
    }
}

/// Strictly checks whether a fault completed before the command's end so faults caused by tearing
/// down the program on `--timeout` are never blamed on it. Exact clock uses zero post-end slack;
/// estimated alignment excludes the last 250 ms before command end.
fn fault_in_window(row: &KosmLensRow, window: Option<(u64, u64)>, alignment: ClockAlignment) -> bool {
    let end_t = fault_end_mach_ns(row);
    if end_t == 0 {
        return false;
    }
    let Some((from, to)) = window else {
        return true;
    };
    let cutoff = match alignment {
        ClockAlignment::Exact => to,
        ClockAlignment::Estimated | ClockAlignment::None => to.saturating_sub(ESTIMATED_FAULT_END_MARGIN_NS),
    };
    cutoff >= from && end_t >= from && end_t <= cutoff
}

fn truncate_detail(text: &str) -> String {
    if text.len() <= MAX_DETAIL_BYTES {
        return text.to_owned();
    }
    let cut = text.floor_char_boundary(MAX_DETAIL_BYTES);
    text[..cut].to_owned()
}

fn matches_refused_kind(pipe_kind: &str, log_what: &str) -> bool {
    log_what == pipe_kind
        || (pipe_kind == "render" && log_what == "logic render")
        || (pipe_kind == "mesh" && log_what == "logic mesh")
}

/// Collects SKIP rows, failed PIPE rows (deduplicating a build failure and its waiters into one
/// refusal per `(epoch, pid, ctx, open_serial, hash, pipeline_id)`), and COMMIT/PART Metal errors
/// belonging to `command_pids` strictly inside `window_mach`.
pub fn collect_gpu_faults(
    rows: &[(u32, KosmLensRow)],
    command_pids: &HashSet<u32>,
    window_mach: Option<(u64, u64)>,
    clock: &ClockModel,
    refused_logs: &[RefusedPipelineLog],
    vm_name: &str,
    helper_pid: u32,
) -> HostFaultSummary {
    if command_pids.is_empty() {
        return HostFaultSummary { events: Vec::new(), total_faults: 0, matched_refused_ids: HashSet::new() };
    }

    let mut by_kind: BTreeMap<&'static str, Acc> = BTreeMap::new();
    let mut matched_refused_ids = HashSet::new();
    // Deduplicate a failed pipeline build (`PIPE_FAILED`) and any waiters that woke up with
    // `PIPE_WAIT | PIPE_FAILED` for the same build into a single refusal, preferring the build row.
    type FailedPipeKey = (u32, u32, u16, u32, u64, u64);
    let mut failed_pipes: BTreeMap<FailedPipeKey, (KosmLensRow, u64)> = BTreeMap::new();
    // Track all failed PIPE rows across ALL PIDs so an unscoped (`pid: None`) refusal log is never
    // attributed when another process also failed a pipeline of the same kind in the same window.
    let mut all_failed_pipe_events: Vec<(u32, &'static str, u64)> = Vec::new();
    let alignment = clock.alignment();

    for &(epoch, row) in rows {
        let mach_ns = fault_end_mach_ns(&row);
        if !fault_in_window(&row, window_mach, alignment) {
            continue;
        }
        let wall_ns = if mach_ns > 0 { clock.mach_to_wall_ns(mach_ns).unwrap_or(0) } else { 0 };
        if row.kind == KOSM_HOST_LENS_PIPE && (row.what & KOSM_HOST_LENS_PIPE_FAILED) != 0 {
            all_failed_pipe_events.push((row.pid, pipe_kind_name(row.what), wall_ns));
        }
        if !command_pids.contains(&row.pid) {
            continue;
        }

        match row.kind {
            KOSM_HOST_LENS_SKIP => {
                let what = skip_kind_name(row.what);
                let ops = row.b.max(1);
                let detail = || {
                    if row.a != 0 {
                        format!("skipped work (record op {}, id {:#x})", row.op, row.a)
                    } else {
                        format!("skipped work (record op {})", row.op)
                    }
                };
                update_acc(&mut by_kind, what, ops, mach_ns, wall_ns, row.pid, detail);
            }
            KOSM_HOST_LENS_PIPE if (row.what & KOSM_HOST_LENS_PIPE_FAILED) != 0 => {
                let key = (epoch, row.pid, row.ctx, row.open_serial, row.a, row.b);
                let is_build = (row.what & KOSM_HOST_LENS_PIPE_WAIT) == 0;
                failed_pipes
                    .entry(key)
                    .and_modify(|(cur_row, cur_mach)| {
                        let cur_is_build = (cur_row.what & KOSM_HOST_LENS_PIPE_WAIT) == 0;
                        let better_row = (is_build && !cur_is_build)
                            || (is_build == cur_is_build
                                && mach_ns > 0
                                && (*cur_mach == 0 || mach_ns < *cur_mach));
                        if better_row {
                            *cur_row = row;
                        }
                        if mach_ns > 0 && (*cur_mach == 0 || mach_ns < *cur_mach) {
                            *cur_mach = mach_ns;
                        }
                    })
                    .or_insert((row, mach_ns));
            }
            KOSM_HOST_LENS_COMMIT | KOSM_HOST_LENS_PART if row.a != 0 => {
                let detail = || {
                    format!(
                        "Metal command buffer error {} (ctx {}, queue {}, commit {})",
                        row.a, row.ctx, row.queue, row.commit_no
                    )
                };
                update_acc(&mut by_kind, "metal_error", 1, mach_ns, wall_ns, row.pid, detail);
            }
            _ => {}
        }
    }

    for (row, mach_ns) in failed_pipes.into_values() {
        let wall_ns = if mach_ns > 0 { clock.mach_to_wall_ns(mach_ns).unwrap_or(0) } else { 0 };
        let kind = pipe_kind_name(row.what);
        // Never match a log stamped with a different PID. Prefer exact-PID matches; for unscoped
        // (`pid: None`) logs from `pvg-host`, match only when no other PID failed a pipeline of
        // the same kind within `REFUSED_MATCH_WINDOW_NS` and the closest log is unique (no ties).
        fn pick_unique(candidates: Vec<(&RefusedPipelineLog, u64)>) -> Option<&RefusedPipelineLog> {
            let min_dist = candidates.iter().map(|&(_, d)| d).min()?;
            let mut at_min = candidates.into_iter().filter(|&(_, d)| d == min_dist);
            let first = at_min.next()?.0;
            if at_min.next().is_some() { None } else { Some(first) }
        }
        let exact_pid_cands: Vec<(&RefusedPipelineLog, u64)> = refused_logs
            .iter()
            .filter(|log| {
                !matched_refused_ids.contains(&log.id)
                    && log.pid == Some(row.pid)
                    && matches_refused_kind(kind, &log.what)
                    && (wall_ns == 0 || log.ts_ns.abs_diff(wall_ns) <= REFUSED_MATCH_WINDOW_NS)
            })
            .map(|log| (log, if wall_ns == 0 { 0 } else { log.ts_ns.abs_diff(wall_ns) }))
            .collect();
        let best_log = pick_unique(exact_pid_cands).or_else(|| {
            let unscoped_cands: Vec<(&RefusedPipelineLog, u64)> = refused_logs
                .iter()
                .filter(|log| {
                    !matched_refused_ids.contains(&log.id)
                        && log.pid.is_none()
                        && matches_refused_kind(kind, &log.what)
                        && (wall_ns == 0 || log.ts_ns.abs_diff(wall_ns) <= REFUSED_MATCH_WINDOW_NS)
                        && !all_failed_pipe_events.iter().any(|&(other_pid, other_kind, other_wall)| {
                            other_pid != row.pid
                                && other_kind == kind
                                && (other_wall == 0
                                    || log.ts_ns.abs_diff(other_wall) <= REFUSED_MATCH_WINDOW_NS)
                        })
                })
                .map(|log| (log, if wall_ns == 0 { 0 } else { log.ts_ns.abs_diff(wall_ns) }))
                .collect();
            pick_unique(unscoped_cands)
        });
        let matched_detail = best_log.and_then(|log| {
            matched_refused_ids.insert(log.id.clone());
            (!log.detail.is_empty()).then(|| format!("{kind}: {}", truncate_detail(&log.detail)))
        });
        let detail = || {
            matched_detail
                .unwrap_or_else(|| format!("{kind} pipeline refused (shader {:016x}, id {})", row.a, row.b))
        };
        update_acc(&mut by_kind, "pipeline_refused", 1, mach_ns, wall_ns, row.pid, detail);
    }

    let mut events = Vec::with_capacity(by_kind.len());
    let mut total_faults = 0u64;
    for (idx, (what, acc)) in by_kind.into_iter().enumerate() {
        total_faults = total_faults.saturating_add(acc.count);
        let guest_ts =
            (acc.first_wall_ns > 0).then(|| clock.host_wall_to_guest_ns(acc.first_wall_ns)).flatten();
        events.push(json!({
            "id": format!("h{helper_pid}-rf-{}", idx + 1),
            "ts_ns": acc.first_wall_ns,
            "guest_ts_ns": guest_ts,
            "source": "host",
            "vm": vm_name,
            "kind": "render.fault",
            "pid": acc.first_pid,
            "proc": Value::Null,
            "data": {
                "what": what,
                "effect": "missing",
                "count": acc.count,
                "first_ts_ns": acc.first_wall_ns,
                "detail": truncate_detail(&acc.detail),
            }
        }));
    }

    HostFaultSummary { events, total_faults, matched_refused_ids }
}

fn update_acc(
    map: &mut BTreeMap<&'static str, Acc>,
    what: &'static str,
    add_count: u64,
    mach_ns: u64,
    wall_ns: u64,
    pid: u32,
    make_detail: impl FnOnce() -> String,
) {
    match map.get_mut(what) {
        Some(acc) => {
            acc.count = acc.count.saturating_add(add_count);
            if mach_ns > 0 && (acc.first_mach_ns == 0 || mach_ns < acc.first_mach_ns) {
                acc.first_mach_ns = mach_ns;
                acc.first_wall_ns = wall_ns;
                acc.first_pid = pid;
                acc.detail = make_detail();
            }
        }
        None => {
            map.insert(
                what,
                Acc {
                    count: add_count,
                    first_mach_ns: mach_ns,
                    first_wall_ns: wall_ns,
                    first_pid: pid,
                    detail: make_detail(),
                },
            );
        }
    }
}
