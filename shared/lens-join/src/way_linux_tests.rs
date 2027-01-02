// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Unit tests for Linux guest surface lineage (`KOSM_HOST_LENS_SURF`) and `lens.status` PID fallback.

use super::way_tests::{
    FREQ_24M, MS, S, TB_DENOM, TB_NUMER, US, fixture, mach_ns_to_ticks, make_ring, rec_clock, rec_row,
};
use super::*;
use guesthouse_guest_exec::ClockSync;
use guesthouse_lens_l0::{
    CLOCK_FLAG_HAS_COUNTER_OFFSET, ClockLine, KOSM_HOST_LENS_COMMIT, KOSM_HOST_LENS_DEEP,
    KOSM_HOST_LENS_SHOW, KOSM_HOST_LENS_SHOWN, KOSM_HOST_LENS_SURF, KOSM_HOST_LENS_SURF_IMPORTED,
    KOSM_HOST_LENS_SURF_INFERRED, KOSM_HOST_LENS_SURF_READ, KOSM_HOST_LENS_SURF_WRITE, KosmLensRow,
};
use serde_json::{Value, json};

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
