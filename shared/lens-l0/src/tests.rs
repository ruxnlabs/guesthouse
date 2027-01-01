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
        json!("not an event"),
    ];
    let mut primary_id = host["id"].as_str().unwrap().to_owned();
    mark_guest_events(&mut events, Some(&mut primary_id), "Win11");
    let of = |field: &str| events[..3].iter().map(|event| event[field].clone()).collect::<Vec<_>>();
    assert_eq!(of("id"), ["g8-1", "g-h42-7", "host-1"]);
    assert_eq!(primary_id, "g-h42-7", "it still names the same event");
    assert_eq!(of("source"), ["guest"; 3]);
    assert_eq!(of("vm"), ["Win11"; 3]);
    assert_eq!(events[3], "not an event");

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
}
