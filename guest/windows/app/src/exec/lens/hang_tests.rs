use super::*;
use guesthouse_lens_capture::{make_v1_event, pack_events};

fn thread(frame: &str) -> CapturedThread {
    CapturedThread { pid: 42, proc_name: "game.exe".into(), tid: 7, frames: vec![frame.to_owned()] }
}

fn trigger_of(report: Option<HangReport>) -> Option<String> {
    report.map(|report| report.event_data["trigger"].as_str().unwrap().to_owned())
}

#[test]
fn a_command_that_did_nothing_for_a_while_and_then_ended_by_itself_did_not_hang() {
    for error in [None, Some(ExecError::StartFailed)] {
        let mut snapshots = Snapshots::default();
        snapshots.asked();
        assert!(!snapshots.is_waited_for(error));
        snapshots.came(Trigger::Stall, &[thread("game.exe!Wait")], 1);
        assert!(snapshots.of_the_end(error).is_none());
    }
}

#[test]
fn the_snapshot_before_the_time_was_up_counts_over_an_earlier_stall_whichever_comes_first() {
    let timeout = Some(ExecError::Timeout);
    let both = [Trigger::Stall, Trigger::PreTimeout];
    for order in [both, [both[1], both[0]]] {
        let mut snapshots = Snapshots::default();
        for trigger in order {
            snapshots.asked();
            assert!(snapshots.is_waited_for(timeout));
            snapshots.came(trigger, &[thread("game.exe!Wait")], 1);
        }
        assert!(!snapshots.is_waited_for(timeout));
        assert_eq!(trigger_of(snapshots.of_the_end(timeout)).as_deref(), Some("pre_timeout"));
    }
}

#[test]
fn a_stall_is_what_there_is_if_the_later_snapshot_found_nothing() {
    let mut snapshots = Snapshots::default();
    snapshots.came(Trigger::Stall, &[thread("game.exe!Wait")], 1);
    snapshots.came(Trigger::PreTimeout, &[], 2);
    let report = snapshots.of_the_end(Some(ExecError::Timeout));
    assert_eq!(trigger_of(report).as_deref(), Some("cpu_zero_stall"));
}

#[test]
fn the_thread_in_own_code_is_kept_however_long_the_names_are() {
    let long = |module: &str, name: usize| format!("{module}!{}", "n".repeat(name));
    for name in [60, 90, 110, 130, 390] {
        let system = CapturedThread { frames: vec![long("ntdll.dll", name); 32], ..thread("") };
        let own = CapturedThread { tid: 9, frames: vec![long("game.exe", name); 32], ..thread("") };
        let threads = [system.clone(), system.clone(), system, own];
        let report = hang_report("pre_timeout", &threads, 1).unwrap();
        let event =
            make_v1_event("g1-1", 1, None, "guest", "vm", "hang.stacks", None, None, report.event_data);
        let (kept, dropped) = pack_events(vec![event]);
        assert_eq!((kept.len(), dropped), (1, None), "names of {name}");
        let data = &kept[0]["data"];
        assert_eq!((&data["thread_count"], &data["threads"][0]["tid"]), (&json!(4), &json!(9)));
        assert!(data["threads"][0]["frames"].as_array().unwrap().len() >= 4);
    }
}

#[test]
fn hang_lead_is_clamped_strictly_below_half_timeout() {
    assert_eq!(effective_hang_lead_ms(None, 1500), None);
    assert_eq!(effective_hang_lead_ms(Some(100), 1500), None);
    assert_eq!(effective_hang_lead_ms(Some(10_000), 1500), Some(Duration::from_millis(1500)));
    assert_eq!(effective_hang_lead_ms(Some(3_000), 1500), Some(Duration::from_millis(1499)));
    assert_eq!(effective_hang_lead_ms(Some(1_000), 1500), Some(Duration::from_millis(499)));
}

#[test]
fn stall_detector_triggers_on_zero_cpu_progress_and_resets_on_activity() {
    let mut det = StallDetector::default();
    let t0 = Instant::now();
    assert!(!det.observe(t0, 50_000, true));
    assert!(!det.observe(t0 + Duration::from_millis(1000), 50_000, true));
    // Active CPU resets window.
    assert!(!det.observe(t0 + Duration::from_millis(1500), 50_000 + MIN_CPU_PROGRESS_100NS, true));
    // Sustained stall past STALL_WINDOW fires once.
    assert!(det.observe(
        t0 + Duration::from_millis(1500) + STALL_WINDOW,
        50_000 + MIN_CPU_PROGRESS_100NS,
        true
    ));
    assert!(!det.observe(
        t0 + Duration::from_millis(5000) + STALL_WINDOW,
        50_000 + MIN_CPU_PROGRESS_100NS,
        true
    ));
}

#[test]
fn hang_stacks_have_the_threads_with_own_code_first() {
    // hang.stacks.data emits captured: true, counts, and per-thread os_tid + first_own_frame.
    let captured = vec![
        CapturedThread {
            pid: 500,
            proc_name: "app.exe".into(),
            tid: 1001,
            frames: vec!["ntdll.dll!NtWaitForWorkViaWorkerFactory+0x14".into()],
        },
        CapturedThread {
            pid: 500,
            proc_name: "app.exe".into(),
            tid: 1002,
            frames: vec![
                "ntdll.dll!NtWaitForSingleObject+0x14".into(),
                "app.exe!DeadlockWorker (worker.cpp:77)".into(),
            ],
        },
    ];
    let (hang_data, count, own) = build_hang_event_data("pre_timeout", &captured);
    assert_eq!(count, 2);
    assert_eq!(own.as_deref(), Some("app.exe!DeadlockWorker (worker.cpp:77)"));
    assert_eq!(hang_data["captured"], true);
    assert_eq!(hang_data["trigger"], "pre_timeout");
    assert_eq!(hang_data["thread_count"], 2);
    assert_eq!(hang_data["own_code_thread_count"], 1);
    assert_eq!(hang_data["system_only_thread_count"], 1);
    let threads = hang_data["threads"].as_array().unwrap();
    assert_eq!(threads.len(), 2);
    assert_eq!(threads[0]["os_tid"], "1002");
    assert_eq!(threads[0]["first_own_frame"], "app.exe!DeadlockWorker (worker.cpp:77)");
    assert_eq!(threads[1]["os_tid"], "1001");
    assert_eq!(threads[1]["tid"], 1001);
    assert!(threads[1]["first_own_frame"].is_null());
}
