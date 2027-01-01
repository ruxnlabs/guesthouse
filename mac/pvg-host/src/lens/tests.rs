// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
use super::*;
use crate::lens::monitor::{
    CTX_HDR_ERROR_DETAIL_OFFSET, CTX_HDR_ERROR_OFFSET, CTX_HDR_INDEX_OFFSET, CTX_HDR_MAGIC_OFFSET,
    CTX_HDR_STATE_OFFSET, KBLOCK_CTX_OFFSET, KCTX_CLOSED_OFFSET, KCTX_STATE_OFFSET, KCTX_STRIDE,
    KOSM_ERR_METAL, KOSM_ERR_NO_MEMORY, KOSM_ERR_TIMEOUT, KOSM_MAGIC, KOSM_STATE_CLOSED, KOSM_STATE_LOST,
    KOSM_STATE_OK,
};
use guesthouse_helper_mac::lens_log::LENS_EVENTS_FILE;
use guesthouse_helper_mac::ram::{Window, for_test};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::AtomicUsize;

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("guesthouse-pvg-lens-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn init_ctx_header(hdr: &Window, ctx: u32) {
    hdr.word(CTX_HDR_MAGIC_OFFSET).unwrap().store(KOSM_MAGIC, Ordering::Release);
    hdr.word(CTX_HDR_INDEX_OFFSET).unwrap().store(ctx, Ordering::Release);
    hdr.word(CTX_HDR_STATE_OFFSET).unwrap().store(KOSM_STATE_OK, Ordering::Release);
    hdr.word(CTX_HDR_ERROR_OFFSET).unwrap().store(0, Ordering::Release);
    hdr.word(CTX_HDR_ERROR_DETAIL_OFFSET).unwrap().store(0, Ordering::Release);
}

fn set_kctx(kb: &Window, ctx: usize, state: u32, closed: u32) {
    let base = KBLOCK_CTX_OFFSET + ctx * KCTX_STRIDE;
    kb.word(base + KCTX_CLOSED_OFFSET).unwrap().store(closed, Ordering::Release);
    kb.word(base + KCTX_STATE_OFFSET).unwrap().store(state, Ordering::Release);
}

fn mark_hdr_lost(hdr: &Window, err: u32, detail: u32) {
    hdr.word(CTX_HDR_ERROR_OFFSET).unwrap().store(err, Ordering::Release);
    hdr.word(CTX_HDR_ERROR_DETAIL_OFFSET).unwrap().store(detail, Ordering::Release);
    hdr.word(CTX_HDR_STATE_OFFSET).unwrap().store(KOSM_STATE_LOST, Ordering::Release);
}

#[test]
fn disabled_handle_never_invokes_closures_or_allocates() {
    let handle = LensHandle::disabled();
    assert!(!handle.is_enabled());
    let called = AtomicUsize::new(0);
    handle.record(|| {
        called.fetch_add(1, Ordering::Relaxed);
        LensEvent::VmPaused
    });
    handle.present_now(1, 0, ShownSurface { mapping: 1, width: 1920, height: 1080, pitch: 7680 }, true, None);
    handle.record_metal_failure(Some(1), Some(0), own::MTL_ERR_OUT_OF_MEMORY);
    handle.record_slot_alloc_failed();
    handle.record_kosm_log(0, "ctx 1: out of memory");
    handle.set_hostmem_bytes(1024);
    let mem = for_test(0x1_0000_0000, 0x2_0000);
    handle.attach_kosm_kernel_block(&mem, 0x1_0000_0000, 0x2_0000);
    handle.observe_kosm_ctx_map(&mem, 0, 0x1_0000_0000, 0x4000);
    handle.poll_kosm_faults();
    handle.detach_kosm();
    handle.attach_pipelines(|| unreachable!("nobody asks"));
    handle.detach_pipelines();
    assert_eq!(called.load(Ordering::Relaxed), 0);
}

#[test]
fn open_if_enabled_does_not_create_file_when_env_disabled() {
    if environment::lens_events_enabled() {
        return;
    }
    let dir = temp_dir("disabled-env");
    let session = LensSession::open_if_enabled(&dir, "win11").unwrap();
    assert!(session.is_none());
    assert!(!dir.join(LENS_EVENTS_FILE).exists());
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn ring_buffer_caps_at_capacity_dropping_oldest_and_drains_on_drop() {
    let dir = temp_dir("ring-cap");
    let total = LENS_EVENT_BUFFER_CAP + 52;
    {
        let session = LensSession::open_raw_with_limit(&dir, "win11", DEFAULT_MAX_FILE_BYTES).unwrap();
        let handle = session.handle();
        assert!(handle.is_enabled());
        for seq in 0..total as u64 {
            handle.record_frame_done(seq, seq * 1000, (seq % 4) as i32, 1920, 1080, true, None);
        }
    }
    let text = fs::read_to_string(dir.join(LENS_EVENTS_FILE)).unwrap();
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), LENS_EVENT_BUFFER_CAP);
    assert!(lines[0].contains("\"seq\":52,"), "first kept line: {}", lines[0]);
    assert!(
        lines.last().unwrap().contains(&format!("\"seq\":{},", total - 1)),
        "last kept line: {}",
        lines.last().unwrap()
    );
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn present_now_uses_monotonic_raw_ns_and_nullable_gpu_ns() {
    let dir = temp_dir("present-now");
    let before = monotonic_raw_ns();
    {
        let session = LensSession::open_raw_with_limit(&dir, "vm", DEFAULT_MAX_FILE_BYTES).unwrap();
        let h = session.handle();
        let surf = ShownSurface { mapping: 1, width: 1920, height: 1080, pitch: 7680 };
        h.present_now(10, 1, surf, true, None);
        h.present_now(11, 2, surf, false, Some(42_000));
    }
    let after = monotonic_raw_ns();
    assert!(before > 0 && after >= before);

    let text = fs::read_to_string(dir.join(LENS_EVENTS_FILE)).unwrap();
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 2);
    assert!(lines[0].contains("\"seq\":10,"), "{}", lines[0]);
    assert!(lines[0].contains("\"zero_copy\":true,\"gpu_ns\":null"), "{}", lines[0]);
    assert!(lines[1].contains("\"seq\":11,"), "{}", lines[1]);
    assert!(lines[1].contains("\"zero_copy\":false,\"gpu_ns\":42000"), "{}", lines[1]);
    let extract_pt = |line: &str| -> u64 {
        let rest = line.split_once("\"present_time\":").unwrap().1;
        rest.split_once(',').unwrap().0.parse().unwrap()
    };
    let pt0 = extract_pt(lines[0]);
    let pt1 = extract_pt(lines[1]);
    assert!(pt0 >= before && pt0 <= after, "pt0={pt0} not in [{before}, {after}]");
    assert!(pt1 >= pt0 && pt1 <= after, "pt1={pt1} not in [{pt0}, {after}]");
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn flusher_thread_drains_concurrent_events_and_samples_vram() {
    let dir = temp_dir("flusher");
    {
        let mut session = LensSession::open_raw_with_limit(&dir, "win11", DEFAULT_MAX_FILE_BYTES).unwrap();
        let handle = session.handle();
        handle.set_hostmem_bytes(64 << 20);
        session.start_flusher_with_interval(Duration::from_millis(25));
        let workers: Vec<_> = (0..4)
            .map(|t| {
                let h = handle.clone();
                std::thread::spawn(move || {
                    for i in 0..25u64 {
                        h.record_frame_done(t * 100 + i, i, (i % 4) as i32, 1280, 720, false, Some(50_000));
                    }
                })
            })
            .collect();
        for w in workers {
            w.join().unwrap();
        }
        let log_path = dir.join(LENS_EVENTS_FILE);
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if fs::read_to_string(&log_path).is_ok_and(|s| s.contains("\"kind\":\"gpu.vram\"")) {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    let text = fs::read_to_string(dir.join(LENS_EVENTS_FILE)).unwrap();
    let presents = text.lines().filter(|l| l.contains("\"kind\":\"gpu.present\"")).count();
    let vrams = text.lines().filter(|l| l.contains("\"kind\":\"gpu.vram\"")).count();
    assert_eq!(presents, 100);
    assert!(vrams >= 1, "expected at least one VRAM sample, got:\n{text}");
    assert!(text.contains(&format!("\"hostmem_bytes\":{}", 64u64 << 20)));
    assert!(text.contains("\"cap_bytes\":null"), "{text}");
    assert!(!text.contains("\"cap_exceeded\""), "{text}");
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn flusher_thread_writes_the_frames_before_a_silence_while_it_lasts() {
    let dir = temp_dir("silence");
    let mut session = LensSession::open_with_limit(&dir, "vm", DEFAULT_MAX_FILE_BYTES).unwrap();
    session.start_flusher_with_interval(Duration::from_millis(25));
    for seq in 0..5 {
        session.handle().record_frame_done(seq, monotonic_raw_ns(), 0, 1, 1, true, None);
    }
    let log = dir.join(LENS_EVENTS_FILE);
    let until = Instant::now() + Duration::from_secs(20);
    while !fs::read_to_string(&log).unwrap().contains("\"layer\":\"rollup\"") {
        assert!(Instant::now() < until, "the window is long over");
        std::thread::sleep(Duration::from_millis(20));
    }
    drop(session);
    let text = fs::read_to_string(&log).unwrap();
    assert_eq!(text.matches("\"layer\":\"rollup\"").count(), 1, "{text}");
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn record_metal_failure_classifies_all_error_codes_without_fabricating_cap_exceeded() {
    let dir = temp_dir("metal-errors");
    {
        let session = LensSession::open_with_limit(&dir, "vm", DEFAULT_MAX_FILE_BYTES).unwrap();
        let h = session.handle();
        h.record_metal_failure(Some(11), Some(2), own::MTL_ERR_TIMEOUT);
        h.record_metal_failure(None, Some(3), own::MTL_ERR_TIMEOUT);
        h.record_metal_failure(Some(12), Some(1), own::MTL_ERR_OUT_OF_MEMORY);
        h.record_metal_failure(Some(14), None, own::MTL_ERR_DEVICE_REMOVED);
        h.record_metal_failure(Some(15), Some(0), own::MTL_ERR_PAGE_FAULT);
        h.record_metal_failure(Some(16), Some(0), own::MTL_ERR_BLACKLISTED);
        h.record_metal_failure(Some(17), Some(-1), own::MTL_ERR_NOT_PERMITTED);
        h.record_metal_failure(None, None, -1);
        h.record_queue_stall(Some(0), Some(42), "reader_fence_timeout", Some(1), Some(150));
        h.record_queue_stall(Some(0), None, "export_drain_timeout", None, Some(3000));
    }
    let text = fs::read_to_string(dir.join(LENS_EVENTS_FILE)).unwrap();
    assert!(!text.contains("\"cap_exceeded\""), "{text}");
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 10, "{text}");
    assert!(lines[0].contains("\"kind\":\"gpu.queue_stall\""));
    assert!(
        lines[0].contains(
            "\"queue\":0,\"fence_value\":11,\"reason\":\"metal_command_buffer_timeout\",\"slot\":2"
        ),
        "{}",
        lines[0]
    );
    assert!(!lines[0].contains("\"space\""), "{}", lines[0]);

    assert!(
        lines[1].contains(
            "\"queue\":0,\"fence_value\":null,\"reason\":\"metal_command_buffer_timeout\",\"slot\":3"
        ),
        "{}",
        lines[1]
    );

    assert!(
        lines[2].contains("\"space\":null,\"stopped\":false,\"reason\":\"metal_out_of_memory\",\"code\":8")
    );
    assert!(lines[3].contains("\"stopped\":true,\"reason\":\"metal_device_removed\",\"code\":11"));
    assert!(lines[4].contains("\"stopped\":false,\"reason\":\"metal_page_fault\",\"code\":3"));
    assert!(lines[5].contains("\"stopped\":true,\"reason\":\"metal_blacklisted\",\"code\":4"));
    assert!(lines[6].contains("\"stopped\":false,\"reason\":\"metal_command_buffer_error\",\"code\":7"));
    assert!(lines[7].contains("\"stopped\":false,\"reason\":\"metal_command_buffer_error\",\"code\":-1"));
    assert!(
        lines[8].contains(
            "\"queue\":0,\"fence_value\":42,\"reason\":\"reader_fence_timeout\",\"slot\":1,\"timeout_ms\":150"
        ),
        "{}",
        lines[8]
    );
    assert!(!lines[8].contains("\"space\""), "{}", lines[8]);
    assert!(
        lines[9].contains(
            "\"queue\":0,\"fence_value\":null,\"reason\":\"export_drain_timeout\",\"timeout_ms\":3000"
        ),
        "{}",
        lines[9]
    );
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn record_slot_alloc_failed_emits_gpu_fault_without_cap_exceeded() {
    let dir = temp_dir("slot-alloc");
    {
        let session = LensSession::open_with_limit(&dir, "vm", DEFAULT_MAX_FILE_BYTES).unwrap();
        let h = session.handle();
        h.record_slot_alloc_failed();
    }
    let text = fs::read_to_string(dir.join(LENS_EVENTS_FILE)).unwrap();
    assert!(!text.contains("\"cap_exceeded\""), "{text}");
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 1);
    assert!(lines[0].contains("\"kind\":\"gpu.fault\""));
    assert!(lines[0].contains("\"space\":null,\"stopped\":false,\"reason\":\"export_slot_alloc_failed\""));
    assert!(!lines[0].contains("\"code\""), "{}", lines[0]);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_pipeline_that_metal_refused_is_said_with_its_reason() {
    let dir = temp_dir("refused-pipeline");
    {
        let session = LensSession::open_with_limit(&dir, "vm", DEFAULT_MAX_FILE_BYTES).unwrap();
        let h = session.handle();
        let why = "Fragment input(s) `user(reg0_0)` mismatching \"mesh\" shader output (AGXMetalG18G:3)";
        h.record_kosm_log(1, &format!("mesh pipeline refused: {why}"));
        h.record_kosm_log(1, "render pipeline refused: no function");
        // What the store says when it opened is no fault.
        h.record_kosm_log(2, "pipeline store /x: 3 archives, 9 bytes, open after 0.3 ms");
        h.record_kosm_log(1, " pipeline refused: ");
        h.record_kosm_log(1, "library 7 (9 bytes, kind 1) refused: program_source:1:1: error: unknown type");
        // The guest names the functions in Metal's reason.
        h.record_kosm_log(1, "mesh pipeline refused: error in function vkQueueSubmit failed (-4)");
    }
    let text = fs::read_to_string(dir.join(LENS_EVENTS_FILE)).unwrap();
    let rows: Vec<&str> = text.lines().collect();
    assert_eq!(rows.len(), 4, "{text}");
    let of = "\"kind\":\"gpu.fault\",\"pid\":null,\"proc\":null,\"data\":{\"space\":null,\"stopped\":false,\
              \"reason\":\"kosm_pipeline_refused\",";
    assert!(rows.iter().all(|row| row.contains(of)), "{text}");
    assert!(
        rows[0].ends_with(
            "\"what\":\"mesh\",\"detail\":\"Fragment input(s) `user(reg0_0)` mismatching \\\"mesh\\\" shader \
             output (AGXMetalG18G:3)\"}}"
        ),
        "{text}"
    );
    assert!(rows[1].ends_with("\"what\":\"render\",\"detail\":\"no function\"}}"), "{text}");
    assert!(rows[2].contains("\"what\":\"library\",\"detail\":\"program_source:1:1: error"), "{text}");
    assert!(rows[3].contains("\"what\":\"mesh\",\"detail\":\"error in function vkQueueSubmit"), "{text}");
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn pipelines_are_recorded_when_their_counts_change_and_once_more_at_the_end() {
    let dir = temp_dir("pipelines");
    {
        let mut session = LensSession::open_with_limit(&dir, "vm", DEFAULT_MAX_FILE_BYTES).unwrap();
        let h = session.handle();
        let built = Arc::new(AtomicU64::new(0));
        let reader = built.clone();
        h.attach_pipelines(move || PipelineCounts {
            built: reader.load(Ordering::Relaxed),
            wait_ns: 12_340_000,
            ..PipelineCounts::default()
        });
        session.start_flusher_with_interval(Duration::from_millis(5));
        std::thread::sleep(Duration::from_millis(60));
        built.store(7, Ordering::Relaxed);
        h.detach_pipelines();
        built.store(9, Ordering::Relaxed);
        std::thread::sleep(Duration::from_millis(30));
    }
    let text = fs::read_to_string(dir.join(LENS_EVENTS_FILE)).unwrap();
    let rows: Vec<&str> = text.lines().filter(|row| row.contains("\"kind\":\"gpu.pipelines\"")).collect();
    assert_eq!(rows.len(), 2, "{text}");
    assert!(rows[0].contains("\"built\":0,") && rows[1].contains("\"built\":7,"), "{text}");
    assert!(rows[0].contains("\"wait_ms\":12.3,"), "{text}");
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn record_kosm_log_parses_contexts_errors_warnings_and_vk_queue_submit() {
    let dir = temp_dir("kosm-log");
    {
        let session = LensSession::open_with_limit(&dir, "vm", DEFAULT_MAX_FILE_BYTES).unwrap();
        let h = session.handle();
        h.record_kosm_log(0, "ctx 4: out of memory allocating buffer");
        h.record_kosm_log(0, "ctx 9: no Metal device");
        h.record_kosm_log(0, "ctx 12: cannot map or allocate buffer");
        h.record_kosm_log(0, "ring init failed");
        h.record_kosm_log(0, "vkQueueSubmit failed: VK_ERROR_DEVICE_LOST");
        h.record_kosm_log(0, "ctx 3: vkQueueSubmit failed (-4) commit 12");
        h.record_kosm_log(1, "ctx 6: vkQueueSubmit failed (-4)");
        h.record_kosm_log(1, "ctx 7 (vkcube): refused, error 22");
        h.record_kosm_log(1, "ctx 8 (app): refused, error bad");
        h.record_kosm_log(1, "ctx 3: 2 commits still running after close");
        h.record_kosm_log(1, "still running 1 callbacks after 3000ms");
        // Operational / non-fault ERROR lines must emit ZERO faults.
        h.record_kosm_log(0, "dump: cannot open /tmp/x");
        h.record_kosm_log(0, "dump: failed writing trace");
        h.record_kosm_log(0, "RT v2 is not offered");
        h.record_kosm_log(0, "pipeline archive failed to save");
        h.record_kosm_log(0, "unrecognized operational notice");
        h.record_kosm_log(1, "harmless warning line");
        h.record_kosm_log(2, "vkQueueSubmit failed (info ignored)");
        h.record_kosm_log(2, "ctx 1: normal info line");
        h.record_kosm_log(3, "debug trace");
    }
    let text = fs::read_to_string(dir.join(LENS_EVENTS_FILE)).unwrap();
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 11, "{text}");
    assert!(lines[0].contains("\"space\":4,\"stopped\":false,\"reason\":\"kosm_out_of_memory\""));
    assert!(lines[1].contains("\"space\":null,\"stopped\":true,\"reason\":\"metal_device_unavailable\""));
    assert!(lines[2].contains("\"space\":12,\"stopped\":false,\"reason\":\"kosm_host_error\""));
    assert!(lines[3].contains("\"space\":null,\"stopped\":false,\"reason\":\"kosm_host_error\""));
    assert!(lines[4].contains("\"space\":null,\"stopped\":false,\"reason\":\"vk_queue_submit_failed\""));
    assert!(!lines[4].contains("\"code\""), "{}", lines[4]);
    assert!(
        lines[5].contains("\"space\":3,\"stopped\":false,\"reason\":\"vk_queue_submit_failed\",\"code\":-4"),
        "{}",
        lines[5]
    );
    assert!(
        lines[6].contains("\"space\":6,\"stopped\":false,\"reason\":\"vk_queue_submit_failed\",\"code\":-4"),
        "{}",
        lines[6]
    );
    assert!(
        lines[7].contains("\"space\":7,\"stopped\":false,\"reason\":\"kosm_context_refused\",\"code\":22")
    );
    assert!(lines[8].contains("\"space\":8,\"stopped\":false,\"reason\":\"kosm_context_refused\""));
    assert!(!lines[8].contains("\"code\""));
    assert!(lines[9].contains("\"kind\":\"gpu.queue_stall\""));
    assert!(
        lines[9]
            .contains("\"queue\":null,\"fence_value\":null,\"reason\":\"kosm_close_timeout\",\"space\":3"),
        "{}",
        lines[9]
    );
    assert!(lines[10].contains("\"kind\":\"gpu.queue_stall\""));
    assert!(
        lines[10].contains("\"queue\":null,\"fence_value\":null,\"reason\":\"kosm_close_timeout\"}"),
        "{}",
        lines[10]
    );
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn vram_sampler_reports_advisory_working_set_deduplicates_and_never_fabricates_cap_exceeded() {
    let mut sampler = VramSampler::new();
    let mut emitted = Vec::new();
    let mut fp_reads = 0usize;
    let stats = |used, rec| {
        Some(MetalMemoryStats { current_allocated_bytes: used, recommended_max_working_set_bytes: rec })
    };

    // 1. First sample always emits even when inactive.
    sampler.sample(
        false,
        100,
        || stats(400, 1000),
        || {
            fp_reads += 1;
            Some(800)
        },
        |e| emitted.push(e),
    );
    assert_eq!(fp_reads, 1);
    assert_eq!(
        emitted,
        vec![LensEvent::GpuVram {
            used_bytes: Some(400),
            cap_bytes: None,
            recommended_max_bytes: Some(1000),
            footprint_bytes: Some(800),
            hostmem_bytes: 100,
        }]
    );
    emitted.clear();

    // 2. Idle tick with unchanged metal & hostmem skips footprint query and emits nothing.
    sampler.sample(
        false,
        100,
        || stats(400, 1000),
        || {
            fp_reads += 1;
            Some(999)
        },
        |e| emitted.push(e),
    );
    assert_eq!(fp_reads, 1);
    assert!(emitted.is_empty());

    // 3. Active tick with unchanged footprint avoids duplicate GpuVram spam.
    sampler.sample(
        true,
        100,
        || stats(400, 1000),
        || {
            fp_reads += 1;
            Some(800)
        },
        |e| emitted.push(e),
    );
    assert_eq!(fp_reads, 2);
    assert!(emitted.is_empty());

    // 4. Exceeding advisory recommendedMaxWorkingSetSize emits ONLY GpuVram (NO VramCapExceeded).
    sampler.sample(false, 100, || stats(1200, 1000), || Some(1500), |e| emitted.push(e));
    assert_eq!(
        emitted,
        vec![LensEvent::GpuVram {
            used_bytes: Some(1200),
            cap_bytes: None,
            recommended_max_bytes: Some(1000),
            footprint_bytes: Some(1500),
            hostmem_bytes: 100,
        }]
    );
    emitted.clear();

    // 5. Missing Metal device reports used_bytes = None and recommended_max_bytes = None.
    sampler.sample(false, 100, || None, || Some(1500), |e| emitted.push(e));
    assert_eq!(
        emitted,
        vec![LensEvent::GpuVram {
            used_bytes: None,
            cap_bytes: None,
            recommended_max_bytes: None,
            footprint_bytes: Some(1500),
            hostmem_bytes: 100,
        }]
    );
    emitted.clear();

    // 6. Zero advisory recommended max maps to None rather than 0.
    sampler.sample(false, 256, || stats(50, 0), || Some(1500), |e| emitted.push(e));
    assert_eq!(
        emitted,
        vec![LensEvent::GpuVram {
            used_bytes: Some(50),
            cap_bytes: None,
            recommended_max_bytes: None,
            footprint_bytes: Some(1500),
            hostmem_bytes: 256,
        }]
    );
}

#[test]
fn kosm_fault_monitor_classifies_all_guest_metal_and_timeout_errors() {
    const BASE: u64 = 0x1_0000_0000;
    const KBLOCK_GPA: u64 = BASE;
    const KBLOCK_BYTES: u64 = 0x2_0000;
    const HDR_STRIDE: u64 = 0x1000;
    const HDR_BASE: u64 = BASE + KBLOCK_BYTES;

    let memory = for_test(BASE, 0x4_0000);
    let kb = Window::new(&memory, KBLOCK_GPA, KBLOCK_BYTES).unwrap();
    let mut monitor = KosmFaultMonitor::new();
    assert!(monitor.attach(&memory, KBLOCK_GPA, KBLOCK_BYTES));

    // Literal `enum mtl_command_queue_error` values (1..=6) from pinned Mesa `d388e9dfe8df`.
    let cases: &[(u32, u32, u32, LensEvent)] = &[
        (
            1,
            KOSM_ERR_METAL,
            1,
            LensEvent::GpuQueueStall {
                space: Some(1),
                queue: None,
                fence_value: None,
                reason: "guest_metal_timeout",
                slot: None,
                timeout_ms: None,
            },
        ),
        (
            2,
            KOSM_ERR_METAL,
            2,
            LensEvent::GpuFault {
                space: Some(2),
                stopped: false,
                reason: "guest_metal_not_permitted",
                code: Some(2),
            },
        ),
        (
            3,
            KOSM_ERR_METAL,
            3,
            LensEvent::GpuFault {
                space: Some(3),
                stopped: false,
                reason: "guest_metal_out_of_memory",
                code: Some(3),
            },
        ),
        (
            4,
            KOSM_ERR_METAL,
            4,
            LensEvent::GpuFault {
                space: Some(4),
                stopped: true,
                reason: "guest_metal_device_removed",
                code: Some(4),
            },
        ),
        (
            5,
            KOSM_ERR_METAL,
            5,
            LensEvent::GpuFault {
                space: Some(5),
                stopped: true,
                reason: "guest_metal_access_revoked",
                code: Some(5),
            },
        ),
        (
            6,
            KOSM_ERR_METAL,
            6,
            LensEvent::GpuFault {
                space: Some(6),
                stopped: false,
                reason: "guest_metal_internal",
                code: Some(6),
            },
        ),
        (
            7,
            KOSM_ERR_METAL,
            99,
            LensEvent::GpuFault {
                space: Some(7),
                stopped: false,
                reason: "guest_metal_command_queue_error",
                code: Some(99),
            },
        ),
        (
            8,
            KOSM_ERR_METAL,
            0,
            LensEvent::GpuFault {
                space: Some(8),
                stopped: false,
                reason: "guest_metal_command_queue_error",
                code: None,
            },
        ),
        (
            9,
            KOSM_ERR_TIMEOUT,
            0,
            LensEvent::GpuQueueStall {
                space: Some(9),
                queue: None,
                fence_value: None,
                reason: "guest_kosm_timeout",
                slot: None,
                timeout_ms: None,
            },
        ),
        (
            10,
            KOSM_ERR_NO_MEMORY,
            17,
            LensEvent::GpuFault {
                space: Some(10),
                stopped: false,
                reason: "guest_context_lost",
                code: Some(17),
            },
        ),
    ];

    for &(ctx, err, detail, _) in cases {
        let hdr_gpa = HDR_BASE + u64::from(ctx) * HDR_STRIDE;
        let hdr = Window::new(&memory, hdr_gpa, HDR_STRIDE).unwrap();
        init_ctx_header(&hdr, ctx);
        assert!(monitor.observe_ctx_map(&memory, ctx, hdr_gpa, HDR_STRIDE));
        mark_hdr_lost(&hdr, err, detail);
        set_kctx(&kb, ctx as usize, KOSM_STATE_LOST, 0);
    }

    let mut got = Vec::new();
    monitor.poll(|ev| got.push(ev));
    let expected: Vec<LensEvent> = cases.iter().map(|(_, _, _, ev)| ev.clone()).collect();
    assert_eq!(got, expected);

    // Polling again without a new context open must never double-emit.
    got.clear();
    monitor.poll(|ev| got.push(ev));
    assert!(got.is_empty());
}

#[test]
fn kosm_fault_monitor_rejects_cursor_glyphs_handles_close_ack_and_reuse() {
    const BASE: u64 = 0x2_0000_0000;
    const KBLOCK_GPA: u64 = BASE;
    const KBLOCK_BYTES: u64 = 0x2_0000;
    const HDR_A: u64 = BASE + 0x2_0000;
    const HDR_B: u64 = BASE + 0x2_4000;
    const HDR_C: u64 = BASE + 0x2_8000;
    const GLYPH_GPA: u64 = BASE + 0x2_c000;

    let memory = for_test(BASE, 0x3_0000);
    let kb = Window::new(&memory, KBLOCK_GPA, KBLOCK_BYTES).unwrap();
    let hdr_a = Window::new(&memory, HDR_A, 0x4000).unwrap();
    let hdr_b = Window::new(&memory, HDR_B, 0x4000).unwrap();
    let hdr_c = Window::new(&memory, HDR_C, 0x4000).unwrap();
    let glyph = Window::new(&memory, GLYPH_GPA, 0x4000).unwrap();

    let mut monitor = KosmFaultMonitor::new();
    assert!(monitor.attach(&memory, KBLOCK_GPA, KBLOCK_BYTES));

    // 1. Cursor glyph (non-magic bytes) and wrong ctx_index are rejected and do not clobber header.
    init_ctx_header(&hdr_a, 3);
    assert!(monitor.observe_ctx_map(&memory, 3, HDR_A, 0x4000));
    glyph.word(CTX_HDR_MAGIC_OFFSET).unwrap().store(0xdead_beef, Ordering::Release);
    assert!(!monitor.observe_ctx_map(&memory, 3, GLYPH_GPA, 0x4000));
    glyph.word(CTX_HDR_MAGIC_OFFSET).unwrap().store(KOSM_MAGIC, Ordering::Release);
    glyph.word(CTX_HDR_INDEX_OFFSET).unwrap().store(99, Ordering::Release);
    assert!(!monitor.observe_ctx_map(&memory, 3, GLYPH_GPA, 0x4000));

    // 2. Real protocol sequence: (OK, 0) -> (LOST, 0) -> (LOST, serial) must emit ONLY 1 event.
    mark_hdr_lost(&hdr_a, KOSM_ERR_METAL, 3);
    set_kctx(&kb, 3, KOSM_STATE_LOST, 0);
    let mut got = Vec::new();
    monitor.poll(|ev| got.push(ev));
    assert_eq!(
        got,
        vec![LensEvent::GpuFault {
            space: Some(3),
            stopped: false,
            reason: "guest_metal_out_of_memory",
            code: Some(3),
        }]
    );
    got.clear();

    // Close acknowledgement sets `hdr.state = CLOSED` and `kctx.closed = serial` while keeping
    // `kctx.state == LOST`: must NOT emit a duplicate fault.
    hdr_a.word(CTX_HDR_STATE_OFFSET).unwrap().store(KOSM_STATE_CLOSED, Ordering::Release);
    set_kctx(&kb, 3, KOSM_STATE_LOST, 1);
    monitor.poll(|ev| got.push(ev));
    assert!(got.is_empty(), "close ack must not emit duplicate fault: {got:?}");

    // 3. Loss first observed AFTER close preserves real error when `hdr.state == CLOSED`.
    init_ctx_header(&hdr_c, 6);
    assert!(monitor.observe_ctx_map(&memory, 6, HDR_C, 0x4000));
    hdr_c.word(CTX_HDR_ERROR_OFFSET).unwrap().store(KOSM_ERR_METAL, Ordering::Release);
    hdr_c.word(CTX_HDR_ERROR_DETAIL_OFFSET).unwrap().store(5, Ordering::Release);
    hdr_c.word(CTX_HDR_STATE_OFFSET).unwrap().store(KOSM_STATE_CLOSED, Ordering::Release);
    set_kctx(&kb, 6, KOSM_STATE_LOST, 9);
    monitor.poll(|ev| got.push(ev));
    assert_eq!(
        got,
        vec![LensEvent::GpuFault {
            space: Some(6),
            stopped: true,
            reason: "guest_metal_access_revoked",
            code: Some(5),
        }]
    );
    got.clear();
    monitor.poll(|ev| got.push(ev));
    assert!(got.is_empty());

    // 4. Context-slot reuse: zeroed (OK, 0) + new `observe_ctx_map` re-arms detection.
    set_kctx(&kb, 3, KOSM_STATE_OK, 0);
    monitor.poll(|ev| got.push(ev));
    assert!(got.is_empty());

    init_ctx_header(&hdr_b, 3);
    assert!(monitor.observe_ctx_map(&memory, 3, HDR_B, 0x4000));
    mark_hdr_lost(&hdr_b, KOSM_ERR_METAL, 2);
    set_kctx(&kb, 3, KOSM_STATE_LOST, 0);
    monitor.poll(|ev| got.push(ev));
    assert_eq!(
        got,
        vec![LensEvent::GpuFault {
            space: Some(3),
            stopped: false,
            reason: "guest_metal_not_permitted",
            code: Some(2),
        }]
    );
    got.clear();

    // 5. Slot reuse WITHOUT an intermediate poll at (OK, 0) still re-arms on `observe_ctx_map`.
    init_ctx_header(&hdr_a, 3);
    assert!(monitor.observe_ctx_map(&memory, 3, HDR_A, 0x4000));
    mark_hdr_lost(&hdr_a, KOSM_ERR_METAL, 1);
    set_kctx(&kb, 3, KOSM_STATE_LOST, 0);
    monitor.poll(|ev| got.push(ev));
    assert_eq!(
        got,
        vec![LensEvent::GpuQueueStall {
            space: Some(3),
            queue: None,
            fence_value: None,
            reason: "guest_metal_timeout",
            slot: None,
            timeout_ms: None,
        }]
    );
    got.clear();

    // 6. Kernel-block-only loss without any mapped header window still emits guest_context_lost.
    set_kctx(&kb, 15, KOSM_STATE_LOST, 0);
    monitor.poll(|ev| got.push(ev));
    assert_eq!(
        got,
        vec![LensEvent::GpuFault {
            space: Some(15),
            stopped: false,
            reason: "guest_context_lost",
            code: None,
        }]
    );
    got.clear();

    // Detaching clears state cleanly.
    monitor.detach();
    set_kctx(&kb, 20, KOSM_STATE_LOST, 0);
    monitor.poll(|ev| got.push(ev));
    assert!(got.is_empty());
}

#[test]
fn kosm_fault_monitor_detects_header_only_timeout_once_without_spam() {
    const BASE: u64 = 0x4_0000_0000;
    const KBLOCK_GPA: u64 = BASE;
    const KBLOCK_BYTES: u64 = 0x2_0000;
    const HDR_A: u64 = BASE + 0x2_0000;
    const HDR_B: u64 = BASE + 0x2_4000;

    let memory = for_test(BASE, 0x3_0000);
    let kb = Window::new(&memory, KBLOCK_GPA, KBLOCK_BYTES).unwrap();
    let hdr_a = Window::new(&memory, HDR_A, 0x4000).unwrap();
    let hdr_b = Window::new(&memory, HDR_B, 0x4000).unwrap();

    let mut monitor = KosmFaultMonitor::new();
    assert!(monitor.attach(&memory, KBLOCK_GPA, KBLOCK_BYTES));

    // Linux guest driver writes `KOSM_ERR_TIMEOUT` + `KOSM_STATE_LOST` ONLY to `kosm_ctx_header`,
    // leaving `kctx.state == KOSM_STATE_OK`.
    init_ctx_header(&hdr_a, 5);
    assert!(monitor.observe_ctx_map(&memory, 5, HDR_A, 0x4000));
    mark_hdr_lost(&hdr_a, KOSM_ERR_TIMEOUT, 0);

    let mut got = Vec::new();
    monitor.poll(|ev| got.push(ev));
    assert_eq!(
        got,
        vec![LensEvent::GpuQueueStall {
            space: Some(5),
            queue: None,
            fence_value: None,
            reason: "guest_kosm_timeout",
            slot: None,
            timeout_ms: None,
        }]
    );
    got.clear();

    // Toggling `hdr.state` back and forth must NOT re-emit a second event for the same open ctx.
    hdr_a.word(CTX_HDR_STATE_OFFSET).unwrap().store(KOSM_STATE_OK, Ordering::Release);
    monitor.poll(|ev| got.push(ev));
    assert!(got.is_empty());
    mark_hdr_lost(&hdr_a, KOSM_ERR_TIMEOUT, 0);
    monitor.poll(|ev| got.push(ev));
    assert!(got.is_empty());

    // Even if `kctx.state` later also becomes `LOST`, the same open context is not double-reported.
    set_kctx(&kb, 5, KOSM_STATE_LOST, 0);
    monitor.poll(|ev| got.push(ev));
    assert!(got.is_empty());

    // Header-only timeout already closed before first poll (`hdr.state == CLOSED`) still reports once.
    init_ctx_header(&hdr_b, 6);
    assert!(monitor.observe_ctx_map(&memory, 6, HDR_B, 0x4000));
    hdr_b.word(CTX_HDR_ERROR_OFFSET).unwrap().store(KOSM_ERR_TIMEOUT, Ordering::Release);
    hdr_b.word(CTX_HDR_STATE_OFFSET).unwrap().store(KOSM_STATE_CLOSED, Ordering::Release);
    monitor.poll(|ev| got.push(ev));
    assert_eq!(
        got,
        vec![LensEvent::GpuQueueStall {
            space: Some(6),
            queue: None,
            fence_value: None,
            reason: "guest_kosm_timeout",
            slot: None,
            timeout_ms: None,
        }]
    );
    got.clear();

    // A new context open (`observe_ctx_map`) re-arms detection for ctx 5.
    set_kctx(&kb, 5, KOSM_STATE_OK, 0);
    init_ctx_header(&hdr_a, 5);
    assert!(monitor.observe_ctx_map(&memory, 5, HDR_A, 0x4000));
    mark_hdr_lost(&hdr_a, KOSM_ERR_TIMEOUT, 0);
    monitor.poll(|ev| got.push(ev));
    assert_eq!(
        got,
        vec![LensEvent::GpuQueueStall {
            space: Some(5),
            queue: None,
            fence_value: None,
            reason: "guest_kosm_timeout",
            slot: None,
            timeout_ms: None,
        }]
    );
}

#[test]
fn flusher_thread_polls_kosm_faults_without_irq() {
    const BASE: u64 = 0x3_0000_0000;
    const KBLOCK_GPA: u64 = BASE;
    const KBLOCK_BYTES: u64 = 0x2_0000;
    const HDR_GPA: u64 = BASE + KBLOCK_BYTES;

    let dir = temp_dir("flusher-kosm-poll");
    let memory = for_test(BASE, 0x3_0000);
    let kb = Window::new(&memory, KBLOCK_GPA, KBLOCK_BYTES).unwrap();
    let hdr = Window::new(&memory, HDR_GPA, 0x4000).unwrap();
    init_ctx_header(&hdr, 2);

    {
        let mut session = LensSession::open_with_limit(&dir, "vm", DEFAULT_MAX_FILE_BYTES).unwrap();
        let h = session.handle();
        h.attach_kosm_kernel_block(&memory, KBLOCK_GPA, KBLOCK_BYTES);
        h.observe_kosm_ctx_map(&memory, 2, HDR_GPA, 0x4000);
        session.start_flusher_with_interval(Duration::from_millis(25));

        mark_hdr_lost(&hdr, KOSM_ERR_METAL, 4);
        set_kctx(&kb, 2, KOSM_STATE_LOST, 0);

        let log_path = dir.join(LENS_EVENTS_FILE);
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if fs::read_to_string(&log_path)
                .is_ok_and(|s| s.contains("\"reason\":\"guest_metal_device_removed\""))
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        h.detach_kosm();
    }

    let text = fs::read_to_string(dir.join(LENS_EVENTS_FILE)).unwrap();
    assert!(
        text.contains("\"space\":2,\"stopped\":true,\"reason\":\"guest_metal_device_removed\",\"code\":4"),
        "{text}"
    );
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn session_drop_bounds_shutdown_drain_under_sustained_flock_contention() {
    for (suffix, with_flusher) in [("direct", false), ("flusher", true)] {
        let dir = temp_dir(&format!("flock-shutdown-{suffix}"));
        let mut session = LensSession::open_with_limit(&dir, "vm", DEFAULT_MAX_FILE_BYTES).unwrap();
        let holder = fs::File::open(dir.join(LENS_EVENTS_FILE)).unwrap();
        holder.try_lock().expect("acquire exclusive flock on lens log");

        let handle = session.handle();
        for seq in 0..250u64 {
            handle.record_frame_done(seq, seq * 1000, 0, 1920, 1080, true, None);
        }
        if with_flusher {
            session.start_flusher_with_interval(Duration::from_secs(10));
        }

        let start = Instant::now();
        drop(session);
        let elapsed = start.elapsed();
        drop(holder);

        assert!(
            elapsed < Duration::from_millis(1500),
            "{suffix}: LensSession::drop took {elapsed:?} under sustained flock contention"
        );
        assert_eq!(fs::metadata(dir.join(LENS_EVENTS_FILE)).unwrap().len(), 0);
        fs::remove_dir_all(dir).unwrap();
    }
}

#[test]
fn kosm_monitor_retires_header_window_after_normal_close_ack() {
    let mem = for_test(0x4000_0000, 0x40000);
    let kb_gpa = 0x4000_0000u64;
    let hdr_gpa = 0x4002_0000u64;
    let kb = Window::new(&mem, kb_gpa, 0x20000).unwrap();
    let hdr = Window::new(&mem, hdr_gpa, 0x4000).unwrap();
    init_ctx_header(&hdr, 9);

    let mut mon = KosmFaultMonitor::new();
    assert!(mon.attach(&mem, kb_gpa, 0x20000));
    assert!(mon.observe_ctx_map(&mem, 9, hdr_gpa, 0x4000));

    // Ordinary closure: kctx.state stays OK while kctx.closed publishes open_serial.
    set_kctx(&kb, 9, KOSM_STATE_OK, 7);
    let mut events = Vec::new();
    mon.poll(|e| events.push(e));
    assert!(events.is_empty(), "{events:?}");

    // Once retired, stale guest pages must no longer be sampled even if reused with matching words.
    mark_hdr_lost(&hdr, KOSM_ERR_TIMEOUT, 0);
    mon.poll(|e| events.push(e));
    assert!(events.is_empty(), "retired header must not be inspected after normal close: {events:?}");

    // Reopening the same context slot zeroes kctx and attaches a fresh header window cleanly.
    init_ctx_header(&hdr, 9);
    set_kctx(&kb, 9, KOSM_STATE_OK, 0);
    assert!(mon.observe_ctx_map(&mem, 9, hdr_gpa, 0x4000));
    mark_hdr_lost(&hdr, KOSM_ERR_TIMEOUT, 0);
    mon.poll(|e| events.push(e));
    assert_eq!(events.len(), 1, "{events:?}");
    assert!(matches!(
        events[0],
        LensEvent::GpuQueueStall {
            space: Some(9),
            queue: None,
            fence_value: None,
            reason: "guest_kosm_timeout",
            ..
        }
    ));
}

#[test]
fn parse_ctx_id_handles_valid_and_invalid_prefixes() {
    assert_eq!(parse_ctx_id("ctx 0: ok"), Some(0));
    assert_eq!(parse_ctx_id("ctx 42 (app): refused"), Some(42));
    assert_eq!(parse_ctx_id("  ctx 7"), Some(7));
    assert_eq!(parse_ctx_id("ctx 7abc: no"), None);
    assert_eq!(parse_ctx_id("ctx : no"), None);
    assert_eq!(parse_ctx_id("other 7"), None);
}

#[test]
fn host_phys_footprint_and_metal_memory_stats_are_readable() {
    let fp = process_phys_footprint();
    assert!(fp.is_some_and(|bytes| bytes > 0), "unexpected footprint: {fp:?}");
    if let Some(stats) = own::metal_memory_stats() {
        assert!(
            stats.recommended_max_working_set_bytes > 0,
            "expected positive recommendedMaxWorkingSetSize"
        );
    }
}
