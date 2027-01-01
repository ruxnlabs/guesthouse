// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Regression tests for every edge case caught in review (coverage, per-frame offset mapping,
//! epoch isolation, strict PID/window attribution, estimated GPU starts, bound/way/passes rules).

use super::*;
use guesthouse_guest_exec::ClockSync;
use guesthouse_lens_l0::{
    CLOCK_FLAG_HAS_COUNTER_OFFSET, ClockLine, GpuRingBody, GpuRingHeader, GpuRingRecord,
    KOSM_HOST_LENS_COMMIT, KOSM_HOST_LENS_DEEP, KOSM_HOST_LENS_LIGHT, KOSM_HOST_LENS_OFF,
    KOSM_HOST_LENS_PART, KOSM_HOST_LENS_PASS, KOSM_HOST_LENS_RENDER, KOSM_HOST_LENS_SKIP,
    KOSM_HOST_LENS_SKIP_PIPELINE, KOSM_HOST_LENS_START_ESTIMATED, KosmLensRow,
};
use serde_json::{Value, json};

const MS: u64 = 1_000_000;
const S: u64 = 1_000_000_000;
const BASE_MACH: u64 = 10_000 * MS;
const BASE_WALL: u64 = 50_000 * MS;
const BASE_QPC: u64 = 5_000 * MS;

fn ns(ms: i64) -> u64 {
    (i128::from(BASE_MACH) + i128::from(ms) * i128::from(MS)) as u64
}

fn qp(ms: u64) -> u64 {
    BASE_QPC + ms * MS
}

fn clk(ms: i64, offset_ms: i64, epoch: u32, depth: u32, flags: u32) -> GpuRingRecord {
    GpuRingRecord {
        seq: 0,
        helper_epoch: epoch,
        body: GpuRingBody::Clock(ClockLine {
            mach_ns: ns(ms),
            wall_ns: (i128::from(BASE_WALL) + i128::from(ms) * i128::from(MS)) as u64,
            counter_offset: offset_ms * MS as i64,
            lost_total: 0,
            helper_pid: 555,
            timebase_numer: 1,
            timebase_denom: 1,
            depth,
            flags,
        }),
    }
}

fn com(start_ms: i64, end_ms: i64, pid: u32, commit_no: u64, epoch: u32) -> GpuRingRecord {
    let s = ns(start_ms);
    let e = ns(end_ms);
    GpuRingRecord {
        seq: 0,
        helper_epoch: epoch,
        body: GpuRingBody::Row(KosmLensRow {
            kind: KOSM_HOST_LENS_COMMIT,
            pid,
            ctx: 1,
            queue: 0,
            open_serial: 1,
            commit_no,
            t: [s - 300_000, s - 200_000, s - 100_000, s, e],
            ..KosmLensRow::default()
        }),
    }
}

fn ring_from(
    mut recs: Vec<GpuRingRecord>,
    capacity: u64,
    write_seq: u64,
    in_ring_missing: u64,
) -> ParsedGpuRing {
    let start_seq = write_seq.saturating_sub(recs.len() as u64).saturating_add(1);
    for (i, r) in recs.iter_mut().enumerate() {
        r.seq = start_seq + i as u64;
    }
    let first_expected = write_seq.saturating_sub(capacity).saturating_add(1);
    let ring_overwritten = first_expected.saturating_sub(1).saturating_add(in_ring_missing);
    let epoch = recs.last().map_or(1, |r| r.helper_epoch);
    ParsedGpuRing {
        header: GpuRingHeader {
            capacity,
            write_seq,
            helper_epoch: epoch,
            helper_pid: 555,
            lost_total: 0,
            ..GpuRingHeader::default()
        },
        records: recs,
        ring_overwritten,
        in_ring_missing,
        missing_seq_ranges: Vec::new(),
        torn_slots: 0,
        truncated_tail_bytes: 0,
    }
}

fn sync_for(dur_ms: u64, with_counter: bool) -> (ClockSync, HostClockBracket) {
    let sync = ClockSync {
        guest_start_ns: BASE_WALL,
        guest_end_ns: BASE_WALL + dur_ms * MS,
        qpc_freq: S,
        qpc_start: BASE_QPC,
        qpc_end: BASE_QPC + dur_ms * MS,
        counter_start: with_counter.then_some(BASE_MACH),
        counter_end: with_counter.then_some(BASE_MACH + dur_ms * MS),
        counter_freq: with_counter.then_some(S),
    };
    let bracket = HostClockBracket {
        from_wall_ns: BASE_WALL,
        to_wall_ns: BASE_WALL + dur_ms * MS,
        from_mach_ns: Some(BASE_MACH),
        to_mach_ns: Some(BASE_MACH + dur_ms * MS),
    };
    (sync, bracket)
}

fn ft_event(pid: u32, start_ms: u64, first: u64, deltas: &[u64]) -> Value {
    json!({
        "id": format!("g-ft-{pid}-{first}"),
        "source": "guest",
        "kind": "frame.times",
        "pid": pid,
        "data": {
            "pid": pid,
            "from_qpc": qp(start_ms),
            "first": first,
            "count": deltas.len() + 1,
            "unit_ns": MS,
            "deltas": encode_uleb128_base64(deltas),
        }
    })
}

fn prof_event(pid: Option<u32>, busiest_ms: f64) -> Value {
    json!({
        "id": "g-prof-1",
        "source": "guest",
        "kind": "frame.profile",
        "pid": pid,
        "data": { "busiest_thread_ms": busiest_ms }
    })
}

#[test]
fn partial_coverage_and_lost_rows_suppress_bound_and_digest_gpu() {
    let (sync, bracket) = sync_for(100, true);
    let guest_events = vec![ft_event(10, 0, 1, &[10; 10]), prof_event(Some(10), 1.0)];

    // 1. case-later: only final 90..100 ms survived after 103 rows overwritten.
    let ring = ring_from(
        vec![clk(90, 0, 1, KOSM_HOST_LENS_DEEP, CLOCK_FLAG_HAS_COUNTER_OFFSET), com(90, 100, 10, 1, 1)],
        2,
        105,
        0,
    );
    let out = join_gpu(&JoinInput {
        vm_name: "win11",
        clock_sync: Some(&sync),
        host_bracket: bracket,
        guest_events: &guest_events,
        ring: &ring,
        refused_logs: &[],
        deep: false,
    });
    assert_eq!(out.digest_gpu, None, "partial coverage (< 95%) must omit digest.gpu");
    let gf = out.events.iter().find(|e| e["kind"] == "gpu.frames").expect("gpu.frames");
    assert!(gf["data"]["covered_pct"].as_u64().unwrap() < 95);
    assert!(gf["data"].get("bound").is_none(), "partial coverage must omit bound");
    assert!(gf["data"]["incomplete_reason"].is_string());

    // 2. Late activation at +50 ms with closing clock at +100 ms -> 50% time coverage -> no bound, no digest.gpu.
    let late_ring = ring_from(
        vec![
            clk(50, 0, 1, KOSM_HOST_LENS_LIGHT, CLOCK_FLAG_HAS_COUNTER_OFFSET),
            com(50, 100, 10, 1, 1),
            clk(100, 0, 1, KOSM_HOST_LENS_LIGHT, CLOCK_FLAG_HAS_COUNTER_OFFSET),
        ],
        64,
        3,
        0,
    );
    let out_late = join_gpu(&JoinInput {
        vm_name: "win11",
        clock_sync: Some(&sync),
        host_bracket: bracket,
        guest_events: &guest_events,
        ring: &late_ring,
        refused_logs: &[],
        deep: false,
    });
    assert_eq!(out_late.digest_gpu, None);
    let gf_late = out_late.events.iter().find(|e| e["kind"] == "gpu.frames").unwrap();
    assert_eq!(gf_late["data"]["covered_pct"], 50);
    assert!(gf_late["data"].get("bound").is_none());

    // 3. Helper switched OFF at +50 ms -> 50% time coverage -> no bound, no digest.gpu.
    let off_ring = ring_from(
        vec![
            clk(0, 0, 1, KOSM_HOST_LENS_LIGHT, CLOCK_FLAG_HAS_COUNTER_OFFSET),
            com(0, 50, 10, 1, 1),
            clk(50, 0, 1, KOSM_HOST_LENS_OFF, CLOCK_FLAG_HAS_COUNTER_OFFSET),
        ],
        64,
        3,
        0,
    );
    let out_off = join_gpu(&JoinInput {
        vm_name: "win11",
        clock_sync: Some(&sync),
        host_bracket: bracket,
        guest_events: &guest_events,
        ring: &off_ring,
        refused_logs: &[],
        deep: false,
    });
    assert_eq!(out_off.digest_gpu, None);
    let gf_off = out_off.events.iter().find(|e| e["kind"] == "gpu.frames").unwrap();
    assert_eq!(gf_off["data"]["covered_pct"], 50);
    assert!(gf_off["data"].get("bound").is_none());
}

#[test]
fn zero_timestamp_failed_commit_reports_fault_but_never_fabricates_wait_verdict() {
    let (sync, bracket) = sync_for(100, true);
    let guest_events = vec![ft_event(10, 0, 1, &[10]), prof_event(Some(10), 1.0)];
    let failed_zero = GpuRingRecord {
        seq: 0,
        helper_epoch: 1,
        body: GpuRingBody::Row(KosmLensRow {
            kind: KOSM_HOST_LENS_COMMIT,
            pid: 10,
            ctx: 1,
            queue: 0,
            open_serial: 1,
            commit_no: 1,
            t: [ns(1), ns(1) + 300_000, ns(1) + 500_000, 0, 0],
            a: 4,
            ..KosmLensRow::default()
        }),
    };
    let ring = ring_from(
        vec![clk(0, 0, 1, KOSM_HOST_LENS_LIGHT, CLOCK_FLAG_HAS_COUNTER_OFFSET), failed_zero],
        64,
        2,
        0,
    );
    let out = join_gpu(&JoinInput {
        vm_name: "win11",
        clock_sync: Some(&sync),
        host_bracket: bracket,
        guest_events: &guest_events,
        ring: &ring,
        refused_logs: &[],
        deep: false,
    });
    assert_eq!(out.host_faults, 1);
    assert_eq!(out.digest_gpu, None, "commit with 0 GPU timestamps must not produce wait verdict");
    assert!(!out.events.iter().any(|e| e["kind"] == "gpu.frames"));
    let st = out.events.iter().find(|e| e["kind"] == "lens.status").expect("status");
    assert_eq!(st["data"]["reason"], "no_gpu_timestamps");
}

#[test]
fn mid_block_offset_jump_excludes_pause_crossing_frames_and_keeps_post_resume_exact() {
    // Pause from +50 to +5050 ms inside a single frame.times block starting at +30 ms.
    let (mut sync, mut bracket) = sync_for(100, true);
    bracket.to_wall_ns = BASE_WALL + 5100 * MS;
    bracket.to_mach_ns = Some(ns(5100));
    sync.guest_end_ns = BASE_WALL + 5100 * MS;
    let guest_events = vec![
        ft_event(10, 30, 1, &[10, 10, 10, 10]),
        prof_event(Some(10), 1.0),
        json!({"source":"guest","kind":"frame.way","data":{"rows":[[10, 5, qp(70), qp(70) + 100_000, 1, 0, 1, 4]]}}),
    ];
    let ring = ring_from(
        vec![
            clk(0, 0, 1, KOSM_HOST_LENS_DEEP, CLOCK_FLAG_HAS_COUNTER_OFFSET),
            com(30, 40, 10, 1, 1),
            clk(42, 0, 1, KOSM_HOST_LENS_DEEP, CLOCK_FLAG_HAS_COUNTER_OFFSET),
            com(40, 50, 10, 2, 1),
            clk(5050, 5000, 1, KOSM_HOST_LENS_DEEP, CLOCK_FLAG_HAS_COUNTER_OFFSET),
            com(5050, 5060, 10, 3, 1),
            com(5060, 5070, 10, 4, 1),
            clk(5100, 5000, 1, KOSM_HOST_LENS_DEEP, CLOCK_FLAG_HAS_COUNTER_OFFSET),
        ],
        64,
        8,
        0,
    );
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
    let gf = out.events.iter().find(|e| e["kind"] == "gpu.frames").expect("gpu.frames");
    // Frame 2 (30..40) and Frame 5 (5060..5070) are strictly outside the (42..50] transition window;
    // Frames 3 (40..50) and 4 (50..60) cross/touch the pause and are excluded!
    assert_eq!(gf["data"]["frames"], 2);
    assert_eq!(gf["data"]["excluded_pause_frames"], 2);
    assert_eq!(gf["data"]["busy_pct"], 100);
    assert_eq!(gf["data"]["gpu_ms"]["p50"], 10.0);
    assert_eq!(gf["data"]["bound"], "gpu");
    // Frame 5's frame.way game duration must be 10 ms (NOT 5010 ms!).
    let fw = out.events.iter().find(|e| e["kind"] == "frame.way").expect("frame.way");
    let f5 = fw["data"]["frames"].as_array().unwrap().iter().find(|f| f["frame"] == 5).expect("frame 5");
    assert_eq!(f5["stations"]["game"]["dur_ms"], 10.0);
}

#[test]
fn older_helper_epoch_offset_is_never_borrowed_by_new_epoch_without_offset() {
    let (sync, bracket) = sync_for(100, true);
    let guest_events = vec![ft_event(10, 0, 1, &[10]), prof_event(Some(10), 1.0)];
    // Epoch 1 had offset +200 ms; Epoch 2 restarted in this command WITHOUT CLOCK_FLAG_HAS_COUNTER_OFFSET.
    let ring = ring_from(
        vec![
            clk(-100, 200, 1, KOSM_HOST_LENS_LIGHT, CLOCK_FLAG_HAS_COUNTER_OFFSET),
            clk(0, 0, 2, KOSM_HOST_LENS_LIGHT, 0),
            com(0, 10, 10, 1, 2),
            clk(100, 0, 2, KOSM_HOST_LENS_LIGHT, 0),
        ],
        64,
        4,
        0,
    );
    let out = join_gpu(&JoinInput {
        vm_name: "win11",
        clock_sync: Some(&sync),
        host_bracket: bracket,
        guest_events: &guest_events,
        ring: &ring,
        refused_logs: &[],
        deep: false,
    });
    assert_ne!(out.alignment, ClockAlignment::Exact, "must not borrow epoch 1 offset");
    let gf = out.events.iter().find(|e| e["kind"] == "gpu.frames").expect("gpu.frames");
    // Under Estimated wall fallback, frame 2 stays at 0..10 ms (100% GPU), NOT shifted to +200..210 ms!
    assert_eq!(gf["data"]["busy_pct"], 100);
    assert_eq!(gf["data"]["bound"], "gpu");
}

#[test]
fn known_fallback_pid_without_intervals_never_substitutes_another_process() {
    let (sync, bracket) = sync_for(100, true);
    // Guest knows command PID is 10, but only unrelated PID 20 ran on the GPU!
    let guest_events = vec![prof_event(Some(10), 1.0)];
    let pass20 = GpuRingRecord {
        seq: 0,
        helper_epoch: 1,
        body: GpuRingBody::Row(KosmLensRow {
            kind: KOSM_HOST_LENS_PASS,
            pid: 20,
            t: [ns(0), 0, ns(100), 0, 0],
            what: KOSM_HOST_LENS_RENDER,
            ..KosmLensRow::default()
        }),
    };
    let ring = ring_from(
        vec![clk(0, 0, 1, KOSM_HOST_LENS_DEEP, CLOCK_FLAG_HAS_COUNTER_OFFSET), com(0, 100, 20, 1, 1), pass20],
        64,
        3,
        0,
    );
    let out = join_gpu(&JoinInput {
        vm_name: "win11",
        clock_sync: Some(&sync),
        host_bracket: bracket,
        guest_events: &guest_events,
        ring: &ring,
        refused_logs: &[],
        deep: true,
    });
    assert_eq!(out.digest_gpu, None, "must not attribute PID 20 to PID 10");
    assert!(!out.events.iter().any(|e| e["kind"] == "gpu.frames"));
    let st = out.events.iter().find(|e| e["kind"] == "lens.status").expect("status");
    assert_eq!(st["pid"], 10);
    assert_eq!(st["data"]["reason"], "no_kosm_commits");
}

#[test]
fn reused_pid_pre_command_faults_are_excluded_and_non_presenting_child_faults_are_included() {
    let (sync, bracket) = sync_for(100, true);
    // Command has presenting PID 10 AND non-presenting child PID 11 (from frame.profile).
    let guest_events = vec![ft_event(10, 0, 1, &[10]), prof_event(Some(11), 1.0)];

    let mut pre_err = com(-60, -50, 10, 1, 1);
    if let GpuRingBody::Row(ref mut r) = pre_err.body {
        r.open_serial = 35;
        r.a = 4;
    }
    let pre_skip = GpuRingRecord {
        seq: 0,
        helper_epoch: 1,
        body: GpuRingBody::Row(KosmLensRow {
            kind: KOSM_HOST_LENS_SKIP,
            pid: 10,
            open_serial: 35,
            t: [ns(-50), 0, 0, 0, 0],
            b: 2,
            what: KOSM_HOST_LENS_SKIP_PIPELINE,
            ..KosmLensRow::default()
        }),
    };
    let child_skip = GpuRingRecord {
        seq: 0,
        helper_epoch: 1,
        body: GpuRingBody::Row(KosmLensRow {
            kind: KOSM_HOST_LENS_SKIP,
            pid: 11,
            t: [ns(20), 0, 0, 0, 0],
            b: 1,
            what: KOSM_HOST_LENS_SKIP_PIPELINE,
            ..KosmLensRow::default()
        }),
    };
    let ring = ring_from(
        vec![
            clk(-70, 0, 1, KOSM_HOST_LENS_LIGHT, CLOCK_FLAG_HAS_COUNTER_OFFSET),
            pre_err,
            pre_skip,
            clk(0, 0, 1, KOSM_HOST_LENS_LIGHT, CLOCK_FLAG_HAS_COUNTER_OFFSET),
            child_skip,
        ],
        64,
        5,
        0,
    );
    let out = join_gpu(&JoinInput {
        vm_name: "win11",
        clock_sync: Some(&sync),
        host_bracket: bracket,
        guest_events: &guest_events,
        ring: &ring,
        refused_logs: &[],
        deep: false,
    });
    // Pre-command PID 10 faults (-60..-50 ms) MUST be excluded; in-command child PID 11 fault MUST be included!
    assert_eq!(out.host_faults, 1);
    let rf: Vec<&Value> = out.events.iter().filter(|e| e["kind"] == "render.fault").collect();
    assert_eq!(rf.len(), 1);
    assert_eq!(rf[0]["pid"], 11);
    // PID 10 had NO commits in [0, 100 ms] -> no gpu.frames!
    assert!(!out.events.iter().any(|e| e["kind"] == "gpu.frames"));
}

#[test]
fn pre_window_part_belonging_to_overlapping_commit_is_not_counted_as_parts_lost() {
    let (sync, bracket) = sync_for(100, true);
    let guest_events = vec![ft_event(10, 0, 1, &[10])];
    let early_part = GpuRingRecord {
        seq: 0,
        helper_epoch: 1,
        body: GpuRingBody::Row(KosmLensRow {
            kind: KOSM_HOST_LENS_PART,
            pid: 10,
            ctx: 1,
            queue: 0,
            open_serial: 1,
            commit_no: 1,
            t: [0, 0, ns(-201), ns(-200), ns(-199)],
            what: 1,
            ..KosmLensRow::default()
        }),
    };
    let mut main_commit = com(0, 10, 10, 1, 1);
    if let GpuRingBody::Row(ref mut r) = main_commit.body {
        r.what = 1; // declares 1 PART
    }
    let ring = ring_from(
        vec![
            clk(-210, 0, 1, KOSM_HOST_LENS_LIGHT, CLOCK_FLAG_HAS_COUNTER_OFFSET),
            early_part,
            clk(0, 0, 1, KOSM_HOST_LENS_LIGHT, CLOCK_FLAG_HAS_COUNTER_OFFSET),
            main_commit,
        ],
        64,
        4,
        0,
    );
    let out = join_gpu(&JoinInput {
        vm_name: "win11",
        clock_sync: Some(&sync),
        host_bracket: bracket,
        guest_events: &guest_events,
        ring: &ring,
        refused_logs: &[],
        deep: false,
    });
    assert_eq!(out.parts_lost, 0, "PART at -200 ms is present and must not count as lost");
}

#[test]
fn monotonic_fallback_trims_post_command_report_tail_using_qpc_duration() {
    // Older guest without counter_* ran for 100 ms, then took 100 ms to generate its report;
    // GPU work at 110..200 ms belongs to the report tail and must be excluded.
    let (sync, mut bracket) = sync_for(100, false);
    bracket.to_wall_ns = BASE_WALL + 200 * MS;
    bracket.to_mach_ns = Some(ns(200));
    let guest_events = vec![prof_event(Some(10), 1.0)];
    let ring = ring_from(vec![clk(0, 0, 1, KOSM_HOST_LENS_LIGHT, 0), com(110, 200, 10, 1, 1)], 64, 2, 0);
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
    assert_eq!(out.digest_gpu, None, "commit in 110..200 ms report tail must be excluded");
    assert!(!out.events.iter().any(|e| e["kind"] == "gpu.frames"));
}

#[test]
fn zero_gpu_start_with_valid_end_estimates_from_submit_or_prev_queue_end_and_masks_part_count() {
    let (sync, bracket) = sync_for(100, true);
    let guest_events = vec![ft_event(10, 0, 1, &[20])];

    // Commit 1 on queue 0: GPU 2..8 ms.
    let c1 = com(2, 8, 10, 1, 1);
    // Commit 2 (older dylib, RT build): submitted at 5 ms, GPU start == 0, GPU end == 14 ms.
    // Later of submit (5 ms) and prev_end on queue 0 (8 ms) is 8 ms -> estimated span 8..14 ms (6 ms)!
    let c2_old_dylib = GpuRingRecord {
        seq: 0,
        helper_epoch: 1,
        body: GpuRingBody::Row(KosmLensRow {
            kind: KOSM_HOST_LENS_COMMIT,
            pid: 10,
            ctx: 1,
            queue: 0,
            open_serial: 1,
            commit_no: 2,
            t: [ns(4), ns(4) + 500_000, ns(5), 0, ns(14)],
            ..KosmLensRow::default()
        }),
    };
    // Commit 3 (newer dylib): already filled t[3] = 16 ms, t[4] = 19 ms, set START_ESTIMATED | 0 PARTs!
    // Must mask START_ESTIMATED off `what` so `parts_lost` stays 0 (not 2^31)!
    let c3_new_dylib = GpuRingRecord {
        seq: 0,
        helper_epoch: 1,
        body: GpuRingBody::Row(KosmLensRow {
            kind: KOSM_HOST_LENS_COMMIT,
            pid: 10,
            ctx: 1,
            queue: 0,
            open_serial: 1,
            commit_no: 3,
            t: [ns(15), ns(15) + 500_000, ns(16), ns(16), ns(19)],
            what: KOSM_HOST_LENS_START_ESTIMATED,
            ..KosmLensRow::default()
        }),
    };

    let ring = ring_from(
        vec![
            clk(0, 0, 1, KOSM_HOST_LENS_LIGHT, CLOCK_FLAG_HAS_COUNTER_OFFSET),
            c1,
            c2_old_dylib,
            c3_new_dylib,
        ],
        64,
        4,
        0,
    );
    let out = join_gpu(&JoinInput {
        vm_name: "win11",
        clock_sync: Some(&sync),
        host_bracket: bracket,
        guest_events: &guest_events,
        ring: &ring,
        refused_logs: &[],
        deep: false,
    });
    assert_eq!(out.parts_lost, 0, "KOSM_HOST_LENS_START_ESTIMATED must be masked off COMMIT.what");
    let gf = out.events.iter().find(|e| e["kind"] == "gpu.frames").expect("gpu.frames");
    // Union: [2..8] U [8..14] U [16..19] = 6 + 6 + 3 = 15 ms out of 20 ms = 75%!
    assert_eq!(gf["data"]["gpu_total_ms"], 15.0);
    assert_eq!(gf["data"]["busy_pct"], 75);
    assert_eq!(gf["data"]["starts_estimated"], 2);
}

#[test]
fn strict_live_clock_coverage_never_extends_500ms_or_from_header_without_rows_and_honors_end_incomplete() {
    use guesthouse_lens_l0::GPU_HDR_FLAG_KOSM_READY;

    let (sync, bracket) = sync_for(100, true);
    let guest_events = vec![ft_event(10, 0, 1, &[10; 10]), prof_event(Some(10), 1.0)];

    // 1. case-offs + liveheader: live clock lines stop at +20 ms (even with live header flags set)
    // over ten 10 ms frames [0..100 ms] -> strictly 20% covered (no 500 ms grace extension),
    // no bound, no digest.gpu.
    let mut offs_ring = ring_from(
        vec![
            clk(0, 0, 1, KOSM_HOST_LENS_DEEP, CLOCK_FLAG_HAS_COUNTER_OFFSET),
            com(0, 10, 10, 1, 1),
            clk(20, 0, 1, KOSM_HOST_LENS_DEEP, CLOCK_FLAG_HAS_COUNTER_OFFSET),
        ],
        64,
        3,
        0,
    );
    offs_ring.header.ack_ask_seq = 1;
    offs_ring.header.last_clock_mach_ns = ns(20);
    offs_ring.header.last_clock_depth = KOSM_HOST_LENS_DEEP;
    offs_ring.header.flags = GPU_HDR_FLAG_KOSM_READY;

    let out_offs = join_gpu(&JoinInput {
        vm_name: "win11",
        clock_sync: Some(&sync),
        host_bracket: bracket,
        guest_events: &guest_events,
        ring: &offs_ring,
        refused_logs: &[],
        deep: false,
    });
    assert_eq!(out_offs.digest_gpu, None, "coverage ending at +20 ms must omit digest.gpu");
    let gf = out_offs.events.iter().find(|e| e["kind"] == "gpu.frames").expect("gpu.frames");
    assert_eq!(gf["data"]["covered_pct"], 20);
    assert!(gf["data"].get("bound").is_none());
    assert_eq!(gf["data"]["incomplete_reason"], "partial_time_coverage");

    // 2. Header with last_clock_mach_ns set but ZERO clock rows -> 0% coverage (never inferred from header).
    let mut hdr_only = ring_from(vec![com(0, 100, 10, 1, 1)], 64, 1, 0);
    hdr_only.header.last_clock_mach_ns = ns(100);
    hdr_only.header.last_clock_depth = KOSM_HOST_LENS_DEEP;
    hdr_only.header.flags = GPU_HDR_FLAG_KOSM_READY;
    let out_hdr = join_gpu(&JoinInput {
        vm_name: "win11",
        clock_sync: Some(&sync),
        host_bracket: bracket,
        guest_events: &guest_events,
        ring: &hdr_only,
        refused_logs: &[],
        deep: false,
    });
    assert_eq!(out_hdr.digest_gpu, None);

    // 3. Full [0..100 ms] ring coverage WITH an incomplete end-of-command drain handshake ->
    // carries both waits into `gpu.frames`, withholds bound and digest.gpu.
    let full_ring = ring_from(
        vec![
            clk(0, 0, 1, KOSM_HOST_LENS_DEEP, CLOCK_FLAG_HAS_COUNTER_OFFSET),
            com(0, 100, 10, 1, 1),
            clk(100, 0, 1, KOSM_HOST_LENS_DEEP, CLOCK_FLAG_HAS_COUNTER_OFFSET),
        ],
        64,
        3,
        0,
    );
    let out_inc = join_gpu_with_handshake(
        &JoinInput {
            vm_name: "win11",
            clock_sync: Some(&sync),
            host_bracket: bracket,
            guest_events: &guest_events,
            ring: &full_ring,
            refused_logs: &[],
            deep: false,
        },
        Some(HandshakeInfo { start: "acknowledged", end: "incomplete", end_incomplete: true }),
    );
    assert_eq!(out_inc.digest_gpu, None, "incomplete end flush must omit digest.gpu");
    let gf_inc = out_inc.events.iter().find(|e| e["kind"] == "gpu.frames").expect("gpu.frames");
    assert!(gf_inc["data"].get("bound").is_none());
    assert_eq!(gf_inc["data"]["incomplete_reason"], "end_flush_incomplete");
    assert_eq!(gf_inc["data"]["handshake"]["start"], "acknowledged");
    assert_eq!(gf_inc["data"]["handshake"]["end"], "incomplete");
}
