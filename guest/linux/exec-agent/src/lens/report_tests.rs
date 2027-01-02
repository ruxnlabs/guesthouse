use super::tests::{
    base_clock, event_of_kind, make_entry, make_feed_buf, seq_ids, set_write_count, write_entry,
};
use crate::lens::clock::CLOCK_HZ;
use crate::lens::feed::{FEED_RING_LEN, FeedCollector, MAX_ENTRIES_PER_PID, MAX_TOTAL_ENTRIES};
use crate::lens::report::{
    HangSample, LINUX_CPU_NOTE, LINUX_HANG_NOTE, ProcSample, ReportInput, STATUS_KIND, command_basename,
    crash_signal_name, drew_to_the_end, finalize_linux_result,
};
use guesthouse_guest_exec::lens::LensDepth;
use guesthouse_guest_exec::{ClockSync, ExecError, LensSignal};
use guesthouse_lens_capture::frame_times::FrameTimes;
use guesthouse_lens_capture::{MAX_DIGEST_BYTES, MAX_EVENT_LINE_BYTES, MAX_LENS_EVENTS_BYTES};
use serde_json::Value;
use std::collections::BTreeMap;

#[test]
fn timeout_with_present_just_after_qpc_end_is_not_classified_as_hang() {
    let mut feed = FeedCollector::default();
    let pid = 777;
    let mut buf = make_feed_buf(pid, 2);
    // Command stopped clock at qpc_end = 2_000_000_000; uncapped app presented one more frame
    // 40 us later before cgroup.kill terminated it.
    write_entry(&mut buf, 0, &make_entry(1, 1_999_800_000, 1_999_810_000, 1));
    write_entry(&mut buf, 1, &make_entry(2, 2_000_040_000, 2_000_050_000, 2));
    assert!(feed.drain_buffer(pid, &buf));

    let sync = ClockSync {
        guest_start_ns: 100_000_000_000,
        guest_end_ns: 101_000_000_000,
        qpc_freq: CLOCK_HZ,
        qpc_start: 1_000_000_000,
        qpc_end: 2_000_000_000,
        ..ClockSync::default()
    };
    assert!(drew_to_the_end(feed.pids[&pid].last_present_ns, &sync));

    let mut seq = 0u64;
    let mut next_id = || {
        seq += 1;
        format!("g777-{seq}")
    };
    let result = finalize_linux_result(
        ReportInput {
            run_id: "r-post-end-present",
            depth: LensDepth::Light,
            slow_frame_ms: 33.3,
            clock_sync: sync,
            feed: &feed,
            observed_pids: &[pid],
            proc_names: &BTreeMap::from([(pid, "vkcube".to_owned())]),
            main_pid: Some(pid),
            main_proc: Some("vkcube"),
            exit_code: None,
            signal: None,
            error: Some(ExecError::Timeout),
            hang_sample: None,
            extra_notes: &[],
            capture_failed: false,
            env_conflict: false,
        },
        &mut next_id,
    );
    let digest = result.lens_digest.expect("digest");
    assert_eq!(digest.signal, LensSignal::Quiet);
    assert!(!result.lens_events.iter().any(|e| e["kind"] == "hang.stacks"));
}

#[test]
fn cross_pid_eviction_prefers_retained_presenter_for_digest() {
    let mut feed = FeedCollector::default();
    let mut push_presents = |pid: u32, count: u64, start_ns_base: u64| {
        let mut buf = make_feed_buf(pid, 0);
        let mut written = 0u64;
        while written < count {
            let chunk = (count - written).min(2000);
            for _ in 0..chunk {
                let n = written;
                let slot = (n % FEED_RING_LEN as u64) as usize;
                let start = start_ns_base + n * 16_000_000;
                write_entry(&mut buf, slot, &make_entry(n + 1, start, start + 1_000_000, n + 1));
                written += 1;
            }
            set_write_count(&mut buf, written);
            assert!(feed.drain_buffer(pid, &buf));
        }
    };

    // PID 10 exits early after 100,000 presents; PID 20 and PID 30 then emit 90,000 each
    // (2 * 65,536 = MAX_TOTAL_ENTRIES = 131,072), evicting all of PID 10's older entries.
    push_presents(10, 100_000, 1_000_000_000);
    push_presents(20, 90_000, 2_000_000_000_000);
    push_presents(30, 90_000, 4_000_000_000_000);

    assert_eq!(feed.total_retained, MAX_TOTAL_ENTRIES);
    assert!(feed.pids[&10].entries.is_empty());
    assert_eq!(feed.pids[&20].entries.len(), MAX_ENTRIES_PER_PID);
    assert_eq!(feed.pids[&30].entries.len(), MAX_ENTRIES_PER_PID);

    let sync = ClockSync {
        guest_start_ns: 100_000_000_000,
        guest_end_ns: 6_000_000_000_000,
        qpc_freq: CLOCK_HZ,
        qpc_start: 1_000_000_000,
        qpc_end: 5_500_000_000_000,
        ..ClockSync::default()
    };
    let mut seq = 0u64;
    let mut next_id = || {
        seq += 1;
        format!("g10-{seq}")
    };
    let result = finalize_linux_result(
        ReportInput {
            run_id: "r-cross-pid-evict",
            depth: LensDepth::Light,
            slow_frame_ms: 33.3,
            clock_sync: sync,
            feed: &feed,
            observed_pids: &[10, 20, 30],
            proc_names: &BTreeMap::new(),
            main_pid: Some(10),
            main_proc: Some("launcher"),
            exit_code: Some(0),
            signal: None,
            error: None,
            hang_sample: None,
            extra_notes: &[],
            capture_failed: false,
            env_conflict: false,
        },
        &mut next_id,
    );
    let digest = result.lens_digest.expect("digest");
    let frames =
        digest.frames.expect("digest.frames must come from a retained presenter, not evicted PID 10");
    assert_eq!(frames.count, (MAX_ENTRIES_PER_PID - 1) as u64);
    let status = result.lens_events.iter().find(|e| e["kind"] == STATUS_KIND).expect("lens.status");
    assert_eq!(status["data"]["primary_pid"], 30);
}

#[test]
fn presenter_with_an_interval_leads_over_lone_presents_without_a_false_hang() {
    const MS: u64 = 1_000_000;
    let start = 1_000 * MS;
    let finish = |feed: &FeedCollector| {
        finalize_linux_result(
            ReportInput {
                run_id: "r-lone-presents",
                depth: LensDepth::Light,
                slow_frame_ms: 33.3,
                clock_sync: base_clock(start, start + 10_000 * MS),
                feed,
                observed_pids: &[10, 20],
                proc_names: &BTreeMap::new(),
                main_pid: Some(10),
                main_proc: Some("launcher"),
                exit_code: None,
                signal: None,
                error: Some(ExecError::Timeout),
                hang_sample: None,
                extra_notes: &[],
                capture_failed: false,
                env_conflict: false,
            },
            &mut seq_ids(),
        )
    };
    // PID 10 presents three times, each into a new feed file, so no two presents are in a row.
    // PID 20 presents two in a row, 16 ms apart.
    let collect = |lone_at: [u64; 3], pair_at: u64| {
        let mut feed = FeedCollector::default();
        for (ino, at) in (1u64..).zip(lone_at) {
            let mut buf = make_feed_buf(10, 1);
            write_entry(&mut buf, 0, &make_entry(1, start + at * MS, start + at * MS, 1));
            assert!(feed.drain_buffer_with_identity(10, Some((1, ino)), &buf));
        }
        let mut buf = make_feed_buf(20, 2);
        for n in 0..2u64 {
            let at = start + (pair_at + n * 16) * MS;
            write_entry(&mut buf, n as usize, &make_entry(n + 1, at, at, n + 1));
        }
        assert!(feed.drain_buffer(20, &buf));
        assert_eq!(feed.pids[&10].total_presents, 3);
        feed
    };
    let frames_of = |result: &guesthouse_guest_exec::LensResult| {
        assert_eq!(event_of_kind(result, STATUS_KIND).expect("lens.status")["data"]["primary_pid"], 20);
        assert_eq!(event_of_kind(result, "frame.times").expect("frame.times")["pid"], 20);
        result.lens_digest.as_ref().and_then(|d| d.frames).expect("digest.frames")
    };

    // Either one drawing until the end is no hang, whichever of them leads.
    for (lone_at, pair_at) in [([100, 5_000, 9_900], 200), ([100, 200, 300], 9_900)] {
        let result = finish(&collect(lone_at, pair_at));
        assert_eq!(frames_of(&result).count, 1);
        assert_eq!(frames_of(&result).p50_ms, Some(16.0));
        assert!(event_of_kind(&result, "hang.stacks").is_none(), "{lone_at:?} {pair_at}");
    }
    // Neither of them drew for the last 9 seconds.
    let result = finish(&collect([100, 200, 300], 400));
    assert_eq!(frames_of(&result).count, 1);
    assert_eq!(result.lens_digest.as_ref().expect("digest").signal, LensSignal::Hang);
    assert!(event_of_kind(&result, "hang.stacks").is_some());

    // With lone presents only, the one that presented still leads, without frame times.
    let mut lone = collect([100, 200, 300], 400);
    lone.pids.remove(&20);
    let result = finish(&lone);
    assert_eq!(event_of_kind(&result, STATUS_KIND).expect("lens.status")["data"]["primary_pid"], 10);
    assert!(result.lens_digest.as_ref().expect("digest").frames.is_none());
}

#[test]
fn report_emits_frame_times_frame_way_status_and_digest_for_deep_stall() {
    let mut feed = FeedCollector::default();
    let pid = 500;
    let mut buf = make_feed_buf(pid, 0);
    let mut t = 1_000_000_000u64;
    let mut entries = Vec::new();
    for i in 1..=10u64 {
        let step = if i == 6 { 50_000_000 } else { 16_000_000 };
        if i > 1 {
            t += step;
        }
        let e = make_entry(i, t, t + 1_000_000, 100 + i);
        write_entry(&mut buf, (i - 1) as usize, &e);
        entries.push(e);
    }
    set_write_count(&mut buf, entries.len() as u64);
    assert!(feed.drain_buffer(pid, &buf));

    // Also add a secondary presenter with 2 frames to verify per-PID frame.times.
    let pid2 = 501;
    let mut buf2 = make_feed_buf(pid2, 2);
    write_entry(&mut buf2, 0, &make_entry(1, 1_010_000_000, 1_011_000_000, 0));
    write_entry(&mut buf2, 1, &make_entry(2, 1_040_000_000, 1_041_000_000, 0));
    assert!(feed.drain_buffer(pid2, &buf2));

    let proc_names = BTreeMap::from([(pid, "vkcube".to_owned()), (pid2, "helper".to_owned())]);
    let clock = base_clock(990_000_000, t + 5_000_000);
    let result = finalize_linux_result(
        ReportInput {
            run_id: "r-test-1",
            depth: LensDepth::Deep,
            slow_frame_ms: 33.3,
            clock_sync: clock,
            feed: &feed,
            observed_pids: &[pid, pid2],
            proc_names: &proc_names,
            main_pid: Some(499),
            main_proc: Some("sh"),
            exit_code: Some(0),
            signal: None,
            error: None,
            hang_sample: None,
            capture_failed: false,
            env_conflict: false,
            extra_notes: &[],
        },
        &mut seq_ids(),
    );

    let digest = result.lens_digest.as_ref().unwrap();
    assert_eq!(digest.signal, LensSignal::FrameStall);
    assert_eq!(digest.next.as_deref(), Some("inspect frame.times"));
    assert!(serde_json::to_vec(digest).unwrap().len() <= MAX_DIGEST_BYTES);
    let frames = digest.frames.unwrap();
    assert_eq!(frames.count, 9);
    assert_eq!(frames.spikes, 1);
    assert_eq!(frames.max_ms, Some(50.0));
    assert_eq!(frames.p50_ms, Some(16.0));

    let ft_events: Vec<&Value> = result.lens_events.iter().filter(|e| e["kind"] == "frame.times").collect();
    assert_eq!(ft_events.len(), 2);
    for ev in &ft_events {
        assert_eq!(ev["source"], "guest");
        assert_eq!(ev["vm"], "");
        assert!(ev["guest_ts_ns"].is_u64());
        let parsed: FrameTimes = serde_json::from_value(ev["data"].clone()).unwrap();
        let offsets = parsed.offsets_ns().unwrap();
        assert_eq!(offsets.len() as u64, parsed.count);
    }
    assert_eq!(ft_events[0]["data"]["pid"], pid);
    assert_eq!(ft_events[1]["data"]["pid"], pid2);

    // `frame.way` carries compact 8-element rows only for `commit_no > 0`.
    let way_ev = event_of_kind(&result, "frame.way").unwrap();
    let rows = way_ev["data"]["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 10);
    assert_eq!(rows[0][0], pid);
    assert_eq!(rows[0][1], 1);
    assert_eq!(rows[0][4], 3); // ctx_index
    assert_eq!(rows[0][5], 1); // queue_index
    assert_eq!(rows[0][6], 7); // open_serial
    assert_eq!(rows[0][7], 101); // commit_no

    // `lens.status` matches the Linux schema exactly.
    let status = event_of_kind(&result, STATUS_KIND).unwrap();
    assert_eq!(status["pid"], pid);
    assert_eq!(status["proc"], "vkcube");
    assert_eq!(status["data"]["guest_os"], "linux");
    assert_eq!(status["data"]["depth"], "deep");
    assert_eq!(status["data"]["cpu_profile"], "unavailable");
    assert_eq!(status["data"]["complete"], true);
    assert_eq!(status["data"]["primary_pid"], pid);
    assert_eq!(status["data"]["pids"], serde_json::json!([499, 500, 501]));
    assert_eq!(status["data"]["feed_dropped"], 0);
    assert_eq!(status["data"]["notes"], serde_json::json!([LINUX_CPU_NOTE]));
}

#[test]
fn dropped_presents_split_segments_without_fabricating_frame_stalls() {
    let pid = 555;
    let mut feed = FeedCollector::default();
    let mut buf = make_feed_buf(pid, 7);
    let base = 1_000_000_000u64;
    // Steady 16 ms presenter; slots 2, 3, 4 (frames 3, 4, 5) are torn/invalid and dropped.
    write_entry(&mut buf, 0, &make_entry(1, base, base + 1_000_000, 1));
    write_entry(&mut buf, 1, &make_entry(2, base + 16_000_000, base + 17_000_000, 2));
    write_entry(&mut buf, 2, &make_entry(99, base + 32_000_000, base + 33_000_000, 3)); // bad frame_no
    write_entry(&mut buf, 3, &make_entry(99, base + 48_000_000, base + 49_000_000, 4)); // bad frame_no
    write_entry(&mut buf, 4, &make_entry(99, base + 64_000_000, base + 65_000_000, 5)); // bad frame_no
    write_entry(&mut buf, 5, &make_entry(6, base + 80_000_000, base + 81_000_000, 6));
    write_entry(&mut buf, 6, &make_entry(7, base + 96_000_000, base + 97_000_000, 7));
    assert!(feed.drain_buffer(pid, &buf));
    assert_eq!(feed.dropped, 3);
    assert_eq!(
        feed.pids[&pid].entries.iter().map(|e| e.entry.frame_no).collect::<Vec<_>>(),
        vec![1, 2, 6, 7]
    );

    let clock = base_clock(base - 10_000_000, base + 100_000_000);
    let result = finalize_linux_result(
        ReportInput {
            run_id: "r-dropped-gap",
            depth: LensDepth::Deep,
            slow_frame_ms: 33.3,
            clock_sync: clock,
            feed: &feed,
            observed_pids: &[pid],
            proc_names: &BTreeMap::from([(pid, "vkcube".to_owned())]),
            main_pid: Some(pid),
            main_proc: Some("vkcube"),
            exit_code: Some(0),
            signal: None,
            error: None,
            hang_sample: None,
            capture_failed: false,
            env_conflict: false,
            extra_notes: &[],
        },
        &mut seq_ids(),
    );

    // No fake 64 ms interval across the dropped gap and no FrameStall signal.
    let digest = result.lens_digest.as_ref().unwrap();
    assert_eq!(digest.signal, LensSignal::Quiet);
    let frames = digest.frames.unwrap();
    assert_eq!(frames.count, 2);
    assert_eq!(frames.spikes, 0);
    assert_eq!(frames.p50_ms, Some(16.0));
    assert_eq!(frames.p95_ms, Some(16.0));
    assert_eq!(frames.max_ms, Some(16.0));

    // Two separate `frame.times` windows with real 1-based `first` frame numbers.
    let ft_events: Vec<FrameTimes> = result
        .lens_events
        .iter()
        .filter(|e| e["kind"] == "frame.times")
        .map(|e| serde_json::from_value(e["data"].clone()).unwrap())
        .collect();
    assert_eq!(ft_events.len(), 2);
    assert_eq!((ft_events[0].first, ft_events[0].count), (1, 2));
    assert_eq!((ft_events[1].first, ft_events[1].count), (6, 2));
    assert_eq!(ft_events[0].offsets_ns().unwrap(), vec![0, 16_000_000]);
    assert_eq!(ft_events[1].offsets_ns().unwrap(), vec![0, 16_000_000]);

    // `frame.way` keeps real frame numbers [1, 2, 6, 7], matching `first + idx + 1`.
    let way_ev = event_of_kind(&result, "frame.way").unwrap();
    let way_frame_nos: Vec<u64> =
        way_ev["data"]["rows"].as_array().unwrap().iter().map(|r| r[1].as_u64().unwrap()).collect();
    assert_eq!(way_frame_nos, vec![1, 2, 6, 7]);

    // Drops mark `complete: false` with `feed_dropped` and a note, without flipping Quiet to Unknown.
    let status = event_of_kind(&result, STATUS_KIND).unwrap();
    assert_eq!(status["data"]["complete"], false);
    assert_eq!(status["data"]["feed_dropped"], 3);
}

#[test]
fn timestamp_rollback_splits_segment_without_underflow_or_fake_stall() {
    let pid = 556;
    let mut feed = FeedCollector::default();
    let mut buf = make_feed_buf(pid, 4);
    write_entry(&mut buf, 0, &make_entry(1, 2_000_000_000, 2_001_000_000, 1));
    write_entry(&mut buf, 1, &make_entry(2, 2_016_000_000, 2_017_000_000, 2));
    write_entry(&mut buf, 2, &make_entry(3, 1_500_000_000, 1_501_000_000, 3)); // rollback
    write_entry(&mut buf, 3, &make_entry(4, 1_516_000_000, 1_517_000_000, 4));
    assert!(feed.drain_buffer(pid, &buf));

    let result = finalize_linux_result(
        ReportInput {
            run_id: "r-rollback",
            depth: LensDepth::Light,
            slow_frame_ms: 33.3,
            clock_sync: base_clock(1_400_000_000, 2_100_000_000),
            feed: &feed,
            observed_pids: &[pid],
            proc_names: &BTreeMap::new(),
            main_pid: Some(pid),
            main_proc: Some("app"),
            exit_code: Some(0),
            signal: None,
            error: None,
            hang_sample: None,
            capture_failed: false,
            env_conflict: false,
            extra_notes: &[],
        },
        &mut seq_ids(),
    );
    let frames = result.lens_digest.as_ref().unwrap().frames.unwrap();
    assert_eq!(frames.count, 2);
    assert_eq!(frames.spikes, 0);
    assert_eq!(frames.max_ms, Some(16.0));
    let ft_events: Vec<FrameTimes> = result
        .lens_events
        .iter()
        .filter(|e| e["kind"] == "frame.times")
        .map(|e| serde_json::from_value(e["data"].clone()).unwrap())
        .collect();
    assert_eq!(ft_events.len(), 2);
    assert_eq!((ft_events[0].first, ft_events[0].count), (1, 2));
    assert_eq!((ft_events[1].first, ft_events[1].count), (3, 2));
}

#[test]
fn deep_thinning_tie_breaks_constant_durations_by_ascending_frame_number() {
    let pid = 601;
    let mut feed = FeedCollector::default();
    let count = 500u64;
    let mut buf = make_feed_buf(pid, count);
    let base = 1_000_000_000u64;
    for i in 1..=count {
        let t = base + (i - 1) * 16_000_000;
        write_entry(&mut buf, (i - 1) as usize, &make_entry(i, t, t + 500_000, i));
    }
    assert!(feed.drain_buffer(pid, &buf));
    let result = finalize_linux_result(
        ReportInput {
            run_id: "r-const-way",
            depth: LensDepth::Deep,
            slow_frame_ms: 33.3,
            clock_sync: base_clock(base - 1_000_000, base + count * 16_000_000),
            feed: &feed,
            observed_pids: &[pid],
            proc_names: &BTreeMap::new(),
            main_pid: Some(pid),
            main_proc: Some("steady"),
            exit_code: Some(0),
            signal: None,
            error: None,
            hang_sample: None,
            capture_failed: false,
            env_conflict: false,
            extra_notes: &[],
        },
        &mut seq_ids(),
    );
    let frame_nos: Vec<u64> = result
        .lens_events
        .iter()
        .filter(|e| e["kind"] == "frame.way")
        .flat_map(|e| e["data"]["rows"].as_array().unwrap().iter())
        .map(|r| r[1].as_u64().unwrap())
        .collect();
    // Host `way.rs` selects median = frame 2 and slowest 5 = frames 3..=7 on constant durations.
    for expected in [1u64, 2, 3, 4, 5, 6, 7, count] {
        assert!(frame_nos.contains(&expected), "missing frame {expected} in {frame_nos:?}");
    }
}

#[test]
fn capture_completeness_marks_blind_runs_unknown_and_keeps_clean_runs_complete() {
    let clock = base_clock(1_000_000_000, 2_000_000_000);
    let empty_feed = FeedCollector::default();
    let procs = BTreeMap::new();

    // 1. Clean non-presenting command -> Quiet and complete: true.
    let clean = finalize_linux_result(
        ReportInput {
            run_id: "r-clean",
            depth: LensDepth::Light,
            slow_frame_ms: 33.3,
            clock_sync: clock,
            feed: &empty_feed,
            observed_pids: &[10],
            proc_names: &procs,
            main_pid: Some(10),
            main_proc: Some("echo"),
            exit_code: Some(0),
            signal: None,
            error: None,
            hang_sample: None,
            capture_failed: false,
            env_conflict: false,
            extra_notes: &[],
        },
        &mut seq_ids(),
    );
    assert_eq!(clean.lens_digest.as_ref().unwrap().signal, LensSignal::Quiet);
    assert_eq!(clean.lens_digest.as_ref().unwrap().next, None);
    assert_eq!(event_of_kind(&clean, STATUS_KIND).unwrap()["data"]["complete"], true);

    // 2. LensDir::create failure -> Unknown and complete: false.
    let failed_dir = finalize_linux_result(
        ReportInput {
            run_id: "r-cap-fail",
            depth: LensDepth::Light,
            slow_frame_ms: 33.3,
            clock_sync: clock,
            feed: &empty_feed,
            observed_pids: &[10],
            proc_names: &procs,
            main_pid: Some(10),
            main_proc: Some("echo"),
            exit_code: Some(0),
            signal: None,
            error: None,
            hang_sample: None,
            capture_failed: true,
            env_conflict: false,
            extra_notes: &["Could not create KOSM_LENS_DIR: PermissionDenied".to_owned()],
        },
        &mut seq_ids(),
    );
    assert_eq!(failed_dir.lens_digest.as_ref().unwrap().signal, LensSignal::Unknown);
    assert_eq!(failed_dir.lens_digest.as_ref().unwrap().next.as_deref(), Some("inspect lens.status"));
    assert_eq!(event_of_kind(&failed_dir, STATUS_KIND).unwrap()["data"]["complete"], false);

    // 3. open.env overriding KOSM_LENS_DIR -> Unknown and complete: false.
    let conflict = finalize_linux_result(
        ReportInput {
            run_id: "r-env-conflict",
            depth: LensDepth::Light,
            slow_frame_ms: 33.3,
            clock_sync: clock,
            feed: &empty_feed,
            observed_pids: &[10],
            proc_names: &procs,
            main_pid: Some(10),
            main_proc: Some("vkcube"),
            exit_code: Some(0),
            signal: None,
            error: None,
            hang_sample: None,
            capture_failed: false,
            env_conflict: true,
            extra_notes: &["Command environment overrides KOSM_LENS_DIR.".to_owned()],
        },
        &mut seq_ids(),
    );
    assert_eq!(conflict.lens_digest.as_ref().unwrap().signal, LensSignal::Unknown);
    assert_eq!(conflict.lens_digest.as_ref().unwrap().next.as_deref(), Some("inspect lens.status"));
    assert_eq!(event_of_kind(&conflict, STATUS_KIND).unwrap()["data"]["complete"], false);

    // 4. Dropped feed entries without blind/stall/fault -> Quiet and complete: false.
    let dropped_feed = FeedCollector { dropped: 4, ..Default::default() };
    let dropped_only = finalize_linux_result(
        ReportInput {
            run_id: "r-dropped-quiet",
            depth: LensDepth::Light,
            slow_frame_ms: 33.3,
            clock_sync: clock,
            feed: &dropped_feed,
            observed_pids: &[10],
            proc_names: &procs,
            main_pid: Some(10),
            main_proc: Some("vkcube"),
            exit_code: Some(0),
            signal: None,
            error: None,
            hang_sample: None,
            capture_failed: false,
            env_conflict: false,
            extra_notes: &[],
        },
        &mut seq_ids(),
    );
    assert_eq!(dropped_only.lens_digest.as_ref().unwrap().signal, LensSignal::Quiet);
    let ds = event_of_kind(&dropped_only, STATUS_KIND).unwrap();
    assert_eq!(ds["data"]["complete"], false);
    assert_eq!(ds["data"]["feed_dropped"], 4);
}

#[test]
fn report_omits_frame_way_in_light_mode_and_thins_large_deep_runs_within_budget() {
    let mut feed = FeedCollector::default();
    let pid = 600;
    let mut buf = make_feed_buf(pid, 0);
    let mut t = 1_000_000_000u64;
    let count = 1000u64;
    for i in 1..=count {
        let step = if i == 500 { 120_000_000 } else { 16_000_000 };
        if i > 1 {
            t += step;
        }
        let slot = ((i - 1) as usize) % FEED_RING_LEN;
        write_entry(&mut buf, slot, &make_entry(i, t, t + 500_000, i));
    }
    set_write_count(&mut buf, count);
    assert!(feed.drain_buffer(pid, &buf));
    let clock = base_clock(990_000_000, t + 1_000_000);
    let procs = BTreeMap::new();

    let light = finalize_linux_result(
        ReportInput {
            run_id: "r-light",
            depth: LensDepth::Light,
            slow_frame_ms: 33.3,
            clock_sync: clock,
            feed: &feed,
            observed_pids: &[pid],
            proc_names: &procs,
            main_pid: Some(pid),
            main_proc: Some("app"),
            exit_code: Some(0),
            signal: None,
            error: None,
            hang_sample: None,
            capture_failed: false,
            env_conflict: false,
            extra_notes: &[],
        },
        &mut seq_ids(),
    );
    assert!(event_of_kind(&light, "frame.way").is_none());
    assert_eq!(event_of_kind(&light, STATUS_KIND).unwrap()["data"]["depth"], "light");

    let deep = finalize_linux_result(
        ReportInput {
            run_id: "r-deep",
            depth: LensDepth::Deep,
            slow_frame_ms: 33.3,
            clock_sync: clock,
            feed: &feed,
            observed_pids: &[pid],
            proc_names: &procs,
            main_pid: Some(pid),
            main_proc: Some("app"),
            exit_code: Some(0),
            signal: None,
            error: None,
            hang_sample: None,
            capture_failed: false,
            env_conflict: false,
            extra_notes: &[],
        },
        &mut seq_ids(),
    );
    let total_bytes = serde_json::to_vec(&deep.lens_events).unwrap().len();
    assert!(total_bytes <= MAX_LENS_EVENTS_BYTES, "bytes={total_bytes}");
    let way_rows: Vec<&Value> = deep
        .lens_events
        .iter()
        .filter(|e| {
            let len = serde_json::to_vec(e).unwrap().len();
            assert!(len <= MAX_EVENT_LINE_BYTES, "event len={len}");
            e["kind"] == "frame.way"
        })
        .flat_map(|e| e["data"]["rows"].as_array().unwrap().iter())
        .collect();
    assert!(!way_rows.is_empty());
    // Must preserve first, last, and slowest frame (frame_no 500).
    let frame_nos: Vec<u64> = way_rows.iter().map(|r| r[1].as_u64().unwrap()).collect();
    assert!(frame_nos.contains(&1));
    assert!(frame_nos.contains(&500));
    assert!(frame_nos.contains(&count));
}

#[test]
fn crash_hang_program_failed_and_quiet_precedence_and_events() {
    let clock = base_clock(1_000_000_000, 3_000_000_000);
    let empty_feed = FeedCollector::default();
    let procs = BTreeMap::from([(777, "boom".to_owned())]);

    // Fatal signals recognized, non-crash signals (SIGTERM=15, SIGKILL=9) not treated as crashes.
    for (sig, name) in [
        (4, "SIGILL"),
        (5, "SIGTRAP"),
        (6, "SIGABRT"),
        (7, "SIGBUS"),
        (8, "SIGFPE"),
        (11, "SIGSEGV"),
        (31, "SIGSYS"),
    ] {
        assert_eq!(crash_signal_name(sig), Some(name));
    }
    assert_eq!(crash_signal_name(9), None);
    assert_eq!(crash_signal_name(15), None);

    // 1. Crash beats timeout, hang, frame_stall, and program_failed.
    let crash = finalize_linux_result(
        ReportInput {
            run_id: "r-crash",
            depth: LensDepth::Light,
            slow_frame_ms: 33.3,
            clock_sync: clock,
            feed: &empty_feed,
            observed_pids: &[777],
            proc_names: &procs,
            main_pid: Some(777),
            main_proc: Some("boom"),
            exit_code: Some(139),
            signal: Some(11),
            error: Some(ExecError::Timeout),
            hang_sample: None,
            capture_failed: false,
            env_conflict: false,
            extra_notes: &[],
        },
        &mut seq_ids(),
    );
    let cd = crash.lens_digest.as_ref().unwrap();
    assert_eq!(cd.signal, LensSignal::Crash);
    assert_eq!(cd.exception.as_deref(), Some("SIGSEGV (11)"));
    assert_eq!(cd.next.as_deref(), Some("inspect crash.dump"));
    let crash_ev = event_of_kind(&crash, "crash.dump").unwrap();
    assert_eq!(crash_ev["pid"], 777);
    assert_eq!(crash_ev["proc"], "boom");
    assert_eq!(crash_ev["data"]["signal"], 11);
    assert_eq!(crash_ev["data"]["signal_name"], "SIGSEGV");
    assert_eq!(crash_ev["data"]["exit_code"], 139);
    assert!(crash_ev["data"]["dump_path"].is_null());

    // 2. Timeout without recent present -> Hang with hang.stacks.
    let hang_sample = HangSample {
        procs: vec![ProcSample {
            pid: 777,
            proc_name: Some("boom".to_owned()),
            state: Some("S".to_owned()),
            wchan: Some("futex_wait_queue".to_owned()),
        }],
        cpu_usage_usec: Some(12_345),
    };
    let hang = finalize_linux_result(
        ReportInput {
            run_id: "r-hang",
            depth: LensDepth::Light,
            slow_frame_ms: 33.3,
            clock_sync: clock,
            feed: &empty_feed,
            observed_pids: &[777],
            proc_names: &procs,
            main_pid: Some(777),
            main_proc: None,
            exit_code: None,
            signal: None,
            error: Some(ExecError::Timeout),
            hang_sample: Some(&hang_sample),
            capture_failed: false,
            env_conflict: false,
            extra_notes: &[],
        },
        &mut seq_ids(),
    );
    let hd = hang.lens_digest.as_ref().unwrap();
    assert_eq!(hd.signal, LensSignal::Hang);
    assert_eq!(hd.next.as_deref(), Some("inspect hang.stacks"));
    let hang_ev = event_of_kind(&hang, "hang.stacks").unwrap();
    assert_eq!(hang_ev["pid"], 777);
    assert_eq!(hang_ev["proc"], "boom");
    assert_eq!(hang_ev["data"]["pid"], 777);
    assert_eq!(hang_ev["data"]["wchan"], "futex_wait_queue");
    assert_eq!(hang_ev["data"]["stacks"], serde_json::json!([]));
    assert_eq!(hang_ev["data"]["note"], LINUX_HANG_NOTE);

    // 3. Timeout WITH a present within the last 500 ms -> NOT Hang!
    assert!(drew_to_the_end(Some(2_500_000_000), &clock));
    assert!(!drew_to_the_end(Some(2_499_999_999), &clock));
    let mut active_feed = FeedCollector::default();
    let mut abuf = make_feed_buf(777, 2);
    write_entry(&mut abuf, 0, &make_entry(1, 2_700_000_000, 2_701_000_000, 0));
    write_entry(&mut abuf, 1, &make_entry(2, 2_716_000_000, 2_717_000_000, 0));
    assert!(active_feed.drain_buffer(777, &abuf));
    let not_hang = finalize_linux_result(
        ReportInput {
            run_id: "r-active-timeout",
            depth: LensDepth::Light,
            slow_frame_ms: 33.3,
            clock_sync: clock,
            feed: &active_feed,
            observed_pids: &[777],
            proc_names: &procs,
            main_pid: Some(777),
            main_proc: None,
            exit_code: None,
            signal: None,
            error: Some(ExecError::Timeout),
            hang_sample: Some(&hang_sample),
            capture_failed: false,
            env_conflict: false,
            extra_notes: &[],
        },
        &mut seq_ids(),
    );
    assert_eq!(not_hang.lens_digest.as_ref().unwrap().signal, LensSignal::Quiet);
    assert!(event_of_kind(&not_hang, "hang.stacks").is_none());

    // 4. Non-zero exit without crash/timeout/cancel -> ProgramFailed.
    let failed = finalize_linux_result(
        ReportInput {
            run_id: "r-fail",
            depth: LensDepth::Light,
            slow_frame_ms: 33.3,
            clock_sync: clock,
            feed: &empty_feed,
            observed_pids: &[],
            proc_names: &BTreeMap::new(),
            main_pid: Some(888),
            main_proc: command_basename("/usr/bin/app").as_deref(),
            exit_code: Some(2),
            signal: None,
            error: None,
            hang_sample: None,
            capture_failed: false,
            env_conflict: false,
            extra_notes: &[],
        },
        &mut seq_ids(),
    );
    assert_eq!(failed.lens_digest.as_ref().unwrap().signal, LensSignal::ProgramFailed);
    assert_eq!(failed.lens_digest.as_ref().unwrap().next.as_deref(), Some("inspect lens.status"));
    assert_eq!(event_of_kind(&failed, STATUS_KIND).unwrap()["proc"], "app");

    // 5. Cancelled command is NOT ProgramFailed or Hang.
    let cancelled = finalize_linux_result(
        ReportInput {
            run_id: "r-cancel",
            depth: LensDepth::Light,
            slow_frame_ms: 33.3,
            clock_sync: clock,
            feed: &empty_feed,
            observed_pids: &[888],
            proc_names: &BTreeMap::new(),
            main_pid: Some(888),
            main_proc: Some("app"),
            exit_code: None,
            signal: None,
            error: Some(ExecError::Cancelled),
            hang_sample: None,
            capture_failed: false,
            env_conflict: false,
            extra_notes: &[],
        },
        &mut seq_ids(),
    );
    assert_eq!(cancelled.lens_digest.as_ref().unwrap().signal, LensSignal::Quiet);
    assert!(event_of_kind(&cancelled, "hang.stacks").is_none());
    assert!(event_of_kind(&cancelled, STATUS_KIND).is_some());
}
