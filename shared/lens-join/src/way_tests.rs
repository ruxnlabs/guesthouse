// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Unit tests for deep-only `frame.way` (8-station frame timeline) and `gpu.passes` (grouped render
//! pass and compute dispatch breakdown).

use super::*;
use guesthouse_guest_exec::ClockSync;
use guesthouse_lens_l0::{
    CLOCK_FLAG_HAS_COUNTER_OFFSET, ClockLine, GpuRingBody, GpuRingHeader, GpuRingRecord,
    KOSM_HOST_LENS_COMMIT, KOSM_HOST_LENS_COMPUTE, KOSM_HOST_LENS_DEEP, KOSM_HOST_LENS_PART,
    KOSM_HOST_LENS_PASS, KOSM_HOST_LENS_PASS_HELPER, KOSM_HOST_LENS_PASS_MIXED, KOSM_HOST_LENS_RENDER,
    KOSM_HOST_LENS_SHOW, KOSM_HOST_LENS_SHOWN, KOSM_HOST_LENS_SURF, KOSM_HOST_LENS_SURF_IMPORTED,
    KOSM_HOST_LENS_SURF_INFERRED, KOSM_HOST_LENS_SURF_READ, KOSM_HOST_LENS_SURF_WRITE, KOSM_HOST_LENS_WAIT,
    KosmLensRow,
};
use serde_json::{Value, json};

const US: u64 = 1_000;
const MS: u64 = 1_000_000;
const S: u64 = 1_000_000_000;
const FREQ_24M: u64 = 24_000_000;
const TB_NUMER: u32 = 125;
const TB_DENOM: u32 = 3;

fn mach_ns_to_ticks(ns: u64) -> u64 {
    ((u128::from(ns) * u128::from(TB_DENOM)) / u128::from(TB_NUMER)) as u64
}

fn fixture() -> (ClockSync, ClockLine, HostClockBracket) {
    let offset_ticks = mach_ns_to_ticks(50 * S) as i64;
    let sync = ClockSync {
        guest_start_ns: 2_000 * S,
        guest_end_ns: 2_001 * S,
        qpc_freq: 10_000_000,
        qpc_start: 10_000_000,
        qpc_end: 20_000_000,
        counter_start: Some(mach_ns_to_ticks(50 * S)),
        counter_end: Some(mach_ns_to_ticks(51 * S)),
        counter_freq: Some(FREQ_24M),
    };
    let clock = ClockLine {
        mach_ns: 100 * S,
        wall_ns: 2_000 * S,
        counter_offset: offset_ticks,
        lost_total: 0,
        helper_pid: 88,
        timebase_numer: TB_NUMER,
        timebase_denom: TB_DENOM,
        depth: KOSM_HOST_LENS_DEEP,
        flags: CLOCK_FLAG_HAS_COUNTER_OFFSET,
    };
    let bracket = HostClockBracket {
        from_wall_ns: 2_000 * S,
        to_wall_ns: 2_001 * S,
        from_mach_ns: Some(100 * S),
        to_mach_ns: Some(101 * S),
    };
    (sync, clock, bracket)
}

fn make_ring(records: Vec<GpuRingRecord>) -> ParsedGpuRing {
    ParsedGpuRing {
        header: GpuRingHeader {
            capacity: 4096,
            write_seq: records.last().map_or(0, |r| r.seq),
            helper_epoch: 1,
            helper_pid: 88,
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

fn rec_clock(seq: u64, clock: ClockLine) -> GpuRingRecord {
    GpuRingRecord { seq, helper_epoch: 1, body: GpuRingBody::Clock(clock) }
}

fn rec_row(seq: u64, row: KosmLensRow) -> GpuRingRecord {
    GpuRingRecord { seq, helper_epoch: 1, body: GpuRingBody::Row(row) }
}

#[test]
fn deep_frame_way_traces_all_eight_stations_negative_handoff_parts_and_missing_honestly() {
    let (sync, clock, bracket) = fixture();
    // 8 frames: durations [10, 10, 10, 12, 15, 20, 25, 40] ms -> frames 2..=9 (first = 1).
    let deltas = [10u64, 10, 10, 12, 15, 20, 25, 40];
    let mut present_mach = vec![100 * S];
    for &d in &deltas {
        present_mach.push(present_mach.last().unwrap() + d * MS);
    }
    let mach_to_qpc = |m: u64| sync.qpc_start + ((m - 100 * S) / 100); // 10 MHz = 100 ns/tick

    // Build guest `frame.way` tuple rows matching real P3 format for frames 2..=9.
    let way_rows: Vec<Value> = (2u64..=9)
        .map(|fno| {
            let ps = present_mach[(fno - 1) as usize];
            let pe = ps + 80 * US;
            json!([42, fno, mach_to_qpc(ps), mach_to_qpc(pe), 8, 0, 20, fno * 10])
        })
        .collect();
    let guest_events = vec![
        json!({
            "id": "g-ft-1",
            "ts_ns": 2_000 * S,
            "source": "guest",
            "kind": "frame.times",
            "pid": 42,
            "data": {
                "pid": 42,
                "from_qpc": sync.qpc_start,
                "first": 1,
                "count": 9,
                "unit_ns": MS,
                "deltas": encode_uleb128_base64(&deltas),
            }
        }),
        json!({
            "id": "g-fw-1",
            "ts_ns": 2_000 * S,
            "source": "guest",
            "kind": "frame.way",
            "data": { "rows": way_rows }
        }),
    ];

    let mut recs = vec![rec_clock(1, clock)];
    let mut seq = 2u64;
    for fno in 2u64..=9 {
        let ps = present_mach[(fno - 1) as usize];
        let prev = present_mach[(fno - 2) as usize];
        // Earlier draw commit during the frame (before the final present commit).
        recs.push(rec_row(
            seq,
            KosmLensRow {
                kind: KOSM_HOST_LENS_COMMIT,
                pid: 42,
                ctx: 8,
                queue: 0,
                open_serial: 20,
                commit_no: fno * 10 - 1,
                t: [prev + MS, prev + MS, prev + MS, prev + 2 * MS, prev + 6 * MS],
                ..KosmLensRow::default()
            },
        ));
        seq += 1;
        // Final present commit: read 0.03 ms BEFORE Present_Start (just like real driver!).
        let read_t = ps - 30 * US;
        let enc_t = ps + 420 * US;
        let sub_t = ps + 520 * US;
        let gs_t = ps + 3 * MS;
        let ge_t = ps + 3 * MS + 600 * US;
        let mut commit = KosmLensRow {
            kind: KOSM_HOST_LENS_COMMIT,
            pid: 42,
            ctx: 8,
            queue: 0,
            open_serial: 20,
            commit_no: fno * 10,
            t: [read_t, enc_t, sub_t, gs_t, ge_t],
            ..KosmLensRow::default()
        };
        if fno == 9 {
            // Frame 9 (slowest, 40 ms): also has an early PART starting GPU 1 ms earlier, plus
            // a composition WAIT -> consumer COMMIT -> SHOW -> SHOWN chain!
            commit.what = 1;
            recs.push(rec_row(
                seq,
                KosmLensRow {
                    kind: KOSM_HOST_LENS_PART,
                    pid: 42,
                    ctx: 8,
                    queue: 0,
                    open_serial: 20,
                    commit_no: 90,
                    t: [0, 0, ps + 450 * US, ps + 2 * MS, ps + 2 * MS + 500 * US],
                    what: 1,
                    ..KosmLensRow::default()
                },
            ));
            seq += 1;
            // DWM (pid 111, ctx 1, queue 0, oser 7, commit 500) waits on game's commit (8, 0, 20, 90).
            let prod_packed = (8u64 << 48) | 20u64;
            recs.push(rec_row(
                seq,
                KosmLensRow {
                    kind: KOSM_HOST_LENS_WAIT,
                    pid: 111,
                    ctx: 1,
                    queue: 0,
                    open_serial: 7,
                    commit_no: 500,
                    t: [ps + 4 * MS, 0, 0, 0, 0],
                    a: prod_packed,
                    b: 90,
                    ..KosmLensRow::default()
                },
            ));
            seq += 1;
            recs.push(rec_row(
                seq,
                KosmLensRow {
                    kind: KOSM_HOST_LENS_COMMIT,
                    pid: 111,
                    ctx: 1,
                    queue: 0,
                    open_serial: 7,
                    commit_no: 500,
                    t: [
                        ps + 4 * MS,
                        ps + 4 * MS + 100 * US,
                        ps + 4 * MS + 200 * US,
                        ps + 5 * MS,
                        ps + 5 * MS + 400 * US,
                    ],
                    ..KosmLensRow::default()
                },
            ));
            seq += 1;
            recs.push(rec_row(
                seq,
                KosmLensRow {
                    kind: KOSM_HOST_LENS_SHOW,
                    pid: 111,
                    ctx: 1,
                    queue: 0,
                    open_serial: 7,
                    commit_no: 500,
                    t: [ps + 6 * MS, 0, 0, 0, 0],
                    a: 777, // seq
                    b: 42,  // mapping_id
                    ..KosmLensRow::default()
                },
            ));
            seq += 1;
            recs.push(rec_row(
                seq,
                KosmLensRow {
                    kind: KOSM_HOST_LENS_SHOWN,
                    pid: 111,
                    ctx: 1,
                    queue: 0,
                    open_serial: 7,
                    commit_no: 500,
                    t: [ps + 6 * MS + 120 * US, 0, 0, 0, 0],
                    a: 777,
                    b: 1, // shown = true
                    ..KosmLensRow::default()
                },
            ));
            seq += 1;
        } else if fno == 8 {
            // Frame 8 has an UNLINKED DWM SHOW right after its present (no WAIT link!):
            // must NOT guess composition or shown by timestamp!
            recs.push(rec_row(
                seq,
                KosmLensRow {
                    kind: KOSM_HOST_LENS_SHOW,
                    pid: 111,
                    ctx: 1,
                    queue: 0,
                    open_serial: 7,
                    commit_no: 499,
                    t: [ps + 5 * MS, 0, 0, 0, 0],
                    a: 776,
                    b: 42,
                    ..KosmLensRow::default()
                },
            ));
            seq += 1;
        }
        recs.push(rec_row(seq, commit));
        seq += 1;
    }

    let ring = make_ring(recs);

    // Light mode MUST emit neither `frame.way` nor `gpu.passes` and MUST NOT consume guest frame.way.
    let light_out = join_gpu(&JoinInput {
        vm_name: "win11",
        clock_sync: Some(&sync),
        host_bracket: bracket,
        guest_events: &guest_events,
        ring: &ring,
        refused_logs: &[],
        deep: false,
    });
    assert!(!light_out.consumed_guest_frame_way);
    assert!(!light_out.events.iter().any(|e| e["kind"] == "frame.way" || e["kind"] == "gpu.passes"));

    // Deep mode emits `frame.way` with median + 5 slowest = 6 frames and consumes raw guest rows.
    let deep_out = join_gpu(&JoinInput {
        vm_name: "win11",
        clock_sync: Some(&sync),
        host_bracket: bracket,
        guest_events: &guest_events,
        ring: &ring,
        refused_logs: &[],
        deep: true,
    });
    assert!(deep_out.consumed_guest_frame_way);
    let fw = deep_out.events.iter().find(|e| e["kind"] == "frame.way").expect("frame.way");
    let frames = fw["data"]["frames"].as_array().unwrap();
    assert_eq!(frames.len(), 6);
    assert_eq!(frames[0]["pick"], "median");
    assert!(frames[1..].iter().all(|f| f["pick"] == "slowest"));

    // Inspect frame 9 (slowest, 40 ms): all 8 stations present, negative handoff preserved, PART earliest GPU start!
    let f9 = frames.iter().find(|f| f["frame"] == 9).expect("frame 9");
    let st9 = &f9["stations"];
    assert_eq!(st9["game"]["start_ms"], 0.0);
    assert_eq!(st9["game"]["dur_ms"], 40.0);
    assert_eq!(st9["present"]["start_ms"], 40.0);
    assert_eq!(st9["present"]["dur_ms"], 0.08);
    // Negative from_present_ms (-0.03 ms) must NOT be clamped to 0 silently!
    assert_eq!(st9["handed_to_kosm"]["from_present_ms"], -0.03);
    assert_eq!(st9["handed_to_kosm"]["start_ms"], 39.97);
    assert_eq!(st9["handed_to_kosm"]["dur_ms"], 0.45);
    assert_eq!(st9["encoding"]["dur_ms"], 0.1);
    // Earliest submit is PART.t[2] (+0.45 ms), earliest GPU start is PART.t[3] (+2.00 ms) -> wait 1.55 ms!
    assert_eq!(st9["gpu_wait"]["dur_ms"], 1.55);
    // GPU station starts at PART.t[3] (42.00 ms), commit union = 0.5 + 0.6 = 1.10 ms, frame union = 4.00 ms!
    assert_eq!(st9["gpu"]["start_ms"], 42.0);
    assert_eq!(st9["gpu"]["dur_ms"], 1.1);
    assert_eq!(st9["gpu"]["frame_gpu_ms"], 4.0);
    assert_eq!(st9["gpu"]["parts"], 1);
    // Composition and shown linked strictly via WAIT -> consumer COMMIT -> SHOW -> SHOWN.
    assert_eq!(st9["composition"]["pid"], 111);
    assert_eq!(st9["composition"]["gpu_ms"], 0.4);
    assert_eq!(st9["shown"]["dur_ms"], 0.12);
    assert_eq!(st9["shown"]["from_present_ms"], 6.12);

    // Inspect frame 8: NO WAIT link -> composition and shown MUST be missing, NEVER guessed by timestamp!
    let f8 = frames.iter().find(|f| f["frame"] == 8).expect("frame 8");
    assert_eq!(f8["stations"]["composition"]["missing"], true);
    assert_eq!(f8["stations"]["shown"]["missing"], true);
}

#[test]
fn deep_gpu_passes_groups_by_hash_kind_size_allows_overlap_over_100pct_and_counts_unmeasured() {
    let (sync, clock, bracket) = fixture();
    let guest_events = vec![json!({
        "id": "g-ft-1",
        "source": "guest",
        "kind": "frame.times",
        "pid": 42,
        "data": {
            "pid": 42,
            "from_qpc": sync.qpc_start,
            "first": 1,
            "count": 3,
            "unit_ns": MS,
            "deltas": encode_uleb128_base64(&[20, 20]),
        }
    })];
    // Total PID 42 union GPU time across the 2 frames = 10 ms ([100.000s..100.010s]).
    // Two overlapping compute passes each take 8 ms -> total 16 ms -> shares 80% + 80% = 160% (> 100%)!
    let mut c1 = KosmLensRow {
        kind: KOSM_HOST_LENS_COMMIT,
        pid: 42,
        ctx: 1,
        queue: 0,
        open_serial: 1,
        commit_no: 1,
        t: [100 * S, 100 * S, 100 * S, 100 * S, 100 * S + 10 * MS],
        op: 7, // 7 unmeasured deep passes (no heap)
        ..KosmLensRow::default()
    };
    c1.b = 1;
    let render_pass = KosmLensRow {
        kind: KOSM_HOST_LENS_PASS,
        pid: 42,
        t: [100 * S, 100 * S + MS, 100 * S + 5 * MS, 0, 0],
        a: 0xaaaa_bbbb_cccc_dddd,
        b: (1920u64 << 48) | (1080u64 << 32) | 42,
        what: KOSM_HOST_LENS_RENDER,
        ..KosmLensRow::default()
    };
    let comp_a = KosmLensRow {
        kind: KOSM_HOST_LENS_PASS,
        pid: 42,
        t: [100 * S + MS, 0, 100 * S + 9 * MS, 0, 0],
        a: 0x1111_2222_3333_4444,
        b: 5, // 1 compute group containing 5 parallel dispatches between barriers
        what: KOSM_HOST_LENS_COMPUTE | (1 << 8),
        op: KOSM_HOST_LENS_PASS_MIXED | KOSM_HOST_LENS_PASS_HELPER,
        ..KosmLensRow::default()
    };
    let comp_b = KosmLensRow {
        kind: KOSM_HOST_LENS_PASS,
        pid: 42,
        t: [100 * S + MS, 0, 100 * S + 9 * MS, 0, 0],
        a: 0x5555_6666_7777_8888,
        b: 3, // 1 compute group containing 3 dispatches, plus an unknown future op bit (1<<5)
        what: KOSM_HOST_LENS_COMPUTE | (2 << 8),
        op: 1 << 5,
        ..KosmLensRow::default()
    };
    // Metal left out this one's first sample, so its place still had the time of a pass 11 s before.
    let old_start = KosmLensRow {
        t: [89 * S, 0, 100 * S + 9 * MS, 0, 0],
        ctx: c1.ctx,
        open_serial: c1.open_serial,
        commit_no: c1.commit_no,
        b: 2,
        ..comp_a
    };
    // Old PASS row from an earlier process that reused PID 42 30s ago -> MUST be ignored!
    let stale_pass = KosmLensRow {
        kind: KOSM_HOST_LENS_PASS,
        pid: 42,
        t: [70 * S, 0, 70 * S + 50 * MS, 0, 0],
        a: 0xdead_beef,
        b: 1,
        what: KOSM_HOST_LENS_COMPUTE,
        ..KosmLensRow::default()
    };

    let ring = make_ring(vec![
        rec_clock(1, clock),
        rec_row(2, stale_pass),
        rec_row(3, c1),
        rec_row(4, render_pass),
        rec_row(5, comp_a),
        rec_row(6, comp_b),
        rec_row(7, old_start),
    ]);
    let out = join_gpu(&JoinInput {
        vm_name: "win11",
        clock_sync: Some(&sync),
        host_bracket: bracket,
        guest_events: &guest_events,
        ring: &ring,
        refused_logs: &[],
        deep: true,
    });
    let gp = out.events.iter().find(|e| e["kind"] == "gpu.passes").expect("gpu.passes");
    assert_eq!(gp["data"]["passes_measured"], 3);
    assert_eq!(gp["data"]["render_passes"], 1);
    assert_eq!(gp["data"]["compute_groups"], 2);
    assert_eq!(gp["data"]["compute_dispatches"], 8);
    assert_eq!(gp["data"]["mixed_groups"], 1);
    assert_eq!(gp["data"]["helper_groups"], 1);
    assert_eq!(gp["data"]["unknown_detail"], "0x20");
    // Those that the commit names, and the two dispatches with a time from before it.
    assert_eq!(gp["data"]["unmeasured"], 7 + 2);
    let note = gp["data"]["note"].as_str().unwrap();
    assert!(
        note.contains("100 %") && note.contains("no time per draw") && note.contains("single dispatch"),
        "{note}"
    );
    let groups = gp["data"]["groups"].as_array().unwrap();
    assert_eq!(groups.len(), 3);
    let share_sum: f64 = groups.iter().map(|g| g["share_pct"].as_f64().unwrap()).sum();
    assert!(share_sum > 200.0, "overlapping passes should exceed 100%, got {share_sum}");
    let rp = groups.iter().find(|g| g["kind"] == "render").unwrap();
    assert_eq!(rp["size"], "1920x1080");
    assert_eq!(rp["draws"], 42);
    assert_eq!(rp["total_ms"], 5.0);
    assert_eq!(rp["per_frame_ms"], 2.5);
    let cp = groups.iter().find(|g| g["hash"] == "1111222233334444").unwrap();
    assert_eq!(cp["groups"], 1);
    assert_eq!(cp["dispatches"], 5);
    assert_eq!(cp["mixed"], 1);
    assert_eq!(cp["helper"], 1);
    let cp_b = groups.iter().find(|g| g["hash"] == "5555666677778888").unwrap();
    assert_eq!(cp_b["groups"], 1);
    assert_eq!(cp_b["dispatches"], 3);
    assert_eq!(cp_b["unknown_detail"], "0x20");
}

#[test]
fn hostile_and_alternate_guest_frame_way_encodings_decode_safely() {
    let bad_and_good = vec![
        // Inverted present_end < present_start, pid=0, overflow ctx -> rejected
        json!({"source":"guest","kind":"frame.way","data":{"rows":[
            [42, 1, 500, 100, 1, 0, 1, 1],
            [0, 2, 100, 200, 1, 0, 1, 2],
            [42, 3, 100, 200, 999999, 0, 1, 3],
            ["bad", 4, 100, 200, 1, 0, 1, 4],
            [42, 5, 100, 200, 1, 0, 1, 5],
        ]}}),
        // Structure-of-Arrays form
        json!({"source":"guest","kind":"frame.way","data":{
            "pid": 42,
            "frame": [6],
            "present_start_qpc": [300],
            "present_end_qpc": [350],
            "ctx": [1],
            "queue": [0],
            "open_serial": [1],
            "commit_no": [6],
        }}),
        // Object-row form
        json!({"source":"guest","kind":"frame.way","data":{"rows":[
            {"pid":42,"frame":7,"present_start_qpc":400,"present_end_qpc":450,"ctx":1,"queue":0,"open_serial":1,"commit_no":7}
        ]}}),
    ];
    let (decoded, saw) = decode_guest_frame_way(&bad_and_good);
    assert!(saw);
    let rows = decoded.get(&42).unwrap();
    let frames: Vec<u64> = rows.iter().map(|r| r.frame).collect();
    assert_eq!(frames, vec![5, 6, 7]);
}

#[test]
fn frame_read_joins_dwm_composition_and_shown_and_distinguishes_not_shown_vs_not_known() {
    let (sync, clock, bracket) = fixture();
    // 5 frames: frames 2..=6 (durations 10, 12, 15, 20, 25 ms).
    // - Frame 2: no reader, later frame 6 WAS read -> "not_shown"
    // - Frames 3 & 4: BOTH name the SAME DWM reader commit (8, 16, 0, 200) -> "not_shown" (frame 6 > 3, 4)
    // - Frame 5: unique DWM reader commit (8, 16, 0, 204) -> full composition + shown!
    // - Frame 6: no reader, and NO later frame was read (max_read_frame = 5 < 6) -> "not_known"!
    let deltas = [10u64, 12, 15, 20, 25];
    let mut present_mach = vec![100 * S];
    for &d in &deltas {
        present_mach.push(present_mach.last().unwrap() + d * MS);
    }
    let mach_to_qpc = |m: u64| sync.qpc_start + ((m - 100 * S) / 100);
    let way_rows: Vec<Value> = (2u64..=6)
        .map(|fno| {
            let ps = present_mach[(fno - 1) as usize];
            json!([42, fno, mach_to_qpc(ps), mach_to_qpc(ps + 70 * US), 0, 0, 19, fno * 10])
        })
        .collect();
    // frame.read tuple order: [prod_ctx, prod_open_serial, prod_queue, prod_commit_no, reader_ctx, reader_open_serial, reader_queue, reader_commit_no]
    let read_rows = json!([
        [0, 19, 0, 30, 8, 16, 0, 200],
        [0, 19, 0, 40, 8, 16, 0, 200],
        [0, 19, 0, 50, 8, 16, 0, 204],
        [0, 19, 0, 50, 8, 16, 0, 209], // later re-read of static frame 5: earliest (204) must win!
    ]);
    let guest_events = vec![
        json!({
            "id": "g-ft",
            "source": "guest",
            "kind": "frame.times",
            "pid": 42,
            "data": {
                "pid": 42,
                "from_qpc": sync.qpc_start,
                "first": 1,
                "count": 6,
                "unit_ns": MS,
                "deltas": encode_uleb128_base64(&deltas),
            }
        }),
        json!({"id": "g-fw", "source": "guest", "kind": "frame.way", "data": {"rows": way_rows}}),
        json!({"id": "g-fr", "source": "guest", "kind": "frame.read", "data": {"rows": read_rows}}),
    ];

    let mut recs = vec![rec_clock(1, clock)];
    let mut seq = 2u64;
    for fno in 2u64..=6 {
        let ps = present_mach[(fno - 1) as usize];
        recs.push(rec_row(
            seq,
            KosmLensRow {
                kind: KOSM_HOST_LENS_COMMIT,
                pid: 42,
                ctx: 0,
                queue: 0,
                open_serial: 19,
                commit_no: fno * 10,
                t: [ps - 30 * US, ps + 400 * US, ps + 500 * US, ps + 4 * MS, ps + 4 * MS + 600 * US],
                ..KosmLensRow::default()
            },
        ));
        seq += 1;
    }
    // DWM commit 204 reads frame 5's surface 0.60 ms after frame 5's GPU end, finishes GPU 0.30 ms later,
    // and SHOW -> SHOWN finishes at +6.30 ms after Present_Start.
    let ps5 = present_mach[4];
    let dwm_read = ps5 + 5 * MS + 200 * US; // 0.60 ms after game GPU end (ps5 + 4.60 ms)
    let dwm_gpu_end = dwm_read + 300 * US;
    recs.push(rec_row(
        seq,
        KosmLensRow {
            kind: KOSM_HOST_LENS_COMMIT,
            pid: 8564,
            ctx: 8,
            queue: 0,
            open_serial: 16,
            commit_no: 204,
            t: [dwm_read, dwm_read + 50 * US, dwm_read + 100 * US, dwm_read + 150 * US, dwm_gpu_end],
            ..KosmLensRow::default()
        },
    ));
    seq += 1;
    recs.push(rec_row(
        seq,
        KosmLensRow {
            kind: KOSM_HOST_LENS_SHOW,
            pid: 8564,
            ctx: 8,
            queue: 0,
            open_serial: 16,
            commit_no: 204,
            t: [ps5 + 6 * MS + 200 * US, 0, 0, 0, 0],
            a: 901,
            b: 12,
            ..KosmLensRow::default()
        },
    ));
    seq += 1;
    recs.push(rec_row(
        seq,
        KosmLensRow {
            kind: KOSM_HOST_LENS_SHOWN,
            pid: 8564,
            ctx: 8,
            queue: 0,
            open_serial: 16,
            commit_no: 204,
            t: [ps5 + 6 * MS + 300 * US, 0, 0, 0, 0],
            a: 901,
            b: 1,
            ..KosmLensRow::default()
        },
    ));

    let out = join_gpu(&JoinInput {
        vm_name: "win11",
        clock_sync: Some(&sync),
        host_bracket: bracket,
        guest_events: &guest_events,
        ring: &make_ring(recs),
        refused_logs: &[],
        deep: true,
    });
    assert!(out.consumed_guest_frame_way);
    assert!(out.consumed_guest_frame_read);
    let fw = out.events.iter().find(|e| e["kind"] == "frame.way").unwrap();
    let frames = fw["data"]["frames"].as_array().unwrap();
    let by_no = |n: u64| frames.iter().find(|f| f["frame"] == n).unwrap();

    // Frame 5: full DWM composition + shown via earliest reader commit 204!
    let f5 = by_no(5);
    assert_eq!(f5["stations"]["composition"]["pid"], 8564);
    assert_eq!(f5["stations"]["composition"]["after_gpu_ms"], 0.6);
    assert_eq!(f5["stations"]["composition"]["dur_ms"], 0.3);
    assert_eq!(f5["stations"]["shown"]["dur_ms"], 0.1);
    assert_eq!(f5["stations"]["shown"]["from_present_ms"], 6.3);

    // Frame 2 (no reader, later frame 5 was read) -> "not_shown"
    assert_eq!(by_no(2)["stations"]["composition"]["status"], "not_shown");
    assert_eq!(by_no(2)["stations"]["shown"]["status"], "not_shown");
    // Frames 3 & 4 (shared reader commit 200, later frame 5 was read) -> "not_shown"
    assert_eq!(by_no(3)["stations"]["composition"]["status"], "not_shown");
    assert_eq!(by_no(4)["stations"]["composition"]["status"], "not_shown");
    // Frame 6 (no reader, NO later frame was read) -> "not_known"
    assert_eq!(by_no(6)["stations"]["composition"]["status"], "not_known");
    assert_eq!(by_no(6)["stations"]["shown"]["status"], "not_known");
}

#[test]
fn linux_surface_lineage_traces_composited_explicit_inferred_and_superseded_frames() {
    // Linux guest uses CLOCK_MONOTONIC (1 GHz) + CNTVCT_EL0 (24 MHz).
    let offset_ticks = mach_ns_to_ticks(50 * S) as i64;
    let sync = ClockSync {
        guest_start_ns: 2_000 * S,
        guest_end_ns: 2_001 * S,
        qpc_freq: 1_000_000_000,
        qpc_start: 500 * S,
        qpc_end: 501 * S,
        counter_start: Some(mach_ns_to_ticks(50 * S)),
        counter_end: Some(mach_ns_to_ticks(51 * S)),
        counter_freq: Some(FREQ_24M),
    };
    let clock = ClockLine {
        mach_ns: 100 * S,
        wall_ns: 2_000 * S,
        counter_offset: offset_ticks,
        lost_total: 0,
        helper_pid: 88,
        timebase_numer: TB_NUMER,
        timebase_denom: TB_DENOM,
        depth: KOSM_HOST_LENS_DEEP,
        flags: CLOCK_FLAG_HAS_COUNTER_OFFSET,
    };
    let bracket = HostClockBracket {
        from_wall_ns: 2_000 * S,
        to_wall_ns: 2_001 * S,
        from_mach_ns: Some(100 * S),
        to_mach_ns: Some(101 * S),
    };
    let mach_to_mono = |m: u64| sync.qpc_start + (m - 100 * S);

    // 4 frames (2..=5) at 16 ms each.
    // Frame 2: superseded (no reader, later frame shown -> "not_shown").
    // Frame 3: explicit SURF_READ (and also an inferred read -> explicit wins, no inferred flag).
    // Frame 4: inferred SURF_READ only -> traced with `"inferred": true`.
    // Frame 5: direct flip SHOW carrying app's own commit -> `"direct_flip"` + shown!
    let deltas = [16u64, 16, 16, 16];
    let mut pm = vec![100 * S + 10 * MS];
    for &d in &deltas {
        pm.push(pm.last().unwrap() + d * MS);
    }
    let app_pid = 2100u32;
    let comp_pid = 1200u32;
    let way_rows: Vec<Value> = (2u64..=5)
        .map(|fno| {
            let ps = pm[(fno - 1) as usize];
            let pe = ps + 120 * US;
            json!([app_pid, fno, mach_to_mono(ps), mach_to_mono(pe), 3, 0, 7, fno * 10])
        })
        .collect();
    let guest_events = vec![
        json!({
            "id": "g-ft-linux",
            "ts_ns": 2_000 * S,
            "source": "guest",
            "kind": "frame.times",
            "pid": app_pid,
            "data": {
                "pid": app_pid,
                "from_qpc": mach_to_mono(pm[0]),
                "first": 1,
                "count": 5,
                "unit_ns": MS,
                "deltas": encode_uleb128_base64(&deltas),
            }
        }),
        json!({
            "id": "g-fw-linux",
            "ts_ns": 2_000 * S,
            "source": "guest",
            "kind": "frame.way",
            "data": { "rows": way_rows }
        }),
    ];

    let mut recs = vec![rec_clock(1, clock)];
    let mut seq = 1u64;
    for fno in 2u64..=5 {
        let ps = pm[(fno - 1) as usize];
        let commit_no = fno * 10;
        let mapping = 0x8000_0000u64 | ((fno & 1) + 1);
        seq += 1;
        recs.push(rec_row(
            seq,
            KosmLensRow {
                kind: KOSM_HOST_LENS_COMMIT,
                pid: app_pid,
                ctx: 3,
                queue: 0,
                open_serial: 7,
                commit_no,
                t: [ps + 50 * US, ps + 100 * US, ps + 200 * US, ps + 300 * US, ps + 3 * MS],
                ..KosmLensRow::default()
            },
        ));
        seq += 1;
        recs.push(rec_row(
            seq,
            KosmLensRow {
                kind: KOSM_HOST_LENS_SURF,
                pid: app_pid,
                ctx: 3,
                queue: 0,
                open_serial: 7,
                commit_no,
                t: [ps + 100 * US, 0, 0, 0, 0],
                a: mapping,
                b: fno, // monotonic surface_gen
                what: KOSM_HOST_LENS_SURF_WRITE,
                op: 0,
                ..KosmLensRow::default()
            },
        ));
    }

    // Frame 3: compositor commit 500 (explicit) and 501 (inferred earlier) -> explicit 500 wins!
    let ps3 = pm[2];
    for (cno, t_off, op) in [
        (501u64, 3 * MS + 100 * US, KOSM_HOST_LENS_SURF_IMPORTED | KOSM_HOST_LENS_SURF_INFERRED),
        (500u64, 3 * MS + 500 * US, KOSM_HOST_LENS_SURF_IMPORTED),
    ] {
        seq += 1;
        recs.push(rec_row(
            seq,
            KosmLensRow {
                kind: KOSM_HOST_LENS_COMMIT,
                pid: comp_pid,
                ctx: 1,
                queue: 0,
                open_serial: 2,
                commit_no: cno,
                t: [
                    ps3 + t_off,
                    ps3 + t_off + 50 * US,
                    ps3 + t_off + 100 * US,
                    ps3 + t_off + 150 * US,
                    ps3 + t_off + 400 * US,
                ],
                ..KosmLensRow::default()
            },
        ));
        seq += 1;
        recs.push(rec_row(
            seq,
            KosmLensRow {
                kind: KOSM_HOST_LENS_SURF,
                pid: comp_pid,
                ctx: 1,
                queue: 0,
                open_serial: 2,
                commit_no: cno,
                t: [ps3 + t_off, 0, 0, 0, 0],
                a: 0x8000_0002,
                b: 3,
                what: KOSM_HOST_LENS_SURF_READ,
                op,
                ..KosmLensRow::default()
            },
        ));
    }
    seq += 1;
    recs.push(rec_row(
        seq,
        KosmLensRow {
            kind: KOSM_HOST_LENS_SHOW,
            pid: comp_pid,
            ctx: 1,
            queue: 0,
            open_serial: 2,
            commit_no: 500,
            t: [ps3 + 4 * MS, 0, 0, 0, 0],
            a: 300,
            b: 0x8000_0009,
            ..KosmLensRow::default()
        },
    ));
    seq += 1;
    recs.push(rec_row(
        seq,
        KosmLensRow {
            kind: KOSM_HOST_LENS_SHOWN,
            pid: comp_pid,
            ctx: 1,
            queue: 0,
            open_serial: 2,
            commit_no: 500,
            t: [ps3 + 4 * MS + 200 * US, 0, 0, 0, 0],
            a: 300,
            b: 1,
            ..KosmLensRow::default()
        },
    ));

    // Frame 4: compositor commit 600 (inferred SURF_READ only) -> traced with inferred: true.
    let ps4 = pm[3];
    seq += 1;
    recs.push(rec_row(
        seq,
        KosmLensRow {
            kind: KOSM_HOST_LENS_COMMIT,
            pid: comp_pid,
            ctx: 1,
            queue: 0,
            open_serial: 2,
            commit_no: 600,
            t: [
                ps4 + 3 * MS + 500 * US,
                ps4 + 3 * MS + 550 * US,
                ps4 + 3 * MS + 600 * US,
                ps4 + 3 * MS + 650 * US,
                ps4 + 4 * MS,
            ],
            ..KosmLensRow::default()
        },
    ));
    seq += 1;
    recs.push(rec_row(
        seq,
        KosmLensRow {
            kind: KOSM_HOST_LENS_SURF,
            pid: comp_pid,
            ctx: 1,
            queue: 0,
            open_serial: 2,
            commit_no: 600,
            t: [ps4 + 3 * MS + 500 * US, 0, 0, 0, 0],
            a: 0x8000_0001,
            b: 4,
            what: KOSM_HOST_LENS_SURF_READ,
            op: KOSM_HOST_LENS_SURF_IMPORTED | KOSM_HOST_LENS_SURF_INFERRED,
            ..KosmLensRow::default()
        },
    ));
    seq += 1;
    recs.push(rec_row(
        seq,
        KosmLensRow {
            kind: KOSM_HOST_LENS_SHOW,
            pid: comp_pid,
            ctx: 1,
            queue: 0,
            open_serial: 2,
            commit_no: 600,
            t: [ps4 + 4 * MS + 100 * US, 0, 0, 0, 0],
            a: 301,
            b: 0x8000_0009,
            ..KosmLensRow::default()
        },
    ));
    seq += 1;
    recs.push(rec_row(
        seq,
        KosmLensRow {
            kind: KOSM_HOST_LENS_SHOWN,
            pid: comp_pid,
            ctx: 1,
            queue: 0,
            open_serial: 2,
            commit_no: 600,
            t: [ps4 + 4 * MS + 300 * US, 0, 0, 0, 0],
            a: 301,
            b: 1,
            ..KosmLensRow::default()
        },
    ));

    // Frame 5: direct flip SHOW carrying app's own commit 50!
    let ps5 = pm[4];
    seq += 1;
    recs.push(rec_row(
        seq,
        KosmLensRow {
            kind: KOSM_HOST_LENS_SHOW,
            pid: app_pid,
            ctx: 3,
            queue: 0,
            open_serial: 7,
            commit_no: 50,
            t: [ps5 + 3 * MS + 100 * US, 0, 0, 0, 0],
            a: 302,
            b: 0x8000_0002,
            ..KosmLensRow::default()
        },
    ));
    seq += 1;
    recs.push(rec_row(
        seq,
        KosmLensRow {
            kind: KOSM_HOST_LENS_SHOWN,
            pid: app_pid,
            ctx: 3,
            queue: 0,
            open_serial: 7,
            commit_no: 50,
            t: [ps5 + 3 * MS + 250 * US, 0, 0, 0, 0],
            a: 302,
            b: 1,
            ..KosmLensRow::default()
        },
    ));

    let out = join_gpu(&JoinInput {
        vm_name: "fedora",
        clock_sync: Some(&sync),
        host_bracket: bracket,
        guest_events: &guest_events,
        ring: &make_ring(recs),
        refused_logs: &[],
        deep: true,
    });
    assert_eq!(out.alignment, ClockAlignment::Exact);
    assert!(out.consumed_guest_frame_way);
    let fw = out.events.iter().find(|e| e["kind"] == "frame.way").unwrap();
    let frames = fw["data"]["frames"].as_array().unwrap();
    let by_no = |n: u64| frames.iter().find(|f| f["frame"] == n).unwrap();

    // Frame 2 superseded by later frames -> "not_shown"
    assert_eq!(by_no(2)["stations"]["composition"]["status"], "not_shown");
    assert_eq!(by_no(2)["stations"]["shown"]["status"], "not_shown");

    // Frame 3 explicit SURF_READ beats earlier inferred read -> no inferred flag, traced to SHOWN!
    let f3 = by_no(3);
    assert_eq!(f3["stations"]["composition"]["pid"], comp_pid);
    assert_eq!(f3["stations"]["composition"]["after_gpu_ms"], 0.5);
    assert!(f3["stations"]["composition"].get("inferred").is_none());
    assert_eq!(f3["stations"]["shown"]["dur_ms"], 0.2);
    assert_eq!(f3["stations"]["shown"]["from_present_ms"], 4.2);

    // Frame 4 inferred SURF_READ -> traced with inferred: true!
    let f4 = by_no(4);
    assert_eq!(f4["stations"]["composition"]["pid"], comp_pid);
    assert_eq!(f4["stations"]["composition"]["inferred"], true);
    assert_eq!(f4["stations"]["shown"]["dur_ms"], 0.2);
    assert_eq!(f4["stations"]["shown"]["from_present_ms"], 4.3);

    // Frame 5 direct scanout -> direct_flip + shown!
    let f5 = by_no(5);
    assert_eq!(f5["stations"]["composition"]["reason"], "direct_flip");
    assert_eq!(f5["stations"]["shown"]["dur_ms"], 0.15);
    assert_eq!(f5["stations"]["shown"]["from_present_ms"], 3.25);
}

#[test]
fn linux_lens_status_primary_pid_enables_zero_frame_process_gpu_attribution() {
    let (sync, clock, bracket) = fixture();
    let guest_events = vec![json!({
        "id": "g-st-1",
        "ts_ns": 2_001 * S,
        "source": "guest",
        "kind": "lens.status",
        "pid": 777,
        "data": {
            "guest_os": "linux",
            "primary_pid": 777,
            "pids": [777],
            "cpu_profile": "unavailable",
        }
    })];
    let recs = vec![
        rec_clock(1, clock),
        rec_row(
            2,
            KosmLensRow {
                kind: KOSM_HOST_LENS_COMMIT,
                pid: 777,
                ctx: 2,
                queue: 0,
                open_serial: 4,
                commit_no: 1,
                t: [
                    100 * S + 10 * MS,
                    100 * S + 11 * MS,
                    100 * S + 12 * MS,
                    100 * S + 100 * MS,
                    100 * S + 600 * MS,
                ],
                ..KosmLensRow::default()
            },
        ),
        rec_clock(3, ClockLine { mach_ns: 101 * S, wall_ns: 2_001 * S, ..clock }),
    ];
    let out = join_gpu(&JoinInput {
        vm_name: "fedora",
        clock_sync: Some(&sync),
        host_bracket: bracket,
        guest_events: &guest_events,
        ring: &make_ring(recs),
        refused_logs: &[],
        deep: false,
    });
    let gf = out.events.iter().find(|e| e["kind"] == "gpu.frames").unwrap();
    assert_eq!(gf["pid"], 777);
    assert_eq!(gf["data"]["scope"], "process");
    assert_eq!(gf["data"]["busy_pct"], 50);
    assert_eq!(out.digest_gpu.unwrap().busy_pct, Some(50));
}

#[test]
fn surface_lineage_enforces_causal_order_prefers_shown_reader_separates_inferred_and_keeps_unverified_not_known()
 {
    let (sync, clock, bracket) = fixture();
    let mach_to_qpc = |m: u64| sync.qpc_start + ((m - 100 * S) / 100);
    let deltas = [16u64, 16, 16, 16];
    let mut pm = vec![100 * S + 10 * MS];
    for &d in &deltas {
        pm.push(pm.last().unwrap() + d * MS);
    }
    let app_pid = 2200u32;
    let comp_pid = 1300u32;
    let cap_pid = 1400u32;

    // Frame 2: unlinked, and the ONLY later frames have unverified/inferred/ambiguous links -> MUST stay "not_known"!
    // Frame 3: SURF_READ precedes SURF_WRITE (stale/colliding) -> ignored -> "not_known".
    // Frame 4: explicit SURF_READ by comp_pid (with SHOW) AND unshown capture cap_pid -> comp_pid wins!
    //          Also frame 5 has an INFERRED read on the same compositor commit 700 -> MUST NOT mark frame 4 shared!
    let way_rows: Vec<Value> = (2u64..=5)
        .map(|fno| {
            let ps = pm[(fno - 1) as usize];
            json!([app_pid, fno, mach_to_qpc(ps), mach_to_qpc(ps + 100 * US), 4, 0, 9, fno * 10])
        })
        .collect();
    let guest_events = vec![
        json!({
            "id": "g-ft-edge",
            "ts_ns": 2_000 * S,
            "source": "guest",
            "kind": "frame.times",
            "pid": app_pid,
            "data": {
                "pid": app_pid,
                "from_qpc": mach_to_qpc(pm[0]),
                "first": 1,
                "count": 5,
                "unit_ns": MS,
                "deltas": encode_uleb128_base64(&deltas),
            }
        }),
        json!({
            "id": "g-fw-edge",
            "ts_ns": 2_000 * S,
            "source": "guest",
            "kind": "frame.way",
            "data": { "rows": way_rows }
        }),
    ];

    let mut recs = vec![rec_clock(1, clock)];
    let mut seq = 1u64;
    for fno in 2u64..=5 {
        let ps = pm[(fno - 1) as usize];
        seq += 1;
        recs.push(rec_row(
            seq,
            KosmLensRow {
                kind: KOSM_HOST_LENS_COMMIT,
                pid: app_pid,
                ctx: 4,
                queue: 0,
                open_serial: 9,
                commit_no: fno * 10,
                t: [ps + 100 * US, ps + 150 * US, ps + 200 * US, ps + 250 * US, ps + 2 * MS],
                ..KosmLensRow::default()
            },
        ));
        seq += 1;
        recs.push(rec_row(
            seq,
            KosmLensRow {
                kind: KOSM_HOST_LENS_SURF,
                pid: app_pid,
                ctx: 4,
                queue: 0,
                open_serial: 9,
                commit_no: fno * 10,
                t: [ps + 150 * US, 0, 0, 0, 0],
                a: 0x8000_0001,
                b: fno,
                what: KOSM_HOST_LENS_SURF_WRITE,
                op: 0,
                ..KosmLensRow::default()
            },
        ));
    }

    // Frame 3: stale SURF_READ whose commit timestamp is BEFORE frame 3's SURF_WRITE (ps3 + 150us) -> rejected!
    let ps3 = pm[2];
    seq += 1;
    recs.push(rec_row(
        seq,
        KosmLensRow {
            kind: KOSM_HOST_LENS_COMMIT,
            pid: comp_pid,
            ctx: 1,
            queue: 0,
            open_serial: 2,
            commit_no: 650,
            t: [ps3 + 50 * US, ps3 + 60 * US, ps3 + 70 * US, ps3 + 80 * US, ps3 + 120 * US],
            ..KosmLensRow::default()
        },
    ));
    seq += 1;
    recs.push(rec_row(
        seq,
        KosmLensRow {
            kind: KOSM_HOST_LENS_SURF,
            pid: comp_pid,
            ctx: 1,
            queue: 0,
            open_serial: 2,
            commit_no: 650,
            t: [ps3 + 50 * US, 0, 0, 0, 0],
            a: 0x8000_0001,
            b: 3,
            what: KOSM_HOST_LENS_SURF_READ,
            op: KOSM_HOST_LENS_SURF_IMPORTED,
            ..KosmLensRow::default()
        },
    ));

    // Frame 4: read by cap_pid (commit 800, no SHOW, earlier) AND comp_pid (commit 700, with SHOW) -> comp_pid wins!
    // Give comp_pid commit 700 a ring-read `COMMIT.t[0]` earlier than producer's encode-time `SURF_WRITE.t[0]`
    // (`ps4 + 120us < ps4 + 150us`), while encode-time `SURF_READ.t[0]` (`ps4 + 2.5ms`) is after `SURF_WRITE.t[0]`,
    // verifying causal ordering compares encode-time SURF timestamps rather than ring-read `COMMIT.t[0]`.
    let ps4 = pm[3];
    seq += 1;
    recs.push(rec_row(
        seq,
        KosmLensRow {
            kind: KOSM_HOST_LENS_COMMIT,
            pid: cap_pid,
            ctx: 5,
            queue: 0,
            open_serial: 1,
            commit_no: 800,
            t: [
                ps4 + 2 * MS + 100 * US,
                ps4 + 2 * MS + 150 * US,
                ps4 + 2 * MS + 200 * US,
                ps4 + 2 * MS + 250 * US,
                ps4 + 2 * MS + 400 * US,
            ],
            ..KosmLensRow::default()
        },
    ));
    seq += 1;
    recs.push(rec_row(
        seq,
        KosmLensRow {
            kind: KOSM_HOST_LENS_SURF,
            pid: cap_pid,
            ctx: 5,
            queue: 0,
            open_serial: 1,
            commit_no: 800,
            t: [ps4 + 2 * MS + 100 * US, 0, 0, 0, 0],
            a: 0x8000_0001,
            b: 4,
            what: KOSM_HOST_LENS_SURF_READ,
            op: KOSM_HOST_LENS_SURF_IMPORTED,
            ..KosmLensRow::default()
        },
    ));
    seq += 1;
    recs.push(rec_row(
        seq,
        KosmLensRow {
            kind: KOSM_HOST_LENS_COMMIT,
            pid: comp_pid,
            ctx: 1,
            queue: 0,
            open_serial: 2,
            commit_no: 700,
            t: [
                ps4 + 120 * US,
                ps4 + 2 * MS + 550 * US,
                ps4 + 2 * MS + 600 * US,
                ps4 + 2 * MS + 650 * US,
                ps4 + 3 * MS,
            ],
            ..KosmLensRow::default()
        },
    ));
    seq += 1;
    recs.push(rec_row(
        seq,
        KosmLensRow {
            kind: KOSM_HOST_LENS_SURF,
            pid: comp_pid,
            ctx: 1,
            queue: 0,
            open_serial: 2,
            commit_no: 700,
            t: [ps4 + 2 * MS + 500 * US, 0, 0, 0, 0],
            a: 0x8000_0001,
            b: 4,
            what: KOSM_HOST_LENS_SURF_READ,
            op: KOSM_HOST_LENS_SURF_IMPORTED,
            ..KosmLensRow::default()
        },
    ));
    seq += 1;
    recs.push(rec_row(
        seq,
        KosmLensRow {
            kind: KOSM_HOST_LENS_SHOW,
            pid: comp_pid,
            ctx: 1,
            queue: 0,
            open_serial: 2,
            commit_no: 700,
            t: [ps4 + 3 * MS + 100 * US, 0, 0, 0, 0],
            a: 400,
            b: 0x8000_0009,
            ..KosmLensRow::default()
        },
    ));
    seq += 1;
    recs.push(rec_row(
        seq,
        KosmLensRow {
            kind: KOSM_HOST_LENS_SHOWN,
            pid: comp_pid,
            ctx: 1,
            queue: 0,
            open_serial: 2,
            commit_no: 700,
            t: [ps4 + 3 * MS + 250 * US, 0, 0, 0, 0],
            a: 400,
            b: 1,
            ..KosmLensRow::default()
        },
    ));

    // Frame 5: inferred SURF_READ hitting commit 700 after frame 5 write (simulated separate commit 700 isn't after ps5;
    // give frame 5 its own inferred read on commit 701 without SHOW so frame 5 is inferred-only).
    let ps5 = pm[4];
    seq += 1;
    recs.push(rec_row(
        seq,
        KosmLensRow {
            kind: KOSM_HOST_LENS_COMMIT,
            pid: comp_pid,
            ctx: 1,
            queue: 0,
            open_serial: 2,
            commit_no: 701,
            t: [
                ps5 + 2 * MS + 500 * US,
                ps5 + 2 * MS + 550 * US,
                ps5 + 2 * MS + 600 * US,
                ps5 + 2 * MS + 650 * US,
                ps5 + 3 * MS,
            ],
            ..KosmLensRow::default()
        },
    ));
    seq += 1;
    recs.push(rec_row(
        seq,
        KosmLensRow {
            kind: KOSM_HOST_LENS_SURF,
            pid: comp_pid,
            ctx: 1,
            queue: 0,
            open_serial: 2,
            commit_no: 701,
            t: [ps5 + 2 * MS + 500 * US, 0, 0, 0, 0],
            a: 0x8000_0001,
            b: 5,
            what: KOSM_HOST_LENS_SURF_READ,
            op: KOSM_HOST_LENS_SURF_IMPORTED | KOSM_HOST_LENS_SURF_INFERRED,
            ..KosmLensRow::default()
        },
    ));

    let out = join_gpu(&JoinInput {
        vm_name: "fedora",
        clock_sync: Some(&sync),
        host_bracket: bracket,
        guest_events: &guest_events,
        ring: &make_ring(recs),
        refused_logs: &[],
        deep: true,
    });
    let fw = out.events.iter().find(|e| e["kind"] == "frame.way").unwrap();
    let frames = fw["data"]["frames"].as_array().unwrap();
    let by_no = |n: u64| frames.iter().find(|f| f["frame"] == n).unwrap();

    // Frame 4: comp_pid (with SHOW) beat earlier unshown cap_pid!
    assert_eq!(by_no(4)["stations"]["composition"]["pid"], comp_pid);
    assert!(by_no(4)["stations"]["composition"].get("inferred").is_none());
    assert_eq!(by_no(4)["stations"]["shown"]["dur_ms"], 0.15);

    // Frame 3: stale read before write was ignored; later frame 4 was explicitly shown -> "not_shown".
    assert_eq!(by_no(3)["stations"]["composition"]["status"], "not_shown");
    assert_eq!(by_no(3)["stations"]["composition"]["reason"], "no_reader_link");

    // Frame 5: inferred only -> traced with inferred: true and no_show_link.
    assert_eq!(by_no(5)["stations"]["composition"]["pid"], comp_pid);
    assert_eq!(by_no(5)["stations"]["composition"]["inferred"], true);
    assert_eq!(by_no(5)["stations"]["shown"]["reason"], "no_show_link");
}

#[test]
fn fallback_guest_pids_prefers_primary_pid_caps_length_and_ignores_legacy_status_without_pids() {
    let legacy_windows = vec![json!({
        "source": "guest",
        "kind": "lens.status",
        "pid": 999,
        "data": { "reason": "no_etw_sampling" }
    })];
    assert!(extract_fallback_guest_pids(&legacy_windows).is_empty());

    let linux_status = vec![json!({
        "source": "guest",
        "kind": "lens.status",
        "pid": 100,
        "data": {
            "guest_os": "linux",
            "primary_pid": 555,
            "pids": [0, -1, "bad", 200, 555, 300],
        }
    })];
    assert_eq!(extract_fallback_guest_pids(&linux_status), vec![555, 100, 200, 300]);

    let flood: Vec<Value> = (1u64..=400)
        .map(|i| {
            json!({
                "source": "guest",
                "kind": "lens.status",
                "data": { "guest_os": "linux", "primary_pid": i }
            })
        })
        .collect();
    assert_eq!(extract_fallback_guest_pids(&flood).len(), 64);
}

#[test]
fn exact_clock_scales_ntp_slew_across_long_runs() {
    // 600 s run with +500 ppm Linux CLOCK_MONOTONIC slew relative to 24 MHz CNTVCT_EL0:
    // without rate scaling, qpc_end would drift by 300 ms; with rate scaling it aligns within < 1 us.
    let host_start_mach = 1_000 * S;
    let cnt_dur_s = 600u64;
    let cnt_freq = 24_000_000u64;
    let cnt_start = 10_000_000u64;
    let cnt_end = cnt_start + cnt_dur_s * cnt_freq; // exact 600.000_000 s on CNTVCT_EL0
    let qpc_start = 50 * S;
    // +500 ppm slew: CLOCK_MONOTONIC advances 600.300_000 s over the same 600.000_000 s hardware interval.
    let qpc_end = qpc_start + cnt_dur_s * S + 300 * MS;

    let sync = ClockSync {
        guest_start_ns: 1_700_000_000 * S,
        guest_end_ns: 1_700_000_000 * S + cnt_dur_s * S + 300 * MS,
        qpc_freq: S,
        qpc_start,
        qpc_end,
        counter_start: Some(cnt_start),
        counter_end: Some(cnt_end),
        counter_freq: Some(cnt_freq),
    };
    let host_start_ticks = (host_start_mach / S) * cnt_freq;
    let offset = (host_start_ticks as i64) - (cnt_start as i64);
    let clock_lines = vec![
        ClockLine {
            mach_ns: host_start_mach,
            wall_ns: 1_700_000_000 * S,
            counter_offset: offset,
            timebase_numer: 125,
            timebase_denom: 3,
            flags: CLOCK_FLAG_HAS_COUNTER_OFFSET,
            ..ClockLine::default()
        },
        ClockLine {
            mach_ns: host_start_mach + cnt_dur_s * S,
            wall_ns: 1_700_000_000 * S + cnt_dur_s * S,
            counter_offset: offset,
            timebase_numer: 125,
            timebase_denom: 3,
            flags: CLOCK_FLAG_HAS_COUNTER_OFFSET,
            ..ClockLine::default()
        },
    ];
    let bracket = HostClockBracket {
        from_wall_ns: 1_700_000_000 * S,
        to_wall_ns: 1_700_000_000 * S + cnt_dur_s * S + 50 * MS,
        from_mach_ns: Some(host_start_mach),
        to_mach_ns: Some(host_start_mach + cnt_dur_s * S + 50 * MS),
    };
    let model = ClockModel::build(Some(&sync), &clock_lines, bracket);
    assert_eq!(model.alignment(), crate::clock::ClockAlignment::Exact);

    // Start, midpoint (300 s), and end (600 s) all stay aligned within 1 microsecond.
    let start_mapped = model.qpc_to_mach_ns(qpc_start).expect("start");
    let mid_mapped = model.qpc_to_mach_ns(qpc_start + 300 * S + 150 * MS).expect("mid");
    let end_mapped = model.qpc_to_mach_ns(qpc_end).expect("end");
    let end_via_add =
        model.qpc_plus_ns_to_mach_ns(qpc_start, cnt_dur_s * S + 300 * MS).expect("end_add").mach_ns;

    assert!(start_mapped.abs_diff(host_start_mach) <= 1_000);
    assert!(mid_mapped.abs_diff(host_start_mach + 300 * S) <= 1_000);
    assert!(end_mapped.abs_diff(host_start_mach + cnt_dur_s * S) <= 1_000);
    assert!(end_via_add.abs_diff(host_start_mach + cnt_dur_s * S) <= 1_000);
}

#[test]
fn decode_frame_times_keeps_slow_stalls_under_ntp_slew_and_handles_pause_jump() {
    use crate::guest_events::decode_frame_times_detailed;

    let cnt_freq = 24_000_000u64;
    let host_start_mach = 1_000 * S;
    let host_start_ticks = (host_start_mach / S) * cnt_freq;
    let cnt_start = 10_000_000u64;
    let offset0 = (host_start_ticks as i64) - (cnt_start as i64);
    let qpc_start = 50 * S;

    let mk_frame_times = |pid: u32, from_qpc: u64, first: u64, unit_ns: u64, deltas: &[u64]| -> Value {
        json!({
            "id": format!("g-ft-{pid}-{first}"),
            "ts_ns": 1_700_000_000 * S,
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
    };

    // 1. 901 frames at ~16.667 ms with a 250 ms stall in a 60 s run, tested at both 15 ppm and 500 ppm.
    for slew_ppm in [15u64, 500u64] {
        let cnt_dur_s = 60u64;
        let cnt_end = cnt_start + cnt_dur_s * cnt_freq;
        let qpc_slew_ns = cnt_dur_s * slew_ppm * 1_000; // 60 s * ppm * 1e-6 * 1e9
        let qpc_end = qpc_start + cnt_dur_s * S + qpc_slew_ns;

        let sync = ClockSync {
            guest_start_ns: 1_700_000_000 * S,
            guest_end_ns: 1_700_000_000 * S + cnt_dur_s * S + qpc_slew_ns,
            qpc_freq: S,
            qpc_start,
            qpc_end,
            counter_start: Some(cnt_start),
            counter_end: Some(cnt_end),
            counter_freq: Some(cnt_freq),
        };
        let clock_lines = vec![
            ClockLine {
                mach_ns: host_start_mach,
                wall_ns: 1_700_000_000 * S,
                counter_offset: offset0,
                timebase_numer: 125,
                timebase_denom: 3,
                flags: CLOCK_FLAG_HAS_COUNTER_OFFSET,
                ..ClockLine::default()
            },
            ClockLine {
                mach_ns: host_start_mach + cnt_dur_s * S,
                wall_ns: 1_700_000_000 * S + cnt_dur_s * S,
                counter_offset: offset0,
                timebase_numer: 125,
                timebase_denom: 3,
                flags: CLOCK_FLAG_HAS_COUNTER_OFFSET,
                ..ClockLine::default()
            },
        ];
        let bracket = HostClockBracket {
            from_wall_ns: 1_700_000_000 * S,
            to_wall_ns: 1_700_000_000 * S + cnt_dur_s * S + 50 * MS,
            from_mach_ns: Some(host_start_mach),
            to_mach_ns: Some(host_start_mach + cnt_dur_s * S + 50 * MS),
        };
        let model = ClockModel::build(Some(&sync), &clock_lines, bracket);
        assert_eq!(model.alignment(), crate::clock::ClockAlignment::Exact);

        let mut deltas_us = vec![16_667u64; 901];
        deltas_us[450] = 250_000; // 250 ms stall
        let ft = mk_frame_times(42, qpc_start + 1_000_000, 1, 1_000, &deltas_us);
        let decoded = decode_frame_times_detailed(&[ft], &model);
        let frames = decoded.by_pid.get(&42).expect("decoded frames");
        assert_eq!(frames.len(), 901, "all 901 frames (incl. 250 ms stall) must survive at {slew_ppm} ppm");
        assert_eq!(decoded.excluded_pause_by_pid.get(&42).copied().unwrap_or(0), 0);
        assert!(
            frames.iter().any(|f| f.dur_ns == 250 * MS),
            "250 ms stall must be retained at {slew_ppm} ppm"
        );
    }

    // 2. +500 ppm slew combined with a 30 s mid-run VM pause jump: both sides map cleanly and a
    // frame crossing the pause is still excluded.
    let active_s = 60u64;
    let pause_s = 30u64;
    let cnt_end = cnt_start + active_s * cnt_freq;
    let qpc_slew_ns = active_s * 500 * 1_000; // +30 ms over 60 s
    let qpc_end = qpc_start + active_s * S + qpc_slew_ns;
    let offset1 = offset0 + (pause_s * cnt_freq) as i64;
    let sync = ClockSync {
        guest_start_ns: 1_700_000_000 * S,
        guest_end_ns: 1_700_000_000 * S + (active_s + pause_s) * S,
        qpc_freq: S,
        qpc_start,
        qpc_end,
        counter_start: Some(cnt_start),
        counter_end: Some(cnt_end),
        counter_freq: Some(cnt_freq),
    };
    let clock_lines = vec![
        ClockLine {
            mach_ns: host_start_mach,
            wall_ns: 1_700_000_000 * S,
            counter_offset: offset0,
            timebase_numer: 125,
            timebase_denom: 3,
            flags: CLOCK_FLAG_HAS_COUNTER_OFFSET,
            ..ClockLine::default()
        },
        ClockLine {
            mach_ns: host_start_mach + 29 * S,
            wall_ns: 1_700_000_000 * S + 29 * S,
            counter_offset: offset0,
            timebase_numer: 125,
            timebase_denom: 3,
            flags: CLOCK_FLAG_HAS_COUNTER_OFFSET,
            ..ClockLine::default()
        },
        ClockLine {
            mach_ns: host_start_mach + (30 + pause_s) * S,
            wall_ns: 1_700_000_000 * S + (30 + pause_s) * S,
            counter_offset: offset1,
            timebase_numer: 125,
            timebase_denom: 3,
            flags: CLOCK_FLAG_HAS_COUNTER_OFFSET,
            ..ClockLine::default()
        },
        ClockLine {
            mach_ns: host_start_mach + (active_s + pause_s) * S,
            wall_ns: 1_700_000_000 * S + (active_s + pause_s) * S,
            counter_offset: offset1,
            timebase_numer: 125,
            timebase_denom: 3,
            flags: CLOCK_FLAG_HAS_COUNTER_OFFSET,
            ..ClockLine::default()
        },
    ];
    let bracket = HostClockBracket {
        from_wall_ns: 1_700_000_000 * S,
        to_wall_ns: 1_700_000_000 * S + (active_s + pause_s) * S + 50 * MS,
        from_mach_ns: Some(host_start_mach),
        to_mach_ns: Some(host_start_mach + (active_s + pause_s) * S + 50 * MS),
    };
    let model = ClockModel::build(Some(&sync), &clock_lines, bracket);
    assert_eq!(model.alignment(), crate::clock::ClockAlignment::Exact);

    // Pre-pause point (10 s active -> 10.005 s slewed QPC) and post-pause point (50 s active -> 50.025 s slewed QPC).
    let pre = model.qpc_to_mach_ns(qpc_start + 10 * S + 5 * MS).expect("pre");
    let post = model.qpc_to_mach_ns(qpc_start + 50 * S + 25 * MS).expect("post");
    assert!(pre.abs_diff(host_start_mach + 10 * S) <= 1_000);
    assert!(post.abs_diff(host_start_mach + (50 + pause_s) * S) <= 1_000);

    // Also decode `frame.times` across the pause under +500 ppm slew: pre-pause and post-pause
    // 250 ms stalls both survive while the frame spanning the jump is excluded.
    let pre_ft = mk_frame_times(42, qpc_start + 10 * S + 5 * MS, 1, 1_000, &[16_667, 250_000]);
    let jump_ft = mk_frame_times(42, qpc_start + 28 * S + 500 * MS, 10, 1_000, &[3_000_000]);
    let post_ft = mk_frame_times(42, qpc_start + 50 * S + 25 * MS, 20, 1_000, &[250_000, 16_667]);
    let decoded_pause = decode_frame_times_detailed(&[pre_ft, jump_ft, post_ft], &model);
    let kept = decoded_pause.by_pid.get(&42).expect("pre and post frames");
    assert_eq!(kept.len(), 4, "2 pre-pause + 2 post-pause frames must be kept");
    assert_eq!(
        decoded_pause.excluded_pause_by_pid.get(&42).copied().unwrap_or(0),
        1,
        "frame crossing the 30 s VM pause must be excluded"
    );
    assert!(kept[0].start_mach_ns.abs_diff(host_start_mach + 10 * S) <= 1_000);
    assert!(kept[2].start_mach_ns.abs_diff(host_start_mach + (50 + pause_s) * S) <= 1_000);
}
