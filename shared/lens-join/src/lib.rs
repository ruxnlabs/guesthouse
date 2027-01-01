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
pub mod faults;
pub mod guest_events;
pub mod intervals;
pub mod passes;
pub mod way;

pub use clock::{ClockAlignment, ClockModel, HostClockBracket, MappedTime, guest_ahead_ns};
pub use faults::{HostFaultSummary, RefusedPipelineLog, pipe_kind_name};
pub use guest_events::{
    DecodedFrameTimes, GuestFrame, GuestProfileInfo, decode_base64, decode_frame_times,
    decode_frame_times_detailed, decode_profile_info, decode_uleb128_list, encode_uleb128_base64,
    extract_fallback_guest_pids, extract_frame_times_pids,
};
pub use intervals::{
    busy_pct, merge_intervals, percentile_sorted, round_hundredths_ms, round_hundredths_ms_signed,
    round_tenths_ms, share_tenths_pct, union_in_window, union_in_windows,
};
pub use way::{GuestReadRow, GuestWayRow, ProducerId, decode_guest_frame_read, decode_guest_frame_way};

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
const MIN_VERDICT_COVERAGE_PCT: u8 = 95;
/// Single GPU interval sanity cap (1 hour in ns).
const MAX_GPU_INTERVAL_NS: u64 = 3_600_000_000_000;
/// Grace window after the last active clock line of a live Commit-A helper (`last_clock_mach_ns > 0`)
/// before treating the tail as uncovered.
const LIVE_CLOCK_STALE_GRACE_NS: u64 = 500_000_000;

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
    pub ctx: u16,
    pub queue: u16,
    pub open_serial: u32,
    pub commit_no: u64,
}

impl CommitKey {
    pub(crate) fn from_row(epoch: u32, row: &KosmLensRow) -> Self {
        Self { epoch, ctx: row.ctx, queue: row.queue, open_serial: row.open_serial, commit_no: row.commit_no }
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
    digest_gpu: DigestGpu,
}

/// Runs the pure guest + Mac GPU join over a parsed `lens-gpu.bin` ring.
pub fn join_gpu(input: &JoinInput<'_>) -> JoinOutput {
    let mut clock_lines = Vec::new();
    let mut epoch_clock_pairs = Vec::new();
    let mut epoch_clocks: BTreeMap<u32, Vec<ClockLine>> = BTreeMap::new();
    let mut rows: Vec<(u32, KosmLensRow)> = Vec::new();
    // Track previous GPU end per `(epoch, pid, ctx, queue, open_serial)` in publication order so
    // older dylibs that leave `t[3] == 0` with `t[4] > 0` (e.g. RT build commits) get their start
    // estimated as `max(submit, prev_end_on_queue)` and flagged with `START_ESTIMATED`.
    let mut prev_gpu_end_by_queue: HashMap<(u32, u32, u16, u16, u32), u64> = HashMap::new();

    for rec in &input.ring.records {
        match rec.body {
            GpuRingBody::Clock(clock) => {
                clock_lines.push(clock);
                epoch_clock_pairs.push((rec.helper_epoch, clock));
                epoch_clocks.entry(rec.helper_epoch).or_default().push(clock);
            }
            GpuRingBody::Row(mut row) => {
                // Unknown row kinds are ignored cleanly for forward compatibility with newer dylibs.
                if (1..=8).contains(&row.kind) {
                    if matches!(row.kind, KOSM_HOST_LENS_COMMIT | KOSM_HOST_LENS_PART) {
                        let qkey = (rec.helper_epoch, row.pid, row.ctx, row.queue, row.open_serial);
                        if row.t[3] == 0 && row.t[4] > 0 {
                            let prev_end = prev_gpu_end_by_queue.get(&qkey).copied().unwrap_or(0);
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
                        if row.t[4] > 0 {
                            prev_gpu_end_by_queue
                                .entry(qkey)
                                .and_modify(|e| *e = (*e).max(row.t[4]))
                                .or_insert(row.t[4]);
                        }
                    }
                    rows.push((rec.helper_epoch, row));
                }
            }
        }
    }

    let clock = ClockModel::build_with_epochs(input.clock_sync, &epoch_clock_pairs, input.host_bracket);
    let helper_pid = input.ring.header.helper_pid;
    let cmd_window = clock.command_window_mach_ns();

    let dylib_lost = compute_dylib_lost(&epoch_clocks, cmd_window);
    let ring_lost = compute_ring_lost(input.ring, &clock_lines, cmd_window);
    // `ring_lost` already includes `in_ring_missing` (torn slots and truncated tail slots counted once).
    let rows_lost = dylib_lost.saturating_add(ring_lost);

    // Index ALL PART rows before window filtering so an early PART from before `cmd_window`
    // belonging to a COMMIT that overlaps `cmd_window` is never miscounted as `parts_lost`.
    let mut observed_parts: HashMap<CommitKey, u32> = HashMap::new();
    for &(epoch, row) in &rows {
        if row.kind == KOSM_HOST_LENS_PART {
            *observed_parts.entry(CommitKey::from_row(epoch, &row)).or_insert(0) += 1;
        }
    }

    let mut expected_parts: HashMap<CommitKey, u32> = HashMap::new();
    let mut raw_intervals_by_pid: BTreeMap<u32, Vec<(u64, u64)>> = BTreeMap::new();
    let mut commit_count_by_pid: BTreeMap<u32, u64> = BTreeMap::new();
    let mut valid_gpu_commits_by_pid: BTreeMap<u32, u64> = BTreeMap::new();
    let mut starts_estimated_by_pid: BTreeMap<u32, u64> = BTreeMap::new();
    let mut surviving_in_cmd = 0u64;
    let mut pipe_waits_by_pid: BTreeMap<u32, Vec<PipeWait>> = BTreeMap::new();
    // P1 emits build completion (`t[1..2]`) and wait (`PIPE_WAIT`, `t[3..4]`) as separate PIPE
    // rows sharing `(epoch, pid, ctx, open_serial, pipeline_id = b)` / `(epoch, pid, hash = a, b)`.
    let mut pipe_builds_by_ctx: HashMap<(u32, u32, u16, u32, u64), u64> = HashMap::new();
    let mut pipe_builds_by_hash: HashMap<(u32, u32, u64, u64), u64> = HashMap::new();

    for &(epoch, row) in &rows {
        if row_touches_command_window(&row, cmd_window) {
            surviving_in_cmd = surviving_in_cmd.saturating_add(1);
        }
        match row.kind {
            KOSM_HOST_LENS_COMMIT => {
                if !commit_overlaps_window(&row, cmd_window) {
                    continue;
                }
                let part_count = row.what & !KOSM_HOST_LENS_START_ESTIMATED;
                if part_count > 0 {
                    expected_parts.insert(CommitKey::from_row(epoch, &row), part_count);
                }
                if is_valid_gpu_interval(row.t[3], row.t[4]) {
                    raw_intervals_by_pid.entry(row.pid).or_default().push((row.t[3], row.t[4]));
                    *valid_gpu_commits_by_pid.entry(row.pid).or_insert(0) += 1;
                    if (row.what & KOSM_HOST_LENS_START_ESTIMATED) != 0 {
                        *starts_estimated_by_pid.entry(row.pid).or_insert(0) += 1;
                    }
                }
                *commit_count_by_pid.entry(row.pid).or_insert(0) += 1;
            }
            KOSM_HOST_LENS_PART => {
                if is_valid_gpu_interval(row.t[3], row.t[4]) && part_overlaps_window(&row, cmd_window) {
                    raw_intervals_by_pid.entry(row.pid).or_default().push((row.t[3], row.t[4]));
                    *valid_gpu_commits_by_pid.entry(row.pid).or_insert(0) += 1;
                    if (row.what & KOSM_HOST_LENS_START_ESTIMATED) != 0 {
                        *starts_estimated_by_pid.entry(row.pid).or_insert(0) += 1;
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
    for (key, expected) in &expected_parts {
        let seen = observed_parts.get(key).copied().unwrap_or(0);
        if *expected > seen {
            parts_lost = parts_lost.saturating_add(u64::from(*expected - seen));
        }
    }

    let merged_by_pid: BTreeMap<u32, Vec<(u64, u64)>> =
        raw_intervals_by_pid.into_iter().map(|(pid, v)| (pid, merge_intervals(v))).collect();

    let coverage_windows = compute_coverage_windows(
        &epoch_clocks,
        &rows,
        clock.active_epochs(),
        cmd_window,
        input.ring.header.last_clock_mach_ns > 0,
    );
    let total_lost = rows_lost.saturating_add(parts_lost);

    let frame_times_pids = extract_frame_times_pids(input.guest_events);
    let fallback_guest_pids = extract_fallback_guest_pids(input.guest_events);
    let decoded_frames = decode_frame_times_detailed(input.guest_events, &clock);
    let frames_by_pid = decoded_frames.by_pid;
    let excluded_pause_by_pid = decoded_frames.excluded_pause_by_pid;
    let profile_info = decode_profile_info(input.guest_events);
    let fallback_pid = profile_info.primary_pid.or_else(|| fallback_guest_pids.first().copied());

    let command_pids: HashSet<u32> = frame_times_pids.iter().copied().collect();

    let mut out = JoinOutput { rows_lost, parts_lost, alignment: clock.alignment(), ..JoinOutput::default() };

    let mut seq_id = 0u64;
    let mut next_id = |tag: &str| {
        seq_id += 1;
        format!("h{helper_pid}-{tag}-{seq_id}")
    };

    let mut primary: Option<PrimaryCandidate> = None;
    let mut gpu_total_by_pid: BTreeMap<u32, u64> = BTreeMap::new();
    if let Some((win_start, win_end)) = cmd_window {
        for (&pid, intervals) in &merged_by_pid {
            gpu_total_by_pid.insert(pid, union_in_window(intervals, win_start, win_end));
        }
    }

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

            let (covered_pct, incomplete_reason) = compute_coverage(
                &coverage_windows,
                &frame_windows,
                span_ns,
                surviving_in_cmd,
                total_lost,
                rows_lost,
                parts_lost,
            );
            let has_full_coverage = covered_pct >= MIN_VERDICT_COVERAGE_PCT;

            let busiest_ms = profile_info.busiest_for(*pid, single_presenter);
            let mut per_frame_gpu_ns = Vec::with_capacity(frames.len());
            let mut per_frame_dur_ns = Vec::with_capacity(frames.len());
            let mut per_frame_gpu_ratio_bp = Vec::with_capacity(frames.len());
            let mut by_gpu = 0u64;
            let mut by_cpu = 0u64;
            let mut by_wait = 0u64;
            let mut by_unknown = 0u64;

            struct FrameMetric {
                frame: GuestFrame,
                gpu_ns: u64,
                bound: Option<FrameBound>,
            }
            let mut metrics = Vec::with_capacity(frames.len());

            for f in frames {
                let gpu_ns = union_in_window(pid_intervals, f.start_mach_ns, f.end_mach_ns);
                per_frame_gpu_ns.push(gpu_ns);
                per_frame_dur_ns.push(f.dur_ns);
                let gpu_bp = if f.dur_ns > 0 {
                    ((u128::from(gpu_ns) * 10_000) / u128::from(f.dur_ns)).min(10_000) as u64
                } else {
                    0
                };
                per_frame_gpu_ratio_bp.push(gpu_bp);

                let frame_bound = classify_frame_bound(gpu_ns, f.dur_ns, busiest_ms);
                match frame_bound {
                    Some(FrameBound::Gpu) => by_gpu += 1,
                    Some(FrameBound::Cpu) => by_cpu += 1,
                    Some(FrameBound::Wait) => by_wait += 1,
                    _ => by_unknown += 1,
                }
                metrics.push(FrameMetric { frame: *f, gpu_ns, bound: frame_bound });
            }

            per_frame_gpu_ns.sort_unstable();
            per_frame_dur_ns.sort_unstable();
            per_frame_gpu_ratio_bp.sort_unstable();

            let p50_gpu_ns = percentile_sorted(&per_frame_gpu_ns, 50).unwrap_or(0);
            let p95_gpu_ns = percentile_sorted(&per_frame_gpu_ns, 95).unwrap_or(0);
            let max_gpu_ns = per_frame_gpu_ns.last().copied().unwrap_or(0);
            let p50_frame_ns = percentile_sorted(&per_frame_dur_ns, 50).unwrap_or(0);
            let p50_gpu_bp = percentile_sorted(&per_frame_gpu_ratio_bp, 50).unwrap_or(0);

            let overall_bound = if !has_full_coverage {
                None
            } else if p50_gpu_bp >= BOUND_THRESHOLD_PCT * 100 {
                Some(FrameBound::Gpu)
            } else if let Some(b_ms) = busiest_ms {
                if p50_frame_ns > 0 {
                    let frame_ms = p50_frame_ns as f64 / 1e6;
                    if b_ms >= 0.85 * frame_ms { Some(FrameBound::Cpu) } else { Some(FrameBound::Wait) }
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

            // Pick up to 8 slowest frames and attach overlapping shader pipeline waits.
            metrics.sort_by(|a, b| {
                b.frame.dur_ns.cmp(&a.frame.dur_ns).then_with(|| a.frame.frame.cmp(&b.frame.frame))
            });
            let waits = pipe_waits_by_pid.get(pid).map(Vec::as_slice).unwrap_or(&[]);
            let mut slowest_json = Vec::with_capacity(MAX_SLOWEST_FRAMES.min(metrics.len()));
            for m in metrics.iter().take(MAX_SLOWEST_FRAMES) {
                let mut frame_waits: Vec<&PipeWait> = waits
                    .iter()
                    .filter(|w| w.wait_start < m.frame.end_mach_ns && w.wait_end > m.frame.start_mach_ns)
                    .collect();
                frame_waits.sort_by_key(|a| std::cmp::Reverse(a.wait_ns));
                let mut entry = Map::new();
                entry.insert("frame".into(), json!(m.frame.frame));
                entry.insert("frame_ms".into(), json!(round_tenths_ms(m.frame.dur_ns)));
                entry.insert("gpu_ms".into(), json!(round_tenths_ms(m.gpu_ns)));
                if has_full_coverage && let Some(b) = m.bound {
                    entry.insert("bound".into(), json!(bound_str(b)));
                }
                if !frame_waits.is_empty() {
                    let list: Vec<Value> = frame_waits
                        .into_iter()
                        .take(MAX_PIPE_WAITS_PER_FRAME)
                        .map(|w| {
                            let mut obj = Map::new();
                            obj.insert("hash".into(), json!(format!("{:016x}", w.hash)));
                            obj.insert("kind".into(), json!(w.kind));
                            if let Some(build_ns) = w.build_ns {
                                obj.insert("build_ms".into(), json!(round_tenths_ms(build_ns)));
                            }
                            obj.insert("wait_ms".into(), json!(round_tenths_ms(w.wait_ns)));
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
            data.insert("busy_pct".into(), json!(pct));
            if let Some(b) = overall_bound {
                data.insert("bound".into(), json!(bound_str(b)));
            }
            if by_unknown == 0 {
                data.insert("by_bound".into(), json!({ "gpu": by_gpu, "cpu": by_cpu, "wait": by_wait }));
            } else {
                data.insert(
                    "by_bound".into(),
                    json!({ "gpu": by_gpu, "cpu": by_cpu, "wait": by_wait, "unknown": by_unknown }),
                );
            }
            data.insert("others_busy_pct".into(), json!(others_pct));
            data.insert("commits".into(), json!(pid_commits));
            if let Some(&est) = starts_estimated_by_pid.get(pid).filter(|&&n| n > 0) {
                data.insert("starts_estimated".into(), json!(est));
            }
            data.insert("gpu_total_ms".into(), json!(round_tenths_ms(pid_gpu_span_ns)));
            data.insert("clock".into(), json!(clock.alignment().as_str()));
            if rows_lost > 0 {
                data.insert("rows_lost".into(), json!(rows_lost));
            }
            if parts_lost > 0 {
                data.insert("parts_lost".into(), json!(parts_lost));
            }
            data.insert("slowest".into(), Value::Array(slowest_json));

            let ts_wall = clock.mach_to_wall_ns(last_frame_end).unwrap_or(input.host_bracket.to_wall_ns);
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
        let (covered_pct, incomplete_reason) = compute_coverage(
            &coverage_windows,
            &cmd_windows,
            span_ns,
            surviving_in_cmd,
            total_lost,
            rows_lost,
            parts_lost,
        );
        let has_full_coverage = covered_pct >= MIN_VERDICT_COVERAGE_PCT;
        let ts_wall = clock.mach_to_wall_ns(win_end).unwrap_or(input.host_bracket.to_wall_ns);

        if let Some(pid) = fallback_pid {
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
                data.insert("gpu_total_ms".into(), json!(round_tenths_ms(gpu_ns)));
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
                data.insert("gpu_total_ms".into(), json!(round_tenths_ms(gpu_ns)));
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
            merged_by_pid: &merged_by_pid,
            gpu_total_by_pid: &gpu_total_by_pid,
            rows: &rows,
            command_pids: &command_pids,
            fallback_pid,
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

/// Builds the merged Mac `mach_ns` stretches during which the active helper epoch(s) were
/// actively recording GPU rows.
fn compute_coverage_windows(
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

fn compute_coverage(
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

fn compute_dylib_lost(epoch_clocks: &BTreeMap<u32, Vec<ClockLine>>, window: Option<(u64, u64)>) -> u64 {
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

fn compute_ring_lost(ring: &ParsedGpuRing, clock_lines: &[ClockLine], window: Option<(u64, u64)>) -> u64 {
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

fn strict_interval_overlaps_window(start: u64, end: u64, window: Option<(u64, u64)>) -> bool {
    let Some((from, to)) = window else {
        return true;
    };
    start < to && end > from
}

fn commit_overlaps_window(row: &KosmLensRow, window: Option<(u64, u64)>) -> bool {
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

fn part_overlaps_window(row: &KosmLensRow, window: Option<(u64, u64)>) -> bool {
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

fn row_touches_command_window(row: &KosmLensRow, window: Option<(u64, u64)>) -> bool {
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
        guesthouse_lens_l0::KOSM_HOST_LENS_PASS => {
            if row.t[0] > 0 && row.t[2] >= row.t[0] {
                row.t[0] <= to && row.t[2] >= from
            } else {
                false
            }
        }
        _ => row.t[0] > 0 && (from..=to).contains(&row.t[0]),
    }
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

fn classify_frame_bound(gpu_ns: u64, frame_ns: u64, busiest_thread_ms: Option<f64>) -> Option<FrameBound> {
    if frame_ns == 0 {
        return None;
    }
    if u128::from(gpu_ns) * 100 >= u128::from(frame_ns) * u128::from(BOUND_THRESHOLD_PCT) {
        return Some(FrameBound::Gpu);
    }
    let b_ms = busiest_thread_ms?;
    let frame_ms = frame_ns as f64 / 1e6;
    if b_ms >= 0.85 * frame_ms { Some(FrameBound::Cpu) } else { Some(FrameBound::Wait) }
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
mod review_tests;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod way_tests;
