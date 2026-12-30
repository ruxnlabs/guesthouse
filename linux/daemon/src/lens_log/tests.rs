use super::*;
use std::fs::{self, OpenOptions};
use std::io::ErrorKind;
use std::os::unix::fs::PermissionsExt;

const MS: u64 = 1_000_000;

pub(super) fn temp_dir(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("guesthouse-lens-log-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn ev(ts_ns: u64, event: SessionEvent) -> StampedEvent {
    StampedEvent { ts_ns, mono_ns: ts_ns, event }
}

fn open_stop(dir: &Path, vm: &str, cap: u64) -> LensLog {
    LensLog::open(dir, vm, cap)
        .unwrap()
        .with_rotation_mode(RotationMode::StopAtCap)
        .with_present_rollup(false)
}

#[test]
fn creates_owner_only_jsonl_with_all_event_kinds_and_escaping() {
    let dir = temp_dir("kinds");
    let mut log = open_stop(&dir, "win\"test\\1", DEFAULT_MAX_FILE_BYTES);
    let mode = fs::metadata(dir.join(LENS_EVENTS_FILE)).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
    let prev_mode = fs::metadata(dir.join(LENS_EVENTS_PREVIOUS_FILE)).unwrap().permissions().mode() & 0o777;
    assert_eq!(prev_mode, 0o600);

    log.write_events(&[
        ev(
            100,
            SessionEvent::VramCapExceeded {
                wanted_bytes: 512,
                on_card_bytes: 4096,
                cap_bytes: 4096,
                skipped: 7,
            },
        ),
        ev(101, SessionEvent::GpuFault { space: Some(7), stopped: false }),
        ev(102, SessionEvent::QueueTimeout { queue: 3, fence_value: 9 }),
        ev(103, SessionEvent::PresentToken { context: 12, token: [1, 2, 3] }),
        ev(104, SessionEvent::FrameDone { windows_frame: 55, present_time: 999, slot: Some(2) }),
        ev(105, SessionEvent::VmPaused),
        ev(106, SessionEvent::VmResumed { paused_ms: 420 }),
    ]);
    log.write_video_use(VideoUse { on_card: 2048, spilled: 128, cap: Some(8192) });

    let text = fs::read_to_string(dir.join(LENS_EVENTS_FILE)).unwrap();
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 8);
    assert!(lines.iter().all(|l| l.len() <= MAX_EVENT_LINE_BYTES));
    assert!(lines.iter().all(|l| serde_json::from_str::<serde_json::Value>(l).is_ok()));
    let pid = std::process::id();
    assert!(lines[0].contains(&format!("\"id\":\"h{pid}-1\"")), "{}", lines[0]);
    assert!(lines[0].contains("\"cap_exceeded\":true") && lines[0].contains("\"skipped\":7"));
    assert!(lines[0].contains("\"vm\":\"win\\\"test\\\\1\""));
    assert!(lines[3].contains("\"layer\":\"present_token\""));
    assert!(lines[4].contains("\"layer\":\"frame_done\""));
    assert!(lines[5].contains("\"state\":\"paused\""));
    assert!(lines[6].contains("\"paused_ms\":420"));
    assert!(lines[7].contains("\"spilled_bytes\":128"));

    drop(log);
    let mut reopened = open_stop(&dir, "win\"test\\1", DEFAULT_MAX_FILE_BYTES);
    reopened.write_events(&[ev(200, SessionEvent::VmPaused)]);
    assert_eq!(fs::read_to_string(dir.join(LENS_EVENTS_PREVIOUS_FILE)).unwrap(), text);
    let text2 = fs::read_to_string(dir.join(LENS_EVENTS_FILE)).unwrap();
    assert_eq!(text2.lines().count(), 1);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn ring2_rotates_and_preserves_late_faults_and_achieves_over_90_percent_rollup_reduction() {
    // 1. 120 FPS sustained load for 5 seconds achieves > 90% byte reduction and passes spikes through.
    let dir = temp_dir("ring2-rollup");
    let mut log = LensLog::open(&dir, "win11", DEFAULT_MAX_FILE_BYTES).unwrap();
    let mut raw_bytes = 0usize;
    let frame_ns = 8_333_333u64;
    let mut mono = 0u64;
    for i in 0..=600u64 {
        if i == 300 {
            // Inject a 50 ms frame spike (> 40 ms) that must pass through immediately!
            mono += 50 * MS;
        } else if i > 0 {
            mono += frame_ns;
        }
        let ts = 1_700_000_000_000_000_000 + mono;
        let event = SessionEvent::FrameDone { windows_frame: i, present_time: mono, slot: Some(0) };
        let (_, raw_data) = format_session_event(event);
        raw_bytes += format_host_line(std::process::id(), "win11", i + 1, ts, PRESENT_KIND, &raw_data).len();
        log.write_events(&[StampedEvent { ts_ns: ts, mono_ns: mono, event }]);
    }
    // Pause for 10 minutes and resume: must NOT create a false spike!
    log.write_events(&[
        StampedEvent { ts_ns: 2_000_000_000_000_000_000, mono_ns: mono + MS, event: SessionEvent::VmPaused },
        StampedEvent {
            ts_ns: 2_000_600_000_000_000_000,
            mono_ns: mono + 600_000 * MS,
            event: SessionEvent::VmResumed { paused_ms: 600_000 },
        },
        StampedEvent {
            ts_ns: 2_000_600_001_000_000_000,
            mono_ns: mono + 600_000 * MS + 1000,
            event: SessionEvent::FrameDone { windows_frame: 601, present_time: 1, slot: Some(0) },
        },
    ]);
    log.flush_rollup();
    let text = fs::read_to_string(dir.join(LENS_EVENTS_FILE)).unwrap();
    let rows: Vec<serde_json::Value> = text.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    let rollups = rows.iter().filter(|r| r["data"]["layer"] == "rollup").count();
    let raw_spikes = rows.iter().filter(|r| r["data"]["layer"] == "frame_done").count();
    assert!(rollups >= 4, "expected >= 4 rollups, got {rollups}");
    assert_eq!(raw_spikes, 1, "only the real 50 ms spike should pass through, not pause gap: {text}");
    let reduction = 100.0 * (1.0 - (text.len() as f64 / raw_bytes as f64));
    assert!(reduction > 90.0, "expected > 90% reduction, got {reduction:.1}%");
    fs::remove_dir_all(dir).unwrap();

    // 2. Small per-file cap in Ring2 rotates slots[0] -> slots[1] and ALWAYS preserves a late gpu.fault!
    let dir2 = temp_dir("ring2-late-fault");
    let cap = 600;
    let mut ring = LensLog::open(&dir2, "win11", cap).unwrap();
    for i in 1..=20u64 {
        ring.write_events(&[ev(i * 1000, SessionEvent::VmPaused)]);
    }
    ring.write_events(&[ev(99_999, SessionEvent::GpuFault { space: Some(42), stopped: true })]);
    drop(ring);

    let active = fs::read_to_string(dir2.join(LENS_EVENTS_FILE)).unwrap();
    let prev = fs::read_to_string(dir2.join(LENS_EVENTS_PREVIOUS_FILE)).unwrap();
    assert!(active.len() as u64 <= cap, "active len {} > {cap}", active.len());
    assert!(prev.len() as u64 <= cap, "prev len {} > {cap}", prev.len());
    assert!(!prev.is_empty(), "expected rotated previous generation in .1.jsonl");
    assert!(active.contains("\"kind\":\"gpu.fault\""), "late fault must be preserved: {active}");
    assert!(!active.contains("\"kind\":\"log.full\""), "Ring2 must rotate instead of stopping: {active}");
    fs::remove_dir_all(dir2).unwrap();
}

#[test]
fn the_frames_before_a_fault_are_written_before_it() {
    let dir = temp_dir("frames-then-fault");
    let mut log = LensLog::open(&dir, "vm", DEFAULT_MAX_FILE_BYTES).unwrap();
    let frame = |i: u64| {
        ev(i * 16 * MS, SessionEvent::FrameDone { windows_frame: i, present_time: 0, slot: Some(0) })
    };
    log.write_events(&(0..=10).map(frame).collect::<Vec<_>>());
    log.write_events(&[ev(170 * MS, SessionEvent::GpuFault { space: Some(1), stopped: false })]);
    log.write_events(&(11..=15).map(frame).collect::<Vec<_>>());
    log.write_events(&[ev(250 * MS, SessionEvent::QueueTimeout { queue: 3, fence_value: 4 })]);
    // With no frame since, there is nothing to write before this one.
    log.write_events(&[ev(260 * MS, SessionEvent::GpuFault { space: Some(1), stopped: true })]);
    let text = fs::read_to_string(dir.join(LENS_EVENTS_FILE)).unwrap();
    let rows: Vec<serde_json::Value> = text.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    let kinds: Vec<&str> = rows.iter().map(|row| row["kind"].as_str().unwrap()).collect();
    assert_eq!(kinds, [PRESENT_KIND, "gpu.fault", PRESENT_KIND, "gpu.queue_stall", "gpu.fault"]);
    assert_eq!((&rows[0]["data"]["count"], &rows[2]["data"]["count"]), (&10.into(), &5.into()));
    drop(log);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_name_of_any_letters_is_one_json_string() {
    assert_eq!(escape_json("Büro \"PC\" 1 \\ 部屋\n\u{1}"), "Büro \\\"PC\\\" 1 \\\\ 部屋\\n\\u0001");
}

#[test]
fn stops_writing_at_max_bytes_in_stop_at_cap_mode() {
    let dir = temp_dir("cap");
    let mut log = open_stop(&dir, "vm", 200);
    for i in 0..10 {
        log.write_events(&[ev(i, SessionEvent::VmPaused)]);
    }
    let text = fs::read_to_string(dir.join(LENS_EVENTS_FILE)).unwrap();
    assert_eq!(text.lines().count(), 1);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn refuses_symlink_directory_fifo_and_hardlink_without_touching_them() {
    // Symlink at lens-events.jsonl.
    {
        let dir = temp_dir("symlink");
        let target = dir.join("target.jsonl");
        fs::write(&target, "untouched\n").unwrap();
        std::os::unix::fs::symlink(&target, dir.join(LENS_EVENTS_FILE)).unwrap();
        assert!(LensLog::open(&dir, "vm", DEFAULT_MAX_FILE_BYTES).is_err());
        assert_eq!(fs::read_to_string(&target).unwrap(), "untouched\n");
        fs::remove_dir_all(dir).unwrap();
    }
    // Directory at lens-events.jsonl.
    {
        let dir = temp_dir("dir-at-log");
        fs::create_dir(dir.join(LENS_EVENTS_FILE)).unwrap();
        assert!(LensLog::open(&dir, "vm", DEFAULT_MAX_FILE_BYTES).is_err());
        assert!(fs::symlink_metadata(dir.join(LENS_EVENTS_FILE)).unwrap().is_dir());
        fs::remove_dir_all(dir).unwrap();
    }
    // Directory at lens-events.1.jsonl.
    {
        let dir = temp_dir("dir-at-prev");
        fs::write(dir.join(LENS_EVENTS_FILE), "existing\n").unwrap();
        fs::set_permissions(dir.join(LENS_EVENTS_FILE), fs::Permissions::from_mode(0o600)).unwrap();
        fs::create_dir(dir.join(LENS_EVENTS_PREVIOUS_FILE)).unwrap();
        assert!(LensLog::open(&dir, "vm", DEFAULT_MAX_FILE_BYTES).is_err());
        assert_eq!(fs::read_to_string(dir.join(LENS_EVENTS_FILE)).unwrap(), "existing\n");
        fs::remove_dir_all(dir).unwrap();
    }
    // FIFO at lens-events.jsonl.
    {
        let dir = temp_dir("fifo-at-log");
        let log_path = dir.join(LENS_EVENTS_FILE);
        assert!(std::process::Command::new("mkfifo").arg(&log_path).status().unwrap().success());
        assert!(LensLog::open(&dir, "vm", DEFAULT_MAX_FILE_BYTES).is_err());
        fs::remove_dir_all(dir).unwrap();
    }
    // Hardlink at lens-events.jsonl.
    {
        let dir = temp_dir("hardlink-at-log");
        let target = dir.join("other.jsonl");
        let log_path = dir.join(LENS_EVENTS_FILE);
        fs::write(&target, "keep\n").unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o644)).unwrap();
        fs::hard_link(&target, &log_path).unwrap();
        let err = LensLog::open(&dir, "vm", DEFAULT_MAX_FILE_BYTES).err().expect("hardlink rejected");
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert_eq!(fs::metadata(&target).unwrap().permissions().mode() & 0o777, 0o644);
        fs::remove_dir_all(dir).unwrap();
    }
}

#[test]
fn stop_at_cap_preserves_reduced_headroom_log_full_and_failed_write_halt() {
    let present = SessionEvent::PresentToken { context: 1, token: [1, 2, 3] };
    let fault = SessionEvent::GpuFault { space: Some(7), stopped: true };
    let max_bytes = PRESENT_BUDGET_MIN_FILE_BYTES;
    let limit = max_bytes / 4 * 3;
    let dir = temp_dir("reduced");
    let mut log = open_stop(&dir, "vm", max_bytes);
    log.write_events(&[ev(1, present)]);
    let length = log.written_bytes();
    log.written_bytes = limit - length;
    log.write_events(&[ev(2, present), ev(3, present), ev(4, fault)]);
    log.written_bytes = log.event_limit;
    log.write_events(&[ev(5, fault), ev(6, fault)]);
    let text = fs::read_to_string(dir.join(LENS_EVENTS_FILE)).unwrap();
    let rows: Vec<serde_json::Value> = text.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    let kinds: Vec<&str> = rows.iter().map(|r| r["kind"].as_str().unwrap()).collect();
    assert_eq!(kinds, [PRESENT_KIND, PRESENT_KIND, LOG_REDUCED_KIND, "gpu.fault", LOG_FULL_KIND]);
    fs::remove_dir_all(dir).unwrap();

    // Failed write halts cleanly.
    let dir2 = temp_dir("failed-write");
    let mut log2 = open_stop(&dir2, "vm", DEFAULT_MAX_FILE_BYTES);
    log2.write_events(&[ev(1, SessionEvent::VmPaused)]);
    let real =
        std::mem::replace(&mut log2.slots[0], OpenOptions::new().write(true).open("/dev/full").unwrap());
    log2.write_events(&[ev(2, SessionEvent::VmPaused)]);
    log2.slots[0] = real;
    log2.write_events(&[ev(3, SessionEvent::VmPaused)]);
    let text2 = fs::read_to_string(dir2.join(LENS_EVENTS_FILE)).unwrap();
    assert_eq!(text2.lines().count(), 1);
    fs::remove_dir_all(dir2).unwrap();
}

#[test]
fn empty_log_preserves_previous_and_symlink_at_previous_is_replaced() {
    let dir = temp_dir("empty-keeps-prev");
    let prev_path = dir.join(LENS_EVENTS_PREVIOUS_FILE);
    let log_path = dir.join(LENS_EVENTS_FILE);
    fs::write(&prev_path, "previous-run\n").unwrap();
    fs::set_permissions(&prev_path, fs::Permissions::from_mode(0o600)).unwrap();
    fs::write(&log_path, "").unwrap();
    fs::set_permissions(&log_path, fs::Permissions::from_mode(0o644)).unwrap();

    let log = LensLog::open(&dir, "vm", DEFAULT_MAX_FILE_BYTES).unwrap();
    assert_eq!(fs::read_to_string(&prev_path).unwrap(), "previous-run\n");
    assert_eq!(fs::metadata(&log_path).unwrap().permissions().mode() & 0o777, 0o600);
    drop(log);
    fs::remove_dir_all(dir).unwrap();

    // Symlink at .1.jsonl is replaced without following when rotating a non-empty log.
    let dir2 = temp_dir("symlink-prev");
    let target = dir2.join("target.jsonl");
    let prev = dir2.join(LENS_EVENTS_PREVIOUS_FILE);
    let cur = dir2.join(LENS_EVENTS_FILE);
    fs::write(&cur, "run1\n").unwrap();
    fs::set_permissions(&cur, fs::Permissions::from_mode(0o600)).unwrap();
    fs::write(&target, "untouched\n").unwrap();
    std::os::unix::fs::symlink(&target, &prev).unwrap();

    let _run2 = LensLog::open(&dir2, "run2", DEFAULT_MAX_FILE_BYTES).unwrap();
    assert_eq!(fs::read_to_string(&target).unwrap(), "untouched\n");
    assert!(fs::symlink_metadata(&prev).unwrap().file_type().is_file());
    assert_eq!(fs::read_to_string(&prev).unwrap(), "run1\n");
    fs::remove_dir_all(dir2).unwrap();
}

#[test]
fn a_lock_on_the_files_costs_no_row_and_a_partial_write_is_taken_back() {
    use guesthouse_lens_l0::{FLOCK_WAIT_LIMIT, FlockGuard};
    use std::os::fd::AsRawFd;

    let dir = temp_dir("ring2-locked");
    let mut log = LensLog::open(&dir, "win11", 320).unwrap();
    // Whoever looks at the files with a lock on them doesn't write, so there is nothing to wait for.
    let readers = [LENS_EVENTS_FILE, LENS_EVENTS_PREVIOUS_FILE].map(|name| {
        let file = File::open(dir.join(name)).unwrap();
        let guard = FlockGuard::acquire_bounded(file.as_raw_fd(), FLOCK_WAIT_LIMIT).unwrap();
        (guard, file)
    });
    log.write_events(&[1, 2, 3].map(|ts_ns| ev(ts_ns, SessionEvent::VmPaused)));
    log.write_events(&[ev(4, SessionEvent::GpuFault { space: Some(9), stopped: true })]);
    drop(readers);
    assert!(!log.full);
    let active = fs::read_to_string(dir.join(LENS_EVENTS_FILE)).unwrap();
    let prev = fs::read_to_string(dir.join(LENS_EVENTS_PREVIOUS_FILE)).unwrap();
    assert!(active.contains("\"kind\":\"gpu.fault\""), "{active}");
    assert_eq!(format!("{prev}{active}").lines().count(), 4, "{prev}{active}");

    // Partial write error rolls back via `ftruncate` to `write_start` leaving clean JSONL.
    let fd0 = log.slots[0].as_raw_fd();
    let before = seek_end_raw(fd0).unwrap();
    let ok = commit_raw_with(
        before,
        b"{\"id\":\"partial-line\"}\n",
        |bytes| {
            write_all_raw(fd0, &bytes[..7]).unwrap();
            Err((7, io::Error::new(ErrorKind::StorageFull, "disk full")))
        },
        |len| truncate_raw(fd0, len),
    );
    assert!(!ok);
    assert_eq!(seek_end_raw(fd0).unwrap(), before);
    let after = fs::read_to_string(dir.join(LENS_EVENTS_FILE)).unwrap();
    assert_eq!(after, active);
    fs::remove_dir_all(dir).unwrap();
}
