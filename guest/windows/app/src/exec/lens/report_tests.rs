use super::*;
use guesthouse_guest_exec::LensSignal;
use guesthouse_lens_capture::{
    CorrelatedHotspot, FoldEvent, FrameFolder, Leaves, MAX_DIGEST_BYTES, MAX_LENS_EVENTS_BYTES, VramTracker,
};

/// Frames that were done at these milliseconds, with one wait from 10 to 20 ms at the place of this name.
fn frames_report(done_ms: &[u64], waited_at: Option<&str>) -> FrameProfileReport {
    const MS: u64 = 1_000_000;
    let mut folder = FrameFolder::default();
    let mut first = |addrs: &[u64]| addrs[0];
    for &at in done_ms {
        folder.push(at * MS, FoldEvent::Present, &mut first);
    }
    if waited_at.is_some() {
        let out = FoldEvent::Switch { old: Some((1, Leaves::Waits)), new: None };
        folder.push(10 * MS, out, &mut first);
        folder.push(20 * MS, FoldEvent::Switch { old: None, new: Some(1) }, &mut first);
        folder.push(20 * MS, FoldEvent::Stack { tid: 1, of: 20 * MS, addrs: vec![1] }, &mut first);
    }
    folder.finish(&mut first);
    folder.report(|_| waited_at.unwrap_or_default().into())
}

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
fn a_game_that_drew_until_its_time_was_up_did_not_hang() {
    let signal = |last_present_qpc, missing| {
        let mut result = ExecResultPayload { error: Some(ExecError::Timeout), ..Default::default() };
        let sync = ClockSync { qpc_freq: 1_000, qpc_end: 20_000, ..ClockSync::default() };
        let frames = FrameProfileReport { last_present_qpc, ..frames_report(&[0, 16], None) };
        let drops = EtwDropStats::default();
        finalize_result(
            "r",
            "vm",
            33.3,
            sync,
            &frames,
            None,
            Some(&hang()),
            None,
            drops,
            missing,
            &mut result,
        );
        let lens = result.lens.unwrap();
        // The stacks are there in any case.
        assert!(lens.lens_events.iter().any(|event| event["kind"] == "hang.stacks"));
        let digest = lens.lens_digest.unwrap();
        assert_eq!(digest.next.as_deref(), Some("inspect hang.stacks"));
        digest.signal
    };
    assert_eq!(signal(Some(19_980), Missing::default()), LensSignal::Quiet);
    assert_eq!(signal(Some(19_500), Missing { notes: &["no vPMU"], is_blind: false }), LensSignal::Quiet);
    assert_eq!(signal(Some(19_499), Missing::default()), LensSignal::Hang);
    assert_eq!(signal(Some(20_001), Missing::default()), LensSignal::Hang);
    assert_eq!(signal(None, Missing::default()), LensSignal::Hang);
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
    let frame_report = frames_report(&[0, 50], Some("game.exe!Tick"));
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
            counter_start: None,
            counter_end: None,
            counter_freq: None,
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
    assert_eq!(fp["data"]["events_lost"], 2);
    assert_eq!(fp["data"]["dropped_buffers"], 1);
    assert_eq!(fp["data"]["cap_drops"], 3);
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
    let sys_only_report = frames_report(&[0, 50], Some("ntdll.dll+0x160E44"));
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

#[test]
fn unsupported_cpu_profiling_notes_degradation_without_making_runs_unknown() {
    use super::super::etw_parse::NO_CPU_PROFILING;

    let degraded = Missing { notes: &[NO_CPU_PROFILING], is_blind: false };
    let quiet = finalized(None, None, degraded);
    let quiet_digest = quiet.lens_digest.unwrap();
    assert_eq!(quiet_digest.signal, LensSignal::Quiet);
    assert_eq!(quiet_digest.next.as_deref(), Some("inspect lens.status"));
    let status = quiet.lens_events.iter().find(|e| e["kind"] == STATUS_KIND).unwrap();
    assert_eq!(status["data"]["complete"], false);
    assert_eq!(status["data"]["notes"], json!([NO_CPU_PROFILING]));

    // Slow DXGI frames without any switches still report frame_stall and point to frame.profile.
    let frame_report = frames_report(&[0, 16, 60], None);
    let mut res = ExecResultPayload { exit_code: Some(0), ..Default::default() };
    finalize_result(
        "r-degraded-frames",
        "win11",
        33.3,
        ClockSync::default(),
        &frame_report,
        None,
        None,
        None,
        EtwDropStats::default(),
        degraded,
        &mut res,
    );
    let lens = res.lens.unwrap();
    let digest = lens.lens_digest.unwrap();
    assert_eq!(digest.signal, LensSignal::FrameStall);
    assert_eq!(digest.next.as_deref(), Some("inspect frame.profile"));
    assert_eq!(digest.frames.unwrap().spikes, 1);
    assert!(lens.lens_events.iter().any(|e| e["kind"] == "frame.profile"));
    assert!(lens.lens_events.iter().any(|e| e["kind"] == STATUS_KIND));

    // A full ETW start failure remains blind and reports unknown.
    let failed = Missing { notes: &["Windows' events can't be captured: access denied"], is_blind: true };
    assert_eq!(finalized(None, None, failed).lens_digest.unwrap().signal, LensSignal::Unknown);

    // An ETW provider or consumer failure AFTER a successful PROFILE fallback must mark the run
    // blind (`unknown`, never `quiet`) and preserve both status notes.
    let mut raw = super::super::correlate::RawCapture::default();
    raw.record_etw_fault("Windows' graphics events can't be enabled: DXGI: access denied");
    raw.record_etw_fault("Windows' graphics events can't be enabled: DXGI: access denied");
    raw.record_etw_fault("Windows' GuesthouseLensGpu event stream failed with error 4201");
    assert!(raw.etw_blind);
    assert_eq!(raw.etw_errors.len(), 2, "duplicate fault notes must be deduplicated");

    let mut notes = vec![NO_CPU_PROFILING];
    notes.extend(raw.etw_errors.iter().map(String::as_str));
    let after_fallback = finalized(None, None, Missing { notes: &notes, is_blind: raw.etw_blind });
    let after_digest = after_fallback.lens_digest.unwrap();
    assert_eq!(after_digest.signal, LensSignal::Unknown);
    assert_eq!(after_digest.next.as_deref(), Some("inspect lens.status"));
    let after_status = after_fallback.lens_events.iter().find(|e| e["kind"] == STATUS_KIND).unwrap();
    assert_eq!(after_status["data"]["complete"], false);
    assert_eq!(after_status["data"]["notes"], json!(notes));
}

#[test]
fn stack_tracing_and_control_trace_failures_report_unknown_not_quiet() {
    use super::super::etw_parse::{
        apply_kernel_startup_status, combine_session_lost, trace_stack_tracing_note,
    };

    // 1. TraceSetInformation failure marks capture blind -> LensSignal::Unknown (never Quiet).
    let stack_note = trace_stack_tracing_note(5).unwrap();
    let mut startup_notes = Vec::new();
    let mut startup_blind = false;
    apply_kernel_startup_status(false, Some(&stack_note), &mut startup_notes, &mut startup_blind);
    assert!(startup_blind);
    let startup_refs: Vec<&str> = startup_notes.iter().map(String::as_str).collect();
    let stack_res = finalized(None, None, Missing { notes: &startup_refs, is_blind: startup_blind });
    let stack_digest = stack_res.lens_digest.unwrap();
    assert_eq!(stack_digest.signal, LensSignal::Unknown);
    assert_eq!(stack_digest.next.as_deref(), Some("inspect lens.status"));
    let stack_status = stack_res.lens_events.iter().find(|e| e["kind"] == STATUS_KIND).unwrap();
    assert_eq!(stack_status["data"]["complete"], false);
    assert_eq!(stack_status["data"]["notes"], json!(startup_notes));

    // 2. ControlTraceW query/stop failure marks capture blind -> LensSignal::Unknown (never Quiet).
    let lost =
        combine_session_lost("GuesthouseLensKernel", Err(4201), "GuesthouseLensGpu", Ok((0, 0)), "query");
    let mut raw = super::super::correlate::RawCapture::default();
    for err in &lost.errors {
        raw.record_etw_fault(err);
    }
    assert!(raw.etw_blind);
    let err_refs: Vec<&str> = raw.etw_errors.iter().map(String::as_str).collect();
    let ct_res = finalized(None, None, Missing { notes: &err_refs, is_blind: raw.etw_blind });
    let ct_digest = ct_res.lens_digest.unwrap();
    assert_eq!(ct_digest.signal, LensSignal::Unknown);
    assert_eq!(ct_digest.next.as_deref(), Some("inspect lens.status"));
    let ct_status = ct_res.lens_events.iter().find(|e| e["kind"] == STATUS_KIND).unwrap();
    assert_eq!(ct_status["data"]["complete"], false);
    assert_eq!(ct_status["data"]["notes"], json!(raw.etw_errors));
}

#[test]
fn a_program_without_frames_has_its_hotspots_but_they_explain_no_end() {
    let hotspots = vec![CorrelatedHotspot {
        frame: "rt.exe!WaitForGpu".into(),
        on_ms: 0.0,
        off_ms: 50.0,
        ready_ms: 0.0,
        slow_share: 0.0,
        normal_share: 1.0,
    }];
    let report = FrameProfileReport { hotspots, ..FrameProfileReport::default() };
    let finalized = |exit_code| {
        let mut result = ExecResultPayload { exit_code: Some(exit_code), ..Default::default() };
        let (sync, drops) = (ClockSync::default(), EtwDropStats::default());
        let missing = Missing::default();
        finalize_result("r", "win11", 33.3, sync, &report, None, None, None, drops, missing, &mut result);
        *result.lens.unwrap()
    };
    let quiet = finalized(0);
    let digest = quiet.lens_digest.unwrap();
    assert_eq!((digest.signal, digest.frames), (LensSignal::Quiet, None));
    assert_eq!(digest.hotspots[0].frame, "rt.exe!WaitForGpu");
    assert_eq!((digest.own_frame, digest.primary_id, digest.next), (None, None, None));
    let profile = quiet.lens_events.iter().find(|event| event["kind"] == "frame.profile").unwrap();
    assert!(profile["data"]["frames"].is_null());
    assert_eq!(profile["data"]["hotspots"][0]["off_ms"], 50.0);
    assert!(profile["data"].get("cap_drops").is_none(), "nothing was lost");

    let crash = finalized(0xC000_0005).lens_digest.unwrap();
    assert_eq!((crash.signal, crash.own_frame), (LensSignal::Crash, None));
    assert!(crash.hotspots.is_empty(), "they would look like the reason");
}

#[test]
fn finalize_result_emits_separate_vram_kosm_regions_and_keeps_vram_alloc_dxgkrnl_only() {
    use super::super::etw_kosm::{KosmAdapterAccumulator, KosmInfoSample, kosm_region_key};

    let mib = 1024 * 1024;
    let mut dxg = VramTracker::new(None);
    dxg.on_alloc(42, 1, 16 * mib, 10, "game.exe!CreateSwapChain".into());
    let dxg_summary = dxg.summary();

    let mut kosm_tracker = VramTracker::new(None);
    kosm_tracker.on_alloc(42, kosm_region_key(1, 1), 64 * mib, 20, "game.exe!GrowArena".into());
    let mut acc = KosmAdapterAccumulator::default();
    acc.record(KosmInfoSample { region_bytes: 128 * mib, pool_used_bytes: 0, region_fails: 0 });
    let kosm_report = KosmRegionsReport {
        process: kosm_tracker.summary(),
        allocs_without_stack: 0,
        adapter: acc.summary(),
    };

    let mut res = ExecResultPayload { exit_code: Some(0), ..Default::default() };
    finalize_capture(
        "r-kosm",
        "win11",
        33.3,
        ClockSync::default(),
        &FrameProfileReport::default(),
        Some(&dxg_summary),
        Graphics { kosm_regions: Some(&kosm_report), ..Graphics::default() },
        None,
        None,
        EtwDropStats::default(),
        Missing::default(),
        &mut res,
    );
    let lens = res.lens.unwrap();
    let dxg_ev = lens.lens_events.iter().find(|e| e["kind"] == "vram.alloc").unwrap();
    let kosm_ev = lens.lens_events.iter().find(|e| e["kind"] == KOSM_REGIONS_EVENT_KIND).unwrap();
    assert_eq!(dxg_ev["data"]["live_bytes"], 16 * mib);
    assert_eq!(kosm_ev["data"]["scope"], "process");
    assert_eq!(kosm_ev["data"]["live_bytes"], 64 * mib);
    assert_eq!(kosm_ev["data"]["hotspots"][0]["frame"], "game.exe!GrowArena");
    assert_eq!(kosm_ev["data"]["adapter"]["scope"], "adapter");
    assert_eq!(kosm_ev["data"]["adapter"]["region_bytes"], 128 * mib);

    // Old driver + new agent: adapter-only KOSM_INFO still emits vram.kosm_regions.
    let adapter_only = KosmRegionsReport {
        process: VramTracker::new(None).summary(),
        allocs_without_stack: 0,
        adapter: acc.summary(),
    };
    let mut old_res = ExecResultPayload { exit_code: Some(0), ..Default::default() };
    finalize_capture(
        "r-kosm-old-driver",
        "win11",
        33.3,
        ClockSync::default(),
        &FrameProfileReport::default(),
        None,
        Graphics { kosm_regions: Some(&adapter_only), ..Graphics::default() },
        None,
        None,
        EtwDropStats::default(),
        Missing::default(),
        &mut old_res,
    );
    let old_lens = old_res.lens.unwrap();
    let old_ev = old_lens.lens_events.iter().find(|e| e["kind"] == KOSM_REGIONS_EVENT_KIND).unwrap();
    assert_eq!(old_ev["data"]["scope"], "adapter");
    assert!(old_ev["data"].get("live_bytes").is_none(), "no process data is not zero bytes");
    assert_eq!(old_ev["data"]["adapter"]["region_bytes"], 128 * mib);

    // No adapter and no ETW events (non-Kosmodrom machine): event is omitted.
    let empty = KosmRegionsReport {
        process: VramTracker::new(None).summary(),
        allocs_without_stack: 0,
        adapter: None,
    };
    let mut none_res = ExecResultPayload { exit_code: Some(0), ..Default::default() };
    finalize_capture(
        "r-no-kosm",
        "win11",
        33.3,
        ClockSync::default(),
        &FrameProfileReport::default(),
        None,
        Graphics { kosm_regions: Some(&empty), ..Graphics::default() },
        None,
        None,
        EtwDropStats::default(),
        Missing::default(),
        &mut none_res,
    );
    assert!(none_res.lens.unwrap().lens_events.iter().all(|e| e["kind"] != KOSM_REGIONS_EVENT_KIND));
}

fn with_graphics(
    code: i64,
    error: Option<ExecError>,
    graphics: Graphics,
    frames: &FrameProfileReport,
) -> LensResult {
    let mut res = ExecResultPayload { exit_code: Some(code), error, ..Default::default() };
    let sync = ClockSync { guest_start_ns: 500, qpc_freq: 1_000_000_000, ..ClockSync::default() };
    finalize_capture(
        "r",
        "win11",
        33.3,
        sync,
        frames,
        None,
        graphics,
        None,
        None,
        EtwDropStats::default(),
        Missing::default(),
        &mut res,
    );
    *res.lens.unwrap()
}

#[test]
fn a_program_can_say_it_failed_without_a_windows_crash_or_anything_to_inspect() {
    let empty = FrameProfileReport::default();
    let digest = |code, error, frames: &FrameProfileReport| {
        with_graphics(code, error, Graphics::default(), frames).lens_digest.unwrap()
    };
    let failed = digest(1, None, &empty);
    assert_eq!((failed.signal, failed.primary_id, failed.next), (LensSignal::ProgramFailed, None, None));
    assert_eq!(digest(0, None, &empty).signal, LensSignal::Quiet);
    assert_eq!(digest(1, Some(ExecError::Timeout), &empty).signal, LensSignal::Hang);
    assert_eq!(digest(1, Some(ExecError::Cancelled), &empty).signal, LensSignal::Quiet);
    assert_eq!(digest(0xC000_0005, None, &empty).signal, LensSignal::Crash);
    assert_eq!(digest(1, None, &frames_report(&[0, 40], None)).signal, LensSignal::FrameStall);
    let framed = digest(1, None, &frames_report(&[0, 16], None));
    assert_eq!(
        (framed.signal, framed.next.as_deref()),
        (LensSignal::ProgramFailed, Some("inspect frame.profile"))
    );
}

#[test]
fn render_faults_are_counted_by_kind_and_point_at_the_first_one() {
    use guesthouse_lens_capture::{EventPriority, event_priority};
    let graphics = || {
        let mut g = Graphics::default();
        g.faults.driver_fault(42, 30, &[1, 1, 3, 0, 0, 0, b'x', 0]);
        g.faults.present_stop(43, 20, &0x887a_0005u32.to_le_bytes());
        g.faults.present_stop(43, 40, &0x887a_0006u32.to_le_bytes());
        g
    };
    let frames = frames_report(&[0, 60], None);
    let lens = with_graphics(1, None, graphics(), &frames);
    let d = lens.lens_digest.unwrap();
    assert_eq!(
        (d.signal, d.faults, d.next.as_deref()),
        (LensSignal::RenderFault, Some(5), Some("inspect render.fault"))
    );
    let mut faults = lens.lens_events.iter().filter(|e| e["kind"] == "render.fault");
    let first = faults.next().unwrap();
    assert_eq!(first["id"], d.primary_id.unwrap());
    assert_eq!(first["pid"], 43);
    assert_eq!(first["data"]["what"], "device_lost");
    assert_eq!(first["data"]["count"], 2);
    assert_eq!(first["data"]["first_ts_ns"], 520);
    assert_eq!(event_priority(first), EventPriority::High);
    assert_eq!(faults.next().unwrap()["data"]["what"], "left_out");
    assert!(faults.next().is_none());
    let crash = with_graphics(0xC000_0005, None, graphics(), &frames).lens_digest.unwrap();
    assert_eq!(
        (crash.signal, crash.faults, crash.next.as_deref()),
        (LensSignal::Crash, Some(5), Some("inspect crash.dump"))
    );
}

#[test]
fn the_way_to_a_frame_and_its_timing_survive_packing() {
    use guesthouse_lens_capture::frame_times::FrameTimes;
    let frames = frames_report(&[0, 16, 33], None);
    let row = [42, 2, 16_000_000, 17_000_000, 17, 0, 3, 92];
    let graphics = Graphics {
        ways: vec![FrameWay { row, reads: vec![], sampled: true, slow_rank: usize::MAX }; 31],
        ..Graphics::default()
    };
    let lens = with_graphics(0, None, graphics, &frames);
    let event = lens.lens_events.iter().find(|e| e["kind"] == "frame.times").unwrap();
    let times: FrameTimes = serde_json::from_value(event["data"].clone()).unwrap();
    assert_eq!(times.offsets_ns().unwrap(), [0, 16_000_000, 33_000_000]);
    let mut events = lens.lens_events.iter().filter(|e| e["kind"] == "frame.way");
    let rows = events.next().unwrap()["data"]["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 30);
    assert_eq!(rows[0], json!(row));
    assert_eq!(events.next().unwrap()["data"]["rows"], json!([row]));
    assert!(events.next().is_none());
    assert!(lens.lens_events.iter().all(|e| e["kind"] != "frame.read"));
}

#[test]
fn frame_reads_follow_the_same_sample_even_under_the_wire_limit() {
    use super::super::etw_render::FrameRead;
    use guesthouse_lens_capture::MAX_EVENT_LINE_BYTES;
    let ways: Vec<_> = (1..=301u64)
        .map(|n| {
            let qpc = i64::MAX as u64 - 1000 + n;
            let serial = u64::from(u32::MAX);
            let commit = u64::MAX - n;
            let row = [serial, n, qpc, qpc + 1, 65535, 65534, serial, commit];
            let reads = (1..=4)
                .map(|k| FrameRead {
                    qpc: qpc + k,
                    row: [65535, serial, 65534, commit, 65533, serial - 1, 0, commit - k],
                })
                .collect();
            FrameWay { row, reads, sampled: true, slow_rank: usize::MAX }
        })
        .collect();
    for filled in [0, MAX_LENS_EVENTS_BYTES - 5000] {
        let mut events = vec![json!("x".repeat(filled))];
        let drops = add_frame_events(&mut events, &ways, &ClockSync::default(), VM_LABEL);
        assert_eq!(drops, 0);
        assert!(serde_json::to_vec(&events).unwrap().len() <= MAX_LENS_EVENTS_BYTES);
        let sample = &events[1..];
        assert!(serde_json::to_vec(sample).unwrap().len() <= 16 * 1024);
        assert!(sample.iter().all(|e| serde_json::to_vec(e).unwrap().len() <= MAX_EVENT_LINE_BYTES));
        let rows = |kind: &str| {
            sample
                .iter()
                .filter(|e| e["kind"] == kind)
                .flat_map(|e| e["data"]["rows"].as_array().unwrap())
                .collect::<Vec<_>>()
        };
        let frames = rows("frame.way");
        let reads = rows("frame.read");
        assert!((2..ways.len()).contains(&frames.len()));
        assert_eq!(frames.first().unwrap()[1], 1);
        assert_eq!(frames.last().unwrap()[1], 301);
        assert_eq!(reads.len(), 4 * frames.len());
        for f in frames {
            let matching =
                reads.iter().filter(|r| [&r[0], &r[1], &r[2], &r[3]] == [&f[4], &f[6], &f[5], &f[7]]);
            assert_eq!(matching.count(), 4);
        }
    }
}

#[test]
fn an_unclear_fault_is_more_useful_than_the_note_about_missing_samples() {
    let mut res = ExecResultPayload::default();
    let mut g = Graphics::default();
    g.faults.driver_fault(42, 100, &[1, 3, 1, 0, 0, 0, 0]);
    finalize_capture(
        "r",
        "vm",
        33.3,
        ClockSync::default(),
        &FrameProfileReport::default(),
        None,
        g,
        None,
        None,
        EtwDropStats::default(),
        Missing { notes: &["no vPMU"], is_blind: false },
        &mut res,
    );
    let lens = res.lens.unwrap();
    assert!(lens.lens_events.iter().any(|e| e["kind"] == STATUS_KIND));
    assert_eq!(lens.lens_digest.unwrap().next.as_deref(), Some("inspect render.fault"));
}

#[test]
fn only_known_missing_work_raises_render_fault() {
    let quiet = FrameProfileReport::default();
    let graphics = |kinds: &[u8]| {
        let mut g = Graphics::default();
        for (i, &kind) in kinds.iter().enumerate() {
            g.faults.driver_fault(42, 30 + i as u64, &[1, kind, 2, 0, 0, 0, b'x', 0]);
        }
        g
    };
    let lens = with_graphics(0, None, graphics(&[3, 7]), &quiet);
    let digest = lens.lens_digest.unwrap();
    assert_eq!((digest.signal, digest.faults, digest.primary_id), (LensSignal::Quiet, None, None));
    assert_eq!(digest.next.as_deref(), Some("inspect render.fault"));
    assert_eq!(lens.lens_events.len(), 2);
    assert!(lens.lens_events.iter().all(|e| e["data"]["effect"] == "unclear"));
    let failed = with_graphics(1, None, graphics(&[3]), &quiet).lens_digest.unwrap();
    assert_eq!(failed.signal, LensSignal::ProgramFailed);
    let lens = with_graphics(0, None, graphics(&[3, 7, 5, 4, 2, 6, 1]), &quiet);
    let d = lens.lens_digest.unwrap();
    assert_eq!((d.signal, d.faults), (LensSignal::RenderFault, Some(10)));
    let first = &lens.lens_events[2];
    assert_eq!(first["id"], d.primary_id.unwrap());
    assert_eq!(first["data"]["what"], "pipeline_failed");
    assert!(lens.lens_events[2..].iter().all(|e| e["data"]["effect"] == "missing"));
}

#[test]
fn a_timeout_without_stacks_never_points_past_lost_work_to_a_slow_frame() {
    let mut g = Graphics::default();
    g.faults.driver_fault(42, 100, &[1, 1, 1, 0, 0, 0, 0]);
    let stopped_drawing = FrameProfileReport { last_present_qpc: None, ..frames_report(&[0, 70], None) };
    let lens = with_graphics(0, Some(ExecError::Timeout), g, &stopped_drawing);
    let d = lens.lens_digest.unwrap();
    assert_eq!((d.signal, d.faults), (LensSignal::Hang, Some(1)));
    assert_eq!((d.primary_id, d.next), (None, None));
}

#[test]
fn keep_eight_slowest_per_process_with_their_reads_in_time_order() {
    use super::super::etw_render::Ways;
    use guesthouse_lens_capture::{FoldEvent, FrameFolder};
    use std::collections::BTreeSet;

    let mut ways = Ways::default();
    let mut folder = FrameFolder::default();
    let mut expected = BTreeSet::new();
    let mut at = 100;
    for frame in 1u64..=5000 {
        let spike = (1..=8).any(|i| frame == i * 501 + 2);
        at += if spike { 400 + frame } else { 10 };
        for pid in [42u32, 43] {
            let time = at + u64::from(pid);
            let number = u64::from(pid) * 10000 + frame;
            if spike {
                expected.insert(number);
            }
            folder.push_for(pid, time, FoldEvent::Present, &mut |_| 0);
            ways.start(pid, 4, time);
            let mut commit = [0; 25];
            commit[1] = 1;
            commit[13] = 7;
            commit[17..25].copy_from_slice(&number.to_le_bytes());
            ways.commit(pid, 4, time + 1, &commit);
            ways.stop(pid, 4, time + 2);
            let mut read = [0; 33];
            read[0] = 1;
            read[3] = 7;
            read[9..17].copy_from_slice(&number.to_le_bytes());
            read[17] = 3;
            read[19] = 9;
            read[25..33].copy_from_slice(&time.to_le_bytes());
            ways.read(44, time + 3, &read);
        }
    }
    folder.finish(&mut |_| 0);
    let ways = ways.rows(&folder);
    assert!(ways.len() <= 301 + 2 * 8);
    let mut events = Vec::new();
    assert_eq!(add_frame_events(&mut events, &ways, &ClockSync::default(), VM_LABEL), 0);
    assert!(serde_json::to_vec(&events).unwrap().len() <= 16 * 1024);
    let rows = |kind: &str| {
        events
            .iter()
            .filter(|e| e["kind"] == kind)
            .flat_map(|e| e["data"]["rows"].as_array().unwrap())
            .collect::<Vec<_>>()
    };
    let (frames, reads) = (rows("frame.way"), rows("frame.read"));
    for (group, clock, commit) in [(&frames, 2, 7), (&reads, 7, 3)] {
        assert!(group.windows(2).all(|p| p[0][clock].as_u64() < p[1][clock].as_u64()));
        let actual: BTreeSet<_> = group.iter().map(|r| r[commit].as_u64().unwrap()).collect();
        assert_eq!(actual.len(), group.len());
        assert!(
            expected.is_subset(&actual),
            "missing {:?}",
            expected.difference(&actual).collect::<Vec<_>>()
        );
        assert!(actual.len() > expected.len());
    }
    assert_eq!(frames.len(), reads.len());
}

#[test]
fn shared_session_timings_are_diagnostic_only() {
    let timing = "ETW delivery after 2 retries, Render 17 ms (marker, seen)";
    let graphics = Graphics { drain_timing: Some(timing), ..Graphics::default() };
    let lens = with_graphics(0, None, graphics, &FrameProfileReport::default());
    let digest = lens.lens_digest.unwrap();
    assert_eq!((digest.signal, digest.next), (LensSignal::Quiet, None));
    let status = lens.lens_events.iter().find(|e| e["kind"] == STATUS_KIND).unwrap();
    assert_eq!(status["data"]["complete"], true);
    assert_eq!(status["data"]["notes"][0], timing);
}
