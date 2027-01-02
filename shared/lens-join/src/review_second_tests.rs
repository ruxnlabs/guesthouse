// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Second-review regression tests covering sequence-local loss accounting, torn PART
//! deduplication, strict submit-required start estimation, unstamped commit coverage,
//! and all four real recordings.

use super::*;
use guesthouse_guest_exec::ClockSync;
use guesthouse_lens_l0::{
    CLOCK_FLAG_HAS_COUNTER_OFFSET, ClockLine, GpuRingBody, GpuRingHeader, GpuRingRecord,
    KOSM_HOST_LENS_COMMIT, KOSM_HOST_LENS_DEEP, KOSM_HOST_LENS_PART, KOSM_HOST_LENS_PASS,
    KOSM_HOST_LENS_RENDER, KOSM_HOST_LENS_START_ESTIMATED, KosmLensRow,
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

fn clk(ms: i64, lost: u64) -> GpuRingRecord {
    GpuRingRecord {
        seq: 0,
        helper_epoch: 1,
        body: GpuRingBody::Clock(ClockLine {
            mach_ns: ns(ms),
            wall_ns: (i128::from(BASE_WALL) + i128::from(ms) * i128::from(MS)) as u64,
            counter_offset: 0,
            lost_total: lost,
            helper_pid: 555,
            timebase_numer: 1,
            timebase_denom: 1,
            depth: KOSM_HOST_LENS_DEEP,
            flags: CLOCK_FLAG_HAS_COUNTER_OFFSET,
        }),
    }
}

fn com(start_ms: i64, end_ms: i64, commit_no: u64, what: u32) -> GpuRingRecord {
    let s = ns(start_ms);
    let e = ns(end_ms);
    GpuRingRecord {
        seq: 0,
        helper_epoch: 1,
        body: GpuRingBody::Row(KosmLensRow {
            kind: KOSM_HOST_LENS_COMMIT,
            pid: 10,
            ctx: 1,
            queue: 0,
            open_serial: 1,
            commit_no,
            t: [s - 300_000, s - 200_000, s - 100_000, s, e],
            what,
            ..KosmLensRow::default()
        }),
    }
}

fn build_ring(
    mut recs: Vec<GpuRingRecord>,
    capacity: u64,
    write_seq: u64,
    tear_seq: Option<u64>,
) -> ParsedGpuRing {
    let start_seq = write_seq.saturating_sub(recs.len() as u64).saturating_add(1);
    for (i, r) in recs.iter_mut().enumerate() {
        r.seq = start_seq + i as u64;
    }
    let mut missing_seq_ranges = Vec::new();
    let mut torn_slots = 0u64;
    if let Some(t) = tear_seq {
        let before = recs.len();
        recs.retain(|r| r.seq != t);
        if recs.len() < before {
            missing_seq_ranges.push((t, t));
            torn_slots = 1;
        }
    }
    let in_ring_missing = missing_seq_ranges.iter().map(|&(a, b)| b - a + 1).sum::<u64>();
    let first_expected = write_seq.saturating_sub(capacity).saturating_add(1);
    let ring_overwritten = first_expected.saturating_sub(1).saturating_add(in_ring_missing);
    ParsedGpuRing {
        header: GpuRingHeader {
            capacity,
            write_seq,
            helper_epoch: 1,
            helper_pid: 555,
            lost_total: 0,
            ..GpuRingHeader::default()
        },
        records: recs,
        ring_overwritten,
        in_ring_missing,
        missing_seq_ranges,
        torn_slots,
        truncated_tail_bytes: 0,
    }
}

fn sync_exact(dur_ms: u64) -> (ClockSync, HostClockBracket) {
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

fn ft(pid: u32, start_ms: u64, deltas: &[u64]) -> Value {
    json!({
        "id": format!("g-ft-{pid}"),
        "source": "guest",
        "kind": "frame.times",
        "pid": pid,
        "data": {
            "pid": pid,
            "from_qpc": qp(start_ms),
            "first": 1,
            "count": deltas.len() + 1,
            "unit_ns": MS,
            "deltas": encode_uleb128_base64(deltas),
        }
    })
}

fn prof(bms: f64) -> Value {
    json!({"id":"g-prof","source":"guest","kind":"frame.profile","data":{"busiest_thread_ms":bms}})
}

#[test]
fn sequence_local_loss_excludes_post_window_pre_frame_prefix_and_earlier_tears_and_dedups_torn_part() {
    let (sync, bracket) = sync_exact(100);
    let guest_10 = vec![ft(10, 0, &[10; 10]), prof(1.0)];

    // 1. case-afterlost: dylib lost=1 first appears at +150 ms AFTER closing clock at +100 ms -> 0 lost, 100%, gpu.
    let afterlost = build_ring(vec![clk(0, 0), com(0, 100, 1, 0), clk(100, 0), clk(150, 1)], 64, 4, None);
    let out = join_gpu(&JoinInput {
        vm_name: "win11",
        clock_sync: Some(&sync),
        host_bracket: bracket,
        guest_events: &guest_10,
        ring: &afterlost,
        refused_logs: &[],
        deep: false,
    });
    assert_eq!(out.rows_lost, 0);
    let gf = out.events.iter().find(|e| e["kind"] == "gpu.frames").unwrap();
    assert_eq!(gf["data"]["covered_pct"], 100);
    assert_eq!(gf["data"]["bound"], "gpu");
    assert!(out.digest_gpu.is_some());

    // 2. case-prefix: 10,000 overwritten prefix slots strictly before clk(1) <= frames_start (10 ms) -> 0 lost, 100%.
    let guest_9 = vec![ft(10, 10, &[10; 9]), prof(1.0)];
    let prefix = build_ring(vec![clk(1, 0), com(10, 100, 1, 0), clk(101, 0)], 3, 10_003, None);
    let out_p = join_gpu(&JoinInput {
        vm_name: "win11",
        clock_sync: Some(&sync),
        host_bracket: bracket,
        guest_events: &guest_9,
        ring: &prefix,
        refused_logs: &[],
        deep: false,
    });
    assert_eq!(out_p.rows_lost, 0);
    let gf_p = out_p.events.iter().find(|e| e["kind"] == "gpu.frames").unwrap();
    assert_eq!(gf_p["data"]["covered_pct"], 100);
    assert_eq!(gf_p["data"]["bound"], "gpu");
    assert!(out_p.digest_gpu.is_some());

    // 3. case-oldtear: torn slot at seq 2 strictly before clk(-994) (seq 3) <= frames_start (0) -> 0 lost, 100%.
    let oldtear = build_ring(
        vec![clk(-1000, 0), com(-997, -996, 15, 0), clk(-994, 0), clk(0, 0), com(0, 100, 1, 0), clk(101, 0)],
        64,
        6,
        Some(2),
    );
    let out_o = join_gpu(&JoinInput {
        vm_name: "win11",
        clock_sync: Some(&sync),
        host_bracket: bracket,
        guest_events: &guest_10,
        ring: &oldtear,
        refused_logs: &[],
        deep: false,
    });
    assert_eq!(out_o.rows_lost, 0);
    let gf_o = out_o.events.iter().find(|e| e["kind"] == "gpu.frames").unwrap();
    assert_eq!(gf_o["data"]["covered_pct"], 100);
    assert_eq!(gf_o["data"]["bound"], "gpu");

    // 4. case-tornpart: 1 surviving commit + 1 torn PART -> counted ONCE (1/2 = 50%, not 33%).
    let torn_part = GpuRingRecord {
        seq: 0,
        helper_epoch: 1,
        body: GpuRingBody::Row(KosmLensRow {
            kind: KOSM_HOST_LENS_PART,
            pid: 10,
            ctx: 1,
            queue: 0,
            open_serial: 1,
            commit_no: 1,
            t: [0, 0, ns(0), ns(0), ns(5)],
            what: 1,
            ..KosmLensRow::default()
        }),
    };
    let tornpart = build_ring(vec![clk(0, 0), torn_part, com(5, 100, 1, 1), clk(100, 0)], 64, 4, Some(2));
    let out_tp = join_gpu(&JoinInput {
        vm_name: "win11",
        clock_sync: Some(&sync),
        host_bracket: bracket,
        guest_events: &guest_10,
        ring: &tornpart,
        refused_logs: &[],
        deep: false,
    });
    assert_eq!(out_tp.digest_gpu, None);
    let gf_tp = out_tp.events.iter().find(|e| e["kind"] == "gpu.frames").unwrap();
    assert_eq!(gf_tp["data"]["covered_pct"], 50);
    assert_eq!(gf_tp["data"]["rows_lost"], 1);
    assert_eq!(gf_tp["data"]["parts_lost"], 1);

    // 5. case-actualcommit & case-actualpart: 20 surviving rows + 1 torn PART -> 20/21 = 95% >= 95% -> verdict!
    let mut ac_recs = vec![clk(0, 0), torn_part, com(5, 81, 1, 1), clk(100, 0)];
    for i in 0..19i64 {
        ac_recs.push(com(81 + i, 82 + i, (i + 2) as u64, 0));
    }
    let ac_len = ac_recs.len() as u64;
    let actualcommit = build_ring(ac_recs, 64, ac_len, Some(2));
    let out_ac = join_gpu(&JoinInput {
        vm_name: "win11",
        clock_sync: Some(&sync),
        host_bracket: bracket,
        guest_events: &guest_10,
        ring: &actualcommit,
        refused_logs: &[],
        deep: false,
    });
    let gf_ac = out_ac.events.iter().find(|e| e["kind"] == "gpu.frames").unwrap();
    assert_eq!(gf_ac["data"]["covered_pct"], 95);
    assert_eq!(gf_ac["data"]["bound"], "gpu");
    assert!(out_ac.digest_gpu.is_some());

    let mut ap_recs = vec![clk(0, 0), torn_part, com(5, 100, 1, 1), clk(100, 0)];
    for i in 0..19i64 {
        ap_recs.push(GpuRingRecord {
            seq: 0,
            helper_epoch: 1,
            body: GpuRingBody::Row(KosmLensRow {
                kind: KOSM_HOST_LENS_PASS,
                pid: 10,
                ctx: 1,
                queue: 0,
                open_serial: 1,
                commit_no: (i + 1) as u64,
                t: [ns(5 + i), 0, ns(6 + i), 0, 0],
                what: KOSM_HOST_LENS_RENDER,
                ..KosmLensRow::default()
            }),
        });
    }
    let ap_len = ap_recs.len() as u64;
    let actualpart = build_ring(ap_recs, 64, ap_len, Some(2));
    let out_ap = join_gpu(&JoinInput {
        vm_name: "win11",
        clock_sync: Some(&sync),
        host_bracket: bracket,
        guest_events: &guest_10,
        ring: &actualpart,
        refused_logs: &[],
        deep: false,
    });
    let gf_ap = out_ap.events.iter().find(|e| e["kind"] == "gpu.frames").unwrap();
    assert_eq!(gf_ap["data"]["covered_pct"], 95);
    assert_eq!(gf_ap["data"]["bound"], "gpu");
    assert!(out_ap.digest_gpu.is_some());
}

#[test]
fn start_estimation_requires_submit_respects_commit_order_and_unstamped_commits_uncover_stretch() {
    let (sync, bracket) = sync_exact(100);
    let guest_10 = vec![ft(10, 0, &[10; 10]), prof(1.0)];

    // 1. case-nosubmit: commit 1 is 0..1 ms; commit 2 has ONLY t[4]=100 ms (t[2]==0, no submit!)
    // -> MUST NOT fabricate 1..100 ms; instead marks [1..100 ms) uncovered -> 1%, no bound, no digest.gpu!
    let no_sub_commit = GpuRingRecord {
        seq: 0,
        helper_epoch: 1,
        body: GpuRingBody::Row(KosmLensRow {
            kind: KOSM_HOST_LENS_COMMIT,
            pid: 10,
            ctx: 1,
            queue: 0,
            open_serial: 1,
            commit_no: 2,
            t: [0, 0, 0, 0, ns(100)],
            ..KosmLensRow::default()
        }),
    };
    let nosubmit = build_ring(vec![clk(0, 0), com(0, 1, 1, 0), no_sub_commit, clk(100, 0)], 64, 4, None);
    let out_ns = join_gpu(&JoinInput {
        vm_name: "win11",
        clock_sync: Some(&sync),
        host_bracket: bracket,
        guest_events: &guest_10,
        ring: &nosubmit,
        refused_logs: &[],
        deep: false,
    });
    assert_eq!(out_ns.digest_gpu, None, "commit without submit must not produce a verdict");
    let gf_ns = out_ns.events.iter().find(|e| e["kind"] == "gpu.frames").unwrap();
    assert_eq!(gf_ns["data"]["covered_pct"], 1);
    assert_eq!(gf_ns["data"]["incomplete_reason"], "unstamped_commits");
    assert_eq!(gf_ns["data"]["unstamped_commits"], 1);
    assert!(gf_ns["data"].get("starts_estimated").is_none());
    assert!(gf_ns["data"].get("bound").is_none());

    // 2. case-zeros: 1 measured commit (0..10 ms) + 9 unstamped commits (t[3]=0, t[4]=0) across frames 2..10
    // -> frames 2..10 are marked uncovered -> 10% covered, incomplete_reason=unstamped_commits, no bound!
    let mut z_recs = vec![clk(0, 0), com(0, 10, 1, 0)];
    for i in 1..10i64 {
        z_recs.push(GpuRingRecord {
            seq: 0,
            helper_epoch: 1,
            body: GpuRingBody::Row(KosmLensRow {
                kind: KOSM_HOST_LENS_COMMIT,
                pid: 10,
                ctx: 1,
                queue: 0,
                open_serial: 1,
                commit_no: (i + 1) as u64,
                t: [ns(i * 10), ns(i * 10) + 100_000, ns(i * 10) + 200_000, 0, 0],
                ..KosmLensRow::default()
            }),
        });
    }
    z_recs.push(clk(100, 0));
    let z_len = z_recs.len() as u64;
    let zeros = build_ring(z_recs, 64, z_len, None);
    let out_z = join_gpu(&JoinInput {
        vm_name: "win11",
        clock_sync: Some(&sync),
        host_bracket: bracket,
        guest_events: &guest_10,
        ring: &zeros,
        refused_logs: &[],
        deep: false,
    });
    assert_eq!(out_z.digest_gpu, None, "9 unstamped commits must not yield 100% wait verdict");
    let gf_z = out_z.events.iter().find(|e| e["kind"] == "gpu.frames").unwrap();
    assert_eq!(gf_z["data"]["covered_pct"], 10);
    assert_eq!(gf_z["data"]["incomplete_reason"], "unstamped_commits");
    assert_eq!(gf_z["data"]["unstamped_commits"], 9);
    assert!(gf_z["data"].get("bound").is_none());

    // 3. case-outoforder: commit 2 (90..100) precedes commit 1 (submit=0, end=90, t[3]=0) in the ring
    // -> commit 1 ignores later commit 2's end and estimates cleanly from submit=0..90 -> 100% GPU!
    let c1_missing_start = GpuRingRecord {
        seq: 0,
        helper_epoch: 1,
        body: GpuRingBody::Row(KosmLensRow {
            kind: KOSM_HOST_LENS_COMMIT,
            pid: 10,
            ctx: 1,
            queue: 0,
            open_serial: 1,
            commit_no: 1,
            t: [ns(0), ns(0), ns(0), 0, ns(90)],
            ..KosmLensRow::default()
        }),
    };
    let ooo = build_ring(vec![clk(0, 0), com(90, 100, 2, 0), c1_missing_start, clk(100, 0)], 64, 4, None);
    let out_ooo = join_gpu(&JoinInput {
        vm_name: "win11",
        clock_sync: Some(&sync),
        host_bracket: bracket,
        guest_events: &guest_10,
        ring: &ooo,
        refused_logs: &[],
        deep: false,
    });
    let gf_ooo = out_ooo.events.iter().find(|e| e["kind"] == "gpu.frames").unwrap();
    assert_eq!(gf_ooo["data"]["covered_pct"], 100);
    assert_eq!(gf_ooo["data"]["busy_pct"], 100);
    assert_eq!(gf_ooo["data"]["starts_estimated"], 1);
    assert_eq!(gf_ooo["data"]["bound"], "gpu");

    // 4. case-partmask: both PART and COMMIT carry START_ESTIMATED | 1 -> parts_lost == 0, starts_estimated == 2.
    let est_part = GpuRingRecord {
        seq: 0,
        helper_epoch: 1,
        body: GpuRingBody::Row(KosmLensRow {
            kind: KOSM_HOST_LENS_PART,
            pid: 10,
            ctx: 1,
            queue: 0,
            open_serial: 1,
            commit_no: 1,
            t: [0, 0, ns(0), ns(1), ns(2)],
            what: KOSM_HOST_LENS_START_ESTIMATED | 1,
            ..KosmLensRow::default()
        }),
    };
    let partmask = build_ring(
        vec![clk(0, 0), est_part, com(2, 10, 1, KOSM_HOST_LENS_START_ESTIMATED | 1), clk(100, 0)],
        64,
        4,
        None,
    );
    let out_pm = join_gpu(&JoinInput {
        vm_name: "win11",
        clock_sync: Some(&sync),
        host_bracket: bracket,
        guest_events: &guest_10,
        ring: &partmask,
        refused_logs: &[],
        deep: false,
    });
    assert_eq!(out_pm.parts_lost, 0);
    let gf_pm = out_pm.events.iter().find(|e| e["kind"] == "gpu.frames").unwrap();
    assert_eq!(gf_pm["data"]["starts_estimated"], 2);
    assert_eq!(gf_pm["data"]["gpu_total_ms"], 9.0);
}

#[test]
fn strict_identity_keys_reject_wrong_pid_part_ambiguous_links_and_unintervaled_picks() {
    use guesthouse_lens_l0::{
        KOSM_HOST_LENS_PIPE, KOSM_HOST_LENS_PIPE_FAILED, KOSM_HOST_LENS_SHOW, KOSM_HOST_LENS_SHOWN,
        KOSM_HOST_LENS_WAIT,
    };

    let (sync, bracket) = sync_exact(100);
    let way_ev = |pid: u32, frame: u64, t_ms: u64, cno: u64| {
        json!({
            "source": "guest",
            "kind": "frame.way",
            "pid": pid,
            "data": { "rows": [[pid, frame, qp(t_ms), qp(t_ms) + 100_000, 1, 0, 1, cno]] }
        })
    };

    // 1. case-wrongpart: PID 11 PART must NOT attach to PID 10 COMMIT even with same (ctx, queue, serial, commit_no).
    let wrong_part = GpuRingRecord {
        seq: 0,
        helper_epoch: 1,
        body: GpuRingBody::Row(KosmLensRow {
            kind: KOSM_HOST_LENS_PART,
            pid: 11,
            ctx: 1,
            queue: 0,
            open_serial: 1,
            commit_no: 1,
            t: [0, 0, ns(0), ns(0), ns(9)],
            what: 1,
            ..KosmLensRow::default()
        }),
    };
    let com10_99 = GpuRingRecord {
        seq: 0,
        helper_epoch: 1,
        body: GpuRingBody::Row(KosmLensRow {
            kind: KOSM_HOST_LENS_COMMIT,
            pid: 10,
            ctx: 1,
            queue: 0,
            open_serial: 1,
            commit_no: 1,
            t: [ns(9) + 600_000, ns(9) + 700_000, ns(9) + 800_000, ns(9) + 900_000, ns(10) + 500_000],
            what: 1,
            ..KosmLensRow::default()
        }),
    };
    let ring_wp = build_ring(vec![clk(0, 0), com10_99, wrong_part, clk(100, 0)], 64, 4, None);
    let out_wp = join_gpu(&JoinInput {
        vm_name: "win11",
        clock_sync: Some(&sync),
        host_bracket: bracket,
        guest_events: &[ft(10, 0, &[10]), way_ev(10, 2, 10, 1)],
        ring: &ring_wp,
        refused_logs: &[],
        deep: true,
    });
    assert_eq!(out_wp.parts_lost, 1, "PID 11 PART must not satisfy PID 10 COMMIT.what=1");
    let fw_wp = out_wp.events.iter().find(|e| e["kind"] == "frame.way").unwrap();
    let gpu_st = &fw_wp["data"]["frames"][0]["stations"]["gpu"];
    assert_eq!(gpu_st["dur_ms"], 0.6);
    assert_eq!(gpu_st["parts"], 0);
    assert_eq!(gpu_st["parts_lost"], 1);

    // 2. case-ambiguousreader: reader COMMIT missing -> BOTH composition AND shown must be not_known.
    let show12 = GpuRingRecord {
        seq: 0,
        helper_epoch: 1,
        body: GpuRingBody::Row(KosmLensRow {
            kind: KOSM_HOST_LENS_SHOW,
            pid: 12,
            ctx: 2,
            queue: 0,
            open_serial: 1,
            commit_no: 1,
            t: [ns(11), 0, 0, 0, 0],
            a: 90,
            ..KosmLensRow::default()
        }),
    };
    let shown12 = GpuRingRecord {
        seq: 0,
        helper_epoch: 1,
        body: GpuRingBody::Row(KosmLensRow {
            kind: KOSM_HOST_LENS_SHOWN,
            pid: 12,
            ctx: 2,
            queue: 0,
            open_serial: 1,
            commit_no: 1,
            t: [ns(12), 0, 0, 0, 0],
            a: 90,
            b: 1,
            ..KosmLensRow::default()
        }),
    };
    let read_ev = json!({"source":"guest","kind":"frame.read","data":{"rows":[[1,1,0,1,2,1,0,1]]}});
    let ring_ar = build_ring(vec![clk(0, 0), com10_99, show12, shown12, clk(100, 0)], 64, 5, None);
    let out_ar = join_gpu(&JoinInput {
        vm_name: "win11",
        clock_sync: Some(&sync),
        host_bracket: bracket,
        guest_events: &[ft(10, 0, &[10]), way_ev(10, 2, 10, 1), read_ev],
        ring: &ring_ar,
        refused_logs: &[],
        deep: true,
    });
    let st_ar =
        &out_ar.events.iter().find(|e| e["kind"] == "frame.way").unwrap()["data"]["frames"][0]["stations"];
    assert_eq!(st_ar["composition"]["status"], "not_known");
    assert_eq!(st_ar["composition"]["reason"], "reader_commit_missing");
    assert_eq!(st_ar["shown"]["status"], "not_known");
    assert_eq!(st_ar["shown"]["reason"], "reader_commit_missing");

    // 3. case-foreignwait: two foreign waiters (PID 11 without COMMIT, PID 20 with COMMIT/SHOW/SHOWN)
    // -> ambiguous -> BOTH composition AND shown must be not_known (never picking PID 11 blindly).
    let wait11 = GpuRingRecord {
        seq: 0,
        helper_epoch: 1,
        body: GpuRingBody::Row(KosmLensRow {
            kind: KOSM_HOST_LENS_WAIT,
            pid: 11,
            ctx: 2,
            queue: 0,
            open_serial: 1,
            commit_no: 1,
            t: [ns(11), 0, 0, 0, 0],
            a: (1u64 << 48) + 1,
            b: 1,
            ..KosmLensRow::default()
        }),
    };
    let wait20 = GpuRingRecord {
        seq: 0,
        helper_epoch: 1,
        body: GpuRingBody::Row(KosmLensRow {
            kind: KOSM_HOST_LENS_WAIT,
            pid: 20,
            ctx: 3,
            queue: 0,
            open_serial: 1,
            commit_no: 1,
            t: [ns(11) + 100_000, 0, 0, 0, 0],
            a: (1u64 << 48) + 1,
            b: 1,
            ..KosmLensRow::default()
        }),
    };
    let com20 = GpuRingRecord {
        seq: 0,
        helper_epoch: 1,
        body: GpuRingBody::Row(KosmLensRow {
            kind: KOSM_HOST_LENS_COMMIT,
            pid: 20,
            ctx: 3,
            queue: 0,
            open_serial: 1,
            commit_no: 1,
            t: [ns(11) + 200_000, ns(11) + 300_000, ns(11) + 400_000, ns(11) + 500_000, ns(12)],
            ..KosmLensRow::default()
        }),
    };
    let ring_fw = build_ring(vec![clk(0, 0), com10_99, wait11, wait20, com20, clk(100, 0)], 64, 6, None);
    let out_fw = join_gpu(&JoinInput {
        vm_name: "win11",
        clock_sync: Some(&sync),
        host_bracket: bracket,
        guest_events: &[ft(10, 0, &[10]), way_ev(10, 2, 10, 1)],
        ring: &ring_fw,
        refused_logs: &[],
        deep: true,
    });
    let st_fw =
        &out_fw.events.iter().find(|e| e["kind"] == "frame.way").unwrap()["data"]["frames"][0]["stations"];
    assert_eq!(st_fw["composition"]["reason"], "ambiguous_waiter");
    assert_eq!(st_fw["shown"]["reason"], "ambiguous_waiter");

    // Single foreign waiter whose COMMIT is missing -> waiter_commit_missing (not 0.0 ms).
    let ring_wm = build_ring(vec![clk(0, 0), com10_99, wait11, clk(100, 0)], 64, 4, None);
    let out_wm = join_gpu(&JoinInput {
        vm_name: "win11",
        clock_sync: Some(&sync),
        host_bracket: bracket,
        guest_events: &[ft(10, 0, &[10]), way_ev(10, 2, 10, 1)],
        ring: &ring_wm,
        refused_logs: &[],
        deep: true,
    });
    let st_wm =
        &out_wm.events.iter().find(|e| e["kind"] == "frame.way").unwrap()["data"]["frames"][0]["stations"];
    assert_eq!(st_wm["composition"]["reason"], "waiter_commit_missing");
    assert_eq!(st_wm["shown"]["reason"], "waiter_commit_missing");

    // 4. case-uncertain: duplicate commit_no=1 across epoch 1 (running at t=0) and epoch 2 (restarted at +9.9 ms)
    // -> ambiguous_commit_link (never guessing by closest timestamp!).
    let mut c_e1 = com(9, 10, 1, 0);
    c_e1.helper_epoch = 1;
    let mut clk_e1 = clk(-20, 0);
    clk_e1.helper_epoch = 1;
    let mut clk_e2 = clk(9, 0);
    clk_e2.helper_epoch = 2;
    let mut c_e2 = com(2, 5, 1, 0);
    c_e2.helper_epoch = 2;
    let mut clk_e2_end = clk(100, 0);
    clk_e2_end.helper_epoch = 2;
    let ring_unc = build_ring(vec![clk_e1, c_e1, clk_e2, c_e2, clk_e2_end], 64, 5, None);
    let out_unc = join_gpu(&JoinInput {
        vm_name: "win11",
        clock_sync: Some(&sync),
        host_bracket: bracket,
        guest_events: &[ft(10, 0, &[10; 10]), way_ev(10, 2, 10, 1)],
        ring: &ring_unc,
        refused_logs: &[],
        deep: true,
    });
    let f2_unc = out_unc.events.iter().find(|e| e["kind"] == "frame.way").unwrap()["data"]["frames"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["frame"] == 2)
        .unwrap()
        .clone();
    assert_eq!(f2_unc["stations"]["gpu"]["status"], "not_known");
    assert_eq!(f2_unc["stations"]["gpu"]["reason"], "ambiguous_commit_link");

    // 5. case-nointerval: frame.way rows WITHOUT frame.times -> NO "pick" ("median"/"slowest") assigned.
    let ring_ni = build_ring(vec![clk(0, 0), com10_99, clk(100, 0)], 64, 3, None);
    let out_ni = join_gpu(&JoinInput {
        vm_name: "win11",
        clock_sync: Some(&sync),
        host_bracket: bracket,
        guest_events: &[way_ev(10, 1, 10, 1), way_ev(10, 2, 20, 2), way_ev(10, 5, 50, 3)],
        ring: &ring_ni,
        refused_logs: &[],
        deep: true,
    });
    let ni_frames = out_ni.events.iter().find(|e| e["kind"] == "frame.way").unwrap()["data"]["frames"]
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(ni_frames.len(), 3);
    for f in &ni_frames {
        assert!(f.get("pick").is_none(), "no-interval frame must not be labelled median/slowest: {f}");
    }

    // 6. case-timeattribution: PID 99 refusal log must NOT match PID 10's failed PIPE row!
    let pipe10 = GpuRingRecord {
        seq: 0,
        helper_epoch: 1,
        body: GpuRingBody::Row(KosmLensRow {
            kind: KOSM_HOST_LENS_PIPE,
            pid: 10,
            t: [ns(1), ns(1) + 100_000, ns(3), 0, 0],
            a: 4,
            b: 5,
            what: KOSM_HOST_LENS_RENDER | KOSM_HOST_LENS_PIPE_FAILED,
            ..KosmLensRow::default()
        }),
    };
    let pid99_log = RefusedPipelineLog {
        id: "h1-3".to_owned(),
        pid: Some(99),
        ts_ns: BASE_WALL + 3 * MS,
        what: "render".to_owned(),
        detail: "other pid 99".to_owned(),
    };
    let ring_ta = build_ring(vec![clk(0, 0), com(0, 10, 1, 0), pipe10, clk(100, 0)], 64, 4, None);
    let out_ta = join_gpu(&JoinInput {
        vm_name: "win11",
        clock_sync: Some(&sync),
        host_bracket: bracket,
        guest_events: &[ft(10, 0, &[10]), prof(1.0)],
        ring: &ring_ta,
        refused_logs: &[pid99_log],
        deep: false,
    });
    assert!(out_ta.matched_refused_ids.is_empty(), "PID 99 log must never be consumed by PID 10");
    let rf = out_ta.events.iter().find(|e| e["kind"] == "render.fault").unwrap();
    assert!(!rf["data"]["detail"].as_str().unwrap().contains("other pid 99"));
}

#[test]
fn post_end_teardown_faults_and_out_of_window_frames_are_excluded_and_pooled_stderr_matches_process() {
    use guesthouse_lens_l0::{
        KOSM_HOST_LENS_PIPE, KOSM_HOST_LENS_PIPE_FAILED, KOSM_HOST_LENS_PIPE_WAIT, KOSM_HOST_LENS_SKIP,
        KOSM_HOST_LENS_SKIP_PIPELINE, digest_line, digest_line_with_events,
    };

    // 1. Live Finding A (Exact): faults completing AFTER command end (e.g. --timeout teardown)
    // must NOT be counted, even if the pipeline was queued or commit started before command end!
    let (sync, bracket) = sync_exact(1000);
    let pipe_queued_before_failed_after = GpuRingRecord {
        seq: 0,
        helper_epoch: 1,
        body: GpuRingBody::Row(KosmLensRow {
            kind: KOSM_HOST_LENS_PIPE,
            pid: 10,
            t: [ns(980), ns(990), ns(1150), 0, 0], // queued/started before 1000 ms, ended at +150 ms
            a: 0xaa,
            b: 1,
            what: KOSM_HOST_LENS_RENDER | KOSM_HOST_LENS_PIPE_FAILED,
            ..KosmLensRow::default()
        }),
    };
    let pipe_wait_failed_after = GpuRingRecord {
        seq: 0,
        helper_epoch: 1,
        body: GpuRingBody::Row(KosmLensRow {
            kind: KOSM_HOST_LENS_PIPE,
            pid: 10,
            t: [ns(980), 0, 0, ns(990), ns(1200)],
            a: 0xbb,
            b: 2,
            what: KOSM_HOST_LENS_RENDER | KOSM_HOST_LENS_PIPE_FAILED | KOSM_HOST_LENS_PIPE_WAIT,
            ..KosmLensRow::default()
        }),
    };
    let commit_err_after = GpuRingRecord {
        seq: 0,
        helper_epoch: 1,
        body: GpuRingBody::Row(KosmLensRow {
            kind: KOSM_HOST_LENS_COMMIT,
            pid: 10,
            ctx: 1,
            queue: 0,
            open_serial: 1,
            commit_no: 2,
            t: [ns(990), ns(992), ns(995), ns(996), ns(1250)], // started before 1000 ms, ended at +250 ms
            a: 2,
            ..KosmLensRow::default()
        }),
    };
    let skip_after = GpuRingRecord {
        seq: 0,
        helper_epoch: 1,
        body: GpuRingBody::Row(KosmLensRow {
            kind: KOSM_HOST_LENS_SKIP,
            pid: 10,
            t: [ns(1150), 0, 0, 0, 0],
            b: 10,
            what: KOSM_HOST_LENS_SKIP_PIPELINE,
            ..KosmLensRow::default()
        }),
    };
    let ring_teardown = build_ring(
        vec![
            clk(0, 0),
            com(0, 100, 1, 0),
            pipe_queued_before_failed_after,
            pipe_wait_failed_after,
            commit_err_after,
            skip_after,
            clk(1300, 0),
        ],
        64,
        7,
        None,
    );
    let out_exact = join_gpu(&JoinInput {
        vm_name: "win11",
        clock_sync: Some(&sync),
        host_bracket: bracket,
        guest_events: &[ft(10, 0, &[100]), prof(1.0)],
        ring: &ring_teardown,
        refused_logs: &[],
        deep: false,
    });
    assert_eq!(out_exact.host_faults, 0, "post-end teardown faults must never be counted");
    assert!(!out_exact.events.iter().any(|e| e["kind"] == "render.fault"));

    // 2. Live Finding A (Estimated): last 250 ms before command end are excluded; faults earlier are kept.
    let mut est_sync = sync;
    est_sync.counter_start = None;
    est_sync.counter_end = None;
    est_sync.counter_freq = None;
    let skip_last_250 = GpuRingRecord {
        seq: 0,
        helper_epoch: 1,
        body: GpuRingBody::Row(KosmLensRow {
            kind: KOSM_HOST_LENS_SKIP,
            pid: 10,
            t: [ns(850), 0, 0, 0, 0], // inside final 250 ms (750..1000) -> excluded under Estimated!
            b: 5,
            what: KOSM_HOST_LENS_SKIP_PIPELINE,
            ..KosmLensRow::default()
        }),
    };
    let skip_early = GpuRingRecord {
        seq: 0,
        helper_epoch: 1,
        body: GpuRingBody::Row(KosmLensRow {
            kind: KOSM_HOST_LENS_SKIP,
            pid: 10,
            t: [ns(500), 0, 0, 0, 0], // before 750 ms -> kept!
            b: 2,
            what: KOSM_HOST_LENS_SKIP_PIPELINE,
            ..KosmLensRow::default()
        }),
    };
    let ring_est_f =
        build_ring(vec![clk(0, 0), com(0, 100, 1, 0), skip_early, skip_last_250, clk(1000, 0)], 64, 5, None);
    let out_est_f = join_gpu(&JoinInput {
        vm_name: "win11",
        clock_sync: Some(&est_sync),
        host_bracket: bracket,
        guest_events: &[ft(10, 0, &[100]), prof(1.0)],
        ring: &ring_est_f,
        refused_logs: &[],
        deep: false,
    });
    assert_eq!(out_est_f.alignment, ClockAlignment::Estimated);
    assert_eq!(out_est_f.host_faults, 2, "only pre-cutoff fault should count under Estimated alignment");

    // 3. Finding 9: case-partialexact ([0, 1000 ms] frame in 100 ms command) & case-afterwindow ([101, 111 ms] in 100 ms).
    let (sync_100, br_100) = sync_exact(100);
    let ring_pe = build_ring(vec![clk(0, 0), com(0, 100, 1, 0), clk(1000, 0)], 64, 3, None);
    let out_pe = join_gpu(&JoinInput {
        vm_name: "win11",
        clock_sync: Some(&sync_100),
        host_bracket: br_100,
        guest_events: &[ft(10, 0, &[1000]), prof(1.0)],
        ring: &ring_pe,
        refused_logs: &[],
        deep: false,
    });
    assert_eq!(out_pe.digest_gpu, None, "1000 ms frame in 100 ms command must be rejected");
    assert!(!out_pe.events.iter().any(|e| e["kind"] == "gpu.frames"));

    let mut est_100 = sync_100;
    est_100.counter_start = None;
    est_100.counter_end = None;
    est_100.counter_freq = None;
    let ring_aw = build_ring(vec![clk(0, 0), com(0, 90, 1, 0), clk(120, 0)], 64, 3, None);
    let out_aw = join_gpu(&JoinInput {
        vm_name: "win11",
        clock_sync: Some(&est_100),
        host_bracket: br_100,
        guest_events: &[ft(10, 101, &[10]), prof(1.0)],
        ring: &ring_aw,
        refused_logs: &[],
        deep: false,
    });
    assert_eq!(out_aw.digest_gpu, None, "frame starting past command end under Estimated must be rejected");
    assert!(!out_aw.events.iter().any(|e| e["kind"] == "gpu.frames"));

    // 4. Finding 8 (case-pooled): PID 10 (3x10 ms) + PID 11 (2x30 ms, 100% GPU) -> stderr pairs
    // PID 11's 30.0 ms GPU with PID 11's own 30.0 ms frame median (NEVER pooled 10.0 ms!).
    let com11 = GpuRingRecord {
        seq: 0,
        helper_epoch: 1,
        body: GpuRingBody::Row(KosmLensRow {
            kind: KOSM_HOST_LENS_COMMIT,
            pid: 11,
            ctx: 2,
            queue: 0,
            open_serial: 1,
            commit_no: 1,
            t: [ns(0), ns(0), ns(0), ns(0), ns(60)],
            ..KosmLensRow::default()
        }),
    };
    let ring_pool = build_ring(vec![clk(0, 0), com(0, 1, 1, 0), com11, clk(100, 0)], 64, 4, None);
    let out_pool = join_gpu(&JoinInput {
        vm_name: "win11",
        clock_sync: Some(&sync_100),
        host_bracket: br_100,
        guest_events: &[ft(10, 0, &[10, 10, 10]), ft(11, 0, &[30, 30]), prof(1.0)],
        ring: &ring_pool,
        refused_logs: &[],
        deep: false,
    });
    let digest_json = json!({
        "signal": "quiet",
        "run_id": "r",
        "frames": { "count": 5, "p50_ms": 10.0, "p95_ms": 30.0, "max_ms": 30.0, "spikes": 0 },
        "gpu": out_pool.digest_gpu,
    });
    let line_full = digest_line_with_events(&digest_json, &out_pool.events).unwrap();
    assert!(
        line_full.contains("GPU 30.0 ms of 30.0 ms a frame, GPU-bound"),
        "expected same-process 30.0 of 30.0 ms, got: {line_full}"
    );
    let line_no_ev = digest_line(&digest_json).unwrap();
    assert!(
        !line_no_ev.contains("of 10.0 ms"),
        "standalone digest_line must never print 30.0 ms of 10.0 ms: {line_no_ev}"
    );
}
