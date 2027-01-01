// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Tests for Finding B(2) (clean trailing stretch verdict on ring wrap-around), Finding C
//! (nearest traced median and `rows_overwritten` slow-frame reason in `frame.way`), and exact
//! verification of all four real recordings plus wrapped `wicked-read.bin`.

use crate::*;
use guesthouse_guest_exec::ClockSync;
use guesthouse_guest_exec::lens::FrameBound;
use guesthouse_lens_l0::{
    CLOCK_FLAG_HAS_COUNTER_OFFSET, ClockLine, GpuRingBody, GpuRingHeader, GpuRingRecord,
    KOSM_HOST_LENS_COMMIT, KOSM_HOST_LENS_DEEP, KOSM_HOST_LENS_PASS, KOSM_HOST_LENS_RENDER, KosmLensRow,
    ParsedGpuRing, digest_line_with_events,
};
use serde_json::{Value, json};

const QPC_FREQ: u64 = 24_000_000;
const CNT_FREQ: u64 = 24_000_000;
const COUNTER_OFFSET: i64 = 100_000;
const START_TICKS: u64 = 1_000_000;
const BASE_WALL: u64 = 1_750_000_000_000_000_000;

fn ticks_to_mach_ns(counter: u64) -> u64 {
    ((i128::from(counter) + i128::from(COUNTER_OFFSET)) * 125 / 3) as u64
}

fn ns_to_ticks(ns: u64) -> u64 {
    (u128::from(ns) * u128::from(QPC_FREQ) / 1_000_000_000) as u64
}

fn make_sync(dur_ns: u64) -> ClockSync {
    let dt = ns_to_ticks(dur_ns);
    ClockSync {
        guest_start_ns: BASE_WALL,
        guest_end_ns: BASE_WALL + dur_ns,
        qpc_start: START_TICKS,
        qpc_end: START_TICKS + dt,
        qpc_freq: QPC_FREQ,
        counter_start: Some(START_TICKS),
        counter_end: Some(START_TICKS + dt),
        counter_freq: Some(CNT_FREQ),
    }
}

fn mk_clock(seq: u64, mach_ns: u64, lost_total: u64) -> GpuRingRecord {
    GpuRingRecord {
        seq,
        helper_epoch: 1,
        body: GpuRingBody::Clock(ClockLine {
            mach_ns,
            wall_ns: BASE_WALL + mach_ns.saturating_sub(ticks_to_mach_ns(START_TICKS)),
            counter_offset: COUNTER_OFFSET,
            lost_total,
            helper_pid: 4242,
            timebase_numer: 125,
            timebase_denom: 3,
            depth: KOSM_HOST_LENS_DEEP,
            flags: CLOCK_FLAG_HAS_COUNTER_OFFSET,
        }),
    }
}

fn mk_commit(seq: u64, pid: u32, commit_no: u64, gs: u64, ge: u64, what: u32) -> GpuRingRecord {
    let read_t = gs.saturating_sub(300_000);
    let enc_t = gs.saturating_sub(200_000);
    let sub_t = gs.saturating_sub(100_000);
    GpuRingRecord {
        seq,
        helper_epoch: 1,
        body: GpuRingBody::Row(KosmLensRow {
            kind: KOSM_HOST_LENS_COMMIT,
            pid,
            ctx: 1,
            queue: 1,
            open_serial: 1,
            commit_no,
            what,
            t: [read_t, enc_t, sub_t, gs, ge],
            ..KosmLensRow::default()
        }),
    }
}

fn mk_pass(seq: u64, pid: u32, commit_no: u64, ps: u64, pe: u64, hash: u64) -> GpuRingRecord {
    GpuRingRecord {
        seq,
        helper_epoch: 1,
        body: GpuRingBody::Row(KosmLensRow {
            kind: KOSM_HOST_LENS_PASS,
            pid,
            ctx: 1,
            queue: 1,
            open_serial: 1,
            commit_no,
            what: KOSM_HOST_LENS_RENDER,
            a: hash,
            b: (1920u64 << 48) | (1080u64 << 32) | 10,
            t: [ps, 0, pe, 0, 0],
            ..KosmLensRow::default()
        }),
    }
}

struct WrappedScenario {
    sync: ClockSync,
    bracket: HostClockBracket,
    guest_events: Vec<Value>,
    ring: ParsedGpuRing,
}

/// Builds a synthetic deep run with `total_frames` frames of nominal `frame_ms` (in ns), where the
/// first `overwritten_frames` were overwritten by ring wrap-around (`first_expected > 1`) and the
/// remaining `total_frames - overwritten_frames` survive in the ring.
#[allow(clippy::too_many_arguments)]
fn build_wrapped_scenario(
    total_frames: usize,
    overwritten_frames: usize,
    nominal_dur_ns: u64,
    gpu_dur_ns: u64,
    extra_slow: &[(usize, u64)],
    inject_torn_in_tail: bool,
    inject_dylib_loss_in_tail: bool,
    inject_missing_part_in_tail: bool,
    stop_clock_early_ns: u64,
) -> WrappedScenario {
    let pid = 7000u32;
    let base_mach = ticks_to_mach_ns(START_TICKS);

    let mut durs: Vec<u64> = vec![nominal_dur_ns; total_frames];
    for &(idx, d) in extra_slow {
        if idx < durs.len() {
            durs[idx] = d;
        }
    }

    let mut deltas_us = Vec::with_capacity(total_frames);
    let mut frame_bounds_mach = Vec::with_capacity(total_frames);
    let mut way_rows = Vec::new();
    let mut cur_ns = 0u64;
    let mut cur_qpc = START_TICKS;
    for (i, &dur_ns) in durs.iter().enumerate() {
        let frame_no = (i + 2) as u64;
        let start_mach = base_mach + cur_ns;
        let end_mach = start_mach + dur_ns;
        let dt_ticks = ns_to_ticks(dur_ns);
        cur_qpc += dt_ticks;
        cur_ns += dur_ns;
        deltas_us.push(dur_ns / 1_000);
        frame_bounds_mach.push((frame_no, start_mach, end_mach));
        // Emit guest `frame.way` every 4th frame (frames 4, 8, 12, ...).
        if frame_no.is_multiple_of(4) {
            let ps_qpc = cur_qpc - ns_to_ticks(500_000);
            way_rows.push(json!([pid, frame_no, ps_qpc, cur_qpc, 1, 1, 1, frame_no]));
        }
    }

    let total_dur_ns = cur_ns;
    let sync = make_sync(total_dur_ns);
    let guest_events = vec![
        json!({
            "kind": "frame.times",
            "pid": pid,
            "data": {
                "pid": pid,
                "first": 1,
                "from_qpc": START_TICKS,
                "count": deltas_us.len() + 1,
                "unit_ns": 1_000,
                "deltas": encode_uleb128_base64(&deltas_us),
            }
        }),
        json!({
            "kind": "frame.way",
            "pid": pid,
            "data": { "rows": way_rows }
        }),
        json!({
            "kind": "cpu.profile",
            "pid": pid,
            "data": { "pid": pid, "busiest_thread_ms": 2.0 }
        }),
    ];

    // Simulate a wrapped ring: overwritten prefix is seqs 1..=overwritten_seq_count.
    let overwritten_seq_count = (overwritten_frames as u64) * 3;
    let first_expected = overwritten_seq_count + 1;
    let mut seq = first_expected;
    let mut records = Vec::new();
    let mut missing_seq_ranges = Vec::new();
    let mut torn_slots = 0u64;
    let mut lost_total = 0u64;

    let tail = &frame_bounds_mach[overwritten_frames..];
    let tail_start = tail.first().map_or(base_mach, |f| f.1);
    let tail_end = tail.last().map_or(base_mach + total_dur_ns, |f| f.2);

    // Opening surviving clock line at `tail_start`.
    records.push(mk_clock(seq, tail_start, lost_total));
    seq += 1;

    let mid_idx = tail.len() / 2;
    for (rel_i, &(frame_no, fs, fe)) in tail.iter().enumerate() {
        if inject_torn_in_tail && rel_i == mid_idx {
            // Skip one sequence number to simulate a torn slot inside the surviving tail.
            missing_seq_ranges.push((seq, seq));
            torn_slots += 1;
            seq += 1;
        }
        let what = if inject_missing_part_in_tail && rel_i == mid_idx { 1 } else { 0 };
        let gs = fs + 1_000_000;
        let ge = (gs + gpu_dur_ns).min(fe);
        records.push(mk_commit(seq, pid, frame_no, gs, ge, what));
        seq += 1;
        records.push(mk_pass(seq, pid, frame_no, gs, ge, 0xdead_beef_cafe_0001));
        seq += 1;
        if rel_i % 50 == 49 {
            if inject_dylib_loss_in_tail && rel_i >= mid_idx {
                lost_total = 1;
            }
            let clk_t = fe.min(tail_end.saturating_sub(stop_clock_early_ns));
            records.push(mk_clock(seq, clk_t, lost_total));
            seq += 1;
        }
    }

    let final_clk = tail_end.saturating_sub(stop_clock_early_ns);
    records.push(mk_clock(seq, final_clk, lost_total));
    let write_seq = seq;
    let capacity = write_seq - first_expected + 1;

    let ring = ParsedGpuRing {
        header: GpuRingHeader {
            capacity,
            write_seq,
            helper_epoch: 1,
            helper_pid: 4242,
            lost_total,
            ack_ask_seq: 2,
            last_clock_mach_ns: final_clk,
            last_clock_depth: KOSM_HOST_LENS_DEEP,
            flags: guesthouse_lens_l0::GPU_HDR_FLAG_KOSM_READY,
        },
        records,
        ring_overwritten: overwritten_seq_count + torn_slots,
        in_ring_missing: torn_slots,
        missing_seq_ranges,
        torn_slots,
        truncated_tail_bytes: 0,
    };

    let bracket = HostClockBracket {
        from_wall_ns: BASE_WALL,
        to_wall_ns: BASE_WALL + total_dur_ns,
        from_mach_ns: Some(base_mach),
        to_mach_ns: Some(base_mach + total_dur_ns),
    };
    WrappedScenario { sync, bracket, guest_events, ring }
}

#[test]
fn clean_trailing_stretch_judges_wrapped_ring_sets_stderr_and_marks_overwritten_slow_frames() {
    // 600 frames × 20 ms = 12 s total. First 200 frames (4 s) overwritten; last 400 frames (8 s)
    // lossless -> >= 5 s and >= 300 frames -> judged on the trailing stretch!
    // GPU runs 18 ms per 20 ms frame (90% -> GPU-bound).
    // Slow frame #50 (index 48 -> frame 50, 80 ms, unsampled) and #52 (index 50 -> frame 52,
    // 76 ms, sampled in frame.way) lie in the overwritten prefix; slow frame #451 (index 449 ->
    // frame 451, 90 ms, unsampled) lies in the surviving tail.
    let sc = build_wrapped_scenario(
        600,
        200,
        20_000_000,
        18_000_000,
        &[(48, 80_000_000), (50, 76_000_000), (449, 90_000_000)],
        false,
        false,
        false,
        0,
    );

    let out = join_gpu(&JoinInput {
        vm_name: "win11",
        clock_sync: Some(&sc.sync),
        host_bracket: sc.bracket,
        guest_events: &sc.guest_events,
        ring: &sc.ring,
        refused_logs: &[],
        deep: true,
    });

    let gf = out.events.iter().find(|e| e["kind"] == "gpu.frames").expect("gpu.frames");
    // Whole-run frames & covered_pct stay whole-run.
    assert_eq!(gf["data"]["frames"], 600);
    assert!(gf["data"]["covered_pct"].as_u64().unwrap() < 95, "{}", gf["data"]);
    assert!(gf["data"]["rows_lost"].as_u64().unwrap() > 0);
    assert!(gf["data"].get("incomplete_reason").is_none(), "{}", gf["data"]);

    // Stretch metadata reports the 400-frame / ~8 s clean tail.
    let stretch = gf["data"].get("stretch").expect("stretch must be present");
    assert_eq!(stretch["frames"], 400);
    let stretch_ms = stretch["to_ms"].as_f64().unwrap() - stretch["from_ms"].as_f64().unwrap();
    assert!((stretch_ms - 8070.0).abs() < 20.0, "stretch_ms={stretch_ms} ({stretch})");

    // Bound, busy, gpu_ms, and digest.gpu come strictly from the 400 stretch frames (90% -> gpu).
    assert_eq!(gf["data"]["bound"], "gpu");
    assert_eq!(gf["data"]["gpu_ms"]["p50"], 18.0);
    assert_eq!(gf["data"]["frame_p50_ms"], 20.0);
    assert!(gf["data"]["busy_pct"].as_u64().unwrap() >= 88, "{}", gf["data"]);
    assert_eq!(gf["data"]["primary"], true);

    let dg = out.digest_gpu.as_ref().expect("digest.gpu must be populated from clean trailing stretch");
    assert_eq!(dg.bound, Some(FrameBound::Gpu));
    assert_eq!(dg.frame_ms, Some(18.0));

    // Stderr line pairs GPU time and frame time from the stretch and appends `, in the last 8 s`.
    let digest = json!({
        "signal": "quiet",
        "gpu": out.digest_gpu,
    });
    let line = digest_line_with_events(&digest, &out.events).expect("digest line");
    assert!(
        line.contains("GPU 18.0 ms of 20.0 ms a frame, GPU-bound, in the last 8 s"),
        "unexpected stderr line: {line}"
    );

    // `gpu.passes` aligns its frame count (400) and windows with the judged stretch.
    let gp = out.events.iter().find(|e| e["kind"] == "gpu.passes").expect("gpu.passes");
    assert_eq!(gp["data"]["frames"], 400);

    // `frame.way`:
    // - `"median"` picks a traced frame (has `stations`, NOT `not_traced`) in the surviving tail.
    // - Slow frame #50 (unsampled, overwritten) -> `not_traced: true, reason: "rows_overwritten"`, NO bogus `gpu_ms`.
    // - Slow frame #52 (sampled in frame.way, COMMIT overwritten) -> stations have `reason: "rows_overwritten"`, NO bogus `frame_gpu_ms`.
    // - Slow frame #451 (unsampled, in surviving tail) -> `not_traced: true, reason: "no_frame_way_row"`, WITH `gpu_ms == 18.0`.
    let fw = out.events.iter().find(|e| e["kind"] == "frame.way").expect("frame.way");
    let traced = fw["data"]["frames"].as_array().unwrap();
    let median = traced.iter().find(|f| f["pick"] == "median").expect("median");
    assert!(median.get("stations").is_some(), "median must be traced: {median}");
    assert!(median.get("not_traced").is_none());
    assert!(median["frame"].as_u64().unwrap() > 200, "median should prefer surviving tail: {median}");

    let f50 = traced.iter().find(|f| f["frame"] == 50).expect("slow overwritten frame 50");
    assert_eq!(f50["not_traced"], true);
    assert_eq!(f50["reason"], "rows_overwritten");
    assert!(f50.get("gpu_ms").is_none(), "overwritten frame must not report bogus 0.0 gpu_ms: {f50}");

    let f52 = traced.iter().find(|f| f["frame"] == 52).expect("slow overwritten sampled frame 52");
    assert_eq!(f52["stations"]["handed_to_kosm"]["reason"], "rows_overwritten");
    assert_eq!(f52["stations"]["gpu"]["reason"], "rows_overwritten");
    assert!(f52["stations"]["gpu"].get("frame_gpu_ms").is_none(), "{}", f52);

    let f451 = traced.iter().find(|f| f["frame"] == 451).expect("slow surviving unsampled frame 451");
    assert_eq!(f451["not_traced"], true);
    assert_eq!(f451["reason"], "no_frame_way_row");
    assert_eq!(f451["gpu_ms"], 18.0);
}

#[test]
fn trailing_stretch_rejects_too_few_frames_too_short_or_any_loss_inside_stretch() {
    // 1. Fewer than 300 surviving frames (250 frames over 6.25 s >= 5 s).
    let sc_few = build_wrapped_scenario(400, 150, 25_000_000, 20_000_000, &[], false, false, false, 0);
    let out_few = join_gpu(&JoinInput {
        vm_name: "win11",
        clock_sync: Some(&sc_few.sync),
        host_bracket: sc_few.bracket,
        guest_events: &sc_few.guest_events,
        ring: &sc_few.ring,
        refused_logs: &[],
        deep: false,
    });
    assert!(out_few.digest_gpu.is_none(), "250 frames must not get verdict");
    let gf = out_few.events.iter().find(|e| e["kind"] == "gpu.frames").unwrap();
    assert!(gf["data"].get("stretch").is_none());
    assert!(gf["data"].get("bound").is_none());

    // 2. Shorter than 5 s (350 surviving frames × 10 ms = 3.5 s < 5 s).
    let sc_short = build_wrapped_scenario(550, 200, 10_000_000, 8_000_000, &[], false, false, false, 0);
    let out_short = join_gpu(&JoinInput {
        vm_name: "win11",
        clock_sync: Some(&sc_short.sync),
        host_bracket: sc_short.bracket,
        guest_events: &sc_short.guest_events,
        ring: &sc_short.ring,
        refused_logs: &[],
        deep: false,
    });
    assert!(out_short.digest_gpu.is_none(), "3.5 s stretch must not get verdict");
    let gf = out_short.events.iter().find(|e| e["kind"] == "gpu.frames").unwrap();
    assert!(gf["data"].get("stretch").is_none());

    // 3. One torn slot inside the surviving stretch -> NO verdict.
    let sc_torn = build_wrapped_scenario(600, 200, 20_000_000, 18_000_000, &[], true, false, false, 0);
    let out_torn = join_gpu(&JoinInput {
        vm_name: "win11",
        clock_sync: Some(&sc_torn.sync),
        host_bracket: sc_torn.bracket,
        guest_events: &sc_torn.guest_events,
        ring: &sc_torn.ring,
        refused_logs: &[],
        deep: false,
    });
    assert!(out_torn.digest_gpu.is_none(), "torn slot inside stretch must withhold verdict");

    // 4. One dylib lost row inside the surviving stretch -> NO verdict.
    let sc_dylib = build_wrapped_scenario(600, 200, 20_000_000, 18_000_000, &[], false, true, false, 0);
    let out_dylib = join_gpu(&JoinInput {
        vm_name: "win11",
        clock_sync: Some(&sc_dylib.sync),
        host_bracket: sc_dylib.bracket,
        guest_events: &sc_dylib.guest_events,
        ring: &sc_dylib.ring,
        refused_logs: &[],
        deep: false,
    });
    assert!(out_dylib.digest_gpu.is_none(), "dylib loss inside stretch must withhold verdict");

    // 5. One missing PART inside the surviving stretch -> NO verdict.
    let sc_part = build_wrapped_scenario(600, 200, 20_000_000, 18_000_000, &[], false, false, true, 0);
    let out_part = join_gpu(&JoinInput {
        vm_name: "win11",
        clock_sync: Some(&sc_part.sync),
        host_bracket: sc_part.bracket,
        guest_events: &sc_part.guest_events,
        ring: &sc_part.ring,
        refused_logs: &[],
        deep: false,
    });
    assert!(out_part.digest_gpu.is_none(), "missing PART inside stretch must withhold verdict");

    // 6. Coverage stops 100 ms before the last frame ends -> NO verdict.
    let sc_early =
        build_wrapped_scenario(600, 200, 20_000_000, 18_000_000, &[], false, false, false, 100_000_000);
    let out_early = join_gpu(&JoinInput {
        vm_name: "win11",
        clock_sync: Some(&sc_early.sync),
        host_bracket: sc_early.bracket,
        guest_events: &sc_early.guest_events,
        ring: &sc_early.ring,
        refused_logs: &[],
        deep: false,
    });
    assert!(out_early.digest_gpu.is_none(), "clock ending before command end must withhold verdict");

    // 7. End flush incomplete -> NO verdict even with a clean 400-frame / 8 s tail.
    let sc_ok = build_wrapped_scenario(600, 200, 20_000_000, 18_000_000, &[], false, false, false, 0);
    let out_end_inc = join_gpu_with_handshake(
        &JoinInput {
            vm_name: "win11",
            clock_sync: Some(&sc_ok.sync),
            host_bracket: sc_ok.bracket,
            guest_events: &sc_ok.guest_events,
            ring: &sc_ok.ring,
            refused_logs: &[],
            deep: false,
        },
        Some(HandshakeInfo { start: "acknowledged", end: "incomplete", end_incomplete: true }),
    );
    assert!(out_end_inc.digest_gpu.is_none(), "incomplete end flush must withhold stretch verdict");
}

#[test]
fn frame_way_median_picks_nearest_traced_frame_while_slowest_stays_not_traced() {
    // 9 frames (frame numbers 2..=10) with durations:
    // f2=12, f3=14, f4=16 (traced), f5=16, f6=20 (exact median, UNTRACED),
    // f7=24, f8=21 (traced, nearest to 20!), f9=100 (slowest, UNTRACED), f10=40.
    let pid = 7100u32;
    let durs_ms: [u64; 9] = [12, 14, 16, 16, 20, 24, 21, 100, 40];
    let base_mach = ticks_to_mach_ns(START_TICKS);
    let mut cur_ns = 0u64;
    let mut cur_qpc = START_TICKS;
    let mut deltas_us = Vec::new();
    let mut way_rows = Vec::new();
    let mut records = vec![mk_clock(1, base_mach, 0)];
    let mut seq = 2u64;
    for (i, &ms) in durs_ms.iter().enumerate() {
        let frame_no = (i + 2) as u64;
        let dur_ns = ms * 1_000_000;
        let fs = base_mach + cur_ns;
        cur_ns += dur_ns;
        cur_qpc += ns_to_ticks(dur_ns);
        deltas_us.push(ms * 1_000);
        records.push(mk_commit(seq, pid, frame_no, fs + 1_000_000, fs + 5_000_000, 0));
        seq += 1;
        if frame_no == 4 || frame_no == 8 {
            way_rows.push(json!([pid, frame_no, cur_qpc - ns_to_ticks(500_000), cur_qpc, 1, 1, 1, frame_no]));
        }
    }
    records.push(mk_clock(seq, base_mach + cur_ns, 0));
    let sync = make_sync(cur_ns);
    let ring = ParsedGpuRing {
        header: GpuRingHeader {
            capacity: 64,
            write_seq: seq,
            helper_epoch: 1,
            helper_pid: 4242,
            lost_total: 0,
            ack_ask_seq: 2,
            last_clock_mach_ns: base_mach + cur_ns,
            last_clock_depth: KOSM_HOST_LENS_DEEP,
            flags: guesthouse_lens_l0::GPU_HDR_FLAG_KOSM_READY,
        },
        records,
        ring_overwritten: 0,
        in_ring_missing: 0,
        missing_seq_ranges: Vec::new(),
        torn_slots: 0,
        truncated_tail_bytes: 0,
    };
    let guest_events = vec![
        json!({
            "kind": "frame.times",
            "pid": pid,
            "data": {
                "pid": pid,
                "first": 1,
                "from_qpc": START_TICKS,
                "count": deltas_us.len() + 1,
                "unit_ns": 1_000,
                "deltas": encode_uleb128_base64(&deltas_us),
            }
        }),
        json!({ "kind": "frame.way", "pid": pid, "data": { "rows": way_rows } }),
    ];
    let out = join_gpu(&JoinInput {
        vm_name: "win11",
        clock_sync: Some(&sync),
        host_bracket: HostClockBracket {
            from_wall_ns: BASE_WALL,
            to_wall_ns: BASE_WALL + cur_ns,
            from_mach_ns: Some(base_mach),
            to_mach_ns: Some(base_mach + cur_ns),
        },
        guest_events: &guest_events,
        ring: &ring,
        refused_logs: &[],
        deep: true,
    });
    let fw = out.events.iter().find(|e| e["kind"] == "frame.way").expect("frame.way");
    let frames = fw["data"]["frames"].as_array().unwrap();
    let median = frames.iter().find(|f| f["pick"] == "median").expect("median");
    assert_eq!(median["frame"], 8, "nearest traced frame to 20 ms median is frame 8 (21 ms): {median}");
    assert!(median.get("stations").is_some(), "median must be traced: {median}");
    assert!(median.get("not_traced").is_none());

    let f9 = frames.iter().find(|f| f["frame"] == 9).expect("slowest untraced frame 9");
    assert_eq!(f9["pick"], "slowest");
    assert_eq!(f9["not_traced"], true);
    assert_eq!(f9["reason"], "no_frame_way_row");
}

#[test]
fn real_recordings_keep_exact_verdicts_and_wicked_read_cut_judges_clean_tail() {
    let Ok(dir) = std::env::var("LENS_REAL_DIR") else {
        return;
    };
    let dir = std::path::Path::new(&dir);
    if !dir.is_dir() {
        return;
    }

    // 1. Check all four real recordings against the exact verified metrics table.
    struct RealCase {
        json: &'static str,
        bin: &'static str,
        pid: u32,
        frames: u64,
        gpu_total_ms: f64,
        busy_pct: u64,
        p50_ms: f64,
        bound: &'static str,
        starts_estimated: Option<u64>,
    }
    let cases = [
        RealCase {
            json: "wicked-read.json",
            bin: "wicked-read.bin",
            pid: 10404,
            frames: 481,
            gpu_total_ms: 1924.0,
            busy_pct: 17,
            p50_ms: 4.8,
            bound: "wait",
            starts_estimated: None,
        },
        RealCase {
            json: "wicked-deep.json",
            bin: "wicked-deep.bin",
            pid: 2652,
            frames: 832,
            gpu_total_ms: 3818.2,
            busy_pct: 26,
            p50_ms: 5.2,
            bound: "wait",
            starts_estimated: None,
        },
        RealCase {
            json: "bmi11-deep.json",
            bin: "bmi11-deep.bin",
            pid: 3332,
            frames: 1200,
            gpu_total_ms: 4079.0,
            busy_pct: 22,
            p50_ms: 3.1,
            bound: "cpu",
            starts_estimated: None,
        },
        RealCase {
            json: "rt-deep.json",
            bin: "rt-deep.bin",
            pid: 2600,
            frames: 921,
            gpu_total_ms: 2688.1,
            busy_pct: 66,
            p50_ms: 2.8,
            bound: "wait",
            starts_estimated: Some(922),
        },
    ];

    for c in cases {
        let jpath = dir.join(c.json);
        let bpath = dir.join(c.bin);
        if !jpath.is_file() || !bpath.is_file() {
            continue;
        }
        let doc: Value = serde_json::from_str(&std::fs::read_to_string(&jpath).unwrap()).unwrap();
        let sync: ClockSync = serde_json::from_value(doc["clock_sync"].clone()).unwrap();
        let guest_events: Vec<Value> = doc["lens_events"]
            .as_array()
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .filter(|e| e["source"].as_str() != Some("host"))
            .collect();
        let ring = guesthouse_lens_l0::parse_ring_bytes(&std::fs::read(&bpath).unwrap()).unwrap();
        let out = join_gpu(&JoinInput {
            vm_name: "win11",
            clock_sync: Some(&sync),
            host_bracket: HostClockBracket {
                from_wall_ns: sync.guest_start_ns,
                to_wall_ns: sync.guest_end_ns,
                from_mach_ns: None,
                to_mach_ns: None,
            },
            guest_events: &guest_events,
            ring: &ring,
            refused_logs: &[],
            deep: true,
        });
        let gf = out
            .events
            .iter()
            .find(|e| e["kind"] == "gpu.frames" && e["pid"] == c.pid)
            .unwrap_or_else(|| panic!("{}: missing gpu.frames for pid {}", c.json, c.pid));
        assert_eq!(gf["data"]["frames"], c.frames, "{}", c.json);
        assert_eq!(gf["data"]["covered_pct"], 100, "{}: {}", c.json, gf["data"]);
        assert_eq!(gf["data"]["gpu_total_ms"], c.gpu_total_ms, "{}", c.json);
        assert_eq!(gf["data"]["busy_pct"], c.busy_pct, "{}", c.json);
        assert_eq!(gf["data"]["gpu_ms"]["p50"], c.p50_ms, "{}", c.json);
        assert_eq!(gf["data"]["bound"], c.bound, "{}", c.json);
        assert_eq!(
            gf["data"].get("starts_estimated").and_then(Value::as_u64),
            c.starts_estimated,
            "{}",
            c.json
        );
        assert!(out.digest_gpu.is_some(), "{}", c.json);

        let has_guest_way = guest_events.iter().any(|e| e["kind"] == "frame.way");
        if has_guest_way
            && let Some(fw) = out.events.iter().find(|e| e["kind"] == "frame.way" && e["pid"] == c.pid)
            && let Some(m) = fw["data"]["frames"].as_array().unwrap().iter().find(|f| f["pick"] == "median")
        {
            assert!(m.get("stations").is_some(), "{}: median must be traced: {m}", c.json);
            assert!(m.get("not_traced").is_none(), "{}: {m}", c.json);
        }
    }

    // 2. Cut real `wicked-read.bin` to simulate an overwritten start keeping the trailing ~70%
    // (enough for >= 300 frames and >= 5 s of clean lossless tail) vs ~40% (< 300 frames) vs a
    // torn slot injected into the surviving 70% tail.
    let wr_json = dir.join("wicked-read.json");
    let wr_bin = dir.join("wicked-read.bin");
    if !wr_json.is_file() || !wr_bin.is_file() {
        return;
    }
    let doc: Value = serde_json::from_str(&std::fs::read_to_string(&wr_json).unwrap()).unwrap();
    let sync: ClockSync = serde_json::from_value(doc["clock_sync"].clone()).unwrap();
    let guest_events: Vec<Value> = doc["lens_events"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter(|e| e["source"].as_str() != Some("host"))
        .collect();
    let full_ring = guesthouse_lens_l0::parse_ring_bytes(&std::fs::read(&wr_bin).unwrap()).unwrap();

    // Find the first and last record seq spanning the command's frames (clocks in command window).
    let bracket = HostClockBracket {
        from_wall_ns: sync.guest_start_ns,
        to_wall_ns: sync.guest_end_ns,
        from_mach_ns: None,
        to_mach_ns: None,
    };
    let clocks: Vec<(u64, u64)> = full_ring
        .records
        .iter()
        .filter_map(|r| match r.body {
            GpuRingBody::Clock(c) if c.mach_ns > 0 => Some((r.seq, c.mach_ns)),
            _ => None,
        })
        .collect();
    // Pick cut points relative to the command's actual clock span (from_wall ~ to_wall).
    let epoch_clocks: Vec<(u32, ClockLine)> = full_ring
        .records
        .iter()
        .filter_map(|r| match r.body {
            GpuRingBody::Clock(c) => Some((r.helper_epoch, c)),
            _ => None,
        })
        .collect();
    let model = ClockModel::build_with_epochs(Some(&sync), &epoch_clocks, bracket);
    let (cmd_start, cmd_end) = model.command_window_mach_ns().expect("cmd window");
    let cmd_dur = cmd_end - cmd_start;

    let cut_ring = |cut_mach: u64, inject_tear: bool| -> ParsedGpuRing {
        let cut_seq =
            clocks.iter().find(|&&(_, m)| m >= cut_mach).map(|&(s, _)| s).expect("clock after cut_mach");
        let mut records: Vec<GpuRingRecord> =
            full_ring.records.iter().copied().filter(|r| r.seq >= cut_seq).collect();
        let mut missing_seq_ranges = Vec::new();
        let mut torn_slots = 0u64;
        if inject_tear {
            // Drop one non-clock record in the middle of the surviving tail.
            if let Some(pos) = records
                .iter()
                .enumerate()
                .skip(records.len() / 2)
                .find(|(_, r)| matches!(r.body, GpuRingBody::Row(_)))
                .map(|(i, _)| i)
            {
                let dropped_seq = records.remove(pos).seq;
                missing_seq_ranges.push((dropped_seq, dropped_seq));
                torn_slots = 1;
            }
        }
        let write_seq = full_ring.header.write_seq;
        let capacity = write_seq - cut_seq + 1;
        let mut header = full_ring.header;
        header.capacity = capacity;
        ParsedGpuRing {
            header,
            records,
            ring_overwritten: cut_seq.saturating_sub(1) + torn_slots,
            in_ring_missing: torn_slots,
            missing_seq_ranges,
            torn_slots,
            truncated_tail_bytes: 0,
        }
    };

    let wr_frames = decode_frame_times_detailed(&guest_events, &model).by_pid.remove(&10404).unwrap();
    let wr_f0 = wr_frames[0].start_mach_ns;
    // Cut `wicked-read.bin` 1.0 s into the frames' span (just before the 5.5 s load frame #129):
    // drops frames ~2..98 (including slow frame 2), leaving ~380 frames and ~10.3 s lossless
    // -> judged via trailing stretch (`>= 300` frames and `>= 5 s`) while whole-run `covered_pct < 95`.
    let clean_cut = wr_f0 + 1_000_000_000;
    let tail_clean = cut_ring(clean_cut, false);
    let out_clean = join_gpu(&JoinInput {
        vm_name: "win11",
        clock_sync: Some(&sync),
        host_bracket: bracket,
        guest_events: &guest_events,
        ring: &tail_clean,
        refused_logs: &[],
        deep: true,
    });
    let gf_clean = out_clean
        .events
        .iter()
        .find(|e| e["kind"] == "gpu.frames" && e["pid"] == 10404)
        .expect("gpu.frames clean cut");
    assert_eq!(gf_clean["data"]["frames"], 481);
    assert!(gf_clean["data"]["covered_pct"].as_u64().unwrap() < 95, "{}", gf_clean["data"]);
    let st = gf_clean["data"]
        .get("stretch")
        .unwrap_or_else(|| panic!("clean tail of wicked-read must produce stretch: {}", gf_clean["data"]));
    assert!(st["frames"].as_u64().unwrap() >= 300, "{st}");
    assert_eq!(gf_clean["data"]["bound"], "wait");
    assert!(out_clean.digest_gpu.is_some());
    let digest_clean = json!({
        "signal": "quiet",
        "gpu": out_clean.digest_gpu,
    });
    let line_clean = digest_line_with_events(&digest_clean, &out_clean.events).expect("stderr line");
    assert!(line_clean.contains(", in the last "), "expected trailing stretch on stderr: {line_clean}");
    let fw_clean = out_clean.events.iter().find(|e| e["kind"] == "frame.way").expect("frame.way clean");
    let fw_frames = fw_clean["data"]["frames"].as_array().unwrap();
    let med_clean = fw_frames.iter().find(|f| f["pick"] == "median").unwrap();
    assert!(med_clean.get("stations").is_some(), "median must be traced: {med_clean}");
    // Slow frame 2 (117.8 ms) was in the overwritten prefix and must report `rows_overwritten`.
    let f2 = fw_frames.iter().find(|f| f["frame"] == 2).expect("slow frame 2 in frame.way");
    let f2_reason = f2
        .get("reason")
        .or_else(|| f2.get("stations").and_then(|s| s["handed_to_kosm"].get("reason")))
        .and_then(Value::as_str);
    assert_eq!(f2_reason, Some("rows_overwritten"), "{f2}");

    // Same cut WITH 1 torn slot inside the surviving tail -> NO verdict!
    let tail_clean_torn = cut_ring(clean_cut, true);
    let out_clean_torn = join_gpu(&JoinInput {
        vm_name: "win11",
        clock_sync: Some(&sync),
        host_bracket: bracket,
        guest_events: &guest_events,
        ring: &tail_clean_torn,
        refused_logs: &[],
        deep: false,
    });
    assert!(out_clean_torn.digest_gpu.is_none(), "torn slot in real wicked-read tail must withhold verdict");

    // Cut `wicked-read.bin` mid-frame-129 (at 25% of cmd_dur): only 4.57 s (< 5 s) of complete
    // frames remain after frame 129 -> MUST withhold verdict!
    let tail_short = cut_ring(cmd_start + cmd_dur / 4, false);
    let out_short = join_gpu(&JoinInput {
        vm_name: "win11",
        clock_sync: Some(&sync),
        host_bracket: bracket,
        guest_events: &guest_events,
        ring: &tail_short,
        refused_logs: &[],
        deep: false,
    });
    assert!(out_short.digest_gpu.is_none(), "4.57 s (< 5 s) tail in wicked-read must withhold verdict");

    // Cut `wicked-read.bin` at 60% of cmd_dur (< 300 surviving frames) -> MUST withhold verdict!
    let tail_40 = cut_ring(cmd_start + (cmd_dur * 3) / 5, false);
    let out_40 = join_gpu(&JoinInput {
        vm_name: "win11",
        clock_sync: Some(&sync),
        host_bracket: bracket,
        guest_events: &guest_events,
        ring: &tail_40,
        refused_logs: &[],
        deep: false,
    });
    assert!(out_40.digest_gpu.is_none(), "< 300 surviving frames in wicked-read must withhold verdict");

    // 3. Also cut `wicked-deep.bin` strictly past its halfway point (~58% elapsed, leaving ~680
    // frames / ~5.9 s of clean tail after load frames 139–141) -> judged via stretch, and slow
    // overwritten frames 139/140 report `rows_overwritten`.
    let wd_json = dir.join("wicked-deep.json");
    let wd_bin = dir.join("wicked-deep.bin");
    if wd_json.is_file() && wd_bin.is_file() {
        let wd_doc: Value = serde_json::from_str(&std::fs::read_to_string(&wd_json).unwrap()).unwrap();
        let wd_sync: ClockSync = serde_json::from_value(wd_doc["clock_sync"].clone()).unwrap();
        let wd_guest: Vec<Value> = wd_doc["lens_events"]
            .as_array()
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .filter(|e| e["source"].as_str() != Some("host"))
            .collect();
        let wd_full = guesthouse_lens_l0::parse_ring_bytes(&std::fs::read(&wd_bin).unwrap()).unwrap();
        let wd_bracket = HostClockBracket {
            from_wall_ns: wd_sync.guest_start_ns,
            to_wall_ns: wd_sync.guest_end_ns,
            from_mach_ns: None,
            to_mach_ns: None,
        };
        let wd_ep: Vec<(u32, ClockLine)> = wd_full
            .records
            .iter()
            .filter_map(|r| match r.body {
                GpuRingBody::Clock(c) => Some((r.helper_epoch, c)),
                _ => None,
            })
            .collect();
        let wd_model = ClockModel::build_with_epochs(Some(&wd_sync), &wd_ep, wd_bracket);
        let (wd_s, wd_e) = wd_model.command_window_mach_ns().unwrap();
        let cut_mach = wd_s + (wd_e - wd_s) / 2;
        let cut_seq = wd_full
            .records
            .iter()
            .find_map(|r| match r.body {
                GpuRingBody::Clock(c) if c.mach_ns >= cut_mach => Some(r.seq),
                _ => None,
            })
            .expect("wd clock after half");
        let records: Vec<GpuRingRecord> =
            wd_full.records.iter().copied().filter(|r| r.seq >= cut_seq).collect();
        let mut header = wd_full.header;
        header.capacity = wd_full.header.write_seq - cut_seq + 1;
        let wd_half = ParsedGpuRing {
            header,
            records,
            ring_overwritten: cut_seq.saturating_sub(1),
            in_ring_missing: 0,
            missing_seq_ranges: Vec::new(),
            torn_slots: 0,
            truncated_tail_bytes: 0,
        };
        let out_wd = join_gpu(&JoinInput {
            vm_name: "win11",
            clock_sync: Some(&wd_sync),
            host_bracket: wd_bracket,
            guest_events: &wd_guest,
            ring: &wd_half,
            refused_logs: &[],
            deep: true,
        });
        let gf_wd = out_wd
            .events
            .iter()
            .find(|e| e["kind"] == "gpu.frames" && e["pid"] == 2652)
            .expect("wd half gpu.frames");
        assert!(gf_wd["data"]["covered_pct"].as_u64().unwrap() < 95, "{}", gf_wd["data"]);
        let st_wd = gf_wd["data"].get("stretch").expect("wicked-deep last half must produce stretch");
        assert!(st_wd["frames"].as_u64().unwrap() >= 600, "{st_wd}");
        assert_eq!(gf_wd["data"]["bound"], "wait");
        assert!(out_wd.digest_gpu.is_some());
        let fw_wd = out_wd.events.iter().find(|e| e["kind"] == "frame.way").expect("wd frame.way");
        let wd_frames = fw_wd["data"]["frames"].as_array().unwrap();
        let med_wd = wd_frames.iter().find(|f| f["pick"] == "median").unwrap();
        assert!(med_wd.get("stations").is_some(), "wd half median must be traced: {med_wd}");
        // Load frame 140 (2913 ms) fell in the overwritten first half -> `rows_overwritten`.
        let f140 = wd_frames.iter().find(|f| f["frame"] == 140).expect("slow frame 140");
        let reason_140 = f140
            .get("reason")
            .or_else(|| f140.get("stations").and_then(|s| s["handed_to_kosm"].get("reason")))
            .and_then(Value::as_str);
        assert_eq!(reason_140, Some("rows_overwritten"), "{f140}");
    }
}
