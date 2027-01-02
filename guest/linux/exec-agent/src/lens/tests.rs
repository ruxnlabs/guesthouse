use crate::lens::clock::{CLOCK_HZ, ClockBracket, Sample, best_of_eight, qpc_to_unix_ns};
use crate::lens::feed::{
    FEED_CLOCK_HZ, FEED_ENTRY_SIZE, FEED_HEADER_SIZE, FEED_MAGIC, FEED_RING_LEN, FEED_TOTAL_SIZE,
    FEED_VERSION, FeedCollector, FeedEntry, MAX_ENTRIES_PER_PID, MAX_TOTAL_ENTRIES, parse_entry,
    parse_feed_filename, parse_header, validate_header,
};
use crate::lens::report::{
    HangSample, LINUX_CPU_NOTE, LINUX_HANG_NOTE, ProcSample, ReportInput, STATUS_KIND, command_basename,
    crash_signal_name, drew_to_the_end, finalize_linux_result,
};
use guesthouse_guest_exec::lens::LensDepth;
use guesthouse_guest_exec::v2::{
    DEFAULT_INITIAL_WINDOW, FEATURE_LENS_CAPTURE, HelloV2, NO_SESSION, V2GuestEvent, V2GuestSession,
};
use guesthouse_guest_exec::{ClockSync, ExecError, Frame, FrameType, LensResult, LensSignal};
use guesthouse_lens_capture::frame_times::FrameTimes;
use guesthouse_lens_capture::{MAX_DIGEST_BYTES, MAX_EVENT_LINE_BYTES, MAX_LENS_EVENTS_BYTES};
use serde_json::Value;
use std::collections::BTreeMap;

fn make_feed_buf(pid: u32, write_count: u64) -> Vec<u8> {
    let mut buf = vec![0u8; FEED_TOTAL_SIZE];
    buf[0..4].copy_from_slice(&FEED_MAGIC.to_le_bytes());
    buf[4..8].copy_from_slice(&FEED_VERSION.to_le_bytes());
    buf[8..12].copy_from_slice(&(FEED_TOTAL_SIZE as u32).to_le_bytes());
    buf[12..16].copy_from_slice(&(FEED_RING_LEN as u32).to_le_bytes());
    buf[16..20].copy_from_slice(&pid.to_le_bytes());
    buf[20..24].copy_from_slice(&1u32.to_le_bytes()); // arm64
    buf[24..32].copy_from_slice(&FEED_CLOCK_HZ.to_le_bytes());
    buf[32..40].copy_from_slice(&write_count.to_le_bytes());
    buf
}

fn write_entry(buf: &mut [u8], slot: usize, entry: &FeedEntry) {
    let off = FEED_HEADER_SIZE + slot * FEED_ENTRY_SIZE;
    buf[off..off + 8].copy_from_slice(&entry.frame_no.to_le_bytes());
    buf[off + 8..off + 16].copy_from_slice(&entry.present_start_ns.to_le_bytes());
    buf[off + 16..off + 24].copy_from_slice(&entry.present_end_ns.to_le_bytes());
    buf[off + 24..off + 32].copy_from_slice(&entry.commit_no.to_le_bytes());
    buf[off + 32..off + 36].copy_from_slice(&entry.open_serial.to_le_bytes());
    buf[off + 36..off + 38].copy_from_slice(&entry.ctx_index.to_le_bytes());
    buf[off + 38..off + 40].copy_from_slice(&entry.queue_index.to_le_bytes());
    buf[off + 40..off + 44].copy_from_slice(&entry.width.to_le_bytes());
    buf[off + 44..off + 48].copy_from_slice(&entry.height.to_le_bytes());
}

fn set_write_count(buf: &mut [u8], write_count: u64) {
    buf[32..40].copy_from_slice(&write_count.to_le_bytes());
}

fn make_entry(frame_no: u64, start_ns: u64, end_ns: u64, commit_no: u64) -> FeedEntry {
    FeedEntry {
        frame_no,
        present_start_ns: start_ns,
        present_end_ns: end_ns,
        commit_no,
        open_serial: 7,
        ctx_index: 3,
        queue_index: 1,
        width: 1920,
        height: 1080,
    }
}

fn base_clock(start_mono: u64, end_mono: u64) -> ClockSync {
    ClockSync {
        guest_start_ns: 1_700_000_000_000_000_000,
        guest_end_ns: 1_700_000_000_000_000_000 + end_mono.saturating_sub(start_mono),
        qpc_freq: CLOCK_HZ,
        qpc_start: start_mono,
        qpc_end: end_mono,
        counter_start: Some(24_000_000),
        counter_end: Some(24_000_000 + end_mono.saturating_sub(start_mono) * 24 / 1000),
        counter_freq: Some(24_000_000),
    }
}

fn seq_ids() -> impl FnMut() -> String {
    let mut seq = 0u64;
    move || {
        seq += 1;
        format!("g99-{seq}")
    }
}

fn event_of_kind<'a>(result: &'a LensResult, kind: &str) -> Option<&'a Value> {
    result.lens_events.iter().find(|ev| ev["kind"] == kind)
}

#[test]
fn v2_protocol_contract_advertises_lens_capture() {
    // Mirrors `wire::Wire::new` and `wire::Protocol::no_session` on portable targets.
    let no_sess = HelloV2::new(32, DEFAULT_INITIAL_WINDOW)
        .with_feature(FEATURE_LENS_CAPTURE)
        .of_session(Some(NO_SESSION));
    assert!(no_sess.has(FEATURE_LENS_CAPTURE));

    let host_hello =
        HelloV2::new(32, DEFAULT_INITIAL_WINDOW).with_feature(FEATURE_LENS_CAPTURE).of_session(Some(1));
    let mut guest = V2GuestSession::new(32, DEFAULT_INITIAL_WINDOW).with_feature(FEATURE_LENS_CAPTURE);
    let V2GuestEvent::Connected { reply, .. } = guest
        .receive(Frame { kind: FrameType::Hello, stream_id: 0, payload: host_hello.encode().unwrap() })
        .unwrap()
    else {
        panic!("expected Connected");
    };
    assert!(reply.has(FEATURE_LENS_CAPTURE));
}

#[test]
fn feed_header_and_entry_layout_match_kosm_lens_feed() {
    assert_eq!(FEED_MAGIC.to_le_bytes(), *b"1DFL");
    assert_eq!(FEED_TOTAL_SIZE, 196_672);

    let mut buf = make_feed_buf(4242, 1);
    buf[40..44].copy_from_slice(&9u32.to_le_bytes());
    buf[44..48].copy_from_slice(&0u32.to_le_bytes());
    buf[48..56].copy_from_slice(&0x1122_3344_5566_7788u64.to_le_bytes());
    buf[56..64].copy_from_slice(&0x99aa_bbcc_ddee_ff00u64.to_le_bytes());
    let sample = FeedEntry {
        frame_no: 17,
        present_start_ns: 1_000_000,
        present_end_ns: 1_250_000,
        commit_no: 999,
        open_serial: 0x1234_5678,
        ctx_index: 0x0201,
        queue_index: 0x0403,
        width: 2560,
        height: 1440,
    };
    write_entry(&mut buf, 0, &sample);

    let header = parse_header(&buf).unwrap();
    assert!(validate_header(&header, 4242));
    assert!(!validate_header(&header, 4243));
    assert_eq!(header.pid, 4242);
    assert_eq!(header.arch, 1);
    assert_eq!(header.clock_hz, 1_000_000_000);
    assert_eq!(header.write_count, 1);
    assert_eq!(header.writer_lock, 9);
    assert_eq!(header.reserved, [0x1122_3344_5566_7788, 0x99aa_bbcc_ddee_ff00]);

    let decoded = parse_entry(&buf[FEED_HEADER_SIZE..FEED_HEADER_SIZE + FEED_ENTRY_SIZE]).unwrap();
    assert_eq!(decoded, sample);

    // Reject bad magic, version, size, ring_len, clock_hz, or zero PID.
    for mutate in [
        (|b: &mut [u8]| b[0..4].copy_from_slice(b"BAD!")) as fn(&mut [u8]),
        |b| b[4..8].copy_from_slice(&2u32.to_le_bytes()),
        |b| b[8..12].copy_from_slice(&128u32.to_le_bytes()),
        |b| b[12..16].copy_from_slice(&16u32.to_le_bytes()),
        |b| b[24..32].copy_from_slice(&10_000_000u64.to_le_bytes()),
        |b| b[16..20].copy_from_slice(&0u32.to_le_bytes()),
    ] {
        let mut bad = buf.clone();
        mutate(&mut bad);
        let h = parse_header(&bad).unwrap();
        assert!(!validate_header(&h, h.pid));
    }
    assert!(parse_header(&buf[..63]).is_none());
    assert!(parse_entry(&buf[FEED_HEADER_SIZE..FEED_HEADER_SIZE + 47]).is_none());
}

#[test]
fn feed_filename_parser_accepts_only_canonical_pids() {
    assert_eq!(parse_feed_filename("present-1.bin"), Some(1));
    assert_eq!(parse_feed_filename("present-4242.bin"), Some(4242));
    for bad in [
        "present-.bin",
        "present-0.bin",
        "present-012.bin",
        "present-+12.bin",
        "present-12a.bin",
        "present-99999999999.bin",
        "other-12.bin",
        "present-12.bin.tmp",
    ] {
        assert_eq!(parse_feed_filename(bad), None, "{bad}");
    }
}

#[test]
fn feed_collector_handles_wrap_torn_reads_and_invalid_entries() {
    let mut collector = FeedCollector::default();
    let pid = 100;
    let mut buf = make_feed_buf(pid, 3);
    write_entry(&mut buf, 0, &make_entry(1, 100, 110, 10));
    write_entry(&mut buf, 1, &make_entry(2, 200, 190, 11)); // invalid: end < start
    write_entry(&mut buf, 2, &make_entry(0, 300, 310, 12)); // invalid: frame_no == 0
    assert!(collector.drain_buffer(pid, &buf));
    assert_eq!(collector.pids[&pid].entries.len(), 1);
    assert_eq!(collector.pids[&pid].total_presents, 1);
    assert_eq!(collector.dropped, 2);

    // Advance past ring wrap so ring_len=4096 overflows next=3 -> skips (5000-4096)-3 = 901 slots.
    let w1 = 5000u64;
    set_write_count(&mut buf, w1);
    for n in 904..w1 {
        let slot = (n % FEED_RING_LEN as u64) as usize;
        write_entry(&mut buf, slot, &make_entry(n + 1, 1_000 + n * 10, 1_005 + n * 10, n + 1));
    }
    let before_dropped = collector.dropped;
    assert!(collector.drain_buffer(pid, &buf));
    // 901 skipped before oldest_live (904) + 1 conservative boundary slot where n + ring_len == w2 (904).
    assert_eq!(collector.dropped - before_dropped, 902);
    assert_eq!(collector.pids[&pid].next, w1);
    assert_eq!(collector.pids[&pid].entries.len(), 1 + (FEED_RING_LEN - 1));

    // Simulate concurrent writer advancing w2 by 5 slots during read -> discards those 5 slots.
    let mut collector2 = FeedCollector::default();
    let mut buf2 = make_feed_buf(pid, w1);
    for n in 904..w1 {
        let slot = (n % FEED_RING_LEN as u64) as usize;
        write_entry(&mut buf2, slot, &make_entry(n + 1, 1_000 + n * 10, 1_005 + n * 10, n + 1));
    }
    let header = parse_header(&buf2).unwrap();
    let mut scratch = Vec::new();
    collector2.drain_with(
        pid,
        Some((1, 1)),
        &header,
        &mut scratch,
        |slot, dst| {
            let off = FEED_HEADER_SIZE + slot * FEED_ENTRY_SIZE;
            dst.copy_from_slice(&buf2[off..off + dst.len()]);
            true
        },
        || Some(w1 + 5),
    );
    // 904 skipped before oldest_live + 6 torn slots (904..910 satisfy n + 4096 <= w1 + 5).
    assert_eq!(collector2.dropped, 904 + 6);
    assert_eq!(collector2.pids[&pid].entries.len(), FEED_RING_LEN - 6);
    assert_eq!(collector2.pids[&pid].entries[0].entry.frame_no, 911);

    // 1. Replacement feed with a different (dev, ino) under the same PID starts a new generation.
    let mut replacement = make_feed_buf(pid, 1);
    write_entry(&mut replacement, 0, &make_entry(1, 50_000, 50_010, 1));
    assert!(collector2.drain_buffer_with_identity(pid, Some((99, 99)), &replacement));
    assert_eq!(collector2.pids[&pid].identity, Some((99, 99)));
    assert_eq!(collector2.pids[&pid].generation, 1);
    assert_eq!(collector2.pids[&pid].resets, 1);
    assert_eq!(collector2.resets, 1);
    assert_eq!(collector2.pids[&pid].next, 1);
    assert_eq!(collector2.pids[&pid].entries.len(), FEED_RING_LEN - 5);
    assert_eq!(collector2.pids[&pid].entries.back().unwrap().generation, 1);
    assert_eq!(collector2.pids[&pid].entries.back().unwrap().entry.frame_no, 1);
}

#[test]
fn feed_collector_rejects_frame_no_mismatch_against_slot_index() {
    let mut collector = FeedCollector::default();
    let pid = 222;
    let mut buf = make_feed_buf(pid, 3);
    write_entry(&mut buf, 0, &make_entry(1, 100, 110, 1)); // n=0 -> frame_no 1 (valid)
    write_entry(&mut buf, 1, &make_entry(5, 200, 210, 2)); // n=1 -> expected 2, got 5 (torn/invalid)
    write_entry(&mut buf, 2, &make_entry(3, 300, 310, 3)); // n=2 -> frame_no 3 (valid)
    assert!(collector.drain_buffer(pid, &buf));
    assert_eq!(collector.dropped, 1);
    let entries = &collector.pids[&pid].entries;
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0].entry.frame_no, 1);
    assert_eq!(entries[1].entry.frame_no, 3);
}

#[test]
fn feed_collector_handles_inode_replacement_counter_reset_and_same_inode_reopen() {
    let pid = 333;
    let id_a = Some((10, 100));
    let id_b = Some((10, 200));

    // 1. Valid same-inode reopen with continued write_count preserves generation and resets == 0.
    let mut collector = FeedCollector::default();
    let mut buf = make_feed_buf(pid, 2);
    write_entry(&mut buf, 0, &make_entry(1, 1_000_000, 1_001_000, 1));
    write_entry(&mut buf, 1, &make_entry(2, 17_000_000, 17_001_000, 2));
    assert!(collector.drain_buffer_with_identity(pid, id_a, &buf));
    set_write_count(&mut buf, 4);
    write_entry(&mut buf, 2, &make_entry(3, 33_000_000, 33_001_000, 3));
    write_entry(&mut buf, 3, &make_entry(4, 49_000_000, 49_001_000, 4));
    assert!(collector.drain_buffer_with_identity(pid, id_a, &buf));
    assert_eq!(collector.resets, 0);
    assert_eq!(collector.dropped, 0);
    assert_eq!(collector.pids[&pid].generation, 0);
    assert_eq!(collector.pids[&pid].entries.len(), 4);
    assert!(collector.pids[&pid].entries.iter().all(|e| e.generation == 0));

    // 2. Counter reset on same inode (write_count < feed.next) starts generation 1 and drains from 0.
    let mut reset_buf = make_feed_buf(pid, 2);
    write_entry(&mut reset_buf, 0, &make_entry(1, 100_000_000, 101_000_000, 10));
    write_entry(&mut reset_buf, 1, &make_entry(2, 116_000_000, 117_000_000, 11));
    assert!(collector.drain_buffer_with_identity(pid, id_a, &reset_buf));
    assert_eq!(collector.resets, 1);
    assert_eq!(collector.pids[&pid].generation, 1);
    assert_eq!(collector.pids[&pid].next, 2);
    assert_eq!(collector.pids[&pid].entries.len(), 6);
    assert_eq!(collector.pids[&pid].entries[4].generation, 1);
    assert_eq!(collector.pids[&pid].entries[4].entry.frame_no, 1);
    assert_eq!(collector.pids[&pid].entries[5].entry.frame_no, 2);

    // 3. Inode replacement (even with higher write_count) starts generation 2 and drains from 0.
    let mut rep_buf = make_feed_buf(pid, 3);
    write_entry(&mut rep_buf, 0, &make_entry(1, 200_000_000, 201_000_000, 20));
    write_entry(&mut rep_buf, 1, &make_entry(2, 216_000_000, 217_000_000, 21));
    write_entry(&mut rep_buf, 2, &make_entry(3, 232_000_000, 233_000_000, 22));
    assert!(collector.drain_buffer_with_identity(pid, id_b, &rep_buf));
    assert_eq!(collector.resets, 2);
    assert_eq!(collector.pids[&pid].identity, id_b);
    assert_eq!(collector.pids[&pid].generation, 2);
    assert_eq!(collector.pids[&pid].entries.len(), 9);
    assert_eq!(collector.pids[&pid].entries[6].generation, 2);
    assert_eq!(collector.pids[&pid].entries[6].entry.frame_no, 1);

    // Report keeps generations in separate non-overlapping segments with no fake cross-gen stall.
    let clock = base_clock(0, 300_000_000);
    let result = finalize_linux_result(
        ReportInput {
            run_id: "r-gen",
            depth: LensDepth::Deep,
            slow_frame_ms: 33.3,
            clock_sync: clock,
            feed: &collector,
            observed_pids: &[pid],
            proc_names: &BTreeMap::new(),
            main_pid: Some(pid),
            main_proc: Some("reused"),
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
    assert_eq!(digest.signal, LensSignal::Quiet);
    let frames = digest.frames.unwrap();
    assert_eq!(frames.count, 6); // (4-1) + (2-1) + (3-1)
    assert_eq!(frames.spikes, 0);
    assert_eq!(frames.max_ms, Some(16.0));
    let ft_events: Vec<FrameTimes> = result
        .lens_events
        .iter()
        .filter(|e| e["kind"] == "frame.times")
        .map(|e| serde_json::from_value(e["data"].clone()).unwrap())
        .collect();
    assert_eq!(ft_events.len(), 3);
    assert_eq!((ft_events[0].first, ft_events[0].count), (1, 4));
    assert_eq!((ft_events[1].first, ft_events[1].count), (5, 2));
    assert_eq!((ft_events[2].first, ft_events[2].count), (7, 3));
    let way_rows: Vec<&Value> = result
        .lens_events
        .iter()
        .filter(|e| e["kind"] == "frame.way")
        .flat_map(|e| e["data"]["rows"].as_array().unwrap().iter())
        .collect();
    let way_frame_nos: Vec<u64> = way_rows.iter().map(|r| r[1].as_u64().unwrap()).collect();
    assert_eq!(way_frame_nos, vec![1, 2, 3, 4, 5, 6, 7, 8, 9]);
    let status = event_of_kind(&result, STATUS_KIND).unwrap();
    assert_eq!(status["data"]["complete"], false);

    // 4. Concurrent reset during read (w2 < w1) advances generation and resets cursor to 0.
    let mut concurrent = FeedCollector::default();
    let mut cbuf = make_feed_buf(pid, 2);
    write_entry(&mut cbuf, 0, &make_entry(1, 1_000, 2_000, 1));
    write_entry(&mut cbuf, 1, &make_entry(2, 17_000, 18_000, 2));
    let hdr = parse_header(&cbuf).unwrap();
    let mut scratch = Vec::new();
    concurrent.drain_with(
        pid,
        id_a,
        &hdr,
        &mut scratch,
        |slot, dst| {
            let off = FEED_HEADER_SIZE + slot * FEED_ENTRY_SIZE;
            dst.copy_from_slice(&cbuf[off..off + dst.len()]);
            true
        },
        || Some(1), // w2 < w1 (2)
    );
    assert_eq!(concurrent.dropped, 2);
    assert_eq!(concurrent.resets, 1);
    assert_eq!(concurrent.pids[&pid].generation, 1);
    assert_eq!(concurrent.pids[&pid].next, 0);
}

#[test]
fn feed_collector_caps_retained_entries_keeping_newest_tail() {
    let mut collector = FeedCollector::default();
    let pid = 7;
    let mut buf = make_feed_buf(pid, 0);
    let mut written = 0u64;
    let batches = 45; // 45 * 2000 = 90,000 presents (> MAX_ENTRIES_PER_PID = 65,536)
    for _ in 0..batches {
        for _ in 0..2000 {
            let n = written;
            let slot = (n % FEED_RING_LEN as u64) as usize;
            let start = 10_000 + n * 1_000;
            write_entry(&mut buf, slot, &make_entry(n + 1, start, start + 500, n + 1));
            written += 1;
        }
        set_write_count(&mut buf, written);
        assert!(collector.drain_buffer(pid, &buf));
    }
    let feed = &collector.pids[&pid];
    assert_eq!(written, 90_000);
    assert_eq!(feed.entries.len(), MAX_ENTRIES_PER_PID);
    assert_eq!(collector.total_retained, MAX_ENTRIES_PER_PID);
    assert_eq!(feed.total_presents, written);
    assert_eq!(feed.last_present_ns, Some(10_000 + (written - 1) * 1_000));
    assert_eq!(collector.dropped, written - MAX_ENTRIES_PER_PID as u64);
    // Newest tail is kept (24,465..=90,000), not the oldest prefix (1..=65,536).
    assert_eq!(feed.entries.front().unwrap().entry.frame_no, written - MAX_ENTRIES_PER_PID as u64 + 1);
    assert_eq!(feed.entries.back().unwrap().entry.frame_no, written);
}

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
fn clock_bracket_aligns_cntvct_and_drops_mismatched_counter() {
    let samples = [
        Sample::between(1000, 5_000, Some((240, 24_000_000)), 1100),
        Sample::between(2000, 6_000, Some((264, 24_000_000)), 2020),
        Sample::between(3000, 7_000, Some((288, 24_000_000)), 3200),
        Sample::between(4000, 8_000, Some((312, 24_000_000)), 4100),
        Sample::between(5000, 9_000, Some((336, 24_000_000)), 5080),
        Sample::between(6000, 10_000, Some((360, 24_000_000)), 6050),
        Sample::between(7000, 11_000, Some((384, 24_000_000)), 7090),
        Sample::between(8000, 12_000, Some((408, 24_000_000)), 8070),
    ];
    let mut idx = 0;
    let picked = best_of_eight(|| {
        let s = samples[idx];
        idx += 1;
        s
    });
    assert_eq!(picked, samples[1]);

    // 1 second elapsed on both CLOCK_MONOTONIC (ns) and 24 MHz CNTVCT_EL0.
    let start = Sample::between(1_000_000_000, 100_000_000_000, Some((100_000, 24_000_000)), 1_000_000_100);
    let end = Sample::between(2_000_000_000, 101_000_000_000, Some((24_100_000, 24_000_000)), 2_000_000_100);
    let sync = ClockBracket::from_start(start, CLOCK_HZ).finish_at(end);
    assert_eq!(sync.qpc_freq, CLOCK_HZ);
    assert_eq!(sync.counter_start, Some(100_000));
    assert_eq!(sync.counter_end, Some(24_100_000));
    assert_eq!(sync.counter_freq, Some(24_000_000));
    assert_eq!(qpc_to_unix_ns(start.qpc + 500_000_000, &sync), start.wall + 500_000_000);

    // Normal Linux NTP/chrony slew (~50 ppm over 2 s) preserves exact CNTVCT_EL0 alignment.
    let slewed_end =
        Sample::between(3_000_100_000, 102_000_100_000, Some((48_100_000, 24_000_000)), 3_000_100_100);
    let sync_slewed = ClockBracket::from_start(start, CLOCK_HZ).finish_at(slewed_end);
    assert_eq!(sync_slewed.counter_start, Some(100_000));
    assert_eq!(sync_slewed.counter_end, Some(48_100_000));
    assert_eq!(sync_slewed.counter_freq, Some(24_000_000));

    // Mismatched counter jump omits counter_* while preserving monotonic/wall sync.
    let bad_end =
        Sample::between(2_000_000_000, 101_000_000_000, Some((48_100_000, 24_000_000)), 2_000_000_100);
    let sync_bad = ClockBracket::from_start(start, CLOCK_HZ).finish_at(bad_end);
    assert_eq!((sync_bad.counter_start, sync_bad.counter_end, sync_bad.counter_freq), (None, None, None));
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
