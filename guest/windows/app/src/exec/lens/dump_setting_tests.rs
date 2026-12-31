use super::DumpGate;
#[cfg(windows)]
use super::{COUNT, KIND, MARK, Place, delete_key, number};
#[cfg(windows)]
use crate::broker::windows::rendezvous::Key;
use std::io::ErrorKind;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::channel;
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::{Duration, Instant};
#[cfg(windows)]
use windows_sys::Win32::System::Registry::{HKEY_CURRENT_USER, KEY_QUERY_VALUE, REG_OPTION_VOLATILE};

#[test]
fn take_and_watch_are_rejected_after_clear_own_on_shutdown() {
    let gate = DumpGate::new();
    let key_present = AtomicBool::new(false);
    let make_calls = AtomicUsize::new(0);
    let add_calls = AtomicUsize::new(0);
    let clean_calls = AtomicUsize::new(0);

    // Before shutdown, taking a lease and watching a program succeed.
    let is_own = gate
        .take(|| {
            make_calls.fetch_add(1, Ordering::SeqCst);
            key_present.store(true, Ordering::SeqCst);
            Ok(true)
        })
        .expect("take before shutdown must succeed");
    assert!(is_own);
    assert!(key_present.load(Ordering::SeqCst));
    assert!(gate.watch(|| {
        add_calls.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }));
    assert_eq!((make_calls.load(Ordering::SeqCst), add_calls.load(Ordering::SeqCst)), (1, 1));

    // Forced shutdown cleans the key even while a detached lease is still outstanding.
    assert!(gate.clear_own_on_shutdown_within(Duration::from_secs(1), || {
        clean_calls.fetch_add(1, Ordering::SeqCst);
        key_present.store(false, Ordering::SeqCst);
    }));
    assert!(!key_present.load(Ordering::SeqCst));
    assert_eq!(clean_calls.load(Ordering::SeqCst), 1);

    // Late take after shutdown must be rejected without touching the registry.
    let err = gate
        .take(|| {
            make_calls.fetch_add(1, Ordering::SeqCst);
            key_present.store(true, Ordering::SeqCst);
            Ok(true)
        })
        .expect_err("take after clear_own_on_shutdown_within must fail");
    assert_eq!(err.kind(), ErrorKind::Interrupted);
    assert_eq!(make_calls.load(Ordering::SeqCst), 1, "make must not be invoked after shutdown");
    assert!(!key_present.load(Ordering::SeqCst), "key must not be recreated after shutdown");

    // Late watch, leftover cleanup, and release of the earlier lease must not touch the registry.
    assert!(!gate.watch(|| {
        add_calls.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }));
    assert_eq!(add_calls.load(Ordering::SeqCst), 1, "watch must not run after shutdown");
    gate.clear_leftover(|| {
        clean_calls.fetch_add(1, Ordering::SeqCst);
    });
    gate.release(|| {
        clean_calls.fetch_add(1, Ordering::SeqCst);
    });
    assert_eq!(clean_calls.load(Ordering::SeqCst), 1, "no redundant cleanup after shutdown");
}

#[test]
fn concurrent_take_and_clear_own_on_shutdown_never_leaves_key_behind() {
    for _ in 0..64 {
        let gate = Arc::new(DumpGate::new());
        let key_present = Arc::new(AtomicBool::new(false));
        let barrier = Arc::new(Barrier::new(5));
        let mut workers = Vec::new();
        for _ in 0..4 {
            let gate = Arc::clone(&gate);
            let key_present = Arc::clone(&key_present);
            let barrier = Arc::clone(&barrier);
            workers.push(thread::spawn(move || {
                barrier.wait();
                match gate.take(|| {
                    key_present.store(true, Ordering::SeqCst);
                    Ok(true)
                }) {
                    Ok(true) => {
                        let _ = gate.watch(|| Ok(()));
                        gate.release(|| {
                            key_present.store(false, Ordering::SeqCst);
                        });
                    }
                    Ok(false) => panic!("unexpected non-own lease"),
                    Err(err) => assert_eq!(err.kind(), ErrorKind::Interrupted),
                }
            }));
        }
        barrier.wait();
        assert!(gate.clear_own_on_shutdown_within(Duration::from_secs(2), || {
            key_present.store(false, Ordering::SeqCst);
        }));
        for worker in workers {
            worker.join().unwrap();
        }
        assert!(
            !key_present.load(Ordering::SeqCst),
            "no late DumpLease::take may recreate a cleaned LocalDumps key after shutdown"
        );
    }
}

#[test]
fn blocked_dump_gate_returns_within_budget_reaches_etw_fallback_and_blocks_late_calls() {
    let gate = Arc::new(DumpGate::new());
    let key_present = Arc::new(AtomicBool::new(false));
    let clean_calls = Arc::new(AtomicUsize::new(0));
    let make_calls = Arc::new(AtomicUsize::new(0));
    let add_calls = Arc::new(AtomicUsize::new(0));
    let etw_fallback_reached = Arc::new(AtomicBool::new(false));
    let (entered_tx, entered_rx) = channel::<()>();
    let (release_tx, release_rx) = channel::<()>();

    // Simulate a paused capture thread holding `DumpGate`'s mutex inside `take()`.
    let paused_gate = Arc::clone(&gate);
    let paused_key = Arc::clone(&key_present);
    let paused = thread::spawn(move || {
        paused_gate.take(|| {
            paused_key.store(true, Ordering::SeqCst);
            let _ = entered_tx.send(());
            let _ = release_rx.recv_timeout(Duration::from_secs(5));
            Ok(true)
        })
    });
    entered_rx.recv_timeout(Duration::from_secs(2)).expect("paused capture must acquire DumpGate");

    // Start queued take/watch threads before shutdown so they pass the atomic pre-check and block
    // on the mutex; once released after a timed-out shutdown, the under-lock latch must reject them.
    let waiting_gate = Arc::clone(&gate);
    let waiting_make_calls = Arc::clone(&make_calls);
    let (waiting_started_tx, waiting_started_rx) = channel::<()>();
    let waiting_take = thread::spawn(move || {
        let _ = waiting_started_tx.send(());
        waiting_gate.take(|| {
            waiting_make_calls.fetch_add(1, Ordering::SeqCst);
            Ok(true)
        })
    });
    let waiting_watch_gate = Arc::clone(&gate);
    let waiting_add_calls = Arc::clone(&add_calls);
    let (waiting_watch_tx, waiting_watch_rx) = channel::<()>();
    let waiting_watch = thread::spawn(move || {
        let _ = waiting_watch_tx.send(());
        waiting_watch_gate.watch(|| {
            waiting_add_calls.fetch_add(1, Ordering::SeqCst);
            Ok(())
        })
    });
    waiting_started_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    waiting_watch_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    thread::sleep(Duration::from_millis(20));

    // Forced shutdown must time out cleanly within `wait_budget` and immediately reach the ETW
    // fallback while the paused capture thread still holds `DumpGate`.
    let started = Instant::now();
    let cleaned = gate.clear_own_on_shutdown_within(Duration::from_millis(50), || {
        clean_calls.fetch_add(1, Ordering::SeqCst);
        key_present.store(false, Ordering::SeqCst);
    });
    etw_fallback_reached.store(true, Ordering::SeqCst);
    let elapsed = started.elapsed();

    assert!(!cleaned, "shutdown cleanup must time out while DumpGate mutex is held");
    assert_eq!(clean_calls.load(Ordering::SeqCst), 0, "clean_own must not run without holding DumpGate");
    assert!(
        etw_fallback_reached.load(Ordering::SeqCst),
        "ETW fallback must be reached immediately while the paused thread still holds DumpGate"
    );
    assert!(elapsed >= Duration::from_millis(35), "returned before wait budget elapsed: {elapsed:?}");
    assert!(elapsed < Duration::from_secs(1), "exceeded bounded wait budget: {elapsed:?}");

    // Even while the paused thread still holds the mutex, new take/watch calls fail immediately.
    let fast_start = Instant::now();
    let err = gate
        .take(|| {
            make_calls.fetch_add(1, Ordering::SeqCst);
            Ok(true)
        })
        .expect_err("take during timed-out shutdown must fail immediately");
    assert_eq!(err.kind(), ErrorKind::Interrupted);
    assert!(!gate.watch(|| {
        add_calls.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }));
    assert!(
        fast_start.elapsed() < Duration::from_millis(500),
        "take/watch after shutdown latch must not block on held mutex"
    );

    // Release the paused capture thread and verify all subsequent operations remain rejected.
    let _ = release_tx.send(());
    assert!(paused.join().unwrap().unwrap());
    let waiting_err =
        waiting_take.join().unwrap().expect_err("queued take must fail with Interrupted after shutdown");
    assert_eq!(waiting_err.kind(), ErrorKind::Interrupted);
    assert!(!waiting_watch.join().unwrap(), "queued watch must return false after shutdown");

    let late_err = gate
        .take(|| {
            make_calls.fetch_add(1, Ordering::SeqCst);
            Ok(true)
        })
        .expect_err("take after paused thread release must still fail");
    assert_eq!(late_err.kind(), ErrorKind::Interrupted);
    assert!(!gate.watch(|| {
        add_calls.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }));
    gate.clear_leftover(|| {
        clean_calls.fetch_add(1, Ordering::SeqCst);
    });
    assert_eq!(make_calls.load(Ordering::SeqCst), 0, "blocked takes must never invoke make");
    assert_eq!(add_calls.load(Ordering::SeqCst), 0, "blocked watches must never invoke add");
    assert_eq!(clean_calls.load(Ordering::SeqCst), 0, "clear_leftover must not run after shutdown");

    // If the paused lease drops before ExitProcess, release cleans up once and latches shut_down.
    gate.release(|| {
        clean_calls.fetch_add(1, Ordering::SeqCst);
        key_present.store(false, Ordering::SeqCst);
    });
    gate.release(|| {
        clean_calls.fetch_add(1, Ordering::SeqCst);
    });
    assert!(!key_present.load(Ordering::SeqCst));
    assert_eq!(clean_calls.load(Ordering::SeqCst), 1);
}

#[test]
fn clear_own_on_shutdown_within_cleans_when_lock_frees_before_deadline() {
    let gate = Arc::new(DumpGate::new());
    let key_present = Arc::new(AtomicBool::new(false));
    let clean_calls = Arc::new(AtomicUsize::new(0));
    let (entered_tx, entered_rx) = channel::<()>();

    let holder_gate = Arc::clone(&gate);
    let holder_key = Arc::clone(&key_present);
    let holder = thread::spawn(move || {
        holder_gate.take(|| {
            holder_key.store(true, Ordering::SeqCst);
            let _ = entered_tx.send(());
            thread::sleep(Duration::from_millis(35));
            Ok(true)
        })
    });
    entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();

    let cleaned = gate.clear_own_on_shutdown_within(Duration::from_secs(1), || {
        clean_calls.fetch_add(1, Ordering::SeqCst);
        key_present.store(false, Ordering::SeqCst);
    });
    assert!(holder.join().unwrap().unwrap());
    assert!(cleaned, "cleanup must succeed when DumpGate frees before wait_budget expires");
    assert!(!key_present.load(Ordering::SeqCst));
    assert_eq!(clean_calls.load(Ordering::SeqCst), 1);
}

/// A key of this test's own, in the user's part of the registry.
#[cfg(windows)]
fn place(name: &str) -> Place {
    let path = format!(r"Software\GuesthouseTest-{name}-{}", std::process::id());
    Place { root: HKEY_CURRENT_USER, path: path.leak() }
}

#[cfg(windows)]
fn is_there(place: &Place) -> bool {
    Key::existing(place.root, place.path, KEY_QUERY_VALUE).is_ok()
}

#[cfg(windows)]
#[test]
fn only_the_programs_that_are_named_get_a_dump() {
    let place = place("named");
    assert!(place.make(7).unwrap());
    place.add("game.exe").unwrap();
    let of_the_game = format!(r"{}\game.exe", place.path);
    let read = |path: &str, name| number(place.root, path, name);
    let said = [read(place.path, COUNT), read(&of_the_game, COUNT), read(&of_the_game, KIND)];
    place.clean();
    assert_eq!(said, [Some(0), Some(10), Some(1)]);
    assert!(!is_there(&place), "nothing is left");
}

#[cfg(windows)]
#[test]
fn an_administrators_setting_stays_as_it_is() {
    let place = place("admin");
    let (key, _) = Key::open(place.root, place.path, None, REG_OPTION_VOLATILE, 0).unwrap();
    key.set_number(COUNT, 3).unwrap();
    let is_own = place.make(7).unwrap();
    let said = [COUNT, MARK].map(|name| number(place.root, place.path, name));
    drop(key);
    place.clean();
    let is_kept = is_there(&place);
    delete_key(place.root, place.path).unwrap();
    assert!(!is_own && is_kept);
    assert_eq!(said, [Some(3), None]);
}

#[cfg(windows)]
#[test]
fn the_next_agent_takes_the_key_over_with_the_programs_in_it() {
    let place = place("next");
    assert!(place.make(7).unwrap());
    place.add("game.exe").unwrap();
    assert!(place.make(8).unwrap());
    let (mark, count) = (place.mark(), number(place.root, &format!(r"{}\game.exe", place.path), COUNT));
    place.clean();
    assert_eq!((mark, count), (Some(8), Some(10)));
}

#[cfg(windows)]
#[test]
fn what_somebody_adds_meanwhile_stays() {
    let place = place("added");
    assert!(place.make(7).unwrap());
    place.add("game.exe").unwrap();
    let theirs = format!(r"{}\tool.exe", place.path);
    for path in [place.path, &theirs] {
        let (key, _) = Key::open(place.root, path, None, REG_OPTION_VOLATILE, 0).unwrap();
        key.set_number(KIND, 2).unwrap();
    }
    place.clean();
    let of_the_game = number(place.root, &format!(r"{}\game.exe", place.path), COUNT);
    let said = [(place.path, KIND), (&theirs, KIND), (place.path, COUNT), (place.path, MARK)];
    let said = said.map(|(path, name)| number(place.root, path, name));
    delete_key(place.root, &theirs).unwrap();
    delete_key(place.root, place.path).unwrap();
    assert_eq!(said, [Some(2), Some(2), None, None]);
    assert_eq!(of_the_game, None);
}

#[cfg(windows)]
#[test]
fn a_setting_that_is_taken_away_meanwhile_is_not_made_again() {
    let place = place("gone");
    assert!(place.make(7).unwrap());
    place.clean();
    assert!(place.add("game.exe").is_err());
    assert!(!is_there(&place));
}
