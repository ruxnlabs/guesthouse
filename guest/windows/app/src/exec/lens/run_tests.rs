use super::*;
use guesthouse_guest_exec::{LensMode, LensOpen, LensResult, LensSignal};
use std::sync::atomic::{AtomicBool, Ordering};

struct ResetDisabled;

impl Drop for ResetDisabled {
    fn drop(&mut self) {
        set_disabled(false);
    }
}

fn lock_run_tests() -> std::sync::MutexGuard<'static, ()> {
    super::lock_test_state()
}

/// Longer than any limit in these tests, and short enough for a test that fails.
const SLOW: Duration = Duration::from_secs(3);
/// What a busy PC may add to a limit.
const SLACK: Duration = Duration::from_millis(700);

fn soon() -> Instant {
    Instant::now() + Duration::from_millis(100)
}

fn exited(code: i64) -> ExecResultPayload {
    ExecResultPayload { exit_code: Some(code), ..Default::default() }
}

fn notes(result: &ExecResultPayload) -> Vec<String> {
    let events = result.lens.iter().flat_map(|lens| &lens.lens_events);
    let status = events.into_iter().find(|event| event["kind"] == "lens.status");
    let notes = status.and_then(|event| event["data"]["notes"].as_array().cloned()).unwrap_or_default();
    notes.iter().filter_map(|note| note.as_str().map(str::to_owned)).collect()
}

/// Waits for the command's end, and says this data.
fn answers(ears: &Ears) {
    ears.is_ready();
    while let Ok(word) = ears.words.recv() {
        if let Word::Over { exit_code, error, .. } = word {
            let mut data = Box::new(ExecResultPayload { exit_code, error, ..Default::default() });
            data.lens = Some(Box::new(LensResult { lens_events_dropped: Some(7), ..Default::default() }));
            return ears.say(data);
        }
    }
}

#[test]
fn the_data_of_a_capture_that_is_in_time_is_in_the_result() {
    let _guard = lock_run_tests();
    let mut lens = LensRun::start(None, answers);
    while !lens.lets_start() {
        thread::yield_now();
    }
    lens.command_starts(None);
    lens.over(Some(3), None);
    let mut result = exited(3);
    lens.finish(&mut result, || None);
    assert_eq!((result.exit_code, result.lens.unwrap().lens_events_dropped), (Some(3), Some(7)));
    assert!(drain(Duration::from_secs(1)));
}

#[test]
fn a_capture_that_is_slow_to_start_holds_the_command_up_only_for_a_moment() {
    let _guard = lock_run_tests();
    let started = Instant::now();
    let lens = LensRun::start(None, |_| thread::sleep(Duration::from_millis(700)));
    assert!(!lens.lets_start());
    while !lens.lets_start() {
        thread::sleep(Duration::from_millis(5));
    }
    assert!(started.elapsed() < START_FOR + SLACK);
    assert!(drain(Duration::from_secs(2)));
}

#[test]
fn a_result_is_never_later_than_the_command_s_limit_allows() {
    let _guard = lock_run_tests();
    let mut lens = LensRun::start(Some(soon()), |ears| {
        ears.is_ready();
        thread::sleep(Duration::from_millis(400));
    });
    let started = Instant::now();
    lens.over(Some(0), None);
    let mut result = exited(0);
    lens.finish(&mut result, || None);
    assert!(started.elapsed() < SLACK);
    assert_eq!(result.exit_code, Some(0));
    assert_eq!(notes(&result), [TOO_LATE]);
    let lens = result.lens.unwrap();
    assert_eq!(lens.lens_digest.unwrap().signal, LensSignal::Unknown);
    assert!(lens.clock_sync.is_none());
    assert!(drain(Duration::from_secs(2)));
}

#[test]
fn a_cancel_that_comes_while_the_data_is_waited_for_shortens_the_wait() {
    let _guard = lock_run_tests();
    let mut lens = LensRun::start(None, |_| thread::sleep(Duration::from_millis(400)));
    lens.over(Some(0), None);
    let (started, wanted) = (Instant::now(), soon());
    let mut result = exited(0);
    lens.finish(&mut result, || Some(wanted));
    assert!(started.elapsed() < SLACK);
    assert_eq!(notes(&result), [TOO_LATE]);
    assert!(drain(Duration::from_secs(2)));
}

#[test]
fn a_capture_that_broke_loses_nothing_but_its_data() {
    let _guard = lock_run_tests();
    let mut lens = LensRun::start(None, |_| {});
    let started = Instant::now();
    lens.over(Some(0xC000_0005), None);
    let mut result = exited(0xC000_0005);
    lens.finish(&mut result, || None);
    assert!(started.elapsed() < SLACK);
    assert_eq!(notes(&result), [NOT_STARTED]);
    // The exit code says this much by itself.
    assert_eq!(result.lens.unwrap().lens_digest.unwrap().signal, LensSignal::Crash);
    assert!(drain(Duration::from_secs(1)));
}

#[test]
fn the_nearest_limit_counts() {
    let _guard = lock_run_tests();
    let now = Instant::now();
    let (near, far) = (now + Duration::from_secs(1), now + Duration::from_secs(60));
    let mut lens = LensRun::start(Some(far), |_| {});
    assert_eq!(lens.until(now), now + FINISH_FOR);
    lens.result_by(near);
    assert_eq!(lens.until(now), near);
    assert!(drain(Duration::from_secs(1)));
}

#[test]
fn disabled_mixed_mode_blocks_lens_mode_on_without_starting_capture() {
    let _guard = lock_run_tests();
    let _reset = ResetDisabled;
    set_disabled(true);
    assert!(is_disabled());

    for mode in [LensMode::On, LensMode::Auto] {
        let invoked = std::sync::Arc::new(AtomicBool::new(false));
        let ran = std::sync::Arc::new(AtomicBool::new(false));
        let cfg = LensOpen { mode, ..LensOpen::default() };
        let invoked_flag = std::sync::Arc::clone(&invoked);
        let ran_flag = std::sync::Arc::clone(&ran);
        let mut lens = start_for_request(Some(&cfg), None, move |_| {
            invoked_flag.store(true, Ordering::SeqCst);
            move |_: &Ears| {
                ran_flag.store(true, Ordering::SeqCst);
            }
        })
        .expect("LensMode::On and Auto still attach a status result");
        assert!(!lens.is_active(), "disabled Lens must not spawn an active capture");
        assert!(lens.lets_start(), "disabled Lens must not delay command start");
        assert!(!invoked.load(Ordering::SeqCst), "make_capture must not be invoked when disabled");
        assert!(!ran.load(Ordering::SeqCst), "capture thread must not run when disabled");

        lens.over(Some(0), None);
        let mut result = exited(0);
        lens.finish(&mut result, || None);
        assert_eq!(notes(&result), [DISABLED_BY_PEER]);
        let payload = result.lens.unwrap();
        assert_eq!(payload.lens_digest.unwrap().signal, LensSignal::Unknown);
        assert!(payload.clock_sync.is_none());
    }

    // LensMode::Off remains a no-op returning None.
    let off = LensOpen { mode: LensMode::Off, ..LensOpen::default() };
    assert!(start_for_request(Some(&off), None, |_| |_: &Ears| {}).is_none());
    assert!(drain(Duration::from_millis(100)));
}

#[test]
fn drain_reports_false_while_a_capture_remains_running_and_true_once_finished() {
    let _guard = lock_run_tests();
    let (release_tx, release_rx) = channel::<()>();
    let _lens = LensRun::start(None, move |ears| {
        ears.is_ready();
        let _ = release_rx.recv_timeout(SLOW);
    });
    assert!(!drain(Duration::from_millis(60)), "drain must return false when a capture is still running");
    let _ = release_tx.send(());
    assert!(drain(Duration::from_secs(2)), "drain must return true once active captures finish");
}

#[test]
fn disabling_after_place_take_aborts_spawn_releases_place_and_reports_disabled() {
    let _guard = lock_run_tests();
    let _reset = ResetDisabled;
    set_disabled(false);
    assert!(drain(Duration::ZERO));

    let ran = std::sync::Arc::new(AtomicBool::new(false));
    let ran_flag = std::sync::Arc::clone(&ran);
    let mut lens = LensRun::start_with_hook(
        None,
        move |_: &Ears| {
            ran_flag.store(true, Ordering::SeqCst);
        },
        || {
            assert_eq!(RUNNING.load(Ordering::SeqCst), 1, "Place::take must increment RUNNING first");
            set_disabled(true);
        },
    );

    assert_eq!(RUNNING.load(Ordering::SeqCst), 0, "aborted start must drop Place and restore RUNNING");
    assert!(drain(Duration::ZERO), "drain must immediately see zero running captures");
    assert!(!lens.is_active(), "re-checked disabled start must not report an active capture");
    assert!(lens.lets_start(), "re-checked disabled start must not delay command start");
    assert!(!ran.load(Ordering::SeqCst), "capture thread must not run when disabled after Place::take");

    lens.over(Some(0), None);
    let mut result = exited(0);
    lens.finish(&mut result, || None);
    assert_eq!(notes(&result), [DISABLED_BY_PEER]);
    let payload = result.lens.unwrap();
    assert_eq!(payload.lens_digest.unwrap().signal, LensSignal::Unknown);
    assert!(payload.clock_sync.is_none());
}

#[test]
fn concurrent_start_never_spawns_capture_after_disable_and_drain() {
    let _guard = lock_run_tests();
    let _reset = ResetDisabled;
    for _ in 0..32 {
        set_disabled(false);
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(5));
        let drained = std::sync::Arc::new(AtomicBool::new(false));
        let started_after_drain = std::sync::Arc::new(AtomicBool::new(false));
        let mut workers = Vec::new();
        for _ in 0..4 {
            let barrier = std::sync::Arc::clone(&barrier);
            let drained = std::sync::Arc::clone(&drained);
            let started_after_drain = std::sync::Arc::clone(&started_after_drain);
            workers.push(thread::spawn(move || {
                barrier.wait();
                let lens = LensRun::start(None, move |_| {
                    if drained.load(Ordering::SeqCst) {
                        started_after_drain.store(true, Ordering::SeqCst);
                    }
                });
                drop(lens);
            }));
        }
        barrier.wait();
        set_disabled(true);
        assert!(drain(Duration::from_secs(2)));
        drained.store(true, Ordering::SeqCst);
        for worker in workers {
            worker.join().unwrap();
        }
        assert!(
            !started_after_drain.load(Ordering::SeqCst),
            "no capture may run after set_disabled(true) + drain() completes"
        );
    }
}

#[test]
fn place_stays_held_until_after_capture_lease_drop_completes() {
    let _guard = lock_run_tests();
    let _reset = ResetDisabled;
    set_disabled(false);
    assert!(drain(Duration::ZERO));

    struct LeaseDropGuard {
        in_drop_tx: Sender<()>,
        allow_drop_rx: Receiver<()>,
        running_during_drop: std::sync::Arc<AtomicUsize>,
    }

    impl Drop for LeaseDropGuard {
        fn drop(&mut self) {
            self.running_during_drop.store(RUNNING.load(Ordering::SeqCst), Ordering::SeqCst);
            let _ = self.in_drop_tx.send(());
            let _ = self.allow_drop_rx.recv_timeout(SLOW);
        }
    }

    let (in_drop_tx, in_drop_rx) = channel();
    let (allow_drop_tx, allow_drop_rx) = channel();
    let running_during_drop = std::sync::Arc::new(AtomicUsize::new(0));
    let seen_running = std::sync::Arc::clone(&running_during_drop);

    let lens = LensRun::start(None, move |ears| {
        let _lease = LeaseDropGuard { in_drop_tx, allow_drop_rx, running_during_drop: seen_running };
        ears.is_ready();
        // Returning immediately drops `_lease` (simulating `EtwLease::end()` / `DumpLease::drop()`).
    });
    in_drop_rx.recv_timeout(SLOW).expect("capture must enter lease Drop");
    assert!(
        running_during_drop.load(Ordering::SeqCst) >= 1,
        "RUNNING must still include this capture while its leases are dropping"
    );
    assert!(
        !drain(Duration::from_millis(60)),
        "drain must not return true while a capture's ETW/Dump lease teardown is still running"
    );
    let _ = allow_drop_tx.send(());
    assert!(drain(Duration::from_secs(2)), "drain must succeed once lease teardown completes");
    drop(lens);
}
