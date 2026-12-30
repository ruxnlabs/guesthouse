use super::*;
use guesthouse_guest_exec::LensSignal;
use guesthouse_lens_capture::{
    CpuSample, FrameCorrelator, FrameWindow, MAX_DIGEST_BYTES, MAX_LENS_EVENTS_BYTES, VramTracker,
};

fn hang() -> HangReport {
    HangReport {
        event_id: make_event_id(),
        ts_ns: 500,
        threads: 6,
        own_frame: Some("game.exe!Lock".into()),
        pid: Some(9),
        proc_name: Some("game.exe".into()),
        event_data: json!({ "trigger": "cpu_zero_stall", "threads": 6 }),
    }
}

/// The result of a command that ended like this, with nothing but this to say of it.
fn finalized(error: Option<ExecError>, hang: Option<&HangReport>, missing: Missing) -> LensResult {
    let mut result = ExecResultPayload { error, ..Default::default() };
    let (sync, frames, drops) =
        (ClockSync::default(), FrameProfileReport::default(), EtwDropStats::default());
    finalize_result("r1", "win11", 33.3, sync, &frames, None, hang, None, drops, missing, &mut result);
    *result.lens.unwrap()
}

#[test]
fn only_a_command_that_ran_out_of_time_hung() {
    let hang = hang();
    let timeout = finalized(Some(ExecError::Timeout), Some(&hang), Missing::default()).lens_digest.unwrap();
    assert_eq!((timeout.signal, timeout.threads), (LensSignal::Hang, Some(6)));
    let cancelled = finalized(Some(ExecError::Cancelled), Some(&hang), Missing::default());
    // The stacks are still there for whoever looks.
    assert!(cancelled.lens_events.iter().any(|event| event["kind"] == "hang.stacks"));
    let digest = cancelled.lens_digest.unwrap();
    assert_eq!((digest.signal, digest.threads, digest.primary_id), (LensSignal::Quiet, None, None));
}

#[test]
fn a_timeout_without_stacks_does_not_point_to_any() {
    let digest = finalized(Some(ExecError::Timeout), None, Missing::default()).lens_digest.unwrap();
    assert_eq!((digest.signal, digest.next), (LensSignal::Hang, None));
    let digest = finalized(Some(ExecError::Timeout), None, Missing { notes: &["why"], is_blind: false })
        .lens_digest
        .unwrap();
    assert_eq!(digest.next.as_deref(), Some("inspect lens.status"));
}

#[test]
fn a_run_that_was_not_captured_is_not_called_quiet() {
    let blind = Missing { notes: &["why"], is_blind: true };
    let digest = finalized(None, None, blind).lens_digest.unwrap();
    assert_eq!(digest.signal, LensSignal::Unknown);
    assert_eq!(digest.next.as_deref(), Some("inspect lens.status"));
    // What is known all the same is still said.
    assert_eq!(
        finalized(Some(ExecError::Timeout), None, blind).lens_digest.unwrap().signal,
        LensSignal::Hang
    );
    // Names that are missing don't make a quiet run any less so.
    let nameless = Missing { notes: &["why"], is_blind: false };
    assert_eq!(finalized(None, None, nameless).lens_digest.unwrap().signal, LensSignal::Quiet);
}

fn is_canonical_guest_event_id(id: &str) -> bool {
    let Some(rest) = id.strip_prefix('g') else { return false };
    let Some((pid, seq)) = rest.split_once('-') else { return false };
    !pid.is_empty()
        && pid.bytes().all(|b| b.is_ascii_digit())
        && !seq.is_empty()
        && seq.bytes().all(|b| b.is_ascii_digit())
}

#[test]
fn the_finalizer_keeps_to_its_schema_and_budgets() {
    // Finalizer packs crash + hang + frames + VRAM within strict digest and event budgets.
    let mut corr = FrameCorrelator::new(33.3);
    corr.add_frame(FrameWindow { frame_id: 1, start_ns: 0, end_ns: 50_000_000 });
    corr.add_sample(CpuSample {
        ts_ns: 10_000_000,
        pid: 9,
        tid: 1,
        weight_ms: 1.0,
        frame: "game.exe!Tick".into(),
    });
    let frame_report = corr.analyze();
    let mut vram = VramTracker::new(Some(256 << 20));
    vram.on_alloc(9, 1, 128 << 20, 100, "game.exe!CreateTex".into());
    let vram_summary = vram.summary();
    let hang = HangReport {
        event_id: make_event_id(),
        ts_ns: 500,
        threads: 6,
        own_frame: Some("game.exe!Lock".into()),
        pid: Some(9),
        proc_name: Some("game.exe".into()),
        event_data: json!({ "trigger": "pre_timeout", "threads": 6 }),
    };
    let crash = CrashReport {
        event_id: make_event_id(),
        ts_ns: 600,
        exception: "0xC0000005 (ACCESS_VIOLATION)".into(),
        own_frame: Some("game.exe!CrashHere".into()),
        pid: Some(9),
        proc_name: Some("game.exe".into()),
        event_data: build_crash_event_data(
            0xC000_0005,
            "0xC0000005 (ACCESS_VIOLATION)",
            &format_exception_hex(0xC000_0005),
            Some(r"C:\Users\u\AppData\Local\CrashDumps\game.exe.9.dmp"),
            Some("game.exe!CrashHere"),
            &["game.exe!CrashHere".into()],
        ),
    };
    let mut res = ExecResultPayload {
        exit_code: Some(0xC000_0005),
        error: Some(ExecError::Timeout),
        ..Default::default()
    };
    finalize_result(
        "r1",
        "win11",
        33.3,
        ClockSync {
            guest_start_ns: 10,
            guest_end_ns: 20,
            qpc_freq: 10_000_000,
            qpc_start: 100,
            qpc_end: 200,
        },
        &frame_report,
        Some(&vram_summary),
        Some(&hang),
        Some(&crash),
        EtwDropStats { etw_events_lost: 2, etw_buffers_lost: 1, raw_cap_drops: 3 },
        Missing::default(),
        &mut res,
    );
    let res = res.lens.unwrap();
    let digest = res.lens_digest.as_ref().unwrap();
    assert_eq!(digest.signal, LensSignal::Crash);
    let digest_len = serde_json::to_vec(digest).unwrap().len();
    assert!(digest_len <= MAX_DIGEST_BYTES, "digest_len={digest_len}");
    assert!(serde_json::to_vec(&res.lens_events).unwrap().len() <= MAX_LENS_EVENTS_BYTES);
    assert!(res.clock_sync.is_some());
    assert_eq!(res.lens_events_dropped, Some(6));
    let fp = res.lens_events.iter().find(|e| e["kind"] == "frame.profile").unwrap();
    assert_eq!(fp["data"]["events_lost"], 5);
    assert_eq!(fp["data"]["dropped_buffers"], 1);
    assert!(fp["data"].get("etw_events_lost").is_none());
    assert!(res.lens_events.iter().any(|e| e["kind"] == "hang.stacks"));
    assert!(res.lens_events.iter().all(|e| e["kind"] != "hang.snapshot" && e["kind"] != "lens.drops"));
    assert!(is_canonical_guest_event_id(digest.primary_id.as_deref().unwrap()));
    for ev in &res.lens_events {
        let eid = ev["id"].as_str().unwrap();
        assert!(is_canonical_guest_event_id(eid), "non-canonical guest event id: {eid}");
    }

    // Hang-only run with ETW drops emits `hang.stacks`, `next = "inspect hang.stacks"`,
    // surfaces drops in `lens_events_dropped`, and never emits unlisted `lens.drops`.
    let mut hang_res = ExecResultPayload { error: Some(ExecError::Timeout), ..Default::default() };
    finalize_result(
        "r2",
        "win11",
        33.3,
        ClockSync::default(),
        &guesthouse_lens_capture::FrameProfileReport::default(),
        None,
        Some(&hang),
        None,
        EtwDropStats { etw_events_lost: 4, etw_buffers_lost: 1, raw_cap_drops: 0 },
        Missing::default(),
        &mut hang_res,
    );
    let hang_res = hang_res.lens.unwrap();
    let hang_digest = hang_res.lens_digest.as_ref().unwrap();
    assert_eq!(hang_digest.signal, LensSignal::Hang);
    assert_eq!(hang_digest.next.as_deref(), Some("inspect hang.stacks"));
    assert_eq!(hang_res.lens_events_dropped, Some(5));
    assert!(hang_res.lens_events.iter().any(|e| e["kind"] == "hang.stacks"));
    assert!(hang_res.lens_events.iter().all(|e| e["kind"] != "lens.drops"));
}

#[test]
fn a_crash_without_a_dump_has_the_same_schema() {
    // Exit-code fallback path in finalize_result also emits canonical crash.dump schema without "frames".
    let mut fallback_res = ExecResultPayload { exit_code: Some(0xC000_0005), ..Default::default() };
    finalize_result(
        "r-fallback",
        "win11",
        33.3,
        ClockSync::default(),
        &guesthouse_lens_capture::FrameProfileReport::default(),
        None,
        None,
        None,
        EtwDropStats::default(),
        Missing::default(),
        &mut fallback_res,
    );
    let fallback_res = fallback_res.lens.unwrap();
    let cd = fallback_res.lens_events.iter().find(|e| e["kind"] == "crash.dump").unwrap();
    let cd_id = cd["id"].as_str().unwrap();
    assert!(is_canonical_guest_event_id(cd_id), "fallback crash id must be canonical: {cd_id}");
    assert_eq!(fallback_res.lens_digest.as_ref().unwrap().primary_id.as_deref(), Some(cd_id));
    assert!(cd["data"].get("frames").is_none(), "fallback crash.dump must not emit 'frames'");
    assert_eq!(cd["data"]["exception_code"], "0xC0000005");
    assert_eq!(cd["data"]["symbol_resolution"], "module_offset_fallback");
    assert_eq!(cd["data"]["top_frames"], json!([]));
}

#[test]
fn finalize_result_ignores_system_frames_when_selecting_frame_own_frame() {
    let mut corr = FrameCorrelator::new(33.3);
    corr.add_frame(FrameWindow { frame_id: 1, start_ns: 0, end_ns: 50_000_000 });
    corr.add_sample(CpuSample {
        ts_ns: 10_000_000,
        pid: 9,
        tid: 1,
        weight_ms: 10.0,
        frame: "ntdll.dll+0x160E44".into(),
    });
    let sys_only_report = corr.analyze();
    let mut res = ExecResultPayload::default();
    finalize_result(
        "r-sys",
        "win11",
        33.3,
        ClockSync::default(),
        &sys_only_report,
        None,
        None,
        None,
        EtwDropStats::default(),
        Missing::default(),
        &mut res,
    );
    let res = res.lens.unwrap();
    let digest = res.lens_digest.as_ref().unwrap();
    assert_eq!(digest.signal, LensSignal::FrameStall);
    assert_eq!(digest.own_frame, None, "must not populate own_frame with ntdll.dll");
    let fp_ev = res.lens_events.iter().find(|e| e["kind"] == "frame.profile").unwrap();
    let fp_id = fp_ev["id"].as_str().unwrap();
    assert!(is_canonical_guest_event_id(fp_id), "non-canonical frame.profile id: {fp_id}");
    assert_eq!(digest.primary_id.as_deref(), Some(fp_id));
}

#[test]
fn an_event_s_id_is_used_once() {
    let id1 = make_event_id();
    let id2 = make_event_id();
    assert!(is_canonical_guest_event_id(&id1), "{id1}");
    assert!(is_canonical_guest_event_id(&id2), "{id2}");
    assert_ne!(id1, id2);
}

#[test]
fn much_video_memory_is_in_the_digest_after_all_of_it_is_gone() {
    let mut vram = VramTracker::new(None);
    for handle in 1..=5 {
        vram.on_alloc(500, handle, 64 << 20, handle, "imgui_vram_d3d11.exe!LeakTexture (main.cpp:88)".into());
    }
    for handle in (1..=5).rev() {
        vram.on_free(500, handle);
    }
    let leak_summary = vram.summary();
    let mut quiet_res = ExecResultPayload { exit_code: Some(0), ..Default::default() };
    finalize_result(
        "r-vram",
        "win11",
        33.3,
        ClockSync::default(),
        &guesthouse_lens_capture::FrameProfileReport::default(),
        Some(&leak_summary),
        None,
        None,
        EtwDropStats::default(),
        Missing::default(),
        &mut quiet_res,
    );
    let quiet_res = quiet_res.lens.unwrap();
    let digest = quiet_res.lens_digest.as_ref().unwrap();
    let vram_ev = quiet_res.lens_events.iter().find(|e| e["kind"] == "vram.alloc").unwrap();
    let vram_id = vram_ev["id"].as_str().unwrap();
    assert!(is_canonical_guest_event_id(vram_id), "non-canonical vram id: {vram_id}");
    assert_eq!(digest.primary_id.as_deref(), Some(vram_id));
    assert_eq!(digest.own_frame.as_deref(), Some("imgui_vram_d3d11.exe!LeakTexture (main.cpp:88)"));
    assert_eq!(digest.next.as_deref(), Some("inspect vram.alloc"));
    assert_eq!(digest.vram.as_ref().and_then(|v| v.peak_mb), Some(320));
    assert_eq!(digest.alloc_hotspots[0].mb, 320);
    assert_eq!(digest.alloc_hotspots[0].count, 5);
}
