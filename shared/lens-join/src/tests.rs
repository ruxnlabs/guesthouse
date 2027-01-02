// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Unit tests for `guesthouse-lens-join`, covering exact/estimated clocks, intervals, faults,
//! helper restarts, Split-ICD, and hostile guest payloads.

use super::guest_events::MAX_DELTAS_B64_BYTES;
use super::*;
use guesthouse_guest_exec::ClockSync;
use guesthouse_guest_exec::lens::FrameBound;
use guesthouse_lens_l0::{
    CLOCK_FLAG_HAS_COUNTER_OFFSET, ClockLine, GpuRingBody, GpuRingHeader, GpuRingRecord,
    KOSM_HOST_LENS_COMPUTE, KOSM_HOST_LENS_LIGHT, KOSM_HOST_LENS_MESH, KOSM_HOST_LENS_PIPE_FAILED,
    KOSM_HOST_LENS_RENDER, KOSM_HOST_LENS_SKIP, KOSM_HOST_LENS_SKIP_LIBRARY, KOSM_HOST_LENS_SKIP_PIPELINE,
};
use serde_json::{Value, json};

const MS: u64 = 1_000_000;
const S: u64 = 1_000_000_000;
/// 24 MHz Apple Silicon CNTVCT_EL0 / mach_absolute_time counter (`125 / 3` ns per tick).
const FREQ_24M: u64 = 24_000_000;
const TB_NUMER: u32 = 125;
const TB_DENOM: u32 = 3;

fn mach_ns_to_ticks(ns: u64) -> u64 {
    ((u128::from(ns) * u128::from(TB_DENOM)) / u128::from(TB_NUMER)) as u64
}

fn make_clock(mach_ns: u64, wall_ns: u64, counter_offset: i64, lost_total: u64) -> ClockLine {
    ClockLine {
        mach_ns,
        wall_ns,
        counter_offset,
        lost_total,
        helper_pid: 77,
        timebase_numer: TB_NUMER,
        timebase_denom: TB_DENOM,
        depth: KOSM_HOST_LENS_LIGHT,
        flags: CLOCK_FLAG_HAS_COUNTER_OFFSET,
    }
}

fn make_ring(records: Vec<GpuRingRecord>) -> ParsedGpuRing {
    ParsedGpuRing {
        header: GpuRingHeader {
            capacity: 4096,
            write_seq: records.last().map_or(0, |r| r.seq),
            helper_epoch: records.last().map_or(1, |r| r.helper_epoch),
            helper_pid: 77,
            lost_total: 0,
            ..GpuRingHeader::default()
        },
        records,
        ring_overwritten: 0,
        in_ring_missing: 0,
        missing_seq_ranges: Vec::new(),
        torn_slots: 0,
        truncated_tail_bytes: 0,
    }
}

fn rec_clock(seq: u64, epoch: u32, clock: ClockLine) -> GpuRingRecord {
    GpuRingRecord { seq, helper_epoch: epoch, body: GpuRingBody::Clock(clock) }
}

fn rec_row(seq: u64, epoch: u32, row: KosmLensRow) -> GpuRingRecord {
    GpuRingRecord { seq, helper_epoch: epoch, body: GpuRingBody::Row(row) }
}

fn commit_row(pid: u32, ctx: u16, queue: u16, commit_no: u64, gpu_start: u64, gpu_end: u64) -> KosmLensRow {
    KosmLensRow {
        kind: KOSM_HOST_LENS_COMMIT,
        pid,
        ctx,
        queue,
        open_serial: 1,
        commit_no,
        t: [
            gpu_start.saturating_sub(2 * MS),
            gpu_start.saturating_sub(MS),
            gpu_start.saturating_sub(MS / 2),
            gpu_start,
            gpu_end,
        ],
        ..KosmLensRow::default()
    }
}

fn part_row(
    pid: u32,
    ctx: u16,
    queue: u16,
    commit_no: u64,
    ordinal: u32,
    gpu_start: u64,
    gpu_end: u64,
) -> KosmLensRow {
    KosmLensRow {
        kind: KOSM_HOST_LENS_PART,
        pid,
        ctx,
        queue,
        open_serial: 1,
        commit_no,
        t: [0, 0, gpu_start.saturating_sub(MS / 2), gpu_start, gpu_end],
        what: ordinal,
        ..KosmLensRow::default()
    }
}

fn frame_times_event(pid: u32, from_qpc: u64, first: u64, unit_ns: u64, deltas: &[u64]) -> Value {
    json!({
        "id": format!("g-ft-{pid}-{first}"),
        "ts_ns": 1_000 * S,
        "source": "guest",
        "kind": "frame.times",
        "pid": pid,
        "data": {
            "pid": pid,
            "from_qpc": from_qpc,
            "first": first,
            "count": deltas.len() + 1,
            "unit_ns": unit_ns,
            "deltas": encode_uleb128_base64(deltas),
        }
    })
}

fn frame_profile_event(pid: u32, busiest_thread_ms: Option<f64>) -> Value {
    let mut data = serde_json::Map::new();
    data.insert("pid".into(), json!(pid));
    if let Some(ms) = busiest_thread_ms {
        data.insert("busiest_thread_ms".into(), json!(ms));
    }
    json!({
        "id": format!("g-fp-{pid}"),
        "ts_ns": 1_000 * S,
        "source": "guest",
        "kind": "frame.profile",
        "pid": pid,
        "data": Value::Object(data),
    })
}

/// Helper building an exact-clock fixture: command runs over Mac mach `[100s, 101s]`,
/// Mac wall `[2000s, 2001s]`, guest CNTVCT starts at `50s` (`counter_offset = +50s` in ticks),
/// guest QPC is 10 MHz starting at `10_000_000` (1 s).
fn exact_clock_fixture() -> (ClockSync, ClockLine, HostClockBracket) {
    let offset_ticks = mach_ns_to_ticks(50 * S) as i64;
    let sync = ClockSync {
        guest_start_ns: 2_005 * S,
        guest_end_ns: 2_006 * S,
        qpc_freq: 10_000_000,
        qpc_start: 10_000_000,
        qpc_end: 20_000_000,
        counter_start: Some(mach_ns_to_ticks(50 * S)),
        counter_end: Some(mach_ns_to_ticks(51 * S)),
        counter_freq: Some(FREQ_24M),
    };
    let clock_line = make_clock(100 * S, 2_000 * S, offset_ticks, 0);
    let bracket = HostClockBracket {
        from_wall_ns: 2_000 * S,
        to_wall_ns: 2_001 * S,
        from_mach_ns: Some(100 * S),
        to_mach_ns: Some(101 * S),
    };
    (sync, clock_line, bracket)
}

#[test]
fn exact_clock_ignores_guest_wall_clock_jump_and_estimated_fallback_works_for_older_guest() {
    let (mut sync, clock_line, bracket) = exact_clock_fixture();
    // Guest administrator sets the Windows clock backward by 1 hour mid-run!
    sync.guest_end_ns = sync.guest_start_ns.saturating_sub(3600 * S);
    assert_eq!(guest_ahead_ns(&sync, bracket.from_wall_ns, bracket.to_wall_ns), None);

    let end_clock = make_clock(101 * S, 2_001 * S, clock_line.counter_offset, 0);
    let ring = make_ring(vec![
        rec_clock(1, 1, clock_line),
        rec_row(2, 1, commit_row(42, 1, 0, 1, 100 * S + MS, 100 * S + 16 * MS)),
        rec_clock(3, 1, end_clock),
    ]);
    // Frame 1: 16 ms starting at qpc_start (exact mach = 100s .. 100.016s).
    let guest_events = vec![frame_times_event(42, sync.qpc_start, 1, 100_000, &[160])];
    let out = join_gpu(&JoinInput {
        vm_name: "win11",
        clock_sync: Some(&sync),
        host_bracket: bracket,
        guest_events: &guest_events,
        ring: &ring,
        refused_logs: &[],
        deep: false,
    });
    assert_eq!(out.alignment, ClockAlignment::Exact);
    let gpu = out.digest_gpu.expect("digest.gpu");
    assert_eq!(gpu.frame_ms, Some(15.0));
    assert_eq!(gpu.busy_pct, Some(94));
    assert_eq!(gpu.bound, Some(FrameBound::Gpu));

    // Older guest without counter_* falls back cleanly to Estimated wall alignment.
    let (mut old_sync, _, bracket) = exact_clock_fixture();
    old_sync.counter_start = None;
    old_sync.counter_end = None;
    old_sync.counter_freq = None;
    let out_est = join_gpu(&JoinInput {
        vm_name: "win11",
        clock_sync: Some(&old_sync),
        host_bracket: bracket,
        guest_events: &guest_events,
        ring: &ring,
        refused_logs: &[],
        deep: false,
    });
    assert_eq!(out_est.alignment, ClockAlignment::Estimated);
    assert_eq!(out_est.digest_gpu.unwrap().frame_ms, Some(15.0));
}

#[test]
fn mid_run_vm_pause_counter_offset_jump_keeps_frames_aligned() {
    let (mut sync, start_clock, mut bracket) = exact_clock_fixture();
    // Guest runs 2s of guest time (qpc +20M, counter +2s), paused for 5s on Mac at mach 101s..106s.
    sync.qpc_end = sync.qpc_start + 20_000_000;
    sync.counter_end = Some(mach_ns_to_ticks(52 * S));
    bracket.to_wall_ns = 2_007 * S;
    bracket.to_mach_ns = Some(107 * S);
    let pre_pause_clock =
        make_clock(100 * S + 900 * MS, 2_000 * S + 900 * MS, mach_ns_to_ticks(50 * S) as i64, 0);
    let resumed_clock = make_clock(106 * S + 5 * MS, 2_006 * S + 5 * MS, mach_ns_to_ticks(55 * S) as i64, 0);

    // Frame 1 at guest +0.5s -> mach 100.5s..100.520s; Frame 2 at guest +1.5s -> mach 106.5s..106.520s.
    let guest_events = vec![
        frame_times_event(42, sync.qpc_start + 5_000_000, 1, MS, &[20]),
        frame_times_event(42, sync.qpc_start + 15_000_000, 2, MS, &[20]),
    ];
    let end_clock = make_clock(107 * S, 2_007 * S, mach_ns_to_ticks(55 * S) as i64, 0);
    let ring = make_ring(vec![
        rec_clock(1, 1, start_clock),
        rec_row(2, 1, commit_row(42, 1, 0, 1, 100 * S + 502 * MS, 100 * S + 520 * MS)),
        rec_clock(3, 1, pre_pause_clock),
        rec_clock(4, 1, resumed_clock),
        rec_row(5, 1, commit_row(42, 1, 0, 2, 106 * S + 502 * MS, 106 * S + 520 * MS)),
        rec_clock(6, 1, end_clock),
    ]);
    let out = join_gpu(&JoinInput {
        vm_name: "win11",
        clock_sync: Some(&sync),
        host_bracket: bracket,
        guest_events: &guest_events,
        ring: &ring,
        refused_logs: &[],
        deep: false,
    });
    assert_eq!(out.alignment, ClockAlignment::Exact);
    let gf = out.events.iter().find(|e| e["kind"] == "gpu.frames").unwrap();
    assert_eq!(gf["data"]["frames"], 2);
    assert_eq!(gf["data"]["gpu_ms"]["p50"], 18.0);
    assert_eq!(gf["data"]["bound"], "gpu");

    // If `counter_offset` differs between command start and end with NO in-window clock line
    // placing the shift, the join refuses to guess alignment and reports `clock_offset_changed`.
    let late_clock = make_clock(107 * S + 500 * MS, 2_007 * S + 500 * MS, mach_ns_to_ticks(55 * S) as i64, 0);
    let untracked_ring = make_ring(vec![rec_clock(1, 1, start_clock), rec_clock(2, 1, late_clock)]);
    let untracked = join_gpu(&JoinInput {
        vm_name: "win11",
        clock_sync: Some(&sync),
        host_bracket: bracket,
        guest_events: &guest_events,
        ring: &untracked_ring,
        refused_logs: &[],
        deep: false,
    });
    assert_eq!(untracked.alignment, ClockAlignment::None);
    assert_eq!(untracked.digest_gpu, None);
    let st = untracked.events.iter().find(|e| e["kind"] == "lens.status").expect("clock mismatch status");
    assert_eq!(st["data"]["reason"], "clock_offset_changed");
}

#[test]
fn overlapping_queues_parts_and_commits_before_command_take_clipped_union() {
    let (sync, clock_line, bracket) = exact_clock_fixture();
    // 1 frame: [100s + 0ms, 100s + 20ms).
    let guest_events = vec![frame_times_event(10, sync.qpc_start, 1, MS, &[20])];

    // Commit 1 began BEFORE the command/frame: [99.990s, 100.005s) -> contributes 5 ms inside frame.
    let c_before = commit_row(10, 1, 0, 1, 100 * S - 10 * MS, 100 * S + 5 * MS);
    // Commit 2 on queue 0 has 1 PART declared (`what = 1`) and 1 PART arrived -> complete (100% covered).
    // PART 1: [100.004s, 100.012s), COMMIT final part: [100.010s, 100.018s).
    let mut c_with_parts = commit_row(10, 1, 0, 2, 100 * S + 10 * MS, 100 * S + 18 * MS);
    c_with_parts.what = 1;
    let p1 = part_row(10, 1, 0, 2, 1, 100 * S + 4 * MS, 100 * S + 12 * MS);
    // Queue 1 completely overlaps [100.002s, 100.016s) -> union stays [100.000s, 100.018s) = 18 ms (90%), NEVER >100%.
    let c_q1 = commit_row(10, 1, 1, 1, 100 * S + 2 * MS, 100 * S + 16 * MS);
    // Unknown kind = 99 must be skipped silently without erroring.
    let unknown = KosmLensRow { kind: 99, pid: 10, ..KosmLensRow::default() };

    let end_clock = make_clock(101 * S, 2_001 * S, clock_line.counter_offset, 0);
    let ring = make_ring(vec![
        rec_clock(1, 1, clock_line),
        rec_row(2, 1, c_before),
        rec_row(3, 1, p1),
        rec_row(4, 1, c_with_parts),
        rec_row(5, 1, c_q1),
        rec_row(6, 1, unknown),
        rec_clock(7, 1, end_clock),
    ]);
    let out = join_gpu(&JoinInput {
        vm_name: "win11",
        clock_sync: Some(&sync),
        host_bracket: bracket,
        guest_events: &guest_events,
        ring: &ring,
        refused_logs: &[],
        deep: false,
    });
    assert_eq!(out.parts_lost, 0);
    let gpu = out.digest_gpu.unwrap();
    assert_eq!(gpu.frame_ms, Some(18.0));
    assert_eq!(gpu.busy_pct, Some(90));
    assert_eq!(gpu.bound, Some(FrameBound::Gpu));

    // When a declared PART is missing (`what = 2`, only 1 arrived -> `parts_lost = 1`, 4/5 = 80% < 95%),
    // `gpu.frames` reports the partial measurement and `parts_lost`, while `bound` and `digest.gpu` are omitted.
    c_with_parts.what = 2;
    let ring_lost = make_ring(vec![
        rec_clock(1, 1, clock_line),
        rec_row(2, 1, c_before),
        rec_row(3, 1, p1),
        rec_row(4, 1, c_with_parts),
        rec_row(5, 1, c_q1),
        rec_row(6, 1, unknown),
        rec_clock(7, 1, end_clock),
    ]);
    let out_lost = join_gpu(&JoinInput {
        vm_name: "win11",
        clock_sync: Some(&sync),
        host_bracket: bracket,
        guest_events: &guest_events,
        ring: &ring_lost,
        refused_logs: &[],
        deep: false,
    });
    assert_eq!(out_lost.parts_lost, 1);
    assert_eq!(out_lost.digest_gpu, None);
    let gf = out_lost.events.iter().find(|e| e["kind"] == "gpu.frames").unwrap();
    assert_eq!(gf["data"]["parts_lost"], 1);
    assert_eq!(gf["data"]["covered_pct"], 80);
    assert_eq!(gf["data"]["incomplete_reason"], "parts_lost");
    assert!(gf["data"].get("bound").is_none());
    assert_eq!(gf["data"]["gpu_ms"]["p50"], 18.0);
    assert_eq!(gf["data"]["busy_pct"], 90);
}

#[test]
fn two_programs_report_per_pid_gpu_frames_others_busy_and_bound_classification() {
    let (sync, clock_line, bracket) = exact_clock_fixture();
    // Program A (PID 100): 4 frames of 20 ms ([100.000s..100.080s]), 10 ms GPU each (50%),
    // busiest_thread_ms = 18.0 ms (90% of 20 ms) -> CPU-bound.
    // Program B (PID 200): 4 frames of 20 ms ([100.000s..100.080s]), 4 ms GPU each (20%),
    // busiest_thread_ms = 5.0 ms (25%) -> wait-bound.
    let guest_events = vec![
        frame_times_event(100, sync.qpc_start, 1, MS, &[20, 20, 20, 20]),
        frame_profile_event(100, Some(18.0)),
        frame_times_event(200, sync.qpc_start, 1, MS, &[20, 20, 20, 20]),
        frame_profile_event(200, Some(5.0)),
    ];
    let mut recs = vec![rec_clock(1, 1, clock_line)];
    let mut seq = 2u64;
    for i in 0..4u64 {
        let base = 100 * S + i * 20 * MS;
        recs.push(rec_row(seq, 1, commit_row(100, 1, 0, i + 1, base, base + 10 * MS)));
        seq += 1;
        recs.push(rec_row(seq, 1, commit_row(200, 2, 0, i + 1, base + 10 * MS, base + 14 * MS)));
        seq += 1;
    }
    let end_clock = make_clock(101 * S, 2_001 * S, clock_line.counter_offset, 0);
    recs.push(rec_clock(seq, 1, end_clock));
    let out = join_gpu(&JoinInput {
        vm_name: "win11",
        clock_sync: Some(&sync),
        host_bracket: bracket,
        guest_events: &guest_events,
        ring: &make_ring(recs),
        refused_logs: &[],
        deep: false,
    });
    let gfs: Vec<&Value> = out.events.iter().filter(|e| e["kind"] == "gpu.frames").collect();
    assert_eq!(gfs.len(), 2);
    let gf_a = gfs.iter().find(|e| e["data"]["pid"] == 100).unwrap();
    let gf_b = gfs.iter().find(|e| e["data"]["pid"] == 200).unwrap();
    assert_eq!(gf_a["data"]["busy_pct"], 50);
    assert_eq!(gf_a["data"]["others_busy_pct"], 20);
    assert_eq!(gf_a["data"]["bound"], "cpu");
    assert_eq!(gf_a["data"]["gpu_bound_frames"], 0);
    assert!(gf_a["data"].get("by_bound").is_none());
    assert_eq!(gf_b["data"]["busy_pct"], 20);
    assert_eq!(gf_b["data"]["others_busy_pct"], 50);
    assert_eq!(gf_b["data"]["bound"], "wait");
    // Primary digest.gpu picks PID 100 (higher total GPU time).
    let gpu = out.digest_gpu.unwrap();
    assert_eq!(gpu.frame_ms, Some(10.0));
    assert_eq!(gpu.bound, Some(FrameBound::Cpu));

    // Without busiest_thread_ms, a <85% GPU process must NEVER guess cpu vs wait (`bound` = None).
    let no_prof = vec![frame_times_event(100, sync.qpc_start, 1, MS, &[20, 20, 20, 20])];
    let out_no_prof = join_gpu(&JoinInput {
        vm_name: "win11",
        clock_sync: Some(&sync),
        host_bracket: bracket,
        guest_events: &no_prof,
        ring: &make_ring(vec![
            rec_clock(1, 1, clock_line),
            rec_row(2, 1, commit_row(100, 1, 0, 1, 100 * S, 100 * S + 10 * MS)),
            rec_clock(3, 1, end_clock),
        ]),
        refused_logs: &[],
        deep: false,
    });
    assert_eq!(out_no_prof.digest_gpu.unwrap().bound, None);
    let gf = out_no_prof.events.iter().find(|e| e["kind"] == "gpu.frames").unwrap();
    assert!(gf["data"].get("bound").is_none());
}

#[test]
fn zero_frames_older_guest_and_split_icd_native_vulkan_behave_honestly() {
    let (sync, clock_line, bracket) = exact_clock_fixture();
    // 1a. Older guest without `frame.times` AND without any guest PID: machine-wide summary only,
    // kept out of per-command `digest.gpu`.
    let end_clock = make_clock(101 * S, 2_001 * S, clock_line.counter_offset, 0);
    let ring = make_ring(vec![
        rec_clock(1, 1, clock_line),
        rec_row(2, 1, commit_row(55, 1, 0, 1, 100 * S, 100 * S + 400 * MS)),
        rec_clock(3, 1, end_clock),
    ]);
    let out = join_gpu(&JoinInput {
        vm_name: "win11",
        clock_sync: Some(&sync),
        host_bracket: bracket,
        guest_events: &[],
        ring: &ring,
        refused_logs: &[],
        deep: false,
    });
    assert_eq!(out.digest_gpu, None);
    let gf = out.events.iter().find(|e| e["kind"] == "gpu.frames").expect("machine-wide gpu.frames");
    assert_eq!(gf["data"]["scope"], "machine");
    assert_eq!(gf["data"]["busy_pct"], 40);

    // 1b. Zero-frame compute run WITH known PID (from `frame.profile`): per-process `digest.gpu`.
    let prof_pid =
        vec![json!({"source":"guest","kind":"frame.profile","pid":55,"data":{"busiest_thread_ms":1.0}})];
    let out_pid = join_gpu(&JoinInput {
        vm_name: "win11",
        clock_sync: Some(&sync),
        host_bracket: bracket,
        guest_events: &prof_pid,
        ring: &ring,
        refused_logs: &[],
        deep: false,
    });
    let gpu = out_pid.digest_gpu.expect("per-process busy_pct");
    assert_eq!(gpu.frame_ms, None);
    assert_eq!(gpu.busy_pct, Some(40));
    assert_eq!(gpu.bound, None);

    // 2. Native Vulkan over Split-ICD: `frame.times` present, 0 COMMIT rows for that PID.
    // Must say NOTHING of the GPU (no 0%, no bound) and explain why in `lens.status`.
    let guest_events = vec![frame_times_event(99, sync.qpc_start, 1, MS, &[16, 16, 17])];
    let split_ring = make_ring(vec![rec_clock(1, 1, clock_line)]);
    let out_split = join_gpu(&JoinInput {
        vm_name: "win11",
        clock_sync: Some(&sync),
        host_bracket: bracket,
        guest_events: &guest_events,
        ring: &split_ring,
        refused_logs: &[],
        deep: false,
    });
    assert_eq!(out_split.digest_gpu, None);
    assert!(!out_split.events.iter().any(|e| e["kind"] == "gpu.frames"));
    let st = out_split.events.iter().find(|e| e["kind"] == "lens.status").expect("lens.status");
    assert_eq!(st["pid"], 99);
    assert_eq!(st["data"]["reason"], "no_kosm_commits");
    assert!(st["data"]["detail"].as_str().unwrap().contains("Split-ICD"));
}

#[test]
fn shader_stutter_and_gpu_faults_attribute_to_command_pids_and_keep_unrelated_refused() {
    let (sync, clock_line, bracket) = exact_clock_fixture();
    // 10 frames: frames 1..=9 are 16 ms, frame 10 is a 65 ms shader-compile stutter.
    let guest_events =
        vec![frame_times_event(42, sync.qpc_start, 1, MS, &[16, 16, 16, 16, 16, 16, 16, 16, 16, 65])];
    let frame10_start = 100 * S + 9 * 16 * MS;

    // P1 emits build completion (t[1..2]) and wait (PIPE_WAIT, t[3..4]) as separate PIPE rows
    // linked by (pid, ctx, open_serial, pipeline_id = b).
    let pipe_build = KosmLensRow {
        kind: KOSM_HOST_LENS_PIPE,
        pid: 42,
        ctx: 1,
        open_serial: 1,
        t: [frame10_start, frame10_start + MS, frame10_start + 46 * MS, 0, 0], // 45 ms build
        a: 0xfeed_face_cafe_babe,
        b: 7,
        what: KOSM_HOST_LENS_MESH,
        ..KosmLensRow::default()
    };
    let pipe_wait = KosmLensRow {
        kind: KOSM_HOST_LENS_PIPE,
        pid: 42,
        ctx: 1,
        open_serial: 1,
        t: [frame10_start, 0, 0, frame10_start + 5 * MS, frame10_start + 46 * MS], // 41 ms wait
        a: 0xfeed_face_cafe_babe,
        b: 7,
        what: KOSM_HOST_LENS_MESH | KOSM_HOST_LENS_PIPE_WAIT,
        ..KosmLensRow::default()
    };
    let pipe_failed = KosmLensRow {
        kind: KOSM_HOST_LENS_PIPE,
        pid: 42,
        t: [frame10_start, frame10_start + MS, frame10_start + 3 * MS, 0, 0],
        a: 0x1111_2222_3333_4444,
        b: 9,
        what: KOSM_HOST_LENS_RENDER | KOSM_HOST_LENS_PIPE_FAILED,
        ..KosmLensRow::default()
    };
    let skip_pipe = KosmLensRow {
        kind: KOSM_HOST_LENS_SKIP,
        pid: 42,
        t: [frame10_start + 10 * MS, 0, 0, 0, 0],
        a: 9,
        b: 3, // 3 skipped draws
        what: KOSM_HOST_LENS_SKIP_PIPELINE,
        op: 0x41,
        ..KosmLensRow::default()
    };
    let mut metal_err = commit_row(42, 1, 0, 10, frame10_start + 47 * MS, frame10_start + 55 * MS);
    metal_err.a = 5; // Metal command buffer error code
    // Fault belonging to an unrelated background process (PID 999): MUST be ignored!
    let other_pid_skip = KosmLensRow {
        kind: KOSM_HOST_LENS_SKIP,
        pid: 999,
        t: [frame10_start + 10 * MS, 0, 0, 0, 0],
        a: 1,
        b: 50,
        what: KOSM_HOST_LENS_SKIP_LIBRARY,
        op: 0x10,
        ..KosmLensRow::default()
    };

    let refused_logs = vec![
        RefusedPipelineLog {
            id: "h-ref-1".into(),
            pid: None,
            ts_ns: 2_000 * S + 9 * 16 * MS + 3 * MS,
            what: "render".into(),
            detail: "bad fragment output".into(),
        },
        RefusedPipelineLog {
            id: "h-ref-other".into(),
            pid: None,
            ts_ns: 2_000 * S + 9 * 16 * MS + 50 * MS,
            what: "render".into(),
            detail: "unrelated background app refusal".into(),
        },
    ];

    let ring = make_ring(vec![
        rec_clock(1, 1, clock_line),
        rec_row(2, 1, commit_row(42, 1, 0, 1, 100 * S, 100 * S + 14 * MS)),
        rec_row(3, 1, pipe_build),
        rec_row(4, 1, pipe_wait),
        rec_row(5, 1, pipe_failed),
        rec_row(6, 1, skip_pipe),
        rec_row(7, 1, metal_err),
        rec_row(8, 1, other_pid_skip),
    ]);
    let out = join_gpu(&JoinInput {
        vm_name: "win11",
        clock_sync: Some(&sync),
        host_bracket: bracket,
        guest_events: &guest_events,
        ring: &ring,
        refused_logs: &refused_logs,
        deep: false,
    });

    // Slowest frames list <= 8 frames, with frame 11 (10th delta after first=1) carrying the shader wait.
    let gf = out.events.iter().find(|e| e["kind"] == "gpu.frames").unwrap();
    let slowest = gf["data"]["slowest"].as_array().unwrap();
    assert_eq!(slowest.len(), 8);
    assert_eq!(slowest[0]["frame"], 11);
    assert_eq!(slowest[0]["frame_ms"], 65.0);
    let waits = slowest[0]["pipe_waits"].as_array().unwrap();
    assert_eq!(waits.len(), 1);
    assert_eq!(waits[0]["hash"], "feedfacecafebabe");
    assert_eq!(waits[0]["kind"], "mesh");
    assert_eq!(waits[0]["build_ms"], 45.0);
    assert_eq!(waits[0]["wait_ms"], 41.0);

    // 3 command faults: skip_pipeline (count 3) + pipeline_refused (count 1) + metal_error (count 1) = 5.
    assert_eq!(out.host_faults, 5);
    let rfs: Vec<&Value> = out.events.iter().filter(|e| e["kind"] == "render.fault").collect();
    assert_eq!(rfs.len(), 3);
    assert!(rfs.iter().all(|e| e["data"]["effect"] == "missing"), "{rfs:?}");
    let pr = rfs.iter().find(|e| e["data"]["what"] == "pipeline_refused").unwrap();
    assert!(pr["data"]["detail"].as_str().unwrap().contains("bad fragment output"));
    // Only the closest matching refused log is claimed; the unrelated one stays as today.
    assert!(out.matched_refused_ids.contains("h-ref-1"));
    assert!(!out.matched_refused_ids.contains("h-ref-other"));
}

#[test]
fn helper_restart_mid_run_and_rows_lost_do_not_underflow_or_collide() {
    let (sync, clock1, bracket) = exact_clock_fixture();
    let mut clock1_before = clock1;
    clock1_before.lost_total = 100; // pre-command baseline
    let mut clock1_during = make_clock(100 * S + 10 * MS, 2_000 * S + 10 * MS, clock1.counter_offset, 107);
    // Helper restarts mid-command (epoch 2): lost_total resets to 0 then reaches 4, commit_no resets to 1.
    let clock2_after = make_clock(100 * S + 40 * MS, 2_000 * S + 40 * MS, clock1.counter_offset, 4);
    clock1_during.depth = KOSM_HOST_LENS_LIGHT;

    let mut c1 = commit_row(42, 1, 0, 1, 100 * S + 2 * MS, 100 * S + 14 * MS);
    c1.what = 1;
    let p1 = part_row(42, 1, 0, 1, 1, 100 * S + MS, 100 * S + 3 * MS);
    // Epoch 2 reuses exact same (ctx=1, queue=0, open_serial=1, commit_no=1) with 0 PARTs.
    let c2 = commit_row(42, 1, 0, 1, 100 * S + 41 * MS, 100 * S + 55 * MS);

    let mut ring = make_ring(vec![
        rec_clock(10, 1, clock1_before),
        rec_row(11, 1, p1),
        rec_row(12, 1, c1),
        rec_clock(13, 1, clock1_during),
        // seq 14 missing (torn/gap)
        rec_clock(15, 2, clock2_after),
        rec_row(16, 2, c2),
    ]);
    ring.ring_overwritten = 10; // 9 prefix before command + 1 internal gap (seq 14)
    ring.in_ring_missing = 1; // torn seq 14 counted once (not added again via torn_slots)
    ring.torn_slots = 1;

    let guest_events = vec![frame_times_event(42, sync.qpc_start, 1, MS, &[20, 20, 20])];
    let out = join_gpu(&JoinInput {
        vm_name: "win11",
        clock_sync: Some(&sync),
        host_bracket: bracket,
        guest_events: &guest_events,
        ring: &ring,
        refused_logs: &[],
        deep: false,
    });
    // dylib_lost = (107 - 100) + 4 = 11; in_ring_missing = 1 (prefix wrap was before command) -> 12.
    assert_eq!(out.rows_lost, 12);
    assert_eq!(out.parts_lost, 0, "epoch 2 commit_no=1 must not collide with epoch 1 commit_no=1");
    let gf = out.events.iter().find(|e| e["kind"] == "gpu.frames").unwrap();
    assert_eq!(gf["data"]["rows_lost"], 12);
    assert_eq!(gf["data"]["commits"], 2);
}

#[test]
fn windows_pid_reuse_outside_command_window_does_not_leak_commits_parts_or_faults() {
    let (sync, clock_line, bracket) = exact_clock_fixture();
    // An older process that ran 30s before this command happened to have the exact same PID (42),
    // declared 3 missing PARTs, had a Metal error, and had a SKIP row.
    let old_t = 70 * S;
    let mut old_commit = commit_row(42, 1, 0, 1, old_t, old_t + 15 * MS);
    old_commit.what = 3;
    old_commit.a = 9;
    let old_skip = KosmLensRow {
        kind: KOSM_HOST_LENS_SKIP,
        pid: 42,
        t: [old_t + 5 * MS, 0, 0, 0, 0],
        a: 1,
        b: 20,
        what: KOSM_HOST_LENS_SKIP_PIPELINE,
        op: 1,
        ..KosmLensRow::default()
    };
    let cur_commit = commit_row(42, 2, 0, 1, 100 * S + MS, 100 * S + 11 * MS);
    let ring = make_ring(vec![
        rec_clock(1, 1, make_clock(old_t, 1_970 * S, clock_line.counter_offset, 0)),
        rec_row(2, 1, old_commit),
        rec_row(3, 1, old_skip),
        rec_clock(4, 1, clock_line),
        rec_row(5, 1, cur_commit),
    ]);
    let guest_events = vec![frame_times_event(42, sync.qpc_start, 1, MS, &[20])];
    let out = join_gpu(&JoinInput {
        vm_name: "win11",
        clock_sync: Some(&sync),
        host_bracket: bracket,
        guest_events: &guest_events,
        ring: &ring,
        refused_logs: &[],
        deep: false,
    });
    assert_eq!(out.parts_lost, 0, "old PID 42 missing PARTs must not pollute current command");
    assert_eq!(out.host_faults, 0, "old PID 42 faults must not pollute current command");
    let gf = out.events.iter().find(|e| e["kind"] == "gpu.frames").unwrap();
    assert_eq!(gf["data"]["commits"], 1);
    assert_eq!(gf["data"]["gpu_ms"]["p50"], 10.0);
}

#[test]
fn hostile_guest_payloads_never_panic_overflow_or_fabricate() {
    let (mut sync, clock_line, bracket) = exact_clock_fixture();
    // Hostile counter_start way outside host monotonic bracket -> exact rejected, falls back cleanly.
    sync.counter_start = Some(u64::MAX - 10);
    sync.counter_end = Some(u64::MAX);

    let ring = make_ring(vec![
        rec_clock(1, 1, clock_line),
        rec_row(2, 1, commit_row(42, 1, 0, 1, 100 * S, 100 * S + 10 * MS)),
    ]);

    let huge_b64 = "A".repeat(MAX_DELTAS_B64_BYTES + 100);
    let overflowing_leb128 = encode_base64_raw(&[0xff; 16]);
    let guest_events = vec![
        // Count u64::MAX, bad base64
        json!({"source":"guest","kind":"frame.times","data":{"pid":42,"from_qpc":sync.qpc_start,"first":1,"count":u64::MAX,"unit_ns":1000,"deltas":"!!!bad!!!"}}),
        // Non-canonical base64 trailing bits
        json!({"source":"guest","kind":"frame.times","data":{"pid":42,"from_qpc":sync.qpc_start,"first":1,"count":1,"unit_ns":1000,"deltas":"AB=="}}),
        // Oversized deltas string
        json!({"source":"guest","kind":"frame.times","data":{"pid":42,"from_qpc":sync.qpc_start,"first":1,"count":1,"unit_ns":1000,"deltas":huge_b64}}),
        // Overflowing LEB128 varint
        json!({"source":"guest","kind":"frame.times","data":{"pid":42,"from_qpc":sync.qpc_start,"first":1,"count":4,"unit_ns":1000,"deltas":overflowing_leb128}}),
        // unit_ns = 0
        json!({"source":"guest","kind":"frame.times","data":{"pid":42,"from_qpc":sync.qpc_start,"first":1,"count":1,"unit_ns":0,"deltas":"EA=="}}),
        // Negative / infinite / huge busiest_thread_ms
        json!({"source":"guest","kind":"frame.profile","pid":42,"data":{"busiest_thread_ms":-5.0}}),
        json!({"source":"guest","kind":"frame.profile","pid":42,"data":{"busiest_thread_ms":1e15}}),
    ];

    let out = join_gpu(&JoinInput {
        vm_name: "win11",
        clock_sync: Some(&sync),
        host_bracket: bracket,
        guest_events: &guest_events,
        ring: &ring,
        refused_logs: &[],
        deep: false,
    });
    assert_eq!(out.alignment, ClockAlignment::Estimated);
    assert_eq!(out.digest_gpu, None);

    // Zero qpc_freq or inverted counter_start > counter_end must cleanly yield Alignment::None.
    let bad_sync = ClockSync {
        guest_start_ns: 0,
        guest_end_ns: 0,
        qpc_freq: 0,
        qpc_start: 10,
        qpc_end: 5,
        counter_start: Some(500),
        counter_end: Some(100),
        counter_freq: Some(0),
    };
    let cm = ClockModel::build(Some(&bad_sync), &[clock_line], bracket);
    assert_eq!(cm.alignment(), ClockAlignment::None);
    assert_eq!(cm.qpc_to_mach_ns(10), None);
    assert!(decode_base64("AB==").is_none());
    assert!(decode_base64("A").is_none());
    assert!(decode_uleb128_list(&[0xff; 16], 10).is_empty());
    let _ = KOSM_HOST_LENS_COMPUTE;
}

fn encode_base64_raw(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0];
        let b1 = chunk.get(1).copied().unwrap_or(0);
        let b2 = chunk.get(2).copied().unwrap_or(0);
        let n = (u32::from(b0) << 16) | (u32::from(b1) << 8) | u32::from(b2);
        out.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
        out.push(if chunk.len() > 1 { TABLE[((n >> 6) & 0x3f) as usize] as char } else { '=' });
        out.push(if chunk.len() > 2 { TABLE[(n & 0x3f) as usize] as char } else { '=' });
    }
    out
}

#[test]
fn real_captures_from_env_join_cleanly() {
    let Ok(dir) = std::env::var("LENS_REAL_DIR") else {
        return;
    };
    let dir = std::path::Path::new(&dir);
    let ring_bytes = std::fs::read(dir.join("wicked-deep.bin")).expect("read wicked-deep.bin");
    let ring = guesthouse_lens_l0::parse_ring_bytes(&ring_bytes).expect("parse ring");
    for name in [
        "wicked-deep.json",
        "wicked-deep-old-driver.json",
        "new_d3d12wicked.json",
        "new_slices.json",
        "old_d3d12wicked.json",
        "old_slices.json",
    ] {
        let raw = std::fs::read_to_string(dir.join(name)).expect(name);
        let doc: Value = serde_json::from_str(&raw).expect(name);
        let sync: ClockSync = serde_json::from_value(doc["clock_sync"].clone()).expect("clock_sync");
        let guest_events: Vec<Value> = doc["lens_events"]
            .as_array()
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .filter(|e| e["source"].as_str() != Some("host"))
            .collect();
        let bracket = HostClockBracket {
            from_wall_ns: sync.guest_start_ns,
            to_wall_ns: sync.guest_end_ns,
            from_mach_ns: None,
            to_mach_ns: None,
        };
        let out = join_gpu(&JoinInput {
            vm_name: "win11",
            clock_sync: Some(&sync),
            host_bracket: bracket,
            guest_events: &guest_events,
            ring: &ring,
            refused_logs: &[],
            deep: name == "wicked-deep.json",
        });
        eprintln!(
            "=== {name} === align={:?} digest_gpu={:?} faults={} rows_lost={} parts_lost={}",
            out.alignment, out.digest_gpu, out.host_faults, out.rows_lost, out.parts_lost
        );
        for ev in &out.events {
            eprintln!("  event {}: {}", ev["kind"], ev["data"]);
        }
        assert_eq!(out.alignment, ClockAlignment::Exact, "{name}");
    }

    // Also verify the `wicked-read.bin` captures (`wicked-read.json` + `guard_*.json`).
    let read_ring_path = dir.join("wicked-read.bin");
    if read_ring_path.is_file() {
        let ring_bytes = std::fs::read(&read_ring_path).expect("read wicked-read.bin");
        let ring = guesthouse_lens_l0::parse_ring_bytes(&ring_bytes).expect("parse wicked-read.bin");
        for name in ["wicked-read.json", "guard_counts.json", "guard_x64.json", "guard_wait.json"] {
            let raw = std::fs::read_to_string(dir.join(name)).expect(name);
            let doc: Value = serde_json::from_str(&raw).expect(name);
            let sync: ClockSync = serde_json::from_value(doc["clock_sync"].clone()).expect("clock_sync");
            let guest_events: Vec<Value> = doc["lens_events"]
                .as_array()
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .filter(|e| e["source"].as_str() != Some("host"))
                .collect();
            let bracket = HostClockBracket {
                from_wall_ns: sync.guest_start_ns,
                to_wall_ns: sync.guest_end_ns,
                from_mach_ns: None,
                to_mach_ns: None,
            };
            let out = join_gpu(&JoinInput {
                vm_name: "win11",
                clock_sync: Some(&sync),
                host_bracket: bracket,
                guest_events: &guest_events,
                ring: &ring,
                refused_logs: &[],
                deep: name == "wicked-read.json",
            });
            eprintln!(
                "=== {name} === align={:?} digest_gpu={:?} faults={} rows_lost={} consumed_way={} consumed_read={}",
                out.alignment,
                out.digest_gpu,
                out.host_faults,
                out.rows_lost,
                out.consumed_guest_frame_way,
                out.consumed_guest_frame_read
            );
            for ev in &out.events {
                let len = serde_json::to_vec(ev).unwrap().len();
                eprintln!("  event {} ({len} B): {}", ev["kind"], ev["data"]);
                assert!(len <= 4096, "{name} {} exceeded 4 KiB: {len}", ev["kind"]);
            }
            assert_eq!(out.alignment, ClockAlignment::Exact, "{name}");
            if name == "wicked-read.json" {
                assert!(out.consumed_guest_frame_way);
                assert!(out.consumed_guest_frame_read);
                let fw = out.events.iter().find(|e| e["kind"] == "frame.way").expect("frame.way");
                let frames = fw["data"]["frames"].as_array().unwrap();
                // Frame 131 (1364.72 ms) had no guest frame.way row and must appear as not_traced!
                let f131 = frames.iter().find(|f| f["frame"] == 131).expect("frame 131 must not disappear");
                assert_eq!(f131["not_traced"], true);
                // Frame 1 (no frame interval) must NOT be ranked as slow.
                assert!(!frames.iter().any(|f| f["frame"] == 1));
                // Every traced frame (with stations) links through DWM PID 8564 to SHOWN.
                let traced_frames: Vec<&Value> =
                    frames.iter().filter(|f| f.get("stations").is_some()).collect();
                assert!(!traced_frames.is_empty());
                assert!(
                    traced_frames.iter().all(|f| f["stations"]["composition"]["pid"].as_u64() == Some(8564))
                );
                assert!(traced_frames.iter().all(|f| f["stations"]["shown"]["from_present_ms"].is_f64()));
                // Clipped shader 404977bcdf0f4ec2 must match clipped frame-span total (398.8 ms, not 400.1 ms).
                let gp = out.events.iter().find(|e| e["kind"] == "gpu.passes").expect("gpu.passes");
                let top = gp["data"]["groups"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|g| g["hash"] == "404977bcdf0f4ec2")
                    .expect("top shader");
                assert_eq!(top["total_ms"], 398.8);
            }
        }
    }

    // Also verify the ray-tracing capture (`rt-deep.json` + `rt-deep.bin`) whose RT build commits
    // have GPU start == 0 and GPU end > 0, recovering estimated starts cleanly.
    let rt_ring_path = dir.join("rt-deep.bin");
    let rt_json_path = dir.join("rt-deep.json");
    if rt_ring_path.is_file() && rt_json_path.is_file() {
        let ring_bytes = std::fs::read(&rt_ring_path).expect("read rt-deep.bin");
        let ring = guesthouse_lens_l0::parse_ring_bytes(&ring_bytes).expect("parse rt-deep.bin");
        let raw = std::fs::read_to_string(&rt_json_path).expect("rt-deep.json");
        let doc: Value = serde_json::from_str(&raw).expect("parse rt-deep.json");
        let sync: ClockSync = serde_json::from_value(doc["clock_sync"].clone()).expect("clock_sync");
        let guest_events: Vec<Value> = doc["lens_events"]
            .as_array()
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .filter(|e| e["source"].as_str() != Some("host"))
            .collect();
        let bracket = HostClockBracket {
            from_wall_ns: sync.guest_start_ns,
            to_wall_ns: sync.guest_end_ns,
            from_mach_ns: None,
            to_mach_ns: None,
        };
        let out = join_gpu(&JoinInput {
            vm_name: "win11",
            clock_sync: Some(&sync),
            host_bracket: bracket,
            guest_events: &guest_events,
            ring: &ring,
            refused_logs: &[],
            deep: true,
        });
        assert_eq!(out.alignment, ClockAlignment::Exact);
        let gf = out
            .events
            .iter()
            .find(|e| e["kind"] == "gpu.frames" && e["pid"] == 2600)
            .expect("rt-deep pid 2600 gpu.frames");
        assert!(
            gf["data"]["starts_estimated"].as_u64().unwrap_or(0) > 0,
            "rt-deep must report estimated starts: {}",
            gf["data"]
        );
        assert!(gf["data"]["covered_pct"].as_u64().unwrap_or(0) >= 95, "{}", gf["data"]);
        assert!(out.digest_gpu.is_some());
    }
}
