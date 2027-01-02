// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Regression tests for review Commit C: single run-level bound decision & `gpu_bound_frames`,
//! clipped `PIPE` waits, failed `PIPE` build+waiter deduplication, `frame.way` full-population
//! ranking with `not_traced` and strict 5-tuple/display links, and `gpu.passes` window alignment
//! & `PASS.op` bits (`MIXED = 2`, `HELPER = 4`).

use super::*;
use guesthouse_guest_exec::ClockSync;
use guesthouse_lens_l0::{
    CLOCK_FLAG_HAS_COUNTER_OFFSET, ClockLine, GpuRingBody, GpuRingHeader, GpuRingRecord,
    KOSM_HOST_LENS_COMMIT, KOSM_HOST_LENS_COMPUTE, KOSM_HOST_LENS_DEEP, KOSM_HOST_LENS_PASS,
    KOSM_HOST_LENS_PASS_HELPER, KOSM_HOST_LENS_PASS_MIXED, KOSM_HOST_LENS_PIPE, KOSM_HOST_LENS_PIPE_FAILED,
    KOSM_HOST_LENS_PIPE_WAIT, KOSM_HOST_LENS_RENDER, KOSM_HOST_LENS_SHOW, KOSM_HOST_LENS_SHOWN,
    KOSM_HOST_LENS_WAIT, KosmLensRow,
};
use serde_json::{Value, json};

const MS: u64 = 1_000_000;
const S: u64 = 1_000_000_000;
const BASE_MACH: u64 = 10_000 * MS;
const BASE_WALL: u64 = 50_000 * MS;
const BASE_QPC: u64 = 5_000 * MS;

fn ns(ms: u64) -> u64 {
    BASE_MACH + ms * MS
}

fn qp(ms: u64) -> u64 {
    BASE_QPC + ms * MS
}

fn clk(ms: u64) -> GpuRingRecord {
    GpuRingRecord {
        seq: 0,
        helper_epoch: 1,
        body: GpuRingBody::Clock(ClockLine {
            mach_ns: ns(ms),
            wall_ns: BASE_WALL + ms * MS,
            counter_offset: 0,
            lost_total: 0,
            helper_pid: 555,
            timebase_numer: 1,
            timebase_denom: 1,
            depth: KOSM_HOST_LENS_DEEP,
            flags: CLOCK_FLAG_HAS_COUNTER_OFFSET,
        }),
    }
}

fn row_rec(row: KosmLensRow) -> GpuRingRecord {
    GpuRingRecord { seq: 0, helper_epoch: 1, body: GpuRingBody::Row(row) }
}

fn com_ns(
    pid: u32,
    ctx: u16,
    queue: u16,
    serial: u32,
    commit_no: u64,
    start: u64,
    end: u64,
) -> GpuRingRecord {
    row_rec(KosmLensRow {
        kind: KOSM_HOST_LENS_COMMIT,
        pid,
        ctx,
        queue,
        open_serial: serial,
        commit_no,
        t: [start - 300_000, start - 200_000, start - 100_000, start, end],
        ..KosmLensRow::default()
    })
}

fn make_ring(mut recs: Vec<GpuRingRecord>) -> ParsedGpuRing {
    for (i, r) in recs.iter_mut().enumerate() {
        r.seq = (i + 1) as u64;
    }
    ParsedGpuRing {
        header: GpuRingHeader {
            capacity: 256,
            write_seq: recs.len() as u64,
            helper_epoch: 1,
            helper_pid: 555,
            lost_total: 0,
            ..GpuRingHeader::default()
        },
        records: recs,
        ring_overwritten: 0,
        in_ring_missing: 0,
        missing_seq_ranges: Vec::new(),
        torn_slots: 0,
        truncated_tail_bytes: 0,
    }
}

fn sync_for(dur_ms: u64) -> (ClockSync, HostClockBracket) {
    let sync = ClockSync {
        guest_start_ns: BASE_WALL,
        guest_end_ns: BASE_WALL + dur_ms * MS,
        qpc_freq: S,
        qpc_start: BASE_QPC,
        qpc_end: BASE_QPC + dur_ms * MS,
        counter_start: Some(BASE_MACH),
        counter_end: Some(BASE_MACH + dur_ms * MS),
        counter_freq: Some(S),
    };
    let bracket = HostClockBracket {
        from_wall_ns: BASE_WALL,
        to_wall_ns: BASE_WALL + dur_ms * MS,
        from_mach_ns: Some(BASE_MACH),
        to_mach_ns: Some(BASE_MACH + dur_ms * MS),
    };
    (sync, bracket)
}

fn ft(pid: u32, start_ms: u64, first: u64, deltas: &[u64]) -> Value {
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

fn prof(pid: Option<u32>, busiest_ms: f64) -> Value {
    json!({
        "id": "g-prof",
        "source": "guest",
        "kind": "frame.profile",
        "pid": pid,
        "data": { "busiest_thread_ms": busiest_ms }
    })
}

#[test]
fn bound_uses_exact_medians_gpu_bound_frames_and_single_presenter_profile_scoping() {
    let (sync, bracket) = sync_for(100);

    // 1. case-median3: frames [10, 20] ms, GPU [10, 0] ms, busiest 9 ms -> run bound CPU,
    // per-frame reports ONLY `gpu_bound_frames: 1` (no `by_bound` overclaiming per-frame CPU/wait!).
    let out3 = join_gpu(&JoinInput {
        vm_name: "win11",
        clock_sync: Some(&sync),
        host_bracket: bracket,
        guest_events: &[ft(10, 0, 1, &[10, 20]), prof(None, 9.0)],
        ring: &make_ring(vec![clk(0), com_ns(10, 1, 0, 1, 1, ns(0), ns(10)), clk(100)]),
        refused_logs: &[],
        deep: false,
    });
    let gf3 = out3.events.iter().find(|e| e["kind"] == "gpu.frames").unwrap();
    assert_eq!(gf3["data"]["bound"], "cpu");
    assert_eq!(gf3["data"]["gpu_bound_frames"], 1);
    assert!(gf3["data"].get("by_bound").is_none());
    let slowest3 = gf3["data"]["slowest"].as_array().unwrap();
    assert_eq!(slowest3[0]["gpu_bound"], false);
    assert_eq!(slowest3[1]["gpu_bound"], true);
    assert!(slowest3[0].get("bound").is_none());

    // 2. case-boundary: exact rational check: [8.5/10, 8.499999/10, 8.5/10] -> exactly 2 GPU-bound
    // frames and median ratio 8.5/10 >= 0.85 -> GPU-bound!
    let out_b = join_gpu(&JoinInput {
        vm_name: "win11",
        clock_sync: Some(&sync),
        host_bracket: bracket,
        guest_events: &[ft(10, 0, 1, &[10, 10, 10]), prof(None, 8.5)],
        ring: &make_ring(vec![
            clk(0),
            com_ns(10, 1, 0, 1, 1, ns(0), ns(0) + 8_500_000),
            com_ns(10, 1, 0, 1, 2, ns(10), ns(10) + 8_499_999),
            com_ns(10, 1, 0, 1, 3, ns(20), ns(20) + 8_500_000),
            clk(100),
        ]),
        refused_logs: &[],
        deep: false,
    });
    let gf_b = out_b.events.iter().find(|e| e["kind"] == "gpu.frames").unwrap();
    assert_eq!(gf_b["data"]["bound"], "gpu");
    assert_eq!(gf_b["data"]["gpu_bound_frames"], 2);

    // 3. case-mix: PID 10 has PID-specific profile 9 ms, PID 11 has NO profile -> PID 10 is CPU,
    // PID 11 MUST have bound = None (never borrowing PID 10's profile)!
    let out_mix = join_gpu(&JoinInput {
        vm_name: "win11",
        clock_sync: Some(&sync),
        host_bracket: bracket,
        guest_events: &[ft(10, 0, 1, &[10, 10]), prof(Some(10), 9.0), ft(11, 0, 1, &[10, 10])],
        ring: &make_ring(vec![
            clk(0),
            com_ns(10, 1, 0, 1, 1, ns(0), ns(2)),
            com_ns(11, 2, 0, 1, 1, ns(0), ns(3)),
            clk(100),
        ]),
        refused_logs: &[],
        deep: false,
    });
    let gf10 = out_mix.events.iter().find(|e| e["kind"] == "gpu.frames" && e["pid"] == 10).unwrap();
    let gf11 = out_mix.events.iter().find(|e| e["kind"] == "gpu.frames" && e["pid"] == 11).unwrap();
    assert_eq!(gf10["data"]["bound"], "cpu");
    assert!(gf11["data"].get("bound").is_none(), "PID 11 must not borrow PID 10's profile");

    // 4. Two presenters with an UNSCOPED (pid=None) profile: neither PID may use pooled busiest_thread_ms!
    let out_two_unscoped = join_gpu(&JoinInput {
        vm_name: "win11",
        clock_sync: Some(&sync),
        host_bracket: bracket,
        guest_events: &[ft(10, 0, 1, &[10, 10]), ft(11, 0, 1, &[10, 10]), prof(None, 9.0)],
        ring: &make_ring(vec![
            clk(0),
            com_ns(10, 1, 0, 1, 1, ns(0), ns(2)),
            com_ns(11, 2, 0, 1, 1, ns(0), ns(3)),
            clk(100),
        ]),
        refused_logs: &[],
        deep: false,
    });
    for ev in out_two_unscoped.events.iter().filter(|e| e["kind"] == "gpu.frames") {
        assert!(ev["data"].get("bound").is_none(), "unscoped profile must not apply to multi-presenter run");
    }
}

#[test]
fn pipe_waits_are_clipped_to_each_frame_and_ranked_by_overlap() {
    let (sync, bracket) = sync_for(1000);
    // Frame 2: [0, 200 ms), Frame 3: [200, 900 ms).
    // Wait A spans [198, 834 ms) (636 ms total: 2 ms in frame 2, 634 ms in frame 3).
    // Wait B spans [10, 60 ms) (50 ms total: all 50 ms inside frame 2).
    let wait_a = row_rec(KosmLensRow {
        kind: KOSM_HOST_LENS_PIPE,
        pid: 10,
        ctx: 1,
        open_serial: 1,
        t: [ns(198), 0, 0, ns(198), ns(834)],
        a: 0xaaaa,
        b: 1,
        what: KOSM_HOST_LENS_RENDER | KOSM_HOST_LENS_PIPE_WAIT,
        ..KosmLensRow::default()
    });
    let wait_b = row_rec(KosmLensRow {
        kind: KOSM_HOST_LENS_PIPE,
        pid: 10,
        ctx: 1,
        open_serial: 1,
        t: [ns(10), 0, 0, ns(10), ns(60)],
        a: 0xbbbb,
        b: 2,
        what: KOSM_HOST_LENS_RENDER | KOSM_HOST_LENS_PIPE_WAIT,
        ..KosmLensRow::default()
    });
    let out = join_gpu(&JoinInput {
        vm_name: "win11",
        clock_sync: Some(&sync),
        host_bracket: bracket,
        guest_events: &[ft(10, 0, 1, &[200, 700])],
        ring: &make_ring(vec![clk(0), com_ns(10, 1, 0, 1, 1, ns(1), ns(5)), wait_a, wait_b]),
        refused_logs: &[],
        deep: false,
    });
    let gf = out.events.iter().find(|e| e["kind"] == "gpu.frames").unwrap();
    let slowest = gf["data"]["slowest"].as_array().unwrap();
    let f2 = slowest.iter().find(|f| f["frame"] == 2).unwrap();
    let f3 = slowest.iter().find(|f| f["frame"] == 3).unwrap();
    // In Frame 2, Wait B (50 ms overlap) MUST outrank Wait A (2 ms overlap, total 636 ms)!
    let f2_waits = f2["pipe_waits"].as_array().unwrap();
    assert_eq!(f2_waits[0]["hash"], "000000000000bbbb");
    assert_eq!(f2_waits[0]["wait_ms"], 50.0);
    assert!(f2_waits[0].get("total_wait_ms").is_none());
    assert_eq!(f2_waits[1]["hash"], "000000000000aaaa");
    assert_eq!(f2_waits[1]["wait_ms"], 2.0);
    assert_eq!(f2_waits[1]["total_wait_ms"], 636.0);
    // In Frame 3, Wait A has 634 ms overlap (total 636 ms).
    let f3_waits = f3["pipe_waits"].as_array().unwrap();
    assert_eq!(f3_waits[0]["wait_ms"], 634.0);
    assert_eq!(f3_waits[0]["total_wait_ms"], 636.0);
}

#[test]
fn failed_pipe_build_and_waiter_count_as_one_refusal_and_library_log_is_not_misattributed() {
    let (sync, bracket) = sync_for(100);
    // case-buildwait: one build failure (`PIPE_FAILED`) + one waiter (`PIPE_WAIT | PIPE_FAILED`)
    // for the same `(pid=10, ctx=1, open_serial=1, hash=4, id=5)` -> MUST count as 1 refusal!
    let build_fail = row_rec(KosmLensRow {
        kind: KOSM_HOST_LENS_PIPE,
        pid: 10,
        ctx: 1,
        open_serial: 1,
        t: [ns(1), ns(1) + 100_000, ns(3), 0, 0],
        a: 4,
        b: 5,
        what: KOSM_HOST_LENS_RENDER | KOSM_HOST_LENS_PIPE_FAILED,
        ..KosmLensRow::default()
    });
    let wait_fail = row_rec(KosmLensRow {
        kind: KOSM_HOST_LENS_PIPE,
        pid: 10,
        ctx: 1,
        open_serial: 1,
        t: [ns(1), 0, 0, ns(2), ns(3)],
        a: 4,
        b: 5,
        what: KOSM_HOST_LENS_RENDER | KOSM_HOST_LENS_PIPE_FAILED | KOSM_HOST_LENS_PIPE_WAIT,
        ..KosmLensRow::default()
    });
    // An unrelated "library" refused log must NOT be consumed by a "render" PIPE row!
    let unrelated_lib_log = RefusedPipelineLog {
        id: "h555-9".to_owned(),
        pid: None,
        ts_ns: BASE_WALL + 3 * MS,
        what: "library".to_owned(),
        detail: "unrelated library failure".to_owned(),
    };
    let out = join_gpu(&JoinInput {
        vm_name: "win11",
        clock_sync: Some(&sync),
        host_bracket: bracket,
        guest_events: &[ft(10, 0, 1, &[10])],
        ring: &make_ring(vec![clk(0), com_ns(10, 1, 0, 1, 1, ns(0), ns(2)), wait_fail, build_fail]),
        refused_logs: &[unrelated_lib_log],
        deep: false,
    });
    assert_eq!(out.host_faults, 1);
    assert!(out.matched_refused_ids.is_empty(), "render PIPE must not consume unrelated library log");
    let rf = out.events.iter().find(|e| e["kind"] == "render.fault").unwrap();
    assert_eq!(rf["data"]["count"], 1);
    assert_eq!(rf["data"]["what"], "pipeline_refused");
}

#[test]
fn frame_way_ranks_all_frames_marks_unsampled_slow_not_traced_and_omits_negative_handoff_dur() {
    let (sync, bracket) = sync_for(1000);
    // 4 frames: durations [10, 12, 80, 150] ms (frames 2, 3, 4, 5).
    // Nearest-rank p50 of [10, 12, 80, 150] is index (4.div_ceil(2) - 1) = 1 -> frame 3 (12 ms)!
    // Only frame 3 and frame 4 have guest `frame.way` rows; frame 5 (slowest, 150 ms!) does NOT.
    // Also test missing `commit.t[1]` (encoding start = 0) on frame 3 with `commit.t[0] < present_start`:
    // `handed_to_kosm` must keep negative `from_present_ms` and OMIT `dur_ms` (never `-1.0`).
    let way_rows = json!([
        [10, 3, qp(22), qp(22) + 100_000, 1, 0, 1, 3],
        [10, 4, qp(102), qp(102) + 100_000, 1, 0, 1, 4],
    ]);
    let c3_no_encode = row_rec(KosmLensRow {
        kind: KOSM_HOST_LENS_COMMIT,
        pid: 10,
        ctx: 1,
        queue: 0,
        open_serial: 1,
        commit_no: 3,
        t: [ns(21), 0, ns(22), ns(22), ns(24)],
        ..KosmLensRow::default()
    });
    let out = join_gpu(&JoinInput {
        vm_name: "win11",
        clock_sync: Some(&sync),
        host_bracket: bracket,
        guest_events: &[
            ft(10, 0, 1, &[10, 12, 80, 150]),
            json!({"source":"guest","kind":"frame.way","data":{"rows":way_rows}}),
        ],
        ring: &make_ring(vec![
            clk(0),
            c3_no_encode,
            com_ns(10, 1, 0, 1, 4, ns(102), ns(105)),
            com_ns(10, 1, 0, 1, 5, ns(120), ns(130)),
        ]),
        refused_logs: &[],
        deep: true,
    });
    let fw = out.events.iter().find(|e| e["kind"] == "frame.way").unwrap();
    let frames = fw["data"]["frames"].as_array().unwrap();
    // Median must be nearest-rank p50 = frame 3 (12 ms), NOT upper middle frame 4 (80 ms)!
    assert_eq!(frames[0]["pick"], "median");
    assert_eq!(frames[0]["frame"], 3);
    assert_eq!(frames[0]["stations"]["handed_to_kosm"]["from_present_ms"], -1.0);
    assert!(
        frames[0]["stations"]["handed_to_kosm"].get("dur_ms").is_none(),
        "missing t[1] must omit dur_ms instead of emitting negative dur_ms"
    );
    // Slowest frame 5 (150 ms) had no frame.way row -> MUST appear as not_traced with its duration and GPU time!
    let f5 = frames.iter().find(|f| f["frame"] == 5).expect("slowest frame 5 must appear");
    assert_eq!(f5["pick"], "slowest");
    assert_eq!(f5["frame_ms"], 150.0);
    assert_eq!(f5["not_traced"], true);
    assert_eq!(f5["reason"], "no_frame_way_row");
    // Frame 5 spans [102, 252 ms): overlaps commit 4 [102, 105 ms) (3 ms) + commit 5 [120, 130 ms) (10 ms) = 13.0 ms.
    assert_eq!(f5["gpu_ms"], 13.0);
}

#[test]
fn frame_way_enforces_five_tuple_and_direct_show_precedence_and_timestamp_reader_order() {
    let (sync, bracket) = sync_for(100);
    let way_row = json!({"source":"guest","kind":"frame.way","data":{"rows":[[10, 2, qp(10), qp(10) + 100_000, 1, 0, 1, 1]]}});

    // 1. case-wrong_pid: PID 11 owns commit (1, 0, 1, 1) -> PID 10 MUST NOT steal PID 11's commit!
    let out_pid = join_gpu(&JoinInput {
        vm_name: "win11",
        clock_sync: Some(&sync),
        host_bracket: bracket,
        guest_events: &[ft(10, 0, 1, &[10]), way_row.clone()],
        ring: &make_ring(vec![
            clk(0),
            com_ns(11, 1, 0, 1, 1, ns(9) + 900_000, ns(10) + 500_000),
            row_rec(KosmLensRow {
                kind: KOSM_HOST_LENS_SHOW,
                pid: 11,
                ctx: 1,
                queue: 0,
                open_serial: 1,
                commit_no: 1,
                t: [ns(11), 0, 0, 0, 0],
                a: 90,
                ..KosmLensRow::default()
            }),
            row_rec(KosmLensRow {
                kind: KOSM_HOST_LENS_SHOWN,
                pid: 11,
                t: [ns(12), 0, 0, 0, 0],
                a: 90,
                b: 1,
                ..KosmLensRow::default()
            }),
        ]),
        refused_logs: &[],
        deep: true,
    });
    let f2_pid = &out_pid.events.iter().find(|e| e["kind"] == "frame.way").unwrap()["data"]["frames"][0];
    assert_eq!(f2_pid["stations"]["gpu"]["reason"], "no_commit_link");
    assert_eq!(f2_pid["stations"]["shown"]["missing"], true);

    // 2. case-wrong_queue: SHOW is on queue 2 while commit is on queue 0 -> MUST NOT match!
    let out_q = join_gpu(&JoinInput {
        vm_name: "win11",
        clock_sync: Some(&sync),
        host_bracket: bracket,
        guest_events: &[ft(10, 0, 1, &[10]), way_row.clone()],
        ring: &make_ring(vec![
            clk(0),
            com_ns(10, 1, 0, 1, 1, ns(9) + 900_000, ns(10) + 500_000),
            row_rec(KosmLensRow {
                kind: KOSM_HOST_LENS_SHOW,
                pid: 10,
                ctx: 1,
                queue: 2,
                open_serial: 1,
                commit_no: 1,
                t: [ns(11), 0, 0, 0, 0],
                a: 90,
                ..KosmLensRow::default()
            }),
            row_rec(KosmLensRow {
                kind: KOSM_HOST_LENS_SHOWN,
                pid: 10,
                t: [ns(12), 0, 0, 0, 0],
                a: 90,
                b: 1,
                ..KosmLensRow::default()
            }),
        ]),
        refused_logs: &[],
        deep: true,
    });
    let f2_q = &out_q.events.iter().find(|e| e["kind"] == "frame.way").unwrap()["data"]["frames"][0];
    assert_eq!(f2_q["stations"]["shown"]["missing"], true, "queue 2 SHOW must not match queue 0 commit");

    // 3. case-waiter: same-PID ctx 3 WAITs on ctx 1 commit while ctx 1 has a direct SHOW ->
    // direct SHOW must win and same-PID WAIT must NOT masquerade as compositor!
    let out_waiter = join_gpu(&JoinInput {
        vm_name: "win11",
        clock_sync: Some(&sync),
        host_bracket: bracket,
        guest_events: &[ft(10, 0, 1, &[10]), way_row.clone()],
        ring: &make_ring(vec![
            clk(0),
            com_ns(10, 1, 0, 1, 1, ns(9) + 900_000, ns(10) + 500_000),
            row_rec(KosmLensRow {
                kind: KOSM_HOST_LENS_WAIT,
                pid: 10,
                ctx: 3,
                queue: 0,
                open_serial: 1,
                commit_no: 1,
                t: [ns(11), 0, 0, 0, 0],
                a: (1u64 << 48) | 1,
                b: 1,
                ..KosmLensRow::default()
            }),
            com_ns(10, 3, 0, 1, 1, ns(11) + 500_000, ns(12)),
            row_rec(KosmLensRow {
                kind: KOSM_HOST_LENS_SHOW,
                pid: 10,
                ctx: 1,
                queue: 0,
                open_serial: 1,
                commit_no: 1,
                t: [ns(11), 0, 0, 0, 0],
                a: 90,
                ..KosmLensRow::default()
            }),
            row_rec(KosmLensRow {
                kind: KOSM_HOST_LENS_SHOWN,
                pid: 10,
                t: [ns(12), 0, 0, 0, 0],
                a: 90,
                b: 1,
                ..KosmLensRow::default()
            }),
        ]),
        refused_logs: &[],
        deep: true,
    });
    let f2_w = &out_waiter.events.iter().find(|e| e["kind"] == "frame.way").unwrap()["data"]["frames"][0];
    assert_eq!(f2_w["stations"]["composition"]["reason"], "direct_flip");
    assert_eq!(f2_w["stations"]["shown"]["from_present_ms"], 2.0);

    // 4. frame.read picks earliest reader by DWM COMMIT.t[0] timestamp (even if commit_no is larger
    // across a different queue/context).
    let read_ev = json!({"source":"guest","kind":"frame.read","data":{"rows":[
        [1, 1, 0, 1, 8, 16, 0, 500],
        [1, 1, 0, 1, 9, 17, 0, 2],
    ]}});
    let out_read = join_gpu(&JoinInput {
        vm_name: "win11",
        clock_sync: Some(&sync),
        host_bracket: bracket,
        guest_events: &[ft(10, 0, 1, &[10]), way_row, read_ev],
        ring: &make_ring(vec![
            clk(0),
            com_ns(10, 1, 0, 1, 1, ns(9) + 900_000, ns(10) + 500_000),
            // Reader commit_no=500 ran EARLIER (11 ms) than reader commit_no=2 (25 ms)!
            com_ns(8564, 8, 0, 16, 500, ns(11), ns(11) + 500_000),
            com_ns(8564, 9, 0, 17, 2, ns(25), ns(25) + 500_000),
        ]),
        refused_logs: &[],
        deep: true,
    });
    let f2_r = &out_read.events.iter().find(|e| e["kind"] == "frame.way").unwrap()["data"]["frames"][0];
    // Must pick commit 500 (start ~10.7 ms), NOT commit 2 (start ~24.7 ms)!
    assert!(f2_r["stations"]["composition"]["start_ms"].as_f64().unwrap() < 15.0);
}

#[test]
fn gpu_passes_clips_to_frame_windows_uses_true_machine_union_and_decodes_mixed_helper_and_zero_dur() {
    let (sync, bracket) = sync_for(100);

    // 1. case-pass: 1 frame [0..10 ms], sequential passes [0..10] and [10..100] -> ONLY [0..10]
    // is inside the frame window -> 10.0 ms, 100.0%, 10.0 ms/frame (NOT 1000% and 100 ms/frame!).
    let out_pass = join_gpu(&JoinInput {
        vm_name: "win11",
        clock_sync: Some(&sync),
        host_bracket: bracket,
        guest_events: &[ft(10, 0, 1, &[10])],
        ring: &make_ring(vec![
            clk(0),
            com_ns(10, 1, 0, 1, 1, ns(0), ns(10)),
            com_ns(10, 1, 0, 1, 2, ns(10), ns(100)),
            row_rec(KosmLensRow {
                kind: KOSM_HOST_LENS_PASS,
                pid: 10,
                t: [ns(0), 0, ns(10), 0, 0],
                what: KOSM_HOST_LENS_RENDER,
                ..KosmLensRow::default()
            }),
            row_rec(KosmLensRow {
                kind: KOSM_HOST_LENS_PASS,
                pid: 10,
                t: [ns(10), 0, ns(100), 0, 0],
                what: KOSM_HOST_LENS_RENDER,
                ..KosmLensRow::default()
            }),
        ]),
        refused_logs: &[],
        deep: true,
    });
    let gp_pass = out_pass.events.iter().find(|e| e["kind"] == "gpu.passes").unwrap();
    assert_eq!(gp_pass["data"]["passes_measured"], 1);
    assert_eq!(gp_pass["data"]["groups"][0]["total_ms"], 10.0);
    assert_eq!(gp_pass["data"]["groups"][0]["per_frame_ms"], 10.0);
    assert_eq!(gp_pass["data"]["groups"][0]["share_pct"], 100.0);

    // 2. case-split: sampled frames [0..10] and [90..100], work ONLY in gap [10..90] ->
    // 0% busy in gpu.frames and NO pass time attributed to those two idle frames!
    let out_split = join_gpu(&JoinInput {
        vm_name: "win11",
        clock_sync: Some(&sync),
        host_bracket: bracket,
        guest_events: &[ft(10, 0, 1, &[10]), ft(10, 90, 10, &[10])],
        ring: &make_ring(vec![
            clk(0),
            com_ns(10, 1, 0, 1, 1, ns(10), ns(90)),
            row_rec(KosmLensRow {
                kind: KOSM_HOST_LENS_PASS,
                pid: 10,
                t: [ns(10), 0, ns(90), 0, 0],
                what: KOSM_HOST_LENS_RENDER,
                ..KosmLensRow::default()
            }),
        ]),
        refused_logs: &[],
        deep: true,
    });
    let gf_split = out_split.events.iter().find(|e| e["kind"] == "gpu.frames").unwrap();
    assert_eq!(gf_split["data"]["busy_pct"], 0);
    assert!(!out_split.events.iter().any(|e| e["kind"] == "gpu.passes"));

    // 3. case-pool: no known guest PID, PID 10 [0..90] + PID 11 [10..100] -> true merged machine
    // union is 100.0 ms (NOT 180.0 ms sum!) and scope == "machine".
    let out_pool = join_gpu(&JoinInput {
        vm_name: "win11",
        clock_sync: Some(&sync),
        host_bracket: bracket,
        guest_events: &[prof(None, 1.0)],
        ring: &make_ring(vec![
            clk(0),
            com_ns(10, 1, 0, 1, 1, ns(0), ns(90)),
            com_ns(11, 2, 0, 1, 1, ns(10), ns(100)),
            row_rec(KosmLensRow {
                kind: KOSM_HOST_LENS_PASS,
                pid: 10,
                t: [ns(0), 0, ns(90), 0, 0],
                what: KOSM_HOST_LENS_RENDER,
                ..KosmLensRow::default()
            }),
            row_rec(KosmLensRow {
                kind: KOSM_HOST_LENS_PASS,
                pid: 11,
                t: [ns(10), 0, ns(100), 0, 0],
                what: KOSM_HOST_LENS_RENDER,
                ..KosmLensRow::default()
            }),
        ]),
        refused_logs: &[],
        deep: true,
    });
    let gp_pool = out_pool.events.iter().find(|e| e["kind"] == "gpu.passes").unwrap();
    assert_eq!(gp_pool["data"]["scope"], "machine");
    assert_eq!(gp_pool["data"]["gpu_union_ms"], 100.0);

    // 4. case-flags + zero-duration PASS row: op = MIXED (2) | HELPER (4) = 6 -> mixed=1, helper=1,
    // NO unknown_detail; zero-duration PASS row inside frame window is still counted!
    let out_flags = join_gpu(&JoinInput {
        vm_name: "win11",
        clock_sync: Some(&sync),
        host_bracket: bracket,
        guest_events: &[ft(10, 0, 1, &[10])],
        ring: &make_ring(vec![
            clk(0),
            com_ns(10, 1, 0, 1, 1, ns(0), ns(10)),
            row_rec(KosmLensRow {
                kind: KOSM_HOST_LENS_PASS,
                pid: 10,
                t: [ns(0), 0, ns(5), 0, 0],
                a: 0x42,
                b: 4,
                what: KOSM_HOST_LENS_COMPUTE,
                op: KOSM_HOST_LENS_PASS_MIXED | KOSM_HOST_LENS_PASS_HELPER,
                ..KosmLensRow::default()
            }),
            row_rec(KosmLensRow {
                kind: KOSM_HOST_LENS_PASS,
                pid: 10,
                t: [ns(6), 0, ns(6), 0, 0], // zero-duration PASS row inside [0..10 ms)
                a: 0x42,
                b: 2,
                what: KOSM_HOST_LENS_COMPUTE,
                op: 0,
                ..KosmLensRow::default()
            }),
        ]),
        refused_logs: &[],
        deep: true,
    });
    let gp_flags = out_flags.events.iter().find(|e| e["kind"] == "gpu.passes").unwrap();
    assert_eq!(gp_flags["data"]["passes_measured"], 2);
    assert_eq!(gp_flags["data"]["compute_groups"], 2);
    assert_eq!(gp_flags["data"]["compute_dispatches"], 6);
    assert_eq!(gp_flags["data"]["mixed_groups"], 1);
    assert_eq!(gp_flags["data"]["helper_groups"], 1);
    assert!(gp_flags["data"].get("unknown_detail").is_none());
}

#[test]
fn strict_frame_times_validation_rejects_corrupt_counts_padding_truncated_leb_and_outside_windows() {
    let (sync, bracket) = sync_for(100);
    let ring = make_ring(vec![clk(0), com_ns(10, 1, 0, 1, 1, ns(2), ns(7))]);

    // 1. Strict base64 padding checks: reject surplus `=` padding.
    assert!(decode_base64("AA===").is_none());
    assert!(decode_base64("AAAA=").is_none());
    assert!(decode_base64("AAA==").is_none());
    assert!(decode_base64("AA=").is_none());
    assert_eq!(decode_base64("AA=="), Some(vec![0]));
    assert_eq!(decode_base64("AA"), Some(vec![0]));

    // 2. Strict LEB128 checks: reject truncated varints (high bit set at EOF) and trailing extra values.
    assert!(decode_uleb128_list_strict(&[10, 0x80], 2).is_none());
    assert!(decode_uleb128_list_strict(&[10, 20], 1).is_none());
    assert_eq!(decode_uleb128_list_strict(&[10, 20], 2), Some(vec![10, 20]));

    // 3. case-corrupt: count=1 with 1 delta, first=0, count mismatch (count=4 with 1 delta), and
    // truncated LEB128 must ALL be rejected -> no gpu.frames and no digest.gpu!
    let corrupt_events = vec![
        json!({"source":"guest","kind":"frame.times","pid":10,"data":{"pid":10,"from_qpc":qp(0),"first":1,"count":1,"unit_ns":MS,"deltas":encode_uleb128_base64(&[10])}}),
        json!({"source":"guest","kind":"frame.times","pid":10,"data":{"pid":10,"from_qpc":qp(0),"first":0,"count":2,"unit_ns":MS,"deltas":encode_uleb128_base64(&[10])}}),
        json!({"source":"guest","kind":"frame.times","pid":10,"data":{"pid":10,"from_qpc":qp(0),"first":1,"count":4,"unit_ns":MS,"deltas":encode_uleb128_base64(&[10])}}),
        json!({"source":"guest","kind":"frame.times","pid":10,"data":{"pid":10,"from_qpc":qp(0),"first":1,"count":3,"unit_ns":MS,"deltas":"CoA="}}),
        prof(Some(10), 1.0),
    ];
    let out_corrupt = join_gpu(&JoinInput {
        vm_name: "win11",
        clock_sync: Some(&sync),
        host_bracket: bracket,
        guest_events: &corrupt_events,
        ring: &ring,
        refused_logs: &[],
        deep: false,
    });
    assert_eq!(out_corrupt.digest_gpu, None);
    assert!(!out_corrupt.events.iter().any(|e| e["kind"] == "gpu.frames"));

    // 4. case-outside: frame window starting at +1,000 ms in a 100 ms command must be rejected!
    let outside_events = vec![ft(10, 1000, 1, &[10]), prof(Some(10), 1.0)];
    let out_outside = join_gpu(&JoinInput {
        vm_name: "win11",
        clock_sync: Some(&sync),
        host_bracket: bracket,
        guest_events: &outside_events,
        ring: &ring,
        refused_logs: &[],
        deep: false,
    });
    assert_eq!(out_outside.digest_gpu, None);
    assert!(!out_outside.events.iter().any(|e| e["kind"] == "gpu.frames"));
}
