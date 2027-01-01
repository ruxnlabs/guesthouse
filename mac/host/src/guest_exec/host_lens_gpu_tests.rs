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
        t: [from_mach + 21 * MS, from_mach + 21 * MS + 300_000, from_mach + 22 * MS, 0, 0],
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

    let mut res = make_exec_result(LensSignal::Quiet, None, sync, vec![]);
    add_host_events_at(
        &mut res,
        &dir.0,
        "Win11",
        from_wall,
        to_wall,
        from_mach,
        to_mach,
        false,
        Some("lens-ask lease table is full"),
    );
    let lens = res.lens.unwrap();
    let pipe = lens.lens_events.iter().find(|e| e["kind"] == PIPELINES_KIND).expect("pipelines event");
    assert_eq!(pipe["data"]["built"], 3);
    assert_eq!(pipe["data"]["wait_ms"], 12.5);
    let ask_st = lens
        .lens_events
        .iter()
        .find(|e| e["kind"] == STATUS_KIND && e["data"]["reason"] == "lens_ask_failed")
        .expect("ask_error must surface in lens.status");
    assert_eq!(ask_st["data"]["detail"], "lens-ask lease table is full");

    // When no new pipelines were built after the activation baseline, no gpu.pipelines event is emitted.
    fs::write(dir.0.join(LENS_EVENTS_FILE), &baseline).unwrap();
    let mut res2 = make_exec_result(LensSignal::Quiet, None, sync, vec![]);
    add_host_events_at(&mut res2, &dir.0, "Win11", from_wall, to_wall, from_mach, to_mach, false, None);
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
