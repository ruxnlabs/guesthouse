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
