use crate::*;
use std::fs;

const MS: u64 = 1_000_000;

#[test]
fn rollup_emits_exact_locked_schema_and_achieves_over_90_percent_reduction_at_120_fps() {
    let mut rollup = PresentRollup::new();
    let mut raw_bytes = 0usize;
    let mut rolled_bytes = 0usize;
    let mut rollups = Vec::new();
    let mut spikes = 0u32;

    // Simulate 10 seconds at 120 FPS (8.333 ms per frame = 1200 frames).
    let frame_ns = 8_333_333u64;
    for i in 0..=1200u64 {
        let mono = i * frame_ns;
        let ts = 1_700_000_000_000_000_000 + mono;
        let raw_line = format_host_line(
            42,
            "win11",
            i + 1,
            ts,
            PRESENT_KIND,
            &format!("{{\"layer\":\"frame_done\",\"windows_frame\":{i},\"present_time\":{mono},\"slot\":0}}"),
        );
        raw_bytes += raw_line.len();
        let out = rollup.on_present(ts, mono);
        if out.is_spike {
            spikes += 1;
            rolled_bytes += raw_line.len();
        }
        if let Some(row) = out.completed_rollup {
            let line = format_host_line(42, "win11", i + 1, row.ts_ns, PRESENT_KIND, &row.to_data_json());
            rolled_bytes += line.len();
            rollups.push(row);
        }
    }
    assert_eq!(spikes, 0);
    assert!(rollups.len() >= 9, "expected >= 9 one-second rollups, got {}", rollups.len());
    // Must exceed 90% byte reduction (actually > 98% at 120 FPS!).
    let reduction = 100.0 * (1.0 - (rolled_bytes as f64 / raw_bytes as f64));
    assert!(reduction > 90.0, "expected > 90% reduction, got {reduction:.1}% ({rolled_bytes}/{raw_bytes})");

    let json = rollups[0].to_data_json();
    assert!(json.starts_with(r#"{"layer":"rollup","window_ms":1000,"count":"#), "{json}");
    assert!(
        json.contains(r#""min_ms":8.3,"p95_ms":8.3,"p99_ms":8.3,"max_ms":8.3,"spikes":0,"dropped":0}"#),
        "{json}"
    );
}

#[test]
fn a_steady_30_fps_has_rollups_and_no_spikes() {
    let mut rollup = PresentRollup::new();
    let (mut spikes, mut rollups) = (0, Vec::new());
    for i in 0..=300u64 {
        // Every other frame is up to 3 ms late, as they are on a real screen.
        let mono = i * 33_333_333 + (i % 2) * 3 * MS;
        let out = rollup.on_present(mono, mono);
        spikes += u32::from(out.is_spike);
        rollups.extend(out.completed_rollup);
    }
    assert_eq!(spikes, 0);
    assert!((9..=10).contains(&rollups.len()), "{}", rollups.len());
    assert!(rollups.iter().all(|row| row.spikes == 0 && (29..=31).contains(&row.count)), "{rollups:?}");
}

#[test]
fn rollup_passes_through_spikes_and_resets_on_vm_pause() {
    let mut rollup = PresentRollup::new();
    // 60 Hz steady frames.
    assert!(!rollup.on_present(100, 0).is_spike);
    assert!(!rollup.on_present(200, 16_600_000).is_spike);
    // 45 ms spike (> 40 ms) passes through immediately.
    let spike = rollup.on_present(300, 61_600_000);
    assert!(spike.is_spike);

    // VM pauses for 10 minutes: `on_pause` flushes current frames and clears `prev_frame_mono_ns`.
    let before_pause = rollup.on_pause().expect("expected flushed pre-pause rollup");
    assert_eq!(before_pause.count, 2);
    assert_eq!(before_pause.spikes, 1);
    rollup.on_resume();

    // First frame after resume (10 minutes later) MUST NOT trigger a false spike!
    let after_resume = rollup.on_present(999_000, 600_000 * MS);
    assert!(!after_resume.is_spike);
    // Second frame 16.6 ms later is normal.
    let next = rollup.on_present(999_100, 600_000 * MS + 16_600_000);
    assert!(!next.is_spike);
}

#[test]
fn a_window_that_no_frame_ends_is_flushed_once_it_is_over() {
    let mut rollup = PresentRollup::new();
    assert_eq!(rollup.flush_if_over(5_000 * MS), None);
    for i in 0..=30u64 {
        rollup.on_present(i, i * 16 * MS);
    }
    assert!(rollup.has_frames());
    assert_eq!(rollup.flush_if_over(1_000 * MS), None, "the next frame may still end it");
    let row = rollup.flush_if_over(1_100 * MS).expect("the window is over");
    assert_eq!((row.count, row.spikes, row.ts_ns), (30, 0, 30));
    assert!(!rollup.has_frames());
    assert_eq!(rollup.flush_if_over(9_000 * MS), None, "nothing is written twice");

    // The frame after the silence is still the slow one that it is, and has a row of its own.
    let after = rollup.on_present(99, 10_000 * MS);
    assert!(after.is_spike);
    let row = after.completed_rollup.expect("its window was over long ago");
    assert_eq!((row.count, row.spikes, row.max_ns), (1, 1, (10_000 - 480) * MS));
}

#[test]
fn a_flush_in_the_middle_starts_a_whole_window() {
    let mut rollup = PresentRollup::new();
    for i in 0..=50u64 {
        rollup.on_present(i, i * 10 * MS);
    }
    assert_eq!(rollup.flush().unwrap().count, 50);
    let ends: Vec<u64> =
        (51..=200u64).filter(|i| rollup.on_present(*i, i * 10 * MS).completed_rollup.is_some()).collect();
    assert_eq!(ends, [150]);
}

#[test]
fn format_tenths_ms_rounds_cleanly_with_one_decimal() {
    assert_eq!(format_tenths_ms(0), "0.0");
    assert_eq!(format_tenths_ms(16_400_000), "16.4");
    assert_eq!(format_tenths_ms(16_949_999), "16.9");
    assert_eq!(format_tenths_ms(16_950_000), "17.0");
    assert_eq!(format_tenths_ms(33_300_000), "33.3");
}

#[cfg(unix)]
#[test]
fn ring2_in_place_rotation_copies_active_to_archive_without_path_syscalls() {
    use std::os::fd::AsRawFd;

    let dir = std::env::temp_dir().join(format!("gh-lens-l0-ring2-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();

    let [active, archive] = open_fresh_ring2_slots(&dir).unwrap();
    let fd0 = active.as_raw_fd();
    let fd1 = archive.as_raw_fd();

    let gen1 = b"{\"id\":\"h1-1\",\"kind\":\"vm.pause\"}\n{\"id\":\"h1-2\",\"kind\":\"gpu.fault\"}\n";
    {
        let _lock = FlockGuard::acquire_bounded(fd0, FLOCK_WAIT_LIMIT).unwrap();
        write_all_raw(fd0, gen1).unwrap();
        let len = seek_end_raw(fd0).unwrap();
        assert_eq!(len, gen1.len() as u64);
        rotate_slots_in_place(fd0, fd1, len, FLOCK_WAIT_LIMIT).unwrap();
        assert_eq!(seek_end_raw(fd0).unwrap(), 0);
        write_all_raw(fd0, b"{\"id\":\"h1-3\",\"kind\":\"gpu.fault\"}\n").unwrap();
    }

    assert_eq!(fs::read(dir.join(LENS_EVENTS_PREVIOUS_FILE)).unwrap(), gen1);
    assert_eq!(
        fs::read_to_string(dir.join(LENS_EVENTS_FILE)).unwrap(),
        "{\"id\":\"h1-3\",\"kind\":\"gpu.fault\"}\n"
    );
    fs::remove_dir_all(&dir).unwrap();
}

#[cfg(unix)]
#[test]
fn range_contains_needle_detects_cross_chunk_vm_pause_marker() {
    use std::io::Write;
    use std::os::fd::AsRawFd;

    let path = std::env::temp_dir().join(format!("gh-lens-l0-needle-{}.jsonl", std::process::id()));
    let _ = fs::remove_file(&path);
    let mut file =
        fs::OpenOptions::new().read(true).write(true).create(true).truncate(true).open(&path).unwrap();
    let needle = b"\"kind\":\"vm.pause\"";
    // Place the needle straddling the 64 KiB `TAIL_INSPECT_BYTES` chunk boundary.
    let prefix_len = (TAIL_INSPECT_BYTES as usize) - 6;
    file.write_all(&vec![b' '; prefix_len]).unwrap();
    file.write_all(needle).unwrap();
    file.write_all(b"\n").unwrap();
    let total = seek_end_raw(file.as_raw_fd()).unwrap();

    assert!(range_contains_needle(file.as_raw_fd(), 0, total, needle));
    assert!(!range_contains_needle(file.as_raw_fd(), 0, prefix_len as u64, needle));
    assert!(!range_contains_needle(file.as_raw_fd(), total, total, needle));
    fs::remove_file(path).unwrap();
}

#[test]
fn a_guests_events_cannot_pass_for_the_hosts() {
    use serde_json::{Value, json};
    let host: Value = serde_json::from_str(&format_host_line(42, "win11", 7, 1, "gpu.fault", "{}")).unwrap();
    let mut events = vec![
        json!({"id": "g8-1", "vm": "windows-guest", "source": "guest", "kind": "frame.profile"}),
        json!({"id": host["id"], "vm": "other", "source": "host", "kind": "gpu.fault"}),
        json!({"id": "host-1", "kind": "x"}),
        json!({"id": "h555-rf-1", "kind": "other"}),
        json!({"id": "h77-gf-1", "kind": "other"}),
        json!({"id": "h-ring-ver", "kind": "other"}),
        json!({"id": "h-ask-err", "kind": "other"}),
        json!("not an event"),
    ];
    let mut primary_id = host["id"].as_str().unwrap().to_owned();
    mark_guest_events(&mut events, Some(&mut primary_id), "Win11");
    let of = |field: &str| events[..7].iter().map(|event| event[field].clone()).collect::<Vec<_>>();
    assert_eq!(
        of("id"),
        ["g8-1", "g-h42-7", "host-1", "g-h555-rf-1", "g-h77-gf-1", "g-h-ring-ver", "g-h-ask-err"]
    );
    assert_eq!(primary_id, "g-h42-7", "it still names the same event");
    assert_eq!(of("source"), ["guest"; 7]);
    assert_eq!(of("vm"), ["Win11"; 7]);
    assert_eq!(events[7], "not an event");

    mark_guest_events(&mut events, None, "");
    assert_eq!(events[0]["vm"], "Win11");
}

#[test]
fn a_digest_is_one_line_with_what_it_has() {
    use serde_json::json;
    let line = |digest| digest_line(&digest);
    assert_eq!(line(json!({"run_id": "r1"})), None);
    assert_eq!(line(json!({"signal": "quiet", "run_id": "r1"})).unwrap(), "quiet");
    let crash = json!({"signal": "crash", "exception": "0xC0000005", "own_frame": "game.exe!Tick"});
    assert_eq!(line(crash).unwrap(), "crash 0xC0000005 in game.exe!Tick");
    let stall = json!({
        "signal": "frame_stall",
        "frames": {"count": 120, "p50_ms": 16.62, "p95_ms": 16.94, "max_ms": 48.5, "spikes": 3},
        "vram": {"peak_mb": 900, "cap_mb": 1024},
    });
    assert_eq!(
        line(stall).unwrap(),
        "frame_stall, 120 frames, p50 16.6 ms, p95 16.9 ms, slowest 48.5 ms, 3 slow, video memory up to 900 MB of 1024 MB"
    );
    let gpu_bound = json!({
        "signal": "quiet",
        "frames": {"count": 120, "p50_ms": 16.6, "p95_ms": 16.9, "max_ms": 18.0, "spikes": 0},
        "gpu": {"frame_ms": 14.2, "busy_pct": 86, "bound": "gpu"},
    });
    assert_eq!(
        line(gpu_bound).unwrap(),
        "quiet, 120 frames, p50 16.6 ms, p95 16.9 ms, slowest 18.0 ms, GPU 14.2 ms of 16.6 ms a frame, GPU-bound"
    );
    let compute_fault = json!({
        "signal": "render_fault",
        "gpu": {"busy_pct": 55},
        "faults": 3,
    });
    assert_eq!(line(compute_fault).unwrap(), "render_fault, GPU 55% busy, 3 graphics faults");
    let cpu_bound = json!({
        "signal": "quiet",
        "gpu": {"frame_ms": 4.1, "busy_pct": 25, "bound": "cpu"},
        "faults": 1,
    });
    assert_eq!(line(cpu_bound).unwrap(), "quiet, GPU 4.1 ms a frame, CPU-bound, 1 graphics fault");

    // Multi-process pooled digest: digest_line_with_events uses primary gpu.frames's own frame_p50_ms
    // (and stretch suffix when present), never mixing populations even when gpu_ms < pooled p50.
    let pooled = json!({
        "signal": "quiet",
        "frames": {"count": 5, "p50_ms": 10.0, "p95_ms": 30.0, "max_ms": 30.0, "spikes": 0},
        "gpu": {"frame_ms": 5.0, "busy_pct": 17, "bound": "wait"},
    });
    let events = vec![
        json!({"source": "host", "kind": "gpu.frames", "data": {"pid": 10, "frames": 3, "frame_p50_ms": 10.0}}),
        json!({"source": "host", "kind": "gpu.frames", "data": {"pid": 11, "frames": 2, "frame_p50_ms": 30.0, "primary": true, "stretch": {"from_ms": 77_000.0, "to_ms": 150_000.0}}}),
    ];
    assert_eq!(
        digest_line_with_events(&pooled, &events).unwrap(),
        "quiet, 5 frames, p50 10.0 ms, p95 30.0 ms, slowest 30.0 ms, GPU 5.0 ms of 30.0 ms a frame, wait-bound, in the last 73 s"
    );
}

#[test]
fn lens_ask_roundtrip_leases_expiry_horizon_and_version_errors() {
    let mut state = AskState { helper_pid: 4242, ..AskState::default() };
    state.set_always_on(false);
    let now = 10_000_000_000u64;
    assert_eq!(state.effective(now), AskSummary::default());

    assert!(state.upsert_lease(
        AskSlot {
            lease_id: 1,
            until_mono_ns: now + 5_000_000_000,
            depth: AskDepth::Light,
            pid: 0,
            client_pid: 10
        },
        now
    ));
    assert!(state.upsert_lease(
        AskSlot {
            lease_id: 2,
            until_mono_ns: now + 4_000_000_000,
            depth: AskDepth::Deep,
            pid: 777,
            client_pid: 11
        },
        now
    ));
    let sum = state.effective(now);
    assert_eq!((sum.always_on, sum.depth, sum.pid, sum.active_leases), (false, AskDepth::Deep, 777, 2));

    // A second deep lease for a different pid widens deep pid to 0 (all).
    assert!(state.upsert_lease(
        AskSlot {
            lease_id: 3,
            until_mono_ns: now + 4_000_000_000,
            depth: AskDepth::Deep,
            pid: 888,
            client_pid: 12
        },
        now
    ));
    assert_eq!(state.effective(now).pid, 0);

    // Corrupted/hostile far-future expiry beyond LENS_ASK_MAX_HORIZON_NS is ignored.
    let mut bad_horizon = AskState::default();
    bad_horizon.slots[0] = Some(AskSlot {
        lease_id: 9,
        until_mono_ns: now + LENS_ASK_MAX_HORIZON_NS + 1,
        depth: AskDepth::Deep,
        pid: 0,
        client_pid: 1,
    });
    assert_eq!(bad_horizon.effective(now).depth, AskDepth::Off);

    // Encode -> decode round-trip and torn-slot rejection.
    let mut encoded = encode_ask(&state);
    assert_eq!(decode_ask(&encoded).unwrap(), state);
    encoded[LENS_ASK_HEADER_BYTES + 10] ^= 0xff; // corrupt slot 0
    let torn = decode_ask(&encoded).unwrap();
    assert!(torn.slots[0].is_none());
    assert!(torn.slots[1].is_some());

    // Wrong version and truncated header return explicit errors.
    let mut wrong_ver = encode_ask(&state);
    wrong_ver[8..12].copy_from_slice(&99u32.to_le_bytes());
    assert_eq!(decode_ask(&wrong_ver), Err(AskError::WrongVersion(99)));
    assert_eq!(decode_ask(&wrong_ver[..16]), Err(AskError::Truncated));
}

#[test]
fn gpu_ring_handles_wrong_version_cutoff_torn_slots_and_unknown_row_kind() {
    assert_eq!(std::mem::size_of::<KosmLensRow>(), 96);
    let hdr = GpuRingHeader {
        capacity: 4,
        write_seq: 3,
        helper_epoch: 1,
        helper_pid: 55,
        lost_total: 0,
        ack_ask_seq: 9,
        last_clock_mach_ns: 500,
        last_clock_depth: KOSM_HOST_LENS_LIGHT,
        flags: GPU_HDR_FLAG_KOSM_READY,
    };
    let clock = ClockLine {
        mach_ns: 500,
        wall_ns: 900,
        counter_offset: -7,
        lost_total: 0,
        helper_pid: 55,
        timebase_numer: 125,
        timebase_denom: 3,
        depth: KOSM_HOST_LENS_LIGHT,
        flags: CLOCK_FLAG_HAS_COUNTER_OFFSET,
    };
    let commit = KosmLensRow {
        kind: KOSM_HOST_LENS_COMMIT,
        pid: 123,
        ctx: 2,
        queue: 1,
        open_serial: 9,
        commit_no: 44,
        t: [10, 20, 30, 40, 50],
        a: 0,
        b: (2u64 << 32) | 5,
        what: 1,
        op: 0,
        pad: [0, 0],
    };
    let unknown_kind = KosmLensRow { kind: 99, pid: 123, ..KosmLensRow::default() };

    let mut raw = Vec::new();
    raw.extend_from_slice(&encode_header(&hdr));
    raw.extend_from_slice(&encode_record(&GpuRingRecord {
        seq: 1,
        helper_epoch: 1,
        body: GpuRingBody::Clock(clock),
    }));
    raw.extend_from_slice(&encode_record(&GpuRingRecord {
        seq: 2,
        helper_epoch: 1,
        body: GpuRingBody::Row(commit),
    }));
    raw.extend_from_slice(&encode_record(&GpuRingRecord {
        seq: 3,
        helper_epoch: 1,
        body: GpuRingBody::Row(unknown_kind),
    }));

    let parsed = parse_ring_bytes(&raw).unwrap();
    assert_eq!(parsed.header, hdr);
    assert_eq!(parsed.records.len(), 3);
    assert_eq!(parsed.records[0].body, GpuRingBody::Clock(clock));
    assert_eq!(parsed.records[1].body, GpuRingBody::Row(commit));
    assert_eq!(parsed.records[2].body, GpuRingBody::Row(unknown_kind));
    assert_eq!(
        (parsed.ring_overwritten, parsed.in_ring_missing, parsed.torn_slots, parsed.truncated_tail_bytes),
        (0, 0, 0, 0)
    );

    // Unpublished slot ahead of `header.write_seq` must never be exposed.
    let mut with_unpublished = raw.clone();
    with_unpublished.extend_from_slice(&encode_record(&GpuRingRecord {
        seq: 4,
        helper_epoch: 1,
        body: GpuRingBody::Row(commit),
    }));
    let parsed_unpub = parse_ring_bytes(&with_unpublished).unwrap();
    assert_eq!(parsed_unpub.records.len(), 3);
    assert_eq!(parsed_unpub.in_ring_missing, 0);

    // Torn slot 2 of 3 counts as 1 missing sequence (never doubled).
    let mut torn_mid = raw.clone();
    torn_mid[LENS_GPU_RECORD_BYTES * 2 + 10] ^= 0xff;
    let parsed_torn = parse_ring_bytes(&torn_mid).unwrap();
    assert_eq!(parsed_torn.records.len(), 2);
    assert_eq!(parsed_torn.torn_slots, 1);
    assert_eq!(parsed_torn.in_ring_missing, 1);
    assert_eq!(parsed_torn.ring_overwritten, 1);

    // Cut off mid-record never yields half a row AND counts the missing tail sequence.
    let cutoff = parse_ring_bytes(&raw[..raw.len() - 50]).unwrap();
    assert_eq!(cutoff.records.len(), 2);
    assert_eq!(cutoff.in_ring_missing, 1);
    assert_eq!(cutoff.ring_overwritten, 1);
    assert_eq!(cutoff.truncated_tail_bytes, LENS_GPU_RECORD_BYTES - 50);

    // Wrong version number returns WrongVersion.
    let mut wrong_ver = raw.clone();
    wrong_ver[8..12].copy_from_slice(&42u32.to_le_bytes());
    assert_eq!(parse_ring_bytes(&wrong_ver), Err(GpuRingError::WrongVersion(42)));
    assert_eq!(parse_ring_bytes(&raw[..64]), Err(GpuRingError::TruncatedHeader));
}
