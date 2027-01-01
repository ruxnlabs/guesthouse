//! Portable pure-arithmetic join of guest Lens events and Mac `lens-gpu.bin` Metal rows.
//!
//! Combines:
//! - Exact guest-to-Mac clock mapping (`ClockSync.counter_*` + helper `ClockLine.counter_offset`)
//!   with wall-clock fallback for older guests.
//! - Per-PID union of `COMMIT` and `PART` GPU intervals across queues (never summing overlapping
//!   queues), per-frame GPU time percentiles, busy %, bound (`gpu`/`cpu`/`wait`), other processes'
//!   busy %, slowest frames with pipeline wait attribution, and `DigestGpu`.
//! - Host GPU fault aggregation (`SKIP`, failed `PIPE`, and `COMMIT`/`PART` Metal errors) into
//!   `render.fault` events and `digest.faults` / `LensSignal::RenderFault`.
//! - Split-ICD (native Vulkan) detection: when a process presented frames but has zero Kosmodrom
//!   `COMMIT`/`PART` rows, nothing is fabricated for its GPU and a `lens.status` note explains why.

pub mod clock;
pub mod faults;
pub mod guest_events;
pub mod intervals;
pub mod passes;
pub mod way;

pub use clock::{ClockAlignment, ClockModel, HostClockBracket, guest_ahead_ns};
pub use faults::{HostFaultSummary, RefusedPipelineLog, pipe_kind_name};
pub use guest_events::{
    GuestFrame, GuestProfileInfo, decode_base64, decode_frame_times, decode_profile_info,
    decode_uleb128_list, encode_uleb128_base64, extract_fallback_guest_pids, extract_frame_times_pids,
};
pub use intervals::{
    busy_pct, merge_intervals, percentile_sorted, round_hundredths_ms, round_hundredths_ms_signed,
    round_tenths_ms, share_tenths_pct, union_in_window,
};
pub use way::{GuestReadRow, GuestWayRow, ProducerId, decode_guest_frame_read, decode_guest_frame_way};

use guesthouse_guest_exec::ClockSync;
use guesthouse_guest_exec::lens::{DigestGpu, FrameBound};
use guesthouse_lens_l0::{
    ClockLine, GpuRingBody, KOSM_HOST_LENS_COMMIT, KOSM_HOST_LENS_PART, KOSM_HOST_LENS_PIPE,
    KOSM_HOST_LENS_PIPE_WAIT, KosmLensRow, ParsedGpuRing,
};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};

/// Maximum slowest frames listed per `gpu.frames` event.
const MAX_SLOWEST_FRAMES: usize = 8;
/// Maximum shader pipeline waits listed per slow frame.
const MAX_PIPE_WAITS_PER_FRAME: usize = 4;
/// Bound classification threshold (85% of frame duration).
const BOUND_THRESHOLD_PCT: u64 = 85;
/// Single GPU interval sanity cap (1 hour in ns).
const MAX_GPU_INTERVAL_NS: u64 = 3_600_000_000_000;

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
    /// Computed `digest.gpu` when GPU data is available for the run.
    pub digest_gpu: Option<DigestGpu>,
    /// Total count of host GPU faults attributed to the command's PIDs.
    pub host_faults: u64,
    /// IDs of `lens-events.jsonl` `kosm_pipeline_refused` rows already represented by a command
    /// `render.fault` event so they are not duplicated.
    pub matched_refused_ids: HashSet<String>,
    /// Total GPU rows lost (dylib overwrites + ring wrap-around + torn slots).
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
    let mut epoch_clocks: BTreeMap<u32, Vec<ClockLine>> = BTreeMap::new();
    let mut rows: Vec<(u32, KosmLensRow)> = Vec::new();

    for rec in &input.ring.records {
        match rec.body {
            GpuRingBody::Clock(clock) => {
                clock_lines.push(clock);
                epoch_clocks.entry(rec.helper_epoch).or_default().push(clock);
            }
            GpuRingBody::Row(row) => {
                // Unknown row kinds are ignored cleanly for forward compatibility with newer dylibs.
                if (1..=8).contains(&row.kind) {
                    rows.push((rec.helper_epoch, row));
                }
            }
        }
    }

    let clock = ClockModel::build(input.clock_sync, &clock_lines, input.host_bracket);
    let helper_pid = input.ring.header.helper_pid;
    let cmd_window = clock.command_window_mach_ns();

    let dylib_lost = compute_dylib_lost(&epoch_clocks, cmd_window);
    let ring_lost = compute_ring_lost(input.ring, &clock_lines, cmd_window);
    let rows_lost = dylib_lost.saturating_add(ring_lost).saturating_add(input.ring.torn_slots);

    // Count expected vs observed PART rows per commit (COMMIT.what = number of PARTs).
    let mut expected_parts: HashMap<CommitKey, u32> = HashMap::new();
    let mut observed_parts: HashMap<CommitKey, u32> = HashMap::new();
    let mut raw_intervals_by_pid: BTreeMap<u32, Vec<(u64, u64)>> = BTreeMap::new();
    let mut commit_count_by_pid: BTreeMap<u32, u64> = BTreeMap::new();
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
                if row.what > 0 {
                    expected_parts.insert(CommitKey::from_row(epoch, &row), row.what);
                }
                if is_valid_gpu_interval(row.t[3], row.t[4]) {
                    raw_intervals_by_pid.entry(row.pid).or_default().push((row.t[3], row.t[4]));
                }
                *commit_count_by_pid.entry(row.pid).or_insert(0) += 1;
            }
            KOSM_HOST_LENS_PART => {
                if !part_overlaps_window(&row, cmd_window) {
                    continue;
                }
                *observed_parts.entry(CommitKey::from_row(epoch, &row)).or_insert(0) += 1;
                if is_valid_gpu_interval(row.t[3], row.t[4]) {
                    raw_intervals_by_pid.entry(row.pid).or_default().push((row.t[3], row.t[4]));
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
                    && interval_overlaps_window(row.t[3], row.t[4], cmd_window)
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

    let frame_times_pids = extract_frame_times_pids(input.guest_events);
    let fallback_guest_pids = extract_fallback_guest_pids(input.guest_events);
    let frames_by_pid = decode_frame_times(input.guest_events, &clock);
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

    if !frames_by_pid.is_empty() {
        for (pid, frames) in &frames_by_pid {
            let stretch_start = frames.first().map_or(0, |f| f.start_mach_ns);
            let stretch_end = frames.last().map_or(0, |f| f.end_mach_ns);
            let stretch_ns = stretch_end.saturating_sub(stretch_start);
            let pid_intervals = merged_by_pid.get(pid).map(Vec::as_slice).unwrap_or(&[]);
            let pid_commits = commit_count_by_pid.get(pid).copied().unwrap_or(0);
            let pid_gpu_stretch_ns = union_in_window(pid_intervals, stretch_start, stretch_end);
            gpu_total_by_pid.insert(*pid, pid_gpu_stretch_ns);

            // Native Vulkan over Split-ICD submits through a separate ICD and has no COMMIT/PART rows.
            // Never report 0 % busy or a bound without Kosmodrom commits; explain why in lens_events.
            if pid_commits == 0 && pid_gpu_stretch_ns == 0 && clock.has_clock_lines() {
                let ts_wall = clock.mach_to_wall_ns(stretch_end).unwrap_or(input.host_bracket.to_wall_ns);
                out.events.push(make_host_event(
                    next_id("st"),
                    ts_wall,
                    clock.host_wall_to_guest_ns(ts_wall),
                    input.vm_name,
                    "lens.status",
                    Some(*pid),
                    json!({
                        "gpu_times": "none",
                        "reason": "no_kosm_commits",
                        "detail": "No Kosmodrom Metal commits were recorded for this process (native Vulkan over Split-ICD, software rendering, or a host library without GPU row reporting gives no Metal GPU times).",
                    }),
                ));
                continue;
            }

            let busiest_ms = profile_info.busiest_for(*pid);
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

            let overall_bound = if p50_gpu_bp >= BOUND_THRESHOLD_PCT * 100 {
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

            let pct = busy_pct(pid_gpu_stretch_ns, stretch_ns);
            let others_intervals = merge_other_pids(&merged_by_pid, Some(*pid));
            let others_gpu_ns = union_in_window(&others_intervals, stretch_start, stretch_end);
            let others_pct = busy_pct(others_gpu_ns, stretch_ns);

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
                if let Some(b) = m.bound {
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
            data.insert("frames".into(), json!(frames.len() as u64));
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
            data.insert("gpu_total_ms".into(), json!(round_tenths_ms(pid_gpu_stretch_ns)));
            data.insert("clock".into(), json!(clock.alignment().as_str()));
            if rows_lost > 0 {
                data.insert("rows_lost".into(), json!(rows_lost));
            }
            if parts_lost > 0 {
                data.insert("parts_lost".into(), json!(parts_lost));
            }
            data.insert("slowest".into(), Value::Array(slowest_json));

            let ts_wall = clock.mach_to_wall_ns(stretch_end).unwrap_or(input.host_bracket.to_wall_ns);
            out.events.push(make_host_event(
                next_id("gf"),
                ts_wall,
                clock.host_wall_to_guest_ns(ts_wall),
                input.vm_name,
                "gpu.frames",
                Some(*pid),
                Value::Object(data),
            ));

            let candidate = PrimaryCandidate {
                frames: frames.len() as u64,
                gpu_total_ns: pid_gpu_stretch_ns,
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
    } else if frame_times_pids.is_empty()
        && let Some((win_start, win_end)) = cmd_window
        && win_end > win_start
    {
        // Older guest without `frame.times` or a zero-frame compute run: report busy_pct and totals
        // without a bound or per-frame GPU time.
        let target_pid = fallback_pid.filter(|p| merged_by_pid.contains_key(p));
        let (target_intervals, others_intervals, total_commits) = match target_pid {
            Some(pid) => (
                merged_by_pid.get(&pid).cloned().unwrap_or_default(),
                merge_other_pids(&merged_by_pid, Some(pid)),
                commit_count_by_pid.get(&pid).copied().unwrap_or(0),
            ),
            None => (
                merge_other_pids(&merged_by_pid, None),
                Vec::new(),
                commit_count_by_pid.values().copied().sum(),
            ),
        };
        let gpu_ns = union_in_window(&target_intervals, win_start, win_end);
        let span_ns = win_end - win_start;
        if total_commits > 0 || gpu_ns > 0 {
            let pct = busy_pct(gpu_ns, span_ns);
            let others_pct = busy_pct(union_in_window(&others_intervals, win_start, win_end), span_ns);
            let mut data = Map::new();
            data.insert("pid".into(), target_pid.map_or(Value::Null, |p| json!(p)));
            data.insert("frames".into(), json!(0));
            data.insert("busy_pct".into(), json!(pct));
            data.insert("others_busy_pct".into(), json!(others_pct));
            data.insert("commits".into(), json!(total_commits));
            data.insert("gpu_total_ms".into(), json!(round_tenths_ms(gpu_ns)));
            if rows_lost > 0 {
                data.insert("rows_lost".into(), json!(rows_lost));
            }
            if parts_lost > 0 {
                data.insert("parts_lost".into(), json!(parts_lost));
            }
            let ts_wall = clock.mach_to_wall_ns(win_end).unwrap_or(input.host_bracket.to_wall_ns);
            out.events.push(make_host_event(
                next_id("gf"),
                ts_wall,
                clock.host_wall_to_guest_ns(ts_wall),
                input.vm_name,
                "gpu.frames",
                target_pid,
                Value::Object(data),
            ));
            out.digest_gpu = Some(DigestGpu { frame_ms: None, busy_pct: Some(pct), bound: None });
        }
    }

    if let Some(best) = primary {
        out.digest_gpu = Some(best.digest_gpu);
    }

    // Aggregate GPU faults belonging to the command's PIDs.
    let fault_pids: HashSet<u32> = if !command_pids.is_empty() {
        command_pids.clone()
    } else if !fallback_guest_pids.is_empty() {
        fallback_guest_pids.into_iter().collect()
    } else {
        HashSet::new()
    };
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
    if ring.ring_overwritten == 0 {
        return 0;
    }
    // Internal sequence gaps inside the surviving snapshot are always counted.
    let mut internal_gaps = 0u64;
    for pair in ring.records.windows(2) {
        internal_gaps =
            internal_gaps.saturating_add(pair[1].seq.saturating_sub(pair[0].seq).saturating_sub(1));
    }
    let Some((from, _)) = window else {
        return ring.ring_overwritten;
    };
    let earliest_clock = clock_lines.iter().filter(|c| c.mach_ns > 0).map(|c| c.mach_ns).min();
    if earliest_clock.is_some_and(|t| t <= from) {
        // The ring still holds records from before this command started, so wrap-around happened earlier.
        internal_gaps
    } else {
        ring.ring_overwritten
    }
}

pub(crate) fn is_valid_gpu_interval(start: u64, end: u64) -> bool {
    start > 0 && end > start && (end - start) <= MAX_GPU_INTERVAL_NS
}

fn interval_overlaps_window(start: u64, end: u64, window: Option<(u64, u64)>) -> bool {
    let Some((from, to)) = window else {
        return true;
    };
    start < to.saturating_add(200_000_000) && end > from.saturating_sub(100_000_000)
}

fn commit_overlaps_window(row: &KosmLensRow, window: Option<(u64, u64)>) -> bool {
    let Some((from, to)) = window else {
        return true;
    };
    let start = row.t[3];
    let end = row.t[4];
    if is_valid_gpu_interval(start, end) {
        return start < to.saturating_add(200_000_000) && end > from.saturating_sub(100_000_000);
    }
    let ts = [row.t[2], row.t[1], row.t[0]].into_iter().find(|&t| t > 0).unwrap_or(0);
    ts == 0 || (from.saturating_sub(100_000_000)..=to.saturating_add(200_000_000)).contains(&ts)
}

fn part_overlaps_window(row: &KosmLensRow, window: Option<(u64, u64)>) -> bool {
    let Some((from, to)) = window else {
        return true;
    };
    let start = row.t[3];
    let end = row.t[4];
    if is_valid_gpu_interval(start, end) {
        return start < to.saturating_add(200_000_000) && end > from.saturating_sub(100_000_000);
    }
    row.t[2] == 0 || (from.saturating_sub(100_000_000)..=to.saturating_add(200_000_000)).contains(&row.t[2])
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
mod tests;
#[cfg(test)]
mod way_tests;
