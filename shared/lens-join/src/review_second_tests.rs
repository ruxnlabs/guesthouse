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
