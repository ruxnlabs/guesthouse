use super::counts::note_zero_copy;
use super::fence::ActiveDirect;
use super::*;

#[test]
fn idle_export_env_toggle() {
    assert!(!idle_export_enabled(None, None));
    assert!(!idle_export_enabled(Some("0"), Some("1")));
    assert!(!idle_export_enabled(Some("1"), None));
    assert!(!idle_export_enabled(Some("1"), Some("0")));
    assert!(idle_export_enabled(Some("1"), Some("1")));
    assert!(idle_export_enabled(Some("sync"), None));
    assert!(idle_export_enabled(Some("sync"), Some("1")));
}

#[test]
fn idle_deferral_reader_reconnect_and_wait_pipelined_told() {
    let mut plan = Plan::default();
    let start = Instant::now();

    // First frame submits immediately (no prior submission) and takes `untold` into Metal's
    // completion handler when wait-pipelined.
    plan.frame();
    assert!(!plan.defer(start, 0, false, false));
    plan.submitted(start);
    plan.tried(&Outcome::Published);
    assert!(!plan.try_again());
    assert_eq!(reply_action(&Outcome::Published, true), ReplyAction::AnswerNow);

    // Next flip arrives 16 ms later with 0 readers and a GPU wait fence attached:
    // export defers the unwatched copy, marks the picture owed, and MUST answer `untold`
    // immediately so the guest flip never hangs.
    let t1 = start + Duration::from_millis(16);
    plan.frame();
    assert!(plan.defer(t1, 0, false, false));
    plan.tried(&Outcome::Deferred);
    assert!(plan.try_again());
    assert_eq!(reply_action(&Outcome::Deferred, true), ReplyAction::AnswerNow);
    assert_eq!(reply_action(&Outcome::Deferred, false), ReplyAction::AnswerNow);

    // A reader reconnects at 20 ms: `defer` returns false immediately and the owed frame
    // can be submitted right away.
    let t2 = start + Duration::from_millis(20);
    assert!(!plan.defer(t2, 1, false, false));

    // If a slot is busy while wait-pipelined, `NoSlot` holds `untold` until a slot frees up,
    // whereas non-wait frames answer immediately; `Refused` always reports refusal.
    assert_eq!(reply_action(&Outcome::NoSlot, true), ReplyAction::HoldForSlot);
    assert_eq!(reply_action(&Outcome::NoSlot, false), ReplyAction::AnswerNow);
    assert_eq!(reply_action(&Outcome::Refused, true), ReplyAction::Refused);
    plan.tried(&Outcome::NoSlot);
    assert!(plan.try_again());
    plan.tried(&Outcome::Published);
    assert!(!plan.try_again());
}

#[test]
fn slot_reallocation_tracks_format_as_well_as_size() {
    assert!(needs_new_slots(None, 1280, 760, FORMAT_BGRA));
    assert!(!needs_new_slots(Some((1280, 760, FORMAT_BGRA)), 1280, 760, FORMAT_BGRA));
    assert!(needs_new_slots(Some((1280, 760, FORMAT_BGRA)), 1280, 760, FORMAT_RGHA));
    assert!(!needs_new_slots(Some((1280, 760, FORMAT_RGHA)), 1280, 760, FORMAT_RGHA));
    assert!(needs_new_slots(Some((1280, 760, FORMAT_RGHA)), 1920, 1080, FORMAT_RGHA));
}

#[test]
fn hdr_slots_follow_what_the_readers_take() {
    assert_eq!(slot_format(FORMAT_L10B, true), FORMAT_L10B);
    assert_eq!(slot_format(FORMAT_L10B, false), FORMAT_L10R);
    for format in [FORMAT_BGRA, FORMAT_L10R, FORMAT_RGHA] {
        assert_eq!(slot_format(format, false), format);
    }
}

#[test]
fn zero_copy_env_default_on_and_opt_out() {
    assert!(zero_copy_scanout_from_env(None));
    assert!(zero_copy_scanout_from_env(Some("")));
    assert!(zero_copy_scanout_from_env(Some("1")));
    assert!(zero_copy_scanout_from_env(Some("true")));
    assert!(!zero_copy_scanout_from_env(Some("0")));
    assert!(!zero_copy_scanout_from_env(Some("false")));
    assert!(!zero_copy_scanout_from_env(Some("OFF")));
}

#[test]
fn the_status_line_has_every_count() {
    let counts = Counts::default();
    counts.readers.store(2, Ordering::Relaxed);
    counts.published.store(3, Ordering::Relaxed);
    counts.skipped.store(2, Ordering::Relaxed);
    let copied = Mutex::new(None);
    for (mapping, format) in [
        (own::OWN | 1, FORMAT_BGRA),
        (1, FORMAT_RGHA),
        (own::OWN | 2, FORMAT_RGHA),
        (own::OWN | 3, FORMAT_L10R),
        (own::OWN | 5, FORMAT_L10B),
    ] {
        note_copied(
            &counts,
            &copied,
            0,
            ShownSurface { mapping, width: 64, height: 32, pitch: 512 },
            format,
            125_000,
        );
    }
    note_zero_copy(
        &counts,
        &copied,
        0,
        ShownSurface { mapping: own::OWN | 4, width: 64, height: 32, pitch: 512 },
    );
    counts.zero_copy_fallbacks.fetch_add(1, Ordering::Relaxed);
    counts.zero_copy_fence_timeouts.fetch_add(2, Ordering::Relaxed);
    assert_eq!(
        counts.line(),
        " readers 2 published 3 skipped 2 dropped 0 failed 0 kosm off shown 0 refused 0 cursor 0 owned_copies 4 mapped_copies 1 owned_fp16_copies 1 owned_pq_copies 2 zero_copy_frames 1 blit_frames 5 zero_copy_fallbacks 1 zero_copy_fence_timeouts 2"
    );
    assert_eq!(
        counts.copy_stats_line(),
        "ok blits 5 blit_ns 625000 zero_copy_frames 1 blit_frames 5 zero_copy_fallbacks 1 zero_copy_fence_timeouts 2"
    );
}

#[test]
fn zero_copy_reader_release_fence_soak_prevents_guest_reader_overlap() {
    use std::sync::atomic::{AtomicBool, AtomicUsize};

    // Simulate a double-buffered guest swapchain (buffers 0 and 1), a publisher using
    // DirectFenceQueue, and a concurrent reader thread that holds the shown slot across a random
    // short display interval before releasing it. Assert ZERO writer/reader overlaps over 500 frames.
    const FRAMES: u64 = 500;
    let reader_holds = Arc::new([AtomicBool::new(false), AtomicBool::new(false)]);
    let overlaps = Arc::new(AtomicUsize::new(0));
    let (frame_tx, frame_rx) = std::sync::mpsc::channel::<(u32, i32)>();
    let (rel_tx, rel_rx) = std::sync::mpsc::channel::<(u32, i32)>();

    let holds_r = Arc::clone(&reader_holds);
    let reader = std::thread::spawn(move || {
        let mut shown: Option<(u32, i32)> = None;
        while let Ok((g, slot)) = frame_rx.recv() {
            // Brief simulated GPU read before swapping displayed slot and releasing the previous one.
            if (slot as u32 + g).is_multiple_of(7) {
                std::thread::yield_now();
            }
            if let Some((old_gen, old_slot)) = shown.replace((g, slot)) {
                holds_r[old_slot as usize].store(false, Ordering::Release);
                let _ = rel_tx.send((old_gen, old_slot));
            }
        }
        if let Some((old_gen, old_slot)) = shown {
            holds_r[old_slot as usize].store(false, Ordering::Release);
            let _ = rel_tx.send((old_gen, old_slot));
        }
    });

    let mut fences = DirectFenceQueue::default();
    let acked = Arc::new(AtomicU64::new(0));
    let mut backbuf = 0usize;

    for seq in 1..=FRAMES {
        // Guest writes into `backbuf`: MUST NOT be held by any reader!
        if reader_holds[backbuf].load(Ordering::Acquire) {
            overlaps.fetch_add(1, Ordering::Relaxed);
        }

        // Publisher acquires `backbuf`, marks reader hold BEFORE publishing, and sends to reader.
        let slot = backbuf as i32;
        reader_holds[backbuf].store(true, Ordering::Release);
        frame_tx.send((1, slot)).unwrap();

        let acked_c = Arc::clone(&acked);
        let told: ShowTold = Arc::new(move |s, ok| {
            assert!(ok, "flip {s} failed unexpectedly");
            let prev = acked_c.swap(s, Ordering::AcqRel);
            assert!(s > prev, "non-monotonic flip ack {s} <= {prev}");
        });
        fences.on_committed(
            Some(ActiveDirect { generation: 1, slot, mapping: own::OWN | (slot as u32 + 1) }),
            Some((seq, told)),
            true,
            Instant::now(),
        );

        // Wait until the fence queue acknowledges `seq` (driven by reader release wakeups).
        loop {
            let out =
                fences.poll(Instant::now(), |_, s| reader_holds[s as usize].load(Ordering::Acquire), |_| {});
            assert_eq!(out.fence_timeouts, 0, "unexpected fence timeout during normal soak");
            if acked.load(Ordering::Acquire) == seq {
                break;
            }
            let _ = rel_rx.recv_timeout(Duration::from_millis(5));
        }
        // Flip to `backbuf` is now acknowledged: guest reclaims the *other* buffer for next frame.
        backbuf ^= 1;
    }

    drop(frame_tx);
    reader.join().unwrap();
    assert_eq!(overlaps.load(Ordering::Relaxed), 0, "detected reader/writer overlap on zero-copy buffer");
    assert_eq!(acked.load(Ordering::Acquire), FRAMES);
}

#[test]
fn deferred_and_noslot_retried_surface_retains_original_seq() {
    use crate::lens::LensSession;
    use guesthouse_helper_mac::lens_log::{DEFAULT_MAX_FILE_BYTES, LENS_EVENTS_FILE};

    unsafe extern "C" {
        fn CFRetain(cf: *const c_void) -> *const c_void;
    }

    let Some(queue) = own::Queue::new() else {
        return;
    };
    let pid = std::process::id();
    let dir = std::env::temp_dir().join(format!("gh-pvg-export-seq-{pid}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let src_pub = Publisher::open(&format!("guesthouse.test-seq-src-{pid}")).unwrap();
    // SAFETY: `queue.metal_device()` lives as long as `queue`.
    let src_made = unsafe { src_pub.resize(queue.metal_device(), own::SLOT_USAGE, 64, 64, FORMAT_BGRA) };
    assert!(src_made > 0);
    let src_slot = src_pub.acquire().unwrap();
    let dst_pub = Arc::new(Publisher::open(&format!("guesthouse.test-seq-dst-{pid}")).unwrap());
    let (wake_tx, wake_rx) = std::sync::mpsc::channel();
    let session = LensSession::open_raw_with_limit(&dir, "seq-vm", DEFAULT_MAX_FILE_BYTES).unwrap();
    let counts = Arc::new(Counts::default());
    let in_flight = Arc::new(AtomicUsize::new(0));
    let mut export = Export {
        publisher: Arc::clone(&dst_pub),
        release_wake: ReleaseWake(std::ptr::null_mut()),
        fences: DirectFenceQueue::default(),
        next_fence_deadline: None,
        own: Some(queue),
        texture: None,
        iosurface: None,
        wait: None,
        counts: Arc::clone(&counts),
        in_flight: Arc::clone(&in_flight),
        gpu_sync: false,
        zero_copy_enabled: false,
        wake: wake_tx,
        plan: Plan::default(),
        idle_export: true,
        snapshot: None,
        cursor_shown: false,
        cursor_dirty: false,
        kosm_cursor: None,
        size: None,
        surface: None,
        surface_seq: 0,
        surface_format: FORMAT_BGRA,
        untold: None,
        copied: Arc::new(Mutex::new(None)),
        early: None,
        early_seen: false,
        lens: session.handle(),
    };

    let make_show = |seq: u64, told: ShowTold| {
        // SAFETY: `src_slot.texture` stays alive until `src_pub.cancel(src_slot)` below;
        // `CFRetain` hands `own::Texture` its own +1 retain count.
        let tex = unsafe { own::Texture::from_retained(CFRetain(src_slot.texture).cast_mut()) };
        Shown::Surface(Show {
            surface: ShownSurface { mapping: own::OWN | 1, width: 64, height: 64, pitch: 256 },
            format: FORMAT_BGRA,
            seq,
            told,
            texture: tex,
            iosurface: None,
            wait: None,
        })
    };
    let acks = Arc::new(Mutex::new(Vec::new()));
    let acks_c = Arc::clone(&acks);
    let told: ShowTold = Arc::new(move |seq, ok| acks_c.lock().unwrap().push((seq, ok)));

    // 1. Force `Outcome::NoSlot` via `in_flight == MAX_IN_FLIGHT`: `try_now` answers `untold`
    // immediately while keeping `surface_seq == 41` for the retry publish.
    in_flight.store(MAX_IN_FLIGHT, Ordering::Release);
    export.take(make_show(41, Arc::clone(&told)));
    export.try_now(true);
    assert!(export.untold.is_none());
    assert!(export.plan.try_again());
    assert_eq!(export.surface_seq, 41);

    in_flight.store(0, Ordering::Release);
    export.try_now(false);
    export.drain_in_flight(&wake_rx);
    assert!(!export.plan.try_again());

    // 2. Immediately send `seq = 42` with 0 readers -> `Outcome::Deferred`: `untold` is taken
    // while `surface_seq` remains `42` until the snapshot forces publication.
    export.take(make_show(42, Arc::clone(&told)));
    export.try_now(true);
    assert!(export.untold.is_none());
    assert!(export.plan.try_again());
    assert_eq!(export.surface_seq, 42);

    let (snap_tx, _snap_rx) = std::sync::mpsc::channel();
    export.request(snap_tx);
    export.try_now(false);
    export.drain_in_flight(&wake_rx);

    // 3. `forget` and `display_takes_over` both reset `surface_seq` to 0.
    export.forget(own::OWN | 1);
    assert_eq!(export.surface_seq, 0);
    export.take(make_show(99, Arc::clone(&told)));
    assert_eq!(export.surface_seq, 99);
    export.display_takes_over(false);
    assert_eq!(export.surface_seq, 0);

    drop(export);
    drop(session);
    src_pub.cancel(src_slot);

    assert_eq!(*acks.lock().unwrap(), vec![(41, true), (42, true), (99, false)]);
    let text = std::fs::read_to_string(dir.join(LENS_EVENTS_FILE)).unwrap();
    let presents: Vec<&str> = text.lines().filter(|l| l.contains("\"kind\":\"gpu.present\"")).collect();
    assert_eq!(presents.len(), 2, "{text}");
    assert!(presents[0].contains("\"seq\":41,"), "{}", presents[0]);
    assert!(presents[1].contains("\"seq\":42,"), "{}", presents[1]);
    assert!(!text.contains("\"seq\":0,"), "retried frame lost original seq:\n{text}");
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn new_slots_failure_distinguishes_missing_queue_from_slot_alloc_without_cap_exceeded() {
    use crate::lens::LensSession;
    use guesthouse_helper_mac::lens_log::{DEFAULT_MAX_FILE_BYTES, LENS_EVENTS_FILE};

    let dir = std::env::temp_dir().join(format!("gh-pvg-export-slots-fail-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    {
        let session = LensSession::open_with_limit(&dir, "vm", DEFAULT_MAX_FILE_BYTES).unwrap();
        let h = session.handle();
        record_new_slots_failure(&h, 0, 1080, 0, false);
        record_new_slots_failure(&h, 1920, 1080, 8, true);
        record_new_slots_failure(&h, 1920, 1080, 0, false);
        record_new_slots_failure(&h, 1920, 1080, 0, true);
    }

    let text = std::fs::read_to_string(dir.join(LENS_EVENTS_FILE)).unwrap();
    assert!(!text.contains("\"cap_exceeded\""), "{text}");
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 2, "{text}");
    assert!(lines[0].contains("\"reason\":\"export_metal_queue_unavailable\""));
    assert!(lines[1].contains("\"reason\":\"export_slot_alloc_failed\""));
    std::fs::remove_dir_all(dir).unwrap();
}
