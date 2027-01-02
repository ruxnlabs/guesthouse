// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Integration tests for `host_lens.rs` joining `lens-gpu.bin` and `lens-events.jsonl` into
//! `LensResult` and `LensDigest` within byte budgets.

use super::*;
use guesthouse_guest_exec::lens::{DigestGpu, FrameBound};
use guesthouse_helper_mac::lens_ask::{LensGpuWriter, mach_now_ns};
use guesthouse_lens_capture::{MAX_DIGEST_BYTES, serialized_len};
use guesthouse_lens_join::encode_uleb128_base64;
use guesthouse_lens_l0::{
    CLOCK_FLAG_HAS_COUNTER_OFFSET, ClockLine, KOSM_HOST_LENS_COMMIT, KOSM_HOST_LENS_LIGHT,
    KOSM_HOST_LENS_PART, KOSM_HOST_LENS_PIPE, KOSM_HOST_LENS_PIPE_FAILED, KOSM_HOST_LENS_RENDER,
    KOSM_HOST_LENS_SKIP, KOSM_HOST_LENS_SKIP_PIPELINE, KosmLensRow, LENS_GPU_FILE, LENS_GPU_MAGIC,
    LENS_GPU_RECORD_BYTES, LENS_GPU_VERSION,
};
use std::fs;
use std::path::PathBuf;

const MS: u64 = 1_000_000;
const S: u64 = 1_000_000_000;
const FREQ_24M: u64 = 24_000_000;
const TB_NUMER: u32 = 125;
const TB_DENOM: u32 = 3;

struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("gh-host-lens-gpu-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn mach_ns_to_ticks(ns: u64) -> u64 {
    ((u128::from(ns) * u128::from(TB_DENOM)) / u128::from(TB_NUMER)) as u64
}

fn make_exec_result(
    signal: LensSignal,
    guest_faults: Option<u64>,
    sync: ClockSync,
    guest_events: Vec<Value>,
) -> ExecResult {
    let digest = LensDigest {
        signal,
        run_id: "r-gpu-1".into(),
        primary_id: None,
        exception: None,
        own_frame: None,
        threads: None,
        gpu: None,
        faults: guest_faults,
        frames: None,
        hotspots: vec![],
        vram: None,
        alloc_hotspots: vec![],
        next: None,
    };
    let mut result = ExecResult::exited(0);
    result.duration_ms = 100;
    result.lens = Some(Box::new(LensResult {
        clock_sync: Some(sync),
        lens_digest: Some(digest),
        lens_events: guest_events,
        ..LensResult::default()
    }));
    result
}

fn sample_clock(mach_ns: u64, wall_ns: u64, counter_offset: i64) -> ClockLine {
    ClockLine {
        mach_ns,
        wall_ns,
        counter_offset,
        lost_total: 0,
        helper_pid: 42,
        timebase_numer: TB_NUMER,
        timebase_denom: TB_DENOM,
        depth: KOSM_HOST_LENS_LIGHT,
        flags: CLOCK_FLAG_HAS_COUNTER_OFFSET,
    }
}

#[test]
fn add_host_events_joins_gpu_ring_merges_faults_and_respects_budgets() {
    let dir = TempDir::new("e2e");
    let from_wall = now_ns().saturating_sub(500 * MS);
    let from_mach = mach_now_ns().saturating_sub(500 * MS);
    let guest_counter_start = mach_ns_to_ticks(10 * S);
    let counter_offset = (mach_ns_to_ticks(from_mach) as i64) - (guest_counter_start as i64);

    let sync = ClockSync {
        guest_start_ns: from_wall + 2 * S,
        guest_end_ns: from_wall + 2 * S + 100 * MS,
        qpc_freq: 10_000_000,
        qpc_start: 10_000_000,
        qpc_end: 11_000_000,
        counter_start: Some(guest_counter_start),
        counter_end: Some(guest_counter_start + mach_ns_to_ticks(100 * MS)),
        counter_freq: Some(FREQ_24M),
    };

    // Write real lens-gpu.bin via LensGpuWriter.
    let mut writer = LensGpuWriter::open(&dir.0).unwrap();
    let commit = KosmLensRow {
        kind: KOSM_HOST_LENS_COMMIT,
        pid: 420,
        ctx: 1,
        queue: 0,
        open_serial: 1,
        commit_no: 1,
        t: [from_mach, from_mach + MS, from_mach + 2 * MS, from_mach + 10 * MS, from_mach + 19 * MS],
        what: 1,
        ..KosmLensRow::default()
    };
    let part = KosmLensRow {
        kind: KOSM_HOST_LENS_PART,
        pid: 420,
        ctx: 1,
        queue: 0,
        open_serial: 1,
        commit_no: 1,
        t: [0, 0, from_mach + 2 * MS, from_mach + 2 * MS, from_mach + 11 * MS],
        what: 1,
        ..KosmLensRow::default()
    };
    let skip = KosmLensRow {
        kind: KOSM_HOST_LENS_SKIP,
        pid: 420,
        t: [from_mach + 5 * MS, 0, 0, 0, 0],
        a: 7,
        b: 2,
        what: KOSM_HOST_LENS_SKIP_PIPELINE,
        op: 3,
        ..KosmLensRow::default()
    };
    let failed_pipe = KosmLensRow {
        kind: KOSM_HOST_LENS_PIPE,
        pid: 420,
        t: [from_mach + 3 * MS, from_mach + 4 * MS, from_mach + 6 * MS, 0, 0],
        a: 0x1234,
        b: 7,
        what: KOSM_HOST_LENS_RENDER | KOSM_HOST_LENS_PIPE_FAILED,
        ..KosmLensRow::default()
    };
    writer
        .write_batch(sample_clock(from_mach, from_wall, counter_offset), &[part, commit, skip, failed_pipe])
        .unwrap();
    writer
        .write_batch(sample_clock(from_mach + 100 * MS, from_wall + 100 * MS, counter_offset), &[])
        .unwrap();

    // Write two `kosm_pipeline_refused` lines in lens-events.jsonl: one matches the failed PIPE
    // (same kind & timestamp), the other is for a different kind/time and must stay as `gpu.fault`.
    let matched_ref = guesthouse_lens_l0::format_host_line(
        42,
        "win11",
        1,
        from_wall + 6 * MS,
        FAULT_KIND,
        &json!({
            "space": null,
            "stopped": false,
            "reason": "kosm_pipeline_refused",
            "what": "render",
            "detail": "matched Metal fragment error"
        })
        .to_string(),
    );
    let unmatched_ref = guesthouse_lens_l0::format_host_line(
        42,
        "win11",
        2,
        from_wall + 6 * MS,
        FAULT_KIND,
        &json!({
            "space": null,
            "stopped": false,
            "reason": "kosm_pipeline_refused",
            "what": "compute",
            "detail": "uncorrelated compute refusal"
        })
        .to_string(),
    );
    fs::write(dir.0.join(LENS_EVENTS_FILE), format!("{matched_ref}{unmatched_ref}")).unwrap();

    let guest_ft = json!({
        "id": "g-ft-1",
        "ts_ns": from_wall + 2 * S,
        "source": "guest",
        "kind": "frame.times",
        "pid": 420,
        "data": {
            "pid": 420,
            "from_qpc": sync.qpc_start,
            "first": 1,
            "count": 2,
            "unit_ns": MS,
            "deltas": encode_uleb128_base64(&[20]),
        }
    });
    let mut res = make_exec_result(LensSignal::FrameStall, Some(1), sync, vec![guest_ft]);
    add_host_events(&mut res, &dir.0, "Win11", from_wall, from_mach, false);

    let lens = res.lens.unwrap();
    let digest = lens.lens_digest.unwrap();
    assert!(serialized_len(&digest) <= MAX_DIGEST_BYTES);
    // Signal upgraded from FrameStall -> RenderFault; faults = 1 (guest) + 2 (skip) + 1 (pipe) = 4.
    assert_eq!(digest.signal, LensSignal::RenderFault);
    assert_eq!(digest.faults, Some(4));
    assert_eq!(
        digest.gpu,
        Some(DigestGpu { frame_ms: Some(17.0), busy_pct: Some(85), bound: Some(FrameBound::Gpu) })
    );

    // Unmatched compute refusal stays as `gpu.fault`, matched render refusal was merged into `render.fault`.
    let gpu_faults: Vec<&Value> = lens.lens_events.iter().filter(|e| e["kind"] == FAULT_KIND).collect();
    assert_eq!(gpu_faults.len(), 1);
    assert_eq!(gpu_faults[0]["data"]["what"], "compute");
    let render_faults: Vec<&Value> =
        lens.lens_events.iter().filter(|e| e["kind"] == RENDER_FAULT_KIND).collect();
    assert_eq!(render_faults.len(), 2);
    let pr = render_faults.iter().find(|e| e["data"]["what"] == "pipeline_refused").unwrap();
    assert!(pr["data"]["detail"].as_str().unwrap().contains("matched Metal fragment error"));

    // Host events serialized size stays <= MOST_BYTES (24 KiB).
    let host_evs: Vec<&Value> = lens.lens_events.iter().filter(|e| e["source"] == "host").collect();
    let host_bytes = serde_json::to_vec(&host_evs).unwrap().len();
    assert!(host_bytes <= MOST_BYTES, "host bytes {host_bytes} > {MOST_BYTES}");
}

#[test]
fn render_fault_does_not_downgrade_hang_and_priority_packing_keeps_gpu_events_under_refused_flood() {
    let dir = TempDir::new("priority");
    let from_wall = now_ns().saturating_sub(500 * MS);
    let from_mach = mach_now_ns().saturating_sub(500 * MS);
    let guest_counter_start = mach_ns_to_ticks(10 * S);
    let counter_offset = (mach_ns_to_ticks(from_mach) as i64) - (guest_counter_start as i64);

    let sync = ClockSync {
        guest_start_ns: from_wall,
        guest_end_ns: from_wall + 100 * MS,
        qpc_freq: 10_000_000,
        qpc_start: 10_000_000,
        qpc_end: 11_000_000,
        counter_start: Some(guest_counter_start),
        counter_end: Some(guest_counter_start + mach_ns_to_ticks(100 * MS)),
        counter_freq: Some(FREQ_24M),
    };

    let mut writer = LensGpuWriter::open(&dir.0).unwrap();
    let commit = KosmLensRow {
        kind: KOSM_HOST_LENS_COMMIT,
        pid: 50,
        ctx: 1,
        queue: 0,
        open_serial: 1,
        commit_no: 1,
        t: [from_mach, from_mach, from_mach, from_mach + MS, from_mach + 19 * MS],
        a: 3, // Metal error
        ..KosmLensRow::default()
    };
    writer.write_batch(sample_clock(from_mach, from_wall, counter_offset), &[commit]).unwrap();

    // Flood lens-events.jsonl with 64 unique huge refused-pipeline lines (> 40 KiB total).
    let mut lines = String::new();
    for i in 0..64u64 {
        let detail = format!("refused pipeline #{i}: {}", "x".repeat(600));
        lines.push_str(&guesthouse_lens_l0::format_host_line(
            42,
            "win11",
            i + 1,
            from_wall + MS,
            FAULT_KIND,
            &json!({"space":null,"stopped":false,"reason":"kosm_pipeline_refused","what":"mesh","detail":detail}).to_string(),
        ));
    }
    fs::write(dir.0.join(LENS_EVENTS_FILE), lines).unwrap();

    let guest_ft = json!({
        "id": "g-ft-1",
        "ts_ns": from_wall,
        "source": "guest",
        "kind": "frame.times",
        "pid": 50,
        "data": {
            "pid": 50,
            "from_qpc": sync.qpc_start,
            "first": 1,
            "count": 2,
            "unit_ns": MS,
            "deltas": encode_uleb128_base64(&[20]),
        }
    });
    let mut res = make_exec_result(LensSignal::Hang, None, sync, vec![guest_ft]);
    add_host_events(&mut res, &dir.0, "Win11", from_wall, from_mach, false);

    let lens = res.lens.unwrap();
    let digest = lens.lens_digest.unwrap();
    assert_eq!(digest.signal, LensSignal::Hang, "render.fault must not override Hang");
    assert_eq!(digest.faults, Some(1));
    assert!(lens.lens_events.iter().any(|e| e["kind"] == RENDER_FAULT_KIND));
    assert!(lens.lens_events.iter().any(|e| e["kind"] == GPU_FRAMES_KIND));
    let host_evs: Vec<&Value> = lens.lens_events.iter().filter(|e| e["source"] == "host").collect();
    assert!(serde_json::to_vec(&host_evs).unwrap().len() <= MOST_BYTES);
    assert!(lens.lens_events_dropped.unwrap_or(0) > 0);
}

#[test]
fn wrong_version_and_cut_off_gpu_ring_files_degrade_safely() {
    let dir = TempDir::new("corrupt");
    let from_wall = now_ns().saturating_sub(200 * MS);
    let from_mach = mach_now_ns().saturating_sub(200 * MS);
    let sync = ClockSync {
        guest_start_ns: from_wall,
        guest_end_ns: from_wall + 50 * MS,
        qpc_freq: 10_000_000,
        qpc_start: 1,
        qpc_end: 500_001,
        ..ClockSync::default()
    };

    // 1. Wrong version header -> emits lens.status(gpu_ring_version_mismatch), never panics.
    let mut bad_hdr = [0u8; LENS_GPU_RECORD_BYTES];
    bad_hdr[0..8].copy_from_slice(&LENS_GPU_MAGIC);
    bad_hdr[8..12].copy_from_slice(&(LENS_GPU_VERSION + 7).to_le_bytes());
    fs::write(dir.0.join(LENS_GPU_FILE), bad_hdr).unwrap();

    let mut res = make_exec_result(LensSignal::Quiet, None, sync, vec![]);
    add_host_events(&mut res, &dir.0, "Win11", from_wall, from_mach, false);
    let lens = res.lens.unwrap();
    let st = lens.lens_events.iter().find(|e| e["kind"] == STATUS_KIND).expect("version status");
    assert_eq!(st["data"]["reason"], "gpu_ring_version_mismatch");
    assert_eq!(st["data"]["found_version"], LENS_GPU_VERSION + 7);

    // 2. Cut-off header (< 128 bytes) -> ignored cleanly with no crash and no fabricated GPU data.
    fs::write(dir.0.join(LENS_GPU_FILE), &bad_hdr[..40]).unwrap();
    let mut res2 = make_exec_result(LensSignal::Quiet, None, sync, vec![]);
    add_host_events(&mut res2, &dir.0, "Win11", from_wall, from_mach, false);
    assert_eq!(res2.lens.unwrap().lens_digest.unwrap().gpu, None);

    // 3. Valid ring cut off halfway through the last slot -> valid records kept, half slot rejected.
    let _ = fs::remove_file(dir.0.join(LENS_GPU_FILE));
    let mut writer = LensGpuWriter::open(&dir.0).unwrap();
    let commit = KosmLensRow {
        kind: KOSM_HOST_LENS_COMMIT,
        pid: 7,
        ctx: 1,
        queue: 0,
        open_serial: 1,
        commit_no: 1,
        t: [from_mach, from_mach, from_mach, from_mach + MS, from_mach + 26 * MS],
        ..KosmLensRow::default()
    };
    writer.write_batch(sample_clock(from_mach, from_wall, 0), &[commit]).unwrap();
    drop(writer);
    let mut raw = fs::read(dir.0.join(LENS_GPU_FILE)).unwrap();
    raw.extend_from_slice(&[0x55u8; 64]); // append half a record
    fs::write(dir.0.join(LENS_GPU_FILE), &raw).unwrap();

    let mut res3 = make_exec_result(LensSignal::Quiet, None, sync, vec![]);
    add_host_events(&mut res3, &dir.0, "Win11", from_wall, from_mach, false);
    let lens3 = res3.lens.unwrap();
    // Without a guest PID, `gpu.frames` reports machine-wide activity and leaves `digest.gpu` None.
    assert_eq!(lens3.lens_digest.unwrap().gpu, None);
    let gf3 = lens3.lens_events.iter().find(|e| e["kind"] == GPU_FRAMES_KIND).expect("machine gpu.frames");
    assert_eq!(gf3["data"]["scope"], "machine");
    assert!(gf3["data"]["busy_pct"].as_u64().is_some());
}

#[test]
fn deep_mode_strips_raw_guest_frame_way_rows_once_host_frame_way_is_produced() {
    use guesthouse_lens_l0::{KOSM_HOST_LENS_DEEP, KOSM_HOST_LENS_PASS};

    let dir = TempDir::new("deep-strip");
    let from_wall = now_ns().saturating_sub(500 * MS);
    let from_mach = mach_now_ns().saturating_sub(500 * MS);
    let guest_counter_start = mach_ns_to_ticks(10 * S);
    let counter_offset = (mach_ns_to_ticks(from_mach) as i64) - (guest_counter_start as i64);

    let sync = ClockSync {
        guest_start_ns: from_wall,
        guest_end_ns: from_wall + 100 * MS,
        qpc_freq: 10_000_000,
        qpc_start: 10_000_000,
        qpc_end: 11_000_000,
        counter_start: Some(guest_counter_start),
        counter_end: Some(guest_counter_start + mach_ns_to_ticks(100 * MS)),
        counter_freq: Some(FREQ_24M),
    };

    let mut writer = LensGpuWriter::open(&dir.0).unwrap();
    let mut clock = sample_clock(from_mach, from_wall, counter_offset);
    clock.depth = KOSM_HOST_LENS_DEEP;
    let commit = KosmLensRow {
        kind: KOSM_HOST_LENS_COMMIT,
        pid: 420,
        ctx: 8,
        queue: 0,
        open_serial: 20,
        commit_no: 5,
        t: [
            from_mach + 19 * MS,
            from_mach + 20 * MS,
            from_mach + 20 * MS + 100_000,
            from_mach + 21 * MS,
            from_mach + 22 * MS,
        ],
        ..KosmLensRow::default()
    };
    let pass = KosmLensRow {
        kind: KOSM_HOST_LENS_PASS,
        pid: 420,
        t: [from_mach + 10 * MS, from_mach + 12 * MS, from_mach + 15 * MS, 0, 0],
        a: 0x1234_5678,
        b: (1280u64 << 48) | (720u64 << 32) | 10,
        what: KOSM_HOST_LENS_RENDER,
        ..KosmLensRow::default()
    };
    writer.write_batch(clock, &[commit, pass]).unwrap();

    let guest_events = vec![
        json!({
            "id": "g-ft-1",
            "source": "guest",
            "kind": "frame.times",
            "pid": 420,
            "data": {
                "pid": 420,
                "from_qpc": sync.qpc_start,
                "first": 1,
                "count": 2,
                "unit_ns": MS,
                "deltas": encode_uleb128_base64(&[20]),
            }
        }),
        json!({
            "id": "g-fw-raw",
            "source": "guest",
            "kind": "frame.way",
            "data": { "rows": [[420, 2, sync.qpc_start + 200_000, sync.qpc_start + 201_000, 8, 0, 20, 5]] }
        }),
        json!({
            "id": "g-fr-raw",
            "source": "guest",
            "kind": "frame.read",
            "data": { "rows": [[8, 20, 0, 5, 1, 16, 0, 99]] }
        }),
    ];
    let mut res = make_exec_result(LensSignal::RenderFault, Some(2), sync, guest_events);
    add_host_events(&mut res, &dir.0, "Win11", from_wall, from_mach, true);

    let lens = res.lens.unwrap();
    // Raw guest `frame.way` and `frame.read` must be gone, replaced by host `frame.way` + `gpu.passes`.
    assert!(!lens.lens_events.iter().any(|e| e["kind"] == FRAME_WAY_KIND && e["source"] == "guest"));
    assert!(!lens.lens_events.iter().any(|e| e["kind"] == FRAME_READ_KIND && e["source"] == "guest"));
    assert!(lens.lens_events.iter().any(|e| e["kind"] == FRAME_WAY_KIND && e["source"] == "host"));
    assert!(lens.lens_events.iter().any(|e| e["kind"] == GPU_PASSES_KIND && e["source"] == "host"));
    // Guest RenderFault signal and fault count stay intact when host adds 0 faults.
    let dig = lens.lens_digest.unwrap();
    assert_eq!(dig.signal, LensSignal::RenderFault);
    assert_eq!(dig.faults, Some(2));
}

#[test]
fn activation_baseline_pipelines_subtract_cleanly_and_ask_error_surfaces_in_status() {
    let dir = TempDir::new("baseline-and-ask-err");
    let from_wall = now_ns().saturating_sub(500 * MS);
    let to_wall = from_wall + 100 * MS;
    let from_mach = mach_now_ns().saturating_sub(500 * MS);
    let to_mach = from_mach + 100 * MS;
    let sync = ClockSync {
        guest_start_ns: from_wall,
        guest_end_ns: to_wall,
        qpc_freq: 10_000_000,
        qpc_start: 1,
        qpc_end: 1_000_001,
        ..ClockSync::default()
    };

    // Baseline gpu.pipelines written 5 ms before command start (activation baseline): built=500.
    // End-of-command flush inside command window: built=503 -> delta must be 3, NOT 503.
    let baseline = guesthouse_lens_l0::format_host_line(
        7,
        "win11",
        1,
        from_wall - 5 * MS,
        PIPELINES_KIND,
        &json!({ "built": 500, "queued": 500, "wait_ms": 100.0, "wait_max_ms": 40.0 }).to_string(),
    );
    let during = guesthouse_lens_l0::format_host_line(
        7,
        "win11",
        2,
        from_wall + 80 * MS,
        PIPELINES_KIND,
        &json!({ "built": 503, "queued": 503, "wait_ms": 112.5, "wait_max_ms": 40.0 }).to_string(),
    );
    fs::write(dir.0.join(LENS_EVENTS_FILE), format!("{baseline}{during}")).unwrap();

    // 1. Acknowledged start: baseline pipelines at from_wall - 5 ms subtract cleanly (503 - 500 = 3).
    let acked = HostHandshake {
        has_ask_file: true,
        always_on: false,
        start_wait: Some(HandshakeWait::Acknowledged),
        end_wait: Some(HandshakeWait::Acknowledged),
        ..HostHandshake::default()
    };
    let mut res = make_exec_result(LensSignal::Quiet, None, sync, vec![]);
    add_host_events_at(&mut res, &dir.0, "Win11", from_wall, to_wall, from_mach, to_mach, false, &acked);
    let lens = res.lens.unwrap();
    let pipe = lens.lens_events.iter().find(|e| e["kind"] == PIPELINES_KIND).expect("pipelines event");
    assert_eq!(pipe["data"]["built"], 3);
    assert_eq!(pipe["data"]["wait_ms"], 12.5);

    // 2. Ask failure -> surfaces in lens.status with baseline=not_known and suppresses pipelines.
    let failed_ask = HostHandshake {
        has_ask_file: true,
        ask_error: Some("lens-ask lease table is full".to_owned()),
        ..HostHandshake::default()
    };
    let mut res_err = make_exec_result(LensSignal::Quiet, None, sync, vec![]);
    add_host_events_at(
        &mut res_err,
        &dir.0,
        "Win11",
        from_wall,
        to_wall,
        from_mach,
        to_mach,
        false,
        &failed_ask,
    );
    let lens_err = res_err.lens.unwrap();
    assert!(
        !lens_err.lens_events.iter().any(|e| e["kind"] == PIPELINES_KIND),
        "unacknowledged start must not report machine pipeline counts as the command's"
    );
    let ask_st = lens_err
        .lens_events
        .iter()
        .find(|e| e["kind"] == STATUS_KIND && e["data"]["reason"] == "lens_ask_failed")
        .expect("ask_error must surface in lens.status");
    assert_eq!(ask_st["data"]["detail"], "lens-ask lease table is full");
    assert_eq!(ask_st["data"]["baseline"], "not_known");
    assert_eq!(ask_st["data"]["complete"], false);

    // 3. When no new pipelines were built after the activation baseline, no gpu.pipelines event is emitted.
    fs::write(dir.0.join(LENS_EVENTS_FILE), &baseline).unwrap();
    let mut res2 = make_exec_result(LensSignal::Quiet, None, sync, vec![]);
    add_host_events_at(&mut res2, &dir.0, "Win11", from_wall, to_wall, from_mach, to_mach, false, &acked);
    let lens2 = res2.lens.unwrap();
    assert!(!lens2.lens_events.iter().any(|e| e["kind"] == PIPELINES_KIND));
}

#[test]
fn backwards_host_wall_clock_does_not_panic_in_command_time_clamp() {
    let sync = ClockSync {
        guest_start_ns: 20_000,
        guest_end_ns: 25_000,
        qpc_freq: 10_000_000,
        qpc_start: 1,
        qpc_end: 50,
        ..ClockSync::default()
    };
    let time = CommandTime { from_ns: 20_000, to_ns: 10_000 };
    let clamped = time.until_the_commands_end(Some(&sync), Some(0));
    assert_eq!(clamped.from_ns, 20_000);
    assert_eq!(clamped.to_ns, 20_000);
}

#[test]
fn guest_gpu_verdict_is_cleared_and_digest_and_guest_budgets_are_enforced_without_host_events() {
    use guesthouse_guest_exec::lens::{DigestGpu, FrameBound};
    use guesthouse_lens_capture::{MAX_DIGEST_BYTES, serialized_len};

    let dir = TempDir::new("guest-budgets-empty-host");
    let from_wall = now_ns().saturating_sub(500 * MS);
    let to_wall = from_wall + 100 * MS;
    let from_mach = mach_now_ns().saturating_sub(500 * MS);
    let to_mach = from_mach + 100 * MS;
    let sync = ClockSync {
        guest_start_ns: from_wall,
        guest_end_ns: to_wall,
        qpc_freq: 10_000_000,
        qpc_start: 1,
        qpc_end: 1_000_001,
        ..ClockSync::default()
    };

    // 1. case-badbudget + forged guest digest.gpu + host-ID collision: even with NO host files in
    // `dir`, `mark_guest_events` clears guest-supplied `digest.gpu`, prefixes `h555-rf-1`, and
    // `add_host_events_at` enforces <= 600 B digest and <= 4096 B per event!
    let mut res = make_exec_result(
        LensSignal::Quiet,
        None,
        sync,
        vec![json!({
            "id": "h555-rf-1",
            "source": "guest",
            "kind": "unusual",
            "data": { "text": "s".repeat(4500) }
        })],
    );
    {
        let dig = res.lens.as_mut().unwrap().lens_digest.as_mut().unwrap();
        dig.run_id = "x".repeat(620);
        dig.gpu = Some(DigestGpu { frame_ms: Some(17.0), busy_pct: Some(100), bound: Some(FrameBound::Gpu) });
    }
    crate::guest_exec::mark_guest_events(&mut res, "Win11");
    add_host_events_at(
        &mut res,
        &dir.0,
        "Win11",
        from_wall,
        to_wall,
        from_mach,
        to_mach,
        false,
        &HostHandshake::default(),
    );

    let lens = res.lens.unwrap();
    let dig = lens.lens_digest.unwrap();
    assert_eq!(dig.gpu, None, "guest-supplied digest.gpu must be cleared");
    assert!(serialized_len(&dig) <= MAX_DIGEST_BYTES, "digest exceeded 600 B");
    assert_eq!(lens.lens_events[0]["id"], "g-h555-rf-1");
    assert!(serde_json::to_vec(&lens.lens_events[0]).unwrap().len() <= MOST_ROW_BYTES);

    // 2. case-limits: 14 separate 3,892-byte guest events (~54.5 KiB > 48 KiB) must be packed to
    // <= 48 KiB even when the host produces zero events.
    let many_guest: Vec<Value> = (0..14)
        .map(|i| {
            json!({
                "id": format!("g-big-{i}"),
                "source": "guest",
                "kind": "unusual",
                "data": { "text": "a".repeat(3800) }
            })
        })
        .collect();
    let mut res2 = make_exec_result(LensSignal::Quiet, None, sync, many_guest);
    crate::guest_exec::mark_guest_events(&mut res2, "Win11");
    add_host_events_at(
        &mut res2,
        &dir.0,
        "Win11",
        from_wall,
        to_wall,
        from_mach,
        to_mach,
        false,
        &HostHandshake::default(),
    );

    let lens2 = res2.lens.unwrap();
    let total_bytes = serde_json::to_vec(&lens2.lens_events).unwrap().len();
    assert!(total_bytes <= GUEST_MOST_BYTES, "guest events exceeded 48 KiB: {total_bytes}");
    assert!(lens2.lens_events_dropped.unwrap_or(0) > 0);
}

#[test]
fn truncated_frame_way_recomputes_traced_and_unkept_pids_preserve_raw_guest_rows() {
    use guesthouse_lens_l0::KOSM_HOST_LENS_DEEP;

    // 1. case-longway: an oversized host `frame.way` event (> 4096 B) has entries popped by
    // `pack_host_events`; `data.traced` MUST be recomputed to match `data.frames.len()`!
    let huge_frames: Vec<Value> = (1..=6)
        .map(|i| {
            json!({
                "frame": 1_000_000_000_000u64 + i,
                "pick": if i == 1 { "median" } else { "slowest" },
                "frame_ms": 16.67,
                "stations": {
                    "game": { "start_ms": 0.0, "dur_ms": 16.67, "extra": "z".repeat(550) },
                    "present": { "start_ms": 16.67, "dur_ms": 0.1 }
                }
            })
        })
        .collect();
    let oversized_way = json!({
        "id": "h77-fw-1",
        "ts_ns": 1_000,
        "source": "host",
        "vm": "Win11",
        "kind": FRAME_WAY_KIND,
        "pid": 10,
        "data": { "pid": 10, "traced": 6, "frames": huge_frames }
    });
    assert!(serde_json::to_vec(&oversized_way).unwrap().len() > MOST_ROW_BYTES);
    let (packed, _) = pack_host_events(vec![oversized_way], MOST_ROW_BYTES, MOST_BYTES);
    assert_eq!(packed.len(), 1);
    let surviving_frames = packed[0]["data"]["frames"].as_array().unwrap().len();
    assert!(surviving_frames < 6);
    assert_eq!(packed[0]["data"]["traced"].as_u64(), Some(surviving_frames as u64));

    // 2. case-eight: 8 presenting PIDs each with full deep `frame.way` summaries exceed 24 KiB;
    // host drops some `frame.way` events to stay <= 24 KiB, and raw guest `frame.way` rows MUST
    // only be removed for PIDs whose host summary survived!
    let dir = TempDir::new("eight-pids-way-budget");
    let from_wall = now_ns().saturating_sub(500 * MS);
    let to_wall = from_wall + 500 * MS;
    let from_mach = mach_now_ns().saturating_sub(500 * MS);
    let to_mach = from_mach + 500 * MS;
    let guest_counter_start = mach_ns_to_ticks(10 * S);
    let counter_offset = (mach_ns_to_ticks(from_mach) as i64) - (guest_counter_start as i64);
    let sync = ClockSync {
        guest_start_ns: from_wall,
        guest_end_ns: to_wall,
        qpc_freq: 10_000_000,
        qpc_start: 10_000_000,
        qpc_end: 15_000_000,
        counter_start: Some(guest_counter_start),
        counter_end: Some(guest_counter_start + mach_ns_to_ticks(500 * MS)),
        counter_freq: Some(FREQ_24M),
    };

    let mut writer = LensGpuWriter::open(&dir.0).unwrap();
    let mut clock = sample_clock(from_mach, from_wall, counter_offset);
    clock.depth = KOSM_HOST_LENS_DEEP;
    let mut rows = Vec::new();
    let mut guest_events = Vec::new();
    for p_idx in 0..10u32 {
        let pid = 100 + p_idx;
        let deltas = [10u64, 11, 12, 13, 14, 15, 16];
        guest_events.push(json!({
            "id": format!("g-ft-{pid}"),
            "source": "guest",
            "kind": "frame.times",
            "pid": pid,
            "data": {
                "pid": pid,
                "from_qpc": sync.qpc_start,
                "first": 1,
                "count": deltas.len() + 1,
                "unit_ns": MS,
                "deltas": encode_uleb128_base64(&deltas),
            }
        }));
        let mut way_rows = Vec::new();
        let mut cum = 0u64;
        for (idx, &d) in deltas.iter().enumerate() {
            cum += d;
            let fno = (idx + 2) as u64;
            let ps_qpc = sync.qpc_start + cum * 10_000;
            let ps_mach = from_mach + cum * MS;
            way_rows.push(json!([pid, fno, ps_qpc, ps_qpc + 1_000, p_idx + 1, 0, 1, fno]));
            rows.push(KosmLensRow {
                kind: KOSM_HOST_LENS_COMMIT,
                pid,
                ctx: (p_idx + 1) as u16,
                queue: 0,
                open_serial: 1,
                commit_no: fno,
                t: [ps_mach - 100_000, ps_mach, ps_mach + 100_000, ps_mach + 200_000, ps_mach + 800_000],
                ..KosmLensRow::default()
            });
        }
        guest_events.push(json!({
            "id": format!("g-fw-{pid}"),
            "source": "guest",
            "kind": FRAME_WAY_KIND,
            "pid": pid,
            "data": { "rows": way_rows }
        }));
    }
    writer.write_batch(clock, &rows).unwrap();

    let mut res = make_exec_result(LensSignal::Quiet, None, sync, guest_events);
    add_host_events_at(
        &mut res,
        &dir.0,
        "Win11",
        from_wall,
        to_wall,
        from_mach,
        to_mach,
        true,
        &HostHandshake::default(),
    );
    let lens = res.lens.unwrap();
    let host_way_pids: HashSet<u64> = lens
        .lens_events
        .iter()
        .filter(|e| e["source"] == "host" && e["kind"] == FRAME_WAY_KIND)
        .filter_map(|e| e["pid"].as_u64())
        .collect();
    let guest_way_pids: HashSet<u64> = lens
        .lens_events
        .iter()
        .filter(|e| e["source"] == "guest" && e["kind"] == FRAME_WAY_KIND)
        .filter_map(|e| e["data"]["rows"].as_array()?.first()?.as_array()?.first()?.as_u64())
        .collect();
    assert!(
        !host_way_pids.is_empty() && host_way_pids.len() < 10,
        "expected host budget eviction: {host_way_pids:?}"
    );
    assert!(!guest_way_pids.is_empty(), "evicted PIDs must keep their raw guest frame.way rows");
    assert!(
        host_way_pids.is_disjoint(&guest_way_pids),
        "kept host PIDs ({host_way_pids:?}) must not overlap surviving raw guest PIDs ({guest_way_pids:?})"
    );
    assert_eq!(
        host_way_pids.len() + guest_way_pids.len(),
        10,
        "every PID must have either host or raw guest way"
    );
}

#[test]
fn unacknowledged_start_suppresses_machine_baselines_and_propagates_both_handshake_waits() {
    let dir = TempDir::new("unacked-handshake");
    let from_wall = now_ns().saturating_sub(500 * MS);
    let to_wall = from_wall + 250 * MS;
    let from_mach = mach_now_ns().saturating_sub(500 * MS);
    let to_mach = from_mach + 250 * MS;
    let guest_counter_start = mach_ns_to_ticks(10 * S);
    let counter_offset = (mach_ns_to_ticks(from_mach) as i64) - (guest_counter_start as i64);
    let sync = ClockSync {
        guest_start_ns: from_wall,
        guest_end_ns: to_wall,
        qpc_freq: 10_000_000,
        qpc_start: 10_000_000,
        qpc_end: 12_500_000,
        counter_start: Some(guest_counter_start),
        counter_end: Some(guest_counter_start + mach_ns_to_ticks(250 * MS)),
        counter_freq: Some(FREQ_24M),
    };

    // Reproduce `nometallong`: helper woke 100 ms into the command and logged lifetime built=500,
    // then built=503, plus a stale context-lost fault and a present rollup inside the command window.
    let late_base = guesthouse_lens_l0::format_host_line(
        7,
        "win11",
        1,
        from_wall + 100 * MS,
        PIPELINES_KIND,
        &json!({ "built": 500, "queued": 500 }).to_string(),
    );
    let late_end = guesthouse_lens_l0::format_host_line(
        7,
        "win11",
        2,
        from_wall + 220 * MS,
        PIPELINES_KIND,
        &json!({ "built": 503, "queued": 503 }).to_string(),
    );
    let stale_fault = guesthouse_lens_l0::format_host_line(
        7,
        "win11",
        3,
        from_wall + 105 * MS,
        FAULT_KIND,
        &json!({ "reason": "guest_context_lost", "stopped": true }).to_string(),
    );
    let late_present = guesthouse_lens_l0::format_host_line(
        7,
        "win11",
        4,
        from_wall + 200 * MS,
        PRESENT_KIND,
        &json!({ "layer": "rollup", "count": 14, "spikes": 0, "max_ms": 16.0 }).to_string(),
    );
    fs::write(dir.0.join(LENS_EVENTS_FILE), format!("{late_base}{late_end}{stale_fault}{late_present}"))
        .unwrap();

    // 1. No Kosmodrom drainer (on-demand, start=Skipped, end=Skipped): MUST NOT report 503 builds
    // or stale faults, and MUST surface both handshake waits + baseline=not_known in lens.status.
    let nometal = HostHandshake {
        has_ask_file: true,
        always_on: false,
        start_wait: Some(HandshakeWait::Skipped),
        end_wait: Some(HandshakeWait::Skipped),
        ..HostHandshake::default()
    };
    let mut res = make_exec_result(LensSignal::Quiet, None, sync, vec![]);
    add_host_events_at(&mut res, &dir.0, "Win11", from_wall, to_wall, from_mach, to_mach, false, &nometal);
    let lens = res.lens.unwrap();
    assert!(!lens.lens_events.iter().any(|e| e["kind"] == PIPELINES_KIND));
    assert!(!lens.lens_events.iter().any(|e| e["kind"] == FAULT_KIND));
    assert!(!lens.lens_events.iter().any(|e| e["kind"] == PRESENT_KIND));
    assert_eq!(lens.lens_digest.unwrap().signal, LensSignal::Quiet);
    let st = lens
        .lens_events
        .iter()
        .find(|e| e["kind"] == STATUS_KIND && e["data"]["reason"] == "start_not_acknowledged")
        .expect("start_not_acknowledged status");
    assert_eq!(st["data"]["start_handshake"], "skipped");
    assert_eq!(st["data"]["end_handshake"], "skipped");
    assert_eq!(st["data"]["baseline"], "not_known");
    assert_eq!(st["data"]["complete"], false);

    // 2. Activation timeout + end flush incomplete with a full GPU ring: suppresses unbaselined
    // logs, withholds bound & digest.gpu, and surfaces both waits in lens.status & gpu.frames.
    let mut writer = LensGpuWriter::open(&dir.0).unwrap();
    let commit = KosmLensRow {
        kind: KOSM_HOST_LENS_COMMIT,
        pid: 420,
        ctx: 1,
        queue: 0,
        open_serial: 1,
        commit_no: 1,
        t: [from_mach, from_mach + MS, from_mach + 2 * MS, from_mach, from_mach + 250 * MS],
        ..KosmLensRow::default()
    };
    writer.write_batch(sample_clock(from_mach, from_wall, counter_offset), &[commit]).unwrap();
    writer.write_batch(sample_clock(to_mach, to_wall, counter_offset), &[]).unwrap();

    let guest_ft = json!({
        "id": "g-ft-1",
        "source": "guest",
        "kind": "frame.times",
        "pid": 420,
        "data": {
            "pid": 420,
            "from_qpc": sync.qpc_start,
            "first": 1,
            "count": 2,
            "unit_ns": MS,
            "deltas": encode_uleb128_base64(&[250]),
        }
    });
    let inc = HostHandshake {
        has_ask_file: true,
        always_on: false,
        start_wait: Some(HandshakeWait::TimedOut),
        end_wait: Some(HandshakeWait::Incomplete),
        ..HostHandshake::default()
    };
    let mut res2 = make_exec_result(LensSignal::Quiet, None, sync, vec![guest_ft]);
    add_host_events_at(&mut res2, &dir.0, "Win11", from_wall, to_wall, from_mach, to_mach, false, &inc);
    let lens2 = res2.lens.unwrap();
    assert_eq!(lens2.lens_digest.unwrap().gpu, None);
    let gf = lens2.lens_events.iter().find(|e| e["kind"] == GPU_FRAMES_KIND).expect("gpu.frames");
    assert!(gf["data"].get("bound").is_none());
    assert_eq!(gf["data"]["incomplete_reason"], "end_flush_incomplete");
    assert_eq!(gf["data"]["handshake"]["start"], "timed_out");
    assert_eq!(gf["data"]["handshake"]["end"], "incomplete");
    let st2 = lens2
        .lens_events
        .iter()
        .find(|e| e["kind"] == STATUS_KIND && e["data"]["reason"] == "end_flush_incomplete")
        .expect("end_flush_incomplete status");
    assert_eq!(st2["data"]["start_handshake"], "timed_out");
    assert_eq!(st2["data"]["end_handshake"], "incomplete");
    assert_eq!(st2["data"]["baseline"], "not_known");
    assert_eq!(st2["data"]["complete"], false);
}
