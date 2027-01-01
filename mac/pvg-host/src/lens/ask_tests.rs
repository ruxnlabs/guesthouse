// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Tests for on-demand host Lens activation through `<run_dir>/lens-ask`.

use super::tests::temp_dir;
use super::*;
use guesthouse_helper_mac::lens_ask::{AskDepth, LensAskLease};
use guesthouse_helper_mac::lens_log::LENS_EVENTS_FILE;
use std::fs;
use std::sync::atomic::AtomicUsize;

#[test]
fn on_demand_session_stays_quiet_until_asked_and_returns_to_quiet() {
    let dir = temp_dir("on-demand");
    {
        let mut session = LensSession::open_for_run(&dir, "vm", false).unwrap();
        let handle = session.handle();
        assert!(handle.has_session());
        assert!(!handle.is_enabled());
        assert!(handle.has_gpu_ring());
        // While quiet, closures passed to `record` are never called.
        let called = Arc::new(AtomicUsize::new(0));
        let called_c = Arc::clone(&called);
        handle.record(move || {
            called_c.fetch_add(1, Ordering::Relaxed);
            LensEvent::VmPaused
        });
        assert_eq!(called.load(Ordering::Relaxed), 0);

        session.start_flusher_with_interval(Duration::from_millis(20));
        std::thread::sleep(Duration::from_millis(80));
        assert_eq!(fs::metadata(dir.join(LENS_EVENTS_FILE)).unwrap().len(), 0);

        // Acquiring a lease wakes recording without a restart.
        let lease = LensAskLease::acquire(&dir, AskDepth::Light, 0).unwrap().unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while !handle.is_enabled() {
            assert!(Instant::now() < deadline, "session did not wake on lens-ask");
            std::thread::sleep(Duration::from_millis(10));
        }
        handle.record_fault(None, false, "on_demand_probe", None);
        while !fs::read_to_string(dir.join(LENS_EVENTS_FILE))
            .is_ok_and(|s| s.contains("\"reason\":\"on_demand_probe\""))
        {
            assert!(Instant::now() < deadline, "event was not flushed while active");
            std::thread::sleep(Duration::from_millis(10));
        }

        // Dropping the lease returns the session to quiet.
        drop(lease);
        let deadline = Instant::now() + Duration::from_secs(2);
        while handle.is_enabled() {
            assert!(Instant::now() < deadline, "session did not return to quiet");
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn on_demand_activation_absorbs_preexisting_lost_context_and_flushes_pipelines_and_presents_before_drop() {
    use super::monitor::{KBLOCK_CTX_OFFSET, KCTX_STATE_OFFSET, KOSM_STATE_LOST};
    use guesthouse_helper_mac::lens_ask::{GPU_HDR_FLAG_KOSM_READY, read_gpu_ring_header};
    use guesthouse_helper_mac::ram::{Window, for_test};
    use std::sync::atomic::AtomicU64;

    let dir = temp_dir("on-demand-baseline");
    let mem = for_test(0x1000_0000, 0x4_0000);
    let kb_gpa = 0x1000_0000u64;
    let kb = Window::new(&mem, kb_gpa, 0x2_0000).unwrap();

    // Mark context 3 LOST and set lifetime built pipelines to 500 BEFORE any lease is taken.
    kb.word(KBLOCK_CTX_OFFSET + 3 * 256 + KCTX_STATE_OFFSET)
        .unwrap()
        .store(KOSM_STATE_LOST, Ordering::Release);
    let built = Arc::new(AtomicU64::new(500));
    let built_reader = Arc::clone(&built);

    {
        let mut session = LensSession::open_for_run(&dir, "vm", false).unwrap();
        let handle = session.handle();
        handle.attach_kosm_kernel_block(&mem, kb_gpa, 0x2_0000);
        handle.attach_pipelines(move || PipelineCounts {
            built: built_reader.load(Ordering::Relaxed),
            ..PipelineCounts::default()
        });
        session.start_flusher_with_interval(Duration::from_millis(15));

        let lease = LensAskLease::acquire(&dir, AskDepth::Light, 0).unwrap().unwrap();
        // Wait for flusher to acknowledge activation.
        let deadline = Instant::now() + Duration::from_secs(2);
        while !read_gpu_ring_header(&dir).ok().flatten().is_some_and(|h| h.ack_ask_seq >= lease.initial_seq())
        {
            assert!(Instant::now() < deadline, "activation was not acknowledged");
            std::thread::sleep(Duration::from_millis(10));
        }

        // Pre-existing lost context must NOT have been emitted; baseline built=500 was logged.
        let text = fs::read_to_string(dir.join(LENS_EVENTS_FILE)).unwrap();
        assert!(!text.contains("guest_context_lost"), "stale lost context leaked: {text}");
        assert!(text.contains("\"built\":500,"), "baseline pipelines missing: {text}");
        assert_eq!(read_gpu_ring_header(&dir).unwrap().unwrap().flags & GPU_HDR_FLAG_KOSM_READY, 0);

        // Simulate 3 new builds and 15 frame presents in a short command (< 1s rollup window).
        built.store(503, Ordering::Relaxed);
        let surface = ShownSurface { mapping: 1, width: 1920, height: 1080, pitch: 7680 };
        for _ in 0..15 {
            handle.present_now(1, 0, surface, true, None);
            std::thread::sleep(Duration::from_millis(2));
        }

        // Request end-of-command flush while KEEPING the lease alive.
        let flush_seq = lease.request_flush().unwrap().unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while !read_gpu_ring_header(&dir).ok().flatten().is_some_and(|h| h.ack_ask_seq >= flush_seq) {
            assert!(Instant::now() < deadline, "flush was not acknowledged");
            std::thread::sleep(Duration::from_millis(10));
        }

        // Both the updated built=503 count and the present rollup must ALREADY be on disk BEFORE drop!
        let text_before_drop = fs::read_to_string(dir.join(LENS_EVENTS_FILE)).unwrap();
        assert!(!text_before_drop.contains("guest_context_lost"), "{text_before_drop}");
        assert!(
            text_before_drop.contains("\"built\":503,"),
            "updated pipelines missing before drop: {text_before_drop}"
        );
        assert!(
            text_before_drop.contains("\"kind\":\"gpu.present\""),
            "present rollup missing before drop: {text_before_drop}"
        );
        drop(lease);
    }
    fs::remove_dir_all(dir).unwrap();
}
