//! Portable pure-arithmetic join of guest Lens events and Mac `lens-gpu.bin` Metal rows.
//!
//! Combines:
//! - Exact guest-to-Mac clock mapping (`ClockSync.counter_*` + helper `ClockLine.counter_offset`
//!   strictly within the active helper epoch) with wall-clock fallback for older guests.
//! - Per-PID union of `COMMIT` and `PART` GPU intervals across queues (never summing overlapping
//!   queues), per-frame GPU time percentiles, busy %, coverage (`covered_pct`), bound
//!   (`gpu`/`cpu`/`wait`, omitted below 95 % coverage), other processes' busy %, slowest frames
//!   with pipeline wait attribution, and `DigestGpu`.
//! - Host GPU fault aggregation (`SKIP`, failed `PIPE`, and `COMMIT`/`PART` Metal errors) strictly
//!   within the command window for all command PIDs (including non-presenting child processes).
//! - Split-ICD (native Vulkan) and missing-timestamp detection: when a process has no valid GPU
//!   intervals, nothing is fabricated for its GPU and a `lens.status` note explains why.

pub mod clock;
mod coverage;
pub mod faults;
pub mod guest_events;
pub mod intervals;
pub mod passes;
pub mod way;
mod way_decode;

pub use clock::{ClockAlignment, ClockModel, HostClockBracket, MappedTime, guest_ahead_ns};
pub use faults::{HostFaultSummary, RefusedPipelineLog, pipe_kind_name};
pub use guest_events::{
    DecodedFrameTimes, GuestFrame, GuestProfileInfo, decode_base64, decode_frame_times,
    decode_frame_times_detailed, decode_profile_info, decode_uleb128_list, decode_uleb128_list_strict,
    encode_uleb128_base64, extract_fallback_guest_pids, extract_frame_times_pids,
};
pub use intervals::{
    busy_pct, merge_intervals, percentile_sorted, round_hundredths_ms, round_hundredths_ms_signed,
    round_tenths_ms, share_tenths_pct, union_in_window, union_in_windows,
};
pub use way_decode::{
    GuestReadRow, GuestWayRow, ProducerId, decode_guest_frame_read, decode_guest_frame_way,
};

pub(crate) use coverage::is_valid_gpu_interval;
use coverage::{
    UnstampedCommit, apply_unstamped_to_coverage, build_unstamped_record, commit_overlaps_window,
    compute_coverage, compute_coverage_windows, compute_dylib_lost, compute_ring_lost,
    estimate_missing_starts, part_overlaps_window, row_touches_command_window,
    strict_interval_overlaps_window,
};
use guesthouse_guest_exec::ClockSync;
use guesthouse_guest_exec::lens::{DigestGpu, FrameBound};
use guesthouse_lens_l0::{
    ClockLine, GpuRingBody, KOSM_HOST_LENS_COMMIT, KOSM_HOST_LENS_PART, KOSM_HOST_LENS_PIPE,
    KOSM_HOST_LENS_PIPE_WAIT, KOSM_HOST_LENS_START_ESTIMATED, KosmLensRow, ParsedGpuRing,
};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};

/// Maximum slowest frames listed per `gpu.frames` event.
const MAX_SLOWEST_FRAMES: usize = 8;
/// Maximum shader pipeline waits listed per slow frame.
const MAX_PIPE_WAITS_PER_FRAME: usize = 4;
/// Bound classification threshold (85% of frame duration).
const BOUND_THRESHOLD_PCT: u64 = 85;
/// Minimum coverage percentage required before publishing a run bound or `digest.gpu`.
pub(crate) const MIN_VERDICT_COVERAGE_PCT: u8 = 95;
/// Single GPU interval sanity cap (1 hour in ns).
pub(crate) const MAX_GPU_INTERVAL_NS: u64 = 3_600_000_000_000;

/// Outcome of the CLI's start/end `lens-ask` handshake with `guesthouse-pvg-host`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HandshakeInfo {
    /// Start wait outcome (`"acknowledged"`, `"incomplete"`, `"timed_out"`, `"skipped"`, `"failed"`).
    pub start: &'static str,
    /// End flush wait outcome (`"acknowledged"`, `"incomplete"`, `"timed_out"`, `"skipped"`, `"failed"`).
    pub end: &'static str,
    /// True when the end flush reported a capped, failed, or timed-out drain, withholding a
    /// definite run bound and `digest.gpu`.
    pub end_incomplete: bool,
}

/// Input bundle for joining one command's guest Lens output with `lens-gpu.bin`.
pub struct JoinInput<'a> {
    pub vm_name: &'a str,
    pub clock_sync: Option<&'a ClockSync>,
    pub host_bracket: HostClockBracket,
    pub guest_events: &'a [Value],
    pub ring: &'a ParsedGpuRing,
    pub refused_logs: &'a [RefusedPipelineLog],
    pub deep: bool,
}

/// Pure join result ready to merge into `LensResult` and `LensDigest`.
#[derive(Debug, Default)]
pub struct JoinOutput {
    /// New host events (`gpu.frames`, `render.fault`, `lens.status`, and in deep mode `frame.way`
    /// and `gpu.passes`).
    pub events: Vec<Value>,
    /// Computed `digest.gpu` when per-process GPU data with >= 95 % coverage is available.
    pub digest_gpu: Option<DigestGpu>,
    /// Total count of host GPU faults attributed to the command's PIDs.
    pub host_faults: u64,
    /// IDs of `lens-events.jsonl` `kosm_pipeline_refused` rows already represented by a command
    /// `render.fault` event so they are not duplicated.
    pub matched_refused_ids: HashSet<String>,
    /// Total GPU rows lost (dylib overwrites + ring wrap-around / in-ring missing slots).
    pub rows_lost: u64,
    /// Missing `PART` rows detected via `COMMIT.what` > observed `PART` count.
    pub parts_lost: u64,
    /// True when guest `frame.way` events were parsed and replaced by host `frame.way` summaries,
    /// allowing the caller to strip the raw guest `frame.way` arrays (~12 KB) from `lens_events`.
    pub consumed_guest_frame_way: bool,
    /// True when guest `frame.read` events were parsed and replaced by host `frame.way` summaries,
    /// allowing the caller to strip the raw guest `frame.read` arrays from `lens_events`.
    pub consumed_guest_frame_read: bool,
    /// Clock alignment mode achieved.
    pub alignment: ClockAlignment,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct CommitKey {
    pub epoch: u32,
    pub pid: u32,
    pub ctx: u16,
    pub queue: u16,
    pub open_serial: u32,
    pub commit_no: u64,
}

impl CommitKey {
    pub(crate) fn from_row(epoch: u32, row: &KosmLensRow) -> Self {
        Self {
            epoch,
            pid: row.pid,
            ctx: row.ctx,
            queue: row.queue,
            open_serial: row.open_serial,
            commit_no: row.commit_no,
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct PipeWait {
    epoch: u32,
    pid: u32,
    ctx: u16,
    open_serial: u32,
    pipeline_id: u64,
    wait_start: u64,
    wait_end: u64,
    build_ns: Option<u64>,
    wait_ns: u64,
    hash: u64,
    kind: &'static str,
}

struct PrimaryCandidate {
    frames: u64,
    gpu_total_ns: u64,
    event_index: usize,
    digest_gpu: DigestGpu,
}

/// Runs the pure guest + Mac GPU join over a parsed `lens-gpu.bin` ring.
pub fn join_gpu(input: &JoinInput<'_>) -> JoinOutput {
    join_gpu_with_handshake(input, None)
}

/// Like [`join_gpu`], also carrying the CLI's start/end `lens-ask` handshake results into
/// `gpu.frames` and withholding verdicts when the end flush reported an incomplete drain.
pub fn join_gpu_with_handshake(input: &JoinInput<'_>, handshake: Option<HandshakeInfo>) -> JoinOutput {
    let mut clocks_with_seq: Vec<(u64, ClockLine)> = Vec::new();
    let mut epoch_clock_pairs = Vec::new();
    let mut epoch_clocks: BTreeMap<u32, Vec<ClockLine>> = BTreeMap::new();
    let mut epoch_clocks_seq: BTreeMap<u32, Vec<(u64, ClockLine)>> = BTreeMap::new();
    let mut rows: Vec<(u32, KosmLensRow)> = Vec::new();

    for rec in &input.ring.records {
        match rec.body {
            GpuRingBody::Clock(clock) => {
                clocks_with_seq.push((rec.seq, clock));
                epoch_clock_pairs.push((rec.helper_epoch, clock));
                epoch_clocks.entry(rec.helper_epoch).or_default().push(clock);
                epoch_clocks_seq.entry(rec.helper_epoch).or_default().push((rec.seq, clock));
            }
            GpuRingBody::Row(row) => {
                // Unknown row kinds are ignored cleanly for forward compatibility with newer dylibs.
                if (1..=8).contains(&row.kind) {
                    rows.push((rec.helper_epoch, row));
                }
            }
        }
    }

    let queue_ends = estimate_missing_starts(&mut rows);

    let clock = ClockModel::build_with_epochs(input.clock_sync, &epoch_clock_pairs, input.host_bracket);
    let helper_pid = input.ring.header.helper_pid;
    let cmd_window = clock.command_window_mach_ns();

    // Index ALL PART rows before window filtering so an early PART from before `cmd_window`
    // belonging to a COMMIT that overlaps `cmd_window` is never miscounted as `parts_lost`.
    let mut observed_parts: HashMap<CommitKey, u32> = HashMap::new();
    for &(epoch, row) in &rows {
        if row.kind == KOSM_HOST_LENS_PART {
            *observed_parts.entry(CommitKey::from_row(epoch, &row)).or_insert(0) += 1;
        }
    }

    let mut expected_parts: HashMap<CommitKey, (u32, u32)> = HashMap::new();
    let mut raw_intervals_by_pid: BTreeMap<u32, Vec<(u64, u64)>> = BTreeMap::new();
    let mut commit_count_by_pid: BTreeMap<u32, u64> = BTreeMap::new();
    let mut valid_gpu_commits_by_pid: BTreeMap<u32, u64> = BTreeMap::new();
    let mut starts_estimated_by_pid: BTreeMap<u32, u64> = BTreeMap::new();
    let mut unstamped_by_pid: BTreeMap<u32, Vec<UnstampedCommit>> = BTreeMap::new();
    let mut pipe_waits_by_pid: BTreeMap<u32, Vec<PipeWait>> = BTreeMap::new();
    // P1 emits build completion (`t[1..2]`) and wait (`PIPE_WAIT`, `t[3..4]`) as separate PIPE
    // rows sharing `(epoch, pid, ctx, open_serial, pipeline_id = b)` / `(epoch, pid, hash = a, b)`.
    let mut pipe_builds_by_ctx: HashMap<(u32, u32, u16, u32, u64), u64> = HashMap::new();
    let mut pipe_builds_by_hash: HashMap<(u32, u32, u64, u64), u64> = HashMap::new();

    for &(epoch, row) in &rows {
        match row.kind {
            KOSM_HOST_LENS_COMMIT => {
                if !commit_overlaps_window(&row, cmd_window) {
                    continue;
                }
                let part_count = row.what & !KOSM_HOST_LENS_START_ESTIMATED;
                if part_count > 0 {
                    expected_parts.insert(CommitKey::from_row(epoch, &row), (row.pid, part_count));
                }
                if is_valid_gpu_interval(row.t[3], row.t[4]) {
                    raw_intervals_by_pid.entry(row.pid).or_default().push((row.t[3], row.t[4]));
                    *valid_gpu_commits_by_pid.entry(row.pid).or_insert(0) += 1;
                    if (row.what & KOSM_HOST_LENS_START_ESTIMATED) != 0 {
                        *starts_estimated_by_pid.entry(row.pid).or_insert(0) += 1;
                    }
                } else {
                    unstamped_by_pid.entry(row.pid).or_default().push(build_unstamped_record(
                        epoch,
                        &row,
                        &queue_ends,
                        cmd_window,
                    ));
                }
                *commit_count_by_pid.entry(row.pid).or_insert(0) += 1;
            }
            KOSM_HOST_LENS_PART => {
                if part_overlaps_window(&row, cmd_window) {
                    if is_valid_gpu_interval(row.t[3], row.t[4]) {
                        raw_intervals_by_pid.entry(row.pid).or_default().push((row.t[3], row.t[4]));
                        *valid_gpu_commits_by_pid.entry(row.pid).or_insert(0) += 1;
                        if (row.what & KOSM_HOST_LENS_START_ESTIMATED) != 0 {
                            *starts_estimated_by_pid.entry(row.pid).or_insert(0) += 1;
                        }
                    } else {
                        unstamped_by_pid.entry(row.pid).or_default().push(build_unstamped_record(
                            epoch,
                            &row,
                            &queue_ends,
                            cmd_window,
                        ));
                    }
                }
            }
            KOSM_HOST_LENS_PIPE => {
                if row.t[1] > 0 && row.t[2] >= row.t[1] {
                    let build_ns = row.t[2] - row.t[1];
                    if build_ns <= MAX_GPU_INTERVAL_NS {
                        pipe_builds_by_ctx
                            .insert((epoch, row.pid, row.ctx, row.open_serial, row.b), build_ns);
                        pipe_builds_by_hash.insert((epoch, row.pid, row.a, row.b), build_ns);
                    }
                }
                let is_wait =
                    (row.what & KOSM_HOST_LENS_PIPE_WAIT) != 0 || (row.t[3] > 0 && row.t[4] > row.t[3]);
                if is_wait
                    && row.t[3] > 0
                    && row.t[4] > row.t[3]
                    && strict_interval_overlaps_window(row.t[3], row.t[4], cmd_window)
                {
                    let wait_ns = row.t[4] - row.t[3];
                    let inline_build = (row.t[1] > 0 && row.t[2] >= row.t[1]).then_some(row.t[2] - row.t[1]);
                    if wait_ns <= MAX_GPU_INTERVAL_NS {
                        pipe_waits_by_pid.entry(row.pid).or_default().push(PipeWait {
                            epoch,
                            pid: row.pid,
                            ctx: row.ctx,
                            open_serial: row.open_serial,
                            pipeline_id: row.b,
                            wait_start: row.t[3],
                            wait_end: row.t[4],
                            build_ns: inline_build,
                            wait_ns,
                            hash: row.a,
                            kind: pipe_kind_name(row.what),
                        });
                    }
                }
            }
            _ => {}
        }
    }

    for waits in pipe_waits_by_pid.values_mut() {
        for w in waits {
            if w.build_ns.is_none() {
                w.build_ns = pipe_builds_by_ctx
                    .get(&(w.epoch, w.pid, w.ctx, w.open_serial, w.pipeline_id))
                    .or_else(|| pipe_builds_by_hash.get(&(w.epoch, w.pid, w.hash, w.pipeline_id)))
                    .copied();
            }
        }
    }

    let mut parts_lost = 0u64;
    let mut parts_lost_by_pid: HashMap<u32, u64> = HashMap::new();
    for (key, &(pid, expected)) in &expected_parts {
        let seen = observed_parts.get(key).copied().unwrap_or(0);
        if expected > seen {
            let diff = u64::from(expected - seen);
            parts_lost = parts_lost.saturating_add(diff);
            *parts_lost_by_pid.entry(pid).or_insert(0) += diff;
        }
    }

    let merged_by_pid: BTreeMap<u32, Vec<(u64, u64)>> =
        raw_intervals_by_pid.into_iter().map(|(pid, v)| (pid, merge_intervals(v))).collect();

    let coverage_windows = compute_coverage_windows(&epoch_clocks, clock.active_epochs());
    let end_incomplete_reason = handshake.filter(|h| h.end_incomplete).map(|h| match h.end {
        "timed_out" => "end_flush_timed_out",
        "failed" => "end_flush_failed",
        _ => "end_flush_incomplete",
    });

    let frame_times_pids = extract_frame_times_pids(input.guest_events);
    let fallback_guest_pids = extract_fallback_guest_pids(input.guest_events);
    let decoded_frames = decode_frame_times_detailed(input.guest_events, &clock);
    let frames_by_pid = decoded_frames.by_pid;
    let excluded_pause_by_pid = decoded_frames.excluded_pause_by_pid;
    let profile_info = decode_profile_info(input.guest_events);
    let fallback_pid = profile_info.primary_pid.or_else(|| fallback_guest_pids.first().copied());

    let command_pids: HashSet<u32> = frame_times_pids.iter().copied().collect();

    // Compute sequence-local loss over the measured frames' span when frames exist (or `cmd_window`
    // otherwise) so pre-frame overwritten prefixes, earlier torn slots, and post-window losses are
    // not blamed on the frames' time.
    let overall_loss_window = if !frames_by_pid.is_empty() {
        let lo = frames_by_pid.values().filter_map(|v| v.first().map(|f| f.start_mach_ns)).min();
        let hi = frames_by_pid.values().filter_map(|v| v.last().map(|f| f.end_mach_ns)).max();
        lo.zip(hi).or(cmd_window)
    } else {
        cmd_window
    };
    let loss_for_window = |win: Option<(u64, u64)>| -> u64 {
        compute_dylib_lost(&epoch_clocks_seq, win).saturating_add(compute_ring_lost(
            input.ring,
            &clocks_with_seq,
            win,
        ))
    };
    let rows_lost = loss_for_window(overall_loss_window);

    let mut out = JoinOutput { rows_lost, parts_lost, alignment: clock.alignment(), ..JoinOutput::default() };

    let mut seq_id = 0u64;
    let mut next_id = |tag: &str| {
        seq_id += 1;
        format!("h{helper_pid}-{tag}-{seq_id}")
    };

    let mut primary: Option<PrimaryCandidate> = None;
    let mut gpu_total_by_pid: BTreeMap<u32, u64> = BTreeMap::new();
    let mut frame_windows_by_pid: BTreeMap<u32, Vec<(u64, u64)>> = BTreeMap::new();
    let all_pids_union_ns = if let Some((win_start, win_end)) = cmd_window {
        for (&pid, intervals) in &merged_by_pid {
            gpu_total_by_pid.insert(pid, union_in_window(intervals, win_start, win_end));
        }
        let all_merged = merge_other_pids(&merged_by_pid, None);
        union_in_window(&all_merged, win_start, win_end)
    } else {
        0
    };

    let single_presenter = frames_by_pid.len() == 1;

    if !frames_by_pid.is_empty() {
        for (pid, frames) in &frames_by_pid {
            let frame_windows =
                merge_intervals(frames.iter().map(|f| (f.start_mach_ns, f.end_mach_ns)).collect());
            let span_ns: u64 = frame_windows.iter().map(|&(s, e)| e - s).sum();
            let last_frame_end = frames.last().map_or(0, |f| f.end_mach_ns);
            let pid_intervals = merged_by_pid.get(pid).map(Vec::as_slice).unwrap_or(&[]);
            let pid_commits = commit_count_by_pid.get(pid).copied().unwrap_or(0);
            let pid_valid_commits = valid_gpu_commits_by_pid.get(pid).copied().unwrap_or(0);
            let pid_gpu_span_ns = union_in_windows(pid_intervals, &frame_windows);
            gpu_total_by_pid.insert(*pid, pid_gpu_span_ns);
            frame_windows_by_pid.insert(*pid, frame_windows.clone());

            // A process without valid Metal GPU intervals (Split-ICD native Vulkan, software
            // rendering, or commits whose GPU start/end stamps were all zero) must never receive
            // 0 % busy or a bound verdict; explain why in `lens.status`.
            if pid_valid_commits == 0 && pid_gpu_span_ns == 0 && clock.has_clock_lines() {
                let ts_wall = clock.mach_to_wall_ns(last_frame_end).unwrap_or(input.host_bracket.to_wall_ns);
                let (reason, detail) = if pid_commits > 0 {
                    (
                        "no_gpu_timestamps",
                        "Kosmodrom commits were recorded for this process, but none carried valid Metal GPU timestamps; GPU time and bound are not known.",
                    )
                } else {
                    (
                        "no_kosm_commits",
                        "No Kosmodrom Metal commits were recorded for this process (native Vulkan over Split-ICD, software rendering, or a host library without GPU row reporting gives no Metal GPU times).",
                    )
                };
                out.events.push(make_host_event(
                    next_id("st"),
                    ts_wall,
                    clock.host_wall_to_guest_ns(ts_wall),
                    input.vm_name,
                    "lens.status",
                    Some(*pid),
                    json!({
                        "gpu_times": "none",
                        "reason": reason,
                        "detail": detail,
                    }),
                ));
                continue;
            }

            let pid_span = frames.first().map(|f| f.start_mach_ns).zip(frames.last().map(|f| f.end_mach_ns));
            let pid_rows_lost = loss_for_window(pid_span);
            let pid_parts_lost = parts_lost_by_pid.get(pid).copied().unwrap_or(0);
            let pid_surviving: u64 =
                rows.iter().filter(|(_, r)| r.pid == *pid && row_touches_command_window(r, pid_span)).count()
                    as u64;
            let pid_unstamped = unstamped_by_pid.get(pid).map(Vec::as_slice).unwrap_or(&[]);
            let (effective_coverage, unstamped_in_frames) =
                apply_unstamped_to_coverage(&coverage_windows, pid_unstamped, frames);
            let (covered_pct, coverage_incomplete) = compute_coverage(
                &coverage_windows,
                &effective_coverage,
                &frame_windows,
                span_ns,
                pid_surviving,
                pid_rows_lost,
                pid_parts_lost,
                0,
            );
            let incomplete_reason = coverage_incomplete.or(end_incomplete_reason);
            let has_full_coverage =
                covered_pct >= MIN_VERDICT_COVERAGE_PCT && end_incomplete_reason.is_none();

            let busiest_ms = profile_info.busiest_for(*pid, single_presenter);
            let mut per_frame_gpu_ns = Vec::with_capacity(frames.len());
            let mut per_frame_dur_ns = Vec::with_capacity(frames.len());
            let mut per_frame_ratios: Vec<(u64, u64)> = Vec::with_capacity(frames.len());
            let mut gpu_bound_frames = 0u64;

            struct FrameMetric {
                frame: GuestFrame,
                gpu_ns: u64,
                gpu_bound: bool,
            }
            let mut metrics = Vec::with_capacity(frames.len());

            for f in frames {
                let gpu_ns = union_in_window(pid_intervals, f.start_mach_ns, f.end_mach_ns);
                per_frame_gpu_ns.push(gpu_ns);
                per_frame_dur_ns.push(f.dur_ns);
                per_frame_ratios.push((gpu_ns, f.dur_ns));
                let gpu_bound = is_frame_gpu_bound(gpu_ns, f.dur_ns);
                if gpu_bound {
                    gpu_bound_frames += 1;
                }
                metrics.push(FrameMetric { frame: *f, gpu_ns, gpu_bound });
            }

            per_frame_gpu_ns.sort_unstable();
            per_frame_dur_ns.sort_unstable();
            per_frame_ratios.sort_unstable_by(|&(g1, d1), &(g2, d2)| {
                (u128::from(g1) * u128::from(d2)).cmp(&(u128::from(g2) * u128::from(d1)))
            });

            let p50_gpu_ns = percentile_sorted(&per_frame_gpu_ns, 50).unwrap_or(0);
            let p95_gpu_ns = percentile_sorted(&per_frame_gpu_ns, 95).unwrap_or(0);
            let max_gpu_ns = per_frame_gpu_ns.last().copied().unwrap_or(0);
            let p50_frame_ns = percentile_sorted(&per_frame_dur_ns, 50).unwrap_or(0);
            let p50_ratio_idx = per_frame_ratios.len().div_ceil(2).saturating_sub(1);
            let (med_ratio_gpu, med_ratio_dur) = per_frame_ratios[p50_ratio_idx];

            // Single run-level bound decision from medians of the same frame population:
            // GPU if median(GPU / frame) >= 0.85, else CPU if busiest_thread_ms / median(frame) >= 0.85,
            // else wait (omitted if coverage < 95% or busiest_thread_ms is unknown for this process).
            let overall_bound = if !has_full_coverage {
                None
            } else if is_frame_gpu_bound(med_ratio_gpu, med_ratio_dur) {
                Some(FrameBound::Gpu)
            } else if let Some(b_ms) = busiest_ms {
                if p50_frame_ns > 0 {
                    let frame_ms = p50_frame_ns as f64 / 1e6;
                    if b_ms * 100.0 >= (BOUND_THRESHOLD_PCT as f64) * frame_ms {
                        Some(FrameBound::Cpu)
                    } else {
                        Some(FrameBound::Wait)
                    }
                } else {
                    None
                }
            } else {
                None
            };

            let pct = busy_pct(pid_gpu_span_ns, span_ns);
            let others_intervals = merge_other_pids(&merged_by_pid, Some(*pid));
            let others_gpu_ns = union_in_windows(&others_intervals, &frame_windows);
            let others_pct = busy_pct(others_gpu_ns, span_ns);

            // Pick up to 8 slowest frames and attach shader pipeline waits clipped to each frame.
            metrics.sort_by(|a, b| {
                b.frame.dur_ns.cmp(&a.frame.dur_ns).then_with(|| a.frame.frame.cmp(&b.frame.frame))
            });
            let waits = pipe_waits_by_pid.get(pid).map(Vec::as_slice).unwrap_or(&[]);
            let mut slowest_json = Vec::with_capacity(MAX_SLOWEST_FRAMES.min(metrics.len()));
            for m in metrics.iter().take(MAX_SLOWEST_FRAMES) {
                let mut frame_waits: Vec<(&PipeWait, u64)> = waits
                    .iter()
                    .filter_map(|w| {
                        let overlap = w
                            .wait_end
                            .min(m.frame.end_mach_ns)
                            .saturating_sub(w.wait_start.max(m.frame.start_mach_ns));
                        (overlap > 0).then_some((w, overlap))
                    })
                    .collect();
                frame_waits
                    .sort_by(|(wa, oa), (wb, ob)| ob.cmp(oa).then_with(|| wb.wait_ns.cmp(&wa.wait_ns)));
                let mut entry = Map::new();
                entry.insert("frame".into(), json!(m.frame.frame));
                entry.insert("frame_ms".into(), json!(round_tenths_ms(m.frame.dur_ns)));
                entry.insert("gpu_ms".into(), json!(round_tenths_ms(m.gpu_ns)));
                if has_full_coverage {
                    entry.insert("gpu_bound".into(), json!(m.gpu_bound));
                }
                if !frame_waits.is_empty() {
                    let list: Vec<Value> = frame_waits
                        .into_iter()
                        .take(MAX_PIPE_WAITS_PER_FRAME)
                        .map(|(w, overlap_ns)| {
                            let mut obj = Map::new();
                            obj.insert("hash".into(), json!(format!("{:016x}", w.hash)));
                            obj.insert("kind".into(), json!(w.kind));
                            if let Some(build_ns) = w.build_ns {
                                obj.insert("build_ms".into(), json!(round_tenths_ms(build_ns)));
                            }
                            obj.insert("wait_ms".into(), json!(round_tenths_ms(overlap_ns)));
                            if overlap_ns < w.wait_ns {
                                obj.insert("total_wait_ms".into(), json!(round_tenths_ms(w.wait_ns)));
                            }
                            Value::Object(obj)
                        })
                        .collect();
                    entry.insert("pipe_waits".into(), Value::Array(list));
                }
                slowest_json.push(Value::Object(entry));
            }

            let mut data = Map::new();
            data.insert("pid".into(), json!(*pid));
            data.insert("scope".into(), json!("process"));
            data.insert("frames".into(), json!(frames.len() as u64));
            data.insert("covered_pct".into(), json!(covered_pct));
            if let Some(why) = incomplete_reason {
                data.insert("incomplete_reason".into(), json!(why));
            }
            if let Some(&excluded) = excluded_pause_by_pid.get(pid).filter(|&&n| n > 0) {
                data.insert("excluded_pause_frames".into(), json!(excluded));
            }
            data.insert(
                "gpu_ms".into(),
                json!({
                    "p50": round_tenths_ms(p50_gpu_ns),
                    "p95": round_tenths_ms(p95_gpu_ns),
                    "max": round_tenths_ms(max_gpu_ns),
                }),
            );
            data.insert("frame_p50_ms".into(), json!(round_tenths_ms(p50_frame_ns)));
            data.insert("busy_pct".into(), json!(pct));
            if let Some(b) = overall_bound {
                data.insert("bound".into(), json!(bound_str(b)));
            }
            if has_full_coverage {
                data.insert("gpu_bound_frames".into(), json!(gpu_bound_frames));
            }
            data.insert("others_busy_pct".into(), json!(others_pct));
            data.insert("commits".into(), json!(pid_commits));
            if let Some(&est) = starts_estimated_by_pid.get(pid).filter(|&&n| n > 0) {
                data.insert("starts_estimated".into(), json!(est));
            }
            if unstamped_in_frames > 0 {
                data.insert("unstamped_commits".into(), json!(unstamped_in_frames));
            }
            data.insert("gpu_total_ms".into(), json!(round_tenths_ms(pid_gpu_span_ns)));
            data.insert("clock".into(), json!(clock.alignment().as_str()));
            if let Some(hs) = handshake {
                data.insert("handshake".into(), json!({ "start": hs.start, "end": hs.end }));
            }
            if pid_rows_lost > 0 {
                data.insert("rows_lost".into(), json!(pid_rows_lost));
            }
            if pid_parts_lost > 0 {
                data.insert("parts_lost".into(), json!(pid_parts_lost));
            }
            data.insert("slowest".into(), Value::Array(slowest_json));

            let ts_wall = clock.mach_to_wall_ns(last_frame_end).unwrap_or(input.host_bracket.to_wall_ns);
            let event_index = out.events.len();
            out.events.push(make_host_event(
                next_id("gf"),
                ts_wall,
                clock.host_wall_to_guest_ns(ts_wall),
                input.vm_name,
                "gpu.frames",
                Some(*pid),
                Value::Object(data),
            ));

            if has_full_coverage {
                let candidate = PrimaryCandidate {
                    frames: frames.len() as u64,
                    gpu_total_ns: pid_gpu_span_ns,
                    event_index,
                    digest_gpu: DigestGpu {
                        frame_ms: Some(round_tenths_ms(p50_gpu_ns)),
                        busy_pct: Some(pct),
                        bound: overall_bound,
                    },
                };
                let is_better = primary.as_ref().is_none_or(|cur| {
                    (candidate.gpu_total_ns, candidate.frames) > (cur.gpu_total_ns, cur.frames)
                });
                if is_better {
                    primary = Some(candidate);
                }
            }
        }
    } else if frame_times_pids.is_empty()
        && let Some((win_start, win_end)) = cmd_window
        && win_end > win_start
    {
        // Older guest without `frame.times` or a zero-frame compute run.
        // Never substitute whole-machine GPU activity when a specific guest PID is known!
        let span_ns = win_end - win_start;
        let cmd_windows = [(win_start, win_end)];
        let ts_wall = clock.mach_to_wall_ns(win_end).unwrap_or(input.host_bracket.to_wall_ns);

        if let Some(pid) = fallback_pid {
            let pid_parts_lost = parts_lost_by_pid.get(&pid).copied().unwrap_or(0);
            let pid_surviving: u64 = rows
                .iter()
                .filter(|(_, r)| r.pid == pid && row_touches_command_window(r, cmd_window))
                .count() as u64;
            let pid_unstamped_count = unstamped_by_pid.get(&pid).map_or(0, |v| v.len() as u64);
            let (covered_pct, coverage_incomplete) = compute_coverage(
                &coverage_windows,
                &coverage_windows,
                &cmd_windows,
                span_ns,
                pid_surviving,
                rows_lost,
                pid_parts_lost,
                pid_unstamped_count,
            );
            let incomplete_reason = coverage_incomplete.or(end_incomplete_reason);
            let has_full_coverage =
                covered_pct >= MIN_VERDICT_COVERAGE_PCT && end_incomplete_reason.is_none();
            let pid_intervals = merged_by_pid.get(&pid).map(Vec::as_slice).unwrap_or(&[]);
            let pid_commits = commit_count_by_pid.get(&pid).copied().unwrap_or(0);
            let pid_valid_commits = valid_gpu_commits_by_pid.get(&pid).copied().unwrap_or(0);
            let gpu_ns = union_in_window(pid_intervals, win_start, win_end);

            if pid_valid_commits > 0 || gpu_ns > 0 {
                let others_intervals = merge_other_pids(&merged_by_pid, Some(pid));
                let pct = busy_pct(gpu_ns, span_ns);
                let others_pct = busy_pct(union_in_window(&others_intervals, win_start, win_end), span_ns);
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
                if let Some(&est) = starts_estimated_by_pid.get(&pid).filter(|&&n| n > 0) {
                    data.insert("starts_estimated".into(), json!(est));
                }
                if pid_unstamped_count > 0 {
                    data.insert("unstamped_commits".into(), json!(pid_unstamped_count));
                }
                data.insert("gpu_total_ms".into(), json!(round_tenths_ms(gpu_ns)));
                if let Some(hs) = handshake {
                    data.insert("handshake".into(), json!({ "start": hs.start, "end": hs.end }));
                }
                if rows_lost > 0 {
                    data.insert("rows_lost".into(), json!(rows_lost));
                }
                if pid_parts_lost > 0 {
                    data.insert("parts_lost".into(), json!(pid_parts_lost));
                }
                out.events.push(make_host_event(
                    next_id("gf"),
                    ts_wall,
                    clock.host_wall_to_guest_ns(ts_wall),
                    input.vm_name,
                    "gpu.frames",
                    Some(pid),
                    Value::Object(data),
                ));
                if has_full_coverage {
                    out.digest_gpu = Some(DigestGpu { frame_ms: None, busy_pct: Some(pct), bound: None });
                }
            } else if clock.has_clock_lines() {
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
                out.events.push(make_host_event(
                    next_id("st"),
                    ts_wall,
                    clock.host_wall_to_guest_ns(ts_wall),
                    input.vm_name,
                    "lens.status",
                    Some(pid),
                    json!({
                        "gpu_times": "none",
                        "reason": reason,
                        "detail": detail,
                    }),
                ));
            }
        } else {
            // No guest PID is known at all: emit an explicit machine-wide summary and keep it out
            // of per-command `digest.gpu`.
            let all_surviving: u64 =
                rows.iter().filter(|(_, r)| row_touches_command_window(r, cmd_window)).count() as u64;
            let all_unstamped: u64 = unstamped_by_pid.values().map(|v| v.len() as u64).sum();
            let (covered_pct, coverage_incomplete) = compute_coverage(
                &coverage_windows,
                &coverage_windows,
                &cmd_windows,
                span_ns,
                all_surviving,
                rows_lost,
                parts_lost,
                all_unstamped,
            );
            let incomplete_reason = coverage_incomplete.or(end_incomplete_reason);
            let all_intervals = merge_other_pids(&merged_by_pid, None);
            let total_commits: u64 = commit_count_by_pid.values().copied().sum();
            let total_valid: u64 = valid_gpu_commits_by_pid.values().copied().sum();
            let gpu_ns = union_in_window(&all_intervals, win_start, win_end);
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
                let total_est: u64 = starts_estimated_by_pid.values().copied().sum();
                if total_est > 0 {
                    data.insert("starts_estimated".into(), json!(total_est));
                }
                if all_unstamped > 0 {
                    data.insert("unstamped_commits".into(), json!(all_unstamped));
                }
                data.insert("gpu_total_ms".into(), json!(round_tenths_ms(gpu_ns)));
                if let Some(hs) = handshake {
                    data.insert("handshake".into(), json!({ "start": hs.start, "end": hs.end }));
                }
                if rows_lost > 0 {
                    data.insert("rows_lost".into(), json!(rows_lost));
                }
                if parts_lost > 0 {
                    data.insert("parts_lost".into(), json!(parts_lost));
                }
                out.events.push(make_host_event(
                    next_id("gf"),
                    ts_wall,
                    clock.host_wall_to_guest_ns(ts_wall),
                    input.vm_name,
                    "gpu.frames",
                    None,
                    Value::Object(data),
                ));
            }
        }
    }

    // If a PID declared `frame.times` but ALL of its frames were excluded due to pause/offset
    // uncertainty, surface a `lens.status` explaining why no GPU frame verdict was produced.
    for (&pid, &excluded) in &excluded_pause_by_pid {
        if excluded > 0 && !frames_by_pid.contains_key(&pid) {
            let ts_wall = input.host_bracket.to_wall_ns;
            out.events.push(make_host_event(
                next_id("st"),
                ts_wall,
                clock.host_wall_to_guest_ns(ts_wall),
                input.vm_name,
                "lens.status",
                Some(pid),
                json!({
                    "reason": "clock_offset_changed",
                    "excluded_pause_frames": excluded,
                    "detail": "All frames for this process crossed a VM pause or uncertain counter_offset transition and were excluded.",
                }),
            ));
        }
    }

    if let Some(best) = primary {
        if let Some(data) = out.events.get_mut(best.event_index).and_then(|e| e["data"].as_object_mut()) {
            data.insert("primary".into(), json!(true));
        }
        out.digest_gpu = Some(best.digest_gpu);
    }

    // Aggregate GPU faults belonging to ALL known command PIDs (both presenting PIDs from
    // `frame.times` and non-presenting child PIDs from other guest diagnostic events).
    let fault_pids: HashSet<u32> =
        command_pids.iter().copied().chain(fallback_guest_pids.iter().copied()).collect();
    let fault_summary = faults::collect_gpu_faults(
        &rows,
        &fault_pids,
        cmd_window,
        &clock,
        input.refused_logs,
        input.vm_name,
        helper_pid,
    );
    out.host_faults = fault_summary.total_faults;
    out.matched_refused_ids = fault_summary.matched_refused_ids;
    out.events.extend(fault_summary.events);

    if input.deep {
        let deep_ctx = way::DeepContext {
            vm_name: input.vm_name,
            clock: &clock,
            cmd_window,
            fallback_wall_ns: input.host_bracket.to_wall_ns,
            guest_events: input.guest_events,
            frames_by_pid: &frames_by_pid,
            frame_windows_by_pid: &frame_windows_by_pid,
            merged_by_pid: &merged_by_pid,
            gpu_total_by_pid: &gpu_total_by_pid,
            all_pids_union_ns,
            rows: &rows,
            command_pids: &command_pids,
            fallback_pid,
            has_any_known_pid: !command_pids.is_empty() || !fallback_guest_pids.is_empty(),
        };
        let deep_out = way::build_deep_events(&deep_ctx, &mut next_id);
        out.consumed_guest_frame_way = deep_out.consumed_guest_frame_way;
        out.consumed_guest_frame_read = deep_out.consumed_guest_frame_read;
        out.events.extend(deep_out.events);
    }

    if clock.has_offset_mismatch() {
        let ts_wall = input.host_bracket.to_wall_ns;
        out.events.push(make_host_event(
            next_id("st"),
            ts_wall,
            clock.host_wall_to_guest_ns(ts_wall),
            input.vm_name,
            "lens.status",
            None,
            json!({
                "reason": "clock_offset_changed",
                "detail": "VM counter_offset changed between the command's start and end without an in-window clock line; guest and host times do not fit.",
            }),
        ));
    }
    if rows_lost > 0 && !out.events.iter().any(|e| e["kind"] == "gpu.frames") {
        let ts_wall = input.host_bracket.to_wall_ns;
        out.events.push(make_host_event(
            next_id("st"),
            ts_wall,
            clock.host_wall_to_guest_ns(ts_wall),
            input.vm_name,
            "lens.status",
            None,
            json!({
                "rows_lost": rows_lost,
                "parts_lost": parts_lost,
                "detail": "Some host GPU Lens rows were overwritten before they could be read.",
            }),
        ));
    }

    out
}

fn merge_other_pids(by_pid: &BTreeMap<u32, Vec<(u64, u64)>>, exclude: Option<u32>) -> Vec<(u64, u64)> {
    let mut all = Vec::new();
    for (&pid, intervals) in by_pid {
        if exclude == Some(pid) {
            continue;
        }
        all.extend_from_slice(intervals);
    }
    merge_intervals(all)
}

fn is_frame_gpu_bound(gpu_ns: u64, frame_ns: u64) -> bool {
    frame_ns > 0 && u128::from(gpu_ns) * 100 >= u128::from(frame_ns) * u128::from(BOUND_THRESHOLD_PCT)
}

fn bound_str(bound: FrameBound) -> &'static str {
    match bound {
        FrameBound::Gpu => "gpu",
        FrameBound::Cpu => "cpu",
        FrameBound::Wait => "wait",
        FrameBound::Unknown => "unknown",
    }
}

pub(crate) fn make_host_event(
    id: String,
    ts_ns: u64,
    guest_ts_ns: Option<u64>,
    vm: &str,
    kind: &str,
    pid: Option<u32>,
    data: Value,
) -> Value {
    json!({
        "id": id,
        "ts_ns": ts_ns,
        "guest_ts_ns": guest_ts_ns,
        "source": "host",
        "vm": vm,
        "kind": kind,
        "pid": pid,
        "proc": Value::Null,
        "data": data,
    })
}

#[cfg(test)]
mod review_deep_tests;
#[cfg(test)]
mod review_second_tests;
#[cfg(test)]
mod review_tests;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod way_tests;
