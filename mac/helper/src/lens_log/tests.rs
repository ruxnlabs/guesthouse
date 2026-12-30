// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1

use super::*;
use std::collections::HashSet;
use std::fs::{self, OpenOptions, Permissions};
use std::io::{ErrorKind, Write};
use std::os::unix::fs::PermissionsExt;

fn temp_dir(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("guesthouse-mac-lens-log-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn assert_unique_ids(text: &str) {
    let mut seen = HashSet::new();
    for line in text.lines() {
        assert!(line.starts_with("{\"id\":\"h") && line.ends_with("}}"), "invalid line: {line}");
        let rest = line.strip_prefix("{\"id\":\"").unwrap();
        let id = rest.split('"').next().unwrap();
        assert!(seen.insert(id.to_owned()), "duplicate id {id} in:\n{text}");
    }
}

#[test]
fn creates_owner_only_jsonl_with_all_v1_event_kinds_and_escaping() {
    let dir = temp_dir("kinds");
    let mut log =
        LensLog::open(&dir, "win\"test\\1\n", DEFAULT_MAX_FILE_BYTES).unwrap().with_present_rollup(false);
    let mode = fs::metadata(dir.join(LENS_EVENTS_FILE)).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);

    log.write_events(&[
        StampedEvent {
            ts_ns: 100,
            event: LensEvent::GpuPresent {
                seq: 55,
                present_time: 999,
                slot: Some(2),
                width: 1920,
                height: 1080,
                zero_copy: true,
                gpu_ns: None,
            },
        },
        StampedEvent {
            ts_ns: 101,
            event: LensEvent::GpuVram {
                used_bytes: Some(2048),
                cap_bytes: None,
                recommended_max_bytes: Some(8192),
                footprint_bytes: Some(4096),
                hostmem_bytes: 512,
            },
        },
        StampedEvent {
            ts_ns: 102,
            event: LensEvent::VramCapExceeded { wanted_bytes: 512, used_bytes: 4096, cap_bytes: 4096 },
        },
        StampedEvent {
            ts_ns: 103,
            event: LensEvent::GpuFault {
                space: Some(7),
                stopped: false,
                reason: "metal_page_fault",
                code: Some(3),
            },
        },
        StampedEvent {
            ts_ns: 104,
            event: LensEvent::GpuQueueStall {
                space: None,
                queue: Some(0),
                fence_value: Some(9),
                reason: "reader_fence_timeout",
                slot: Some(1),
                timeout_ms: Some(150),
            },
        },
        StampedEvent {
            ts_ns: 105,
            event: LensEvent::GpuQueueStall {
                space: Some(7),
                queue: None,
                fence_value: None,
                reason: "guest_metal_timeout",
                slot: None,
                timeout_ms: None,
            },
        },
        StampedEvent { ts_ns: 106, event: LensEvent::VmPaused },
        StampedEvent { ts_ns: 107, event: LensEvent::VmResumed { paused_ms: Some(420) } },
        StampedEvent { ts_ns: 108, event: LensEvent::VmResumed { paused_ms: None } },
    ]);

    let text = fs::read_to_string(dir.join(LENS_EVENTS_FILE)).unwrap();
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 9);
    assert!(lines.iter().all(|l| l.len() <= MAX_EVENT_LINE_BYTES));
    assert_unique_ids(&text);
    let pid = std::process::id();
    assert!(lines[0].contains(&format!("\"id\":\"h{pid}-1\"")), "{}", lines[0]);
    assert!(lines[0].contains("\"vm\":\"win\\\"test\\\\1\\n\""));
    assert!(lines[0].contains("\"guest_ts_ns\":null,\"source\":\"host\""));
    assert!(lines[0].contains("\"pid\":null,\"proc\":null,\"data\":"));
    assert!(lines[0].contains("\"kind\":\"gpu.present\""));
    assert!(lines[0].contains("\"layer\":\"frame_done\""));
    assert!(lines[0].contains("\"gpu_ns\":null"));
    assert!(lines[1].contains("\"kind\":\"gpu.vram\""));
    assert!(lines[1].contains("\"used_bytes\":2048,\"cap_bytes\":null,\"recommended_max_bytes\":8192"));
    assert!(lines[2].contains("\"cap_exceeded\":true"));
    assert!(lines[3].contains("\"kind\":\"gpu.fault\""));
    assert!(lines[4].contains("\"kind\":\"gpu.queue_stall\""));
    assert!(lines[4].contains("\"queue\":0,\"fence_value\":9"));
    assert!(
        lines[5]
            .contains("\"queue\":null,\"fence_value\":null,\"reason\":\"guest_metal_timeout\",\"space\":7")
    );
    assert!(lines[6].contains("\"state\":\"paused\""));
    assert!(lines[7].contains("\"paused_ms\":420"));
    assert!(lines[8].contains("\"paused_ms\":null"));
    assert!(lines.iter().all(|l| !l.contains("possible_causes")));

    drop(log);
    let mut reopened = LensLog::open_from_seq(&dir, "win\"test\\1\n", DEFAULT_MAX_FILE_BYTES, 10).unwrap();
    assert!(reopened.write_event(StampedEvent { ts_ns: 200, event: LensEvent::VmPaused }));
    let text2 = fs::read_to_string(dir.join(LENS_EVENTS_FILE)).unwrap();
    assert_eq!(text2.lines().count(), 10);
    assert_unique_ids(&text2);
    assert!(text2.lines().last().unwrap().contains(&format!("\"id\":\"h{pid}-10\"")));
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn tightens_existing_regular_file_mode_and_rejects_symlink_hardlink_and_fifo() {
    let dir = temp_dir("perms");
    let path = dir.join(LENS_EVENTS_FILE);
    fs::write(&path, "").unwrap();
    fs::set_permissions(&path, Permissions::from_mode(0o644)).unwrap();
    assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o644);
    let _log = LensLog::open(&dir, "vm", DEFAULT_MAX_FILE_BYTES).unwrap();
    assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
    drop(_log);

    // Hardlink must be rejected.
    let alias = dir.join("alias.jsonl");
    fs::hard_link(&path, &alias).unwrap();
    let err = LensLog::open(&dir, "vm", DEFAULT_MAX_FILE_BYTES).err().unwrap();
    assert!(is_unsafe_path_error(&err), "{err}");
    fs::remove_file(&alias).unwrap();
    fs::remove_file(&path).unwrap();

    // Symlink must be rejected without touching target.
    let target = dir.join("target.jsonl");
    fs::write(&target, "untouched\n").unwrap();
    std::os::unix::fs::symlink(&target, &path).unwrap();
    let err = LensLog::open(&dir, "vm", DEFAULT_MAX_FILE_BYTES).err().unwrap();
    assert!(is_unsafe_path_error(&err), "{err}");
    assert_eq!(fs::read_to_string(&target).unwrap(), "untouched\n");

    // FIFO must be rejected without blocking.
    let fifo_dir = temp_dir("fifo");
    let fifo_path = fifo_dir.join(LENS_EVENTS_FILE);
    let c_fifo = std::ffi::CString::new(fifo_path.as_os_str().as_encoded_bytes()).unwrap();
    // SAFETY: `c_fifo` is NUL-terminated.
    assert_eq!(unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) }, 0);
    let err = LensLog::open(&fifo_dir, "vm", DEFAULT_MAX_FILE_BYTES).err().unwrap();
    assert!(is_unsafe_path_error(&err), "{err}");

    // Directory at the log path must be rejected too.
    let nested_dir = temp_dir("dir-at-path");
    fs::create_dir(nested_dir.join(LENS_EVENTS_FILE)).unwrap();
    let err = LensLog::open(&nested_dir, "vm", DEFAULT_MAX_FILE_BYTES).err().unwrap();
    assert!(is_unsafe_path_error(&err), "{err}");

    fs::remove_dir_all(dir).unwrap();
    fs::remove_dir_all(fifo_dir).unwrap();
    fs::remove_dir_all(nested_dir).unwrap();
}

#[test]
fn enforces_max_bytes_across_multiple_writers_and_line_cap() {
    let dir = temp_dir("cap");
    // Big enough for one `vm.pause` (~150 B) plus the reserved `log.full` closing line (~190 B),
    // not enough for a second `vm.pause`.
    let mut w1 = LensLog::open(&dir, "vm", 420).unwrap().with_rotation_mode(RotationMode::StopAtCap);
    let mut w2 = LensLog::open(&dir, "vm", 420).unwrap().with_rotation_mode(RotationMode::StopAtCap);
    assert!(w1.write_event(StampedEvent { ts_ns: 1, event: LensEvent::VmPaused }));
    // Second writer observes the real file length via `lseek`, emits `log.full`, and stops cleanly.
    assert!(!w2.write_event(StampedEvent { ts_ns: 2, event: LensEvent::VmPaused }));
    let text = fs::read_to_string(dir.join(LENS_EVENTS_FILE)).unwrap();
    assert!(text.len() <= 420, "len={}", text.len());
    assert_eq!(text.matches("\"kind\":\"vm.pause\"").count(), 1, "{text}");
    assert_eq!(text.matches("\"kind\":\"log.full\"").count(), 1, "{text}");

    // Overlong VM name pushing the serialized line past 4096 bytes is dropped cleanly.
    let dir2 = temp_dir("longline");
    let huge_vm = "a".repeat(MAX_EVENT_LINE_BYTES);
    let mut log = LensLog::open(&dir2, &huge_vm, DEFAULT_MAX_FILE_BYTES).unwrap();
    assert!(!log.write_event(StampedEvent { ts_ns: 1, event: LensEvent::VmPaused }));
    assert_eq!(fs::metadata(dir2.join(LENS_EVENTS_FILE)).unwrap().len(), 0);
    fs::remove_dir_all(dir).unwrap();
    fs::remove_dir_all(dir2).unwrap();
}

#[test]
fn reserves_headroom_for_diagnostic_events_past_high_rate_budget_without_duplicate_notices() {
    let dir = temp_dir("present-budget");
    let mut log = LensLog::open(&dir, "vm", 2048)
        .unwrap()
        .with_rotation_mode(RotationMode::StopAtCap)
        .with_present_rollup(false)
        .with_present_cap(512);
    let mut presents = 0;
    for i in 1..=20u64 {
        let ok = log.write_event(StampedEvent {
            ts_ns: i,
            event: LensEvent::GpuPresent {
                seq: i,
                present_time: i * 16_000_000,
                slot: Some(0),
                width: 1920,
                height: 1080,
                zero_copy: true,
                gpu_ns: None,
            },
        });
        if ok {
            presents += 1;
        }
    }
    assert!((1..20).contains(&presents), "presents={presents}");
    // Periodic VRAM snapshots stay enabled past the gpu.present budget (matching Linux #1675).
    assert!(log.write_event(StampedEvent {
        ts_ns: 50,
        event: LensEvent::GpuVram {
            used_bytes: Some(1024),
            cap_bytes: None,
            recommended_max_bytes: Some(4096),
            footprint_bytes: Some(2048),
            hostmem_bytes: 0,
        },
    }));
    // Reopening the log in a replacement helper does not emit a second truncation notice.
    let next = log.next_id();
    drop(log);
    let mut reopened = LensLog::open_from_seq(&dir, "vm", 2048, next)
        .unwrap()
        .with_rotation_mode(RotationMode::StopAtCap)
        .with_present_rollup(false)
        .with_present_cap(512);
    assert!(!reopened.write_event(StampedEvent {
        ts_ns: 60,
        event: LensEvent::GpuPresent {
            seq: 99,
            present_time: 99,
            slot: Some(0),
            width: 1920,
            height: 1080,
            zero_copy: true,
            gpu_ns: None,
        },
    }));
    // High-priority diagnostic events still write into the reserved tail.
    assert!(reopened.write_event(StampedEvent {
        ts_ns: 100,
        event: LensEvent::GpuFault {
            space: Some(1),
            stopped: true,
            reason: "metal_page_fault",
            code: Some(3),
        },
    }));
    assert!(reopened.write_event(StampedEvent { ts_ns: 101, event: LensEvent::VmPaused }));

    let text = fs::read_to_string(dir.join(LENS_EVENTS_FILE)).unwrap();
    assert!(text.len() <= 2048, "len={}", text.len());
    assert_unique_ids(&text);
    assert_eq!(text.matches("\"kind\":\"log.reduced\"").count(), 1, "{text}");
    assert_eq!(text.matches("\"left_out\":[\"gpu.present\"]").count(), 1, "{text}");
    assert_eq!(text.matches("\"kind\":\"gpu.vram\"").count(), 1, "{text}");
    assert_eq!(text.matches("\"kind\":\"gpu.fault\"").count(), 1, "{text}");
    assert_eq!(text.matches("\"kind\":\"vm.pause\"").count(), 1, "{text}");
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn lock_seek_partial_write_and_batch_deadline_preserve_integrity() {
    let dir = temp_dir("fault-inject");
    let path = dir.join(LENS_EVENTS_FILE);
    let mut log = LensLog::open(&dir, "vm", 4096).unwrap();

    // 1. Lock failure skips cleanly without writing.
    assert!(!log.write_line_with(
        1,
        "vm.pause",
        "{\"state\":\"paused\"}",
        false,
        FLOCK_WAIT_LIMIT,
        || Err::<(), _>(io::Error::new(ErrorKind::WouldBlock, "busy")),
        |f| f.seek(SeekFrom::End(0)),
        |_| panic!("must not write without lock"),
        |_| Ok(()),
    ));
    assert_eq!(fs::metadata(&path).unwrap().len(), 0);

    // 2. Seek failure skips cleanly without falling back to local written_bytes.
    assert!(!log.write_line_with(
        2,
        "vm.pause",
        "{\"state\":\"paused\"}",
        false,
        FLOCK_WAIT_LIMIT,
        || Ok(()),
        |_| Err(io::Error::other("seek failed")),
        |_| panic!("must not write when seek fails"),
        |_| Ok(()),
    ));
    assert_eq!(fs::metadata(&path).unwrap().len(), 0);

    // 3. Batch deadline bounds total wait even with many queued events under sustained flock.
    let holder = OpenOptions::new().append(true).open(&path).unwrap();
    // SAFETY: `holder` stays open until unlocked below.
    assert_eq!(unsafe { libc::flock(holder.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) }, 0);
    let batch = vec![StampedEvent { ts_ns: 3, event: LensEvent::VmPaused }; 200];
    let start = Instant::now();
    let written = log.write_events_until(&batch, start + Duration::from_millis(120));
    assert_eq!(written, 0);
    assert!(start.elapsed() < Duration::from_millis(500), "elapsed={:?}", start.elapsed());
    assert_eq!(fs::metadata(&path).unwrap().len(), 0);
    // SAFETY: unlock `holder`.
    assert_eq!(unsafe { libc::flock(holder.as_raw_fd(), libc::LOCK_UN) }, 0);
    drop(holder);

    // 4. Write one healthy line, then simulate a partial write that rolls back via ftruncate.
    assert!(log.write_event(StampedEvent { ts_ns: 4, event: LensEvent::VmPaused }));
    let good_len = fs::metadata(&path).unwrap().len();
    let fd = log.slots[0].as_raw_fd();
    assert!(!log.write_line_with(
        5,
        "vm.pause",
        "{\"state\":\"paused\"}",
        false,
        FLOCK_WAIT_LIMIT,
        || Ok(()),
        |f| f.seek(SeekFrom::End(0)),
        |bytes| {
            let mut f = OpenOptions::new().append(true).open(&path).unwrap();
            f.write_all(&bytes[..17]).unwrap();
            Err((17, io::Error::other("simulated short write")))
        },
        |len| truncate_raw(fd, len),
    ));
    assert_eq!(fs::metadata(&path).unwrap().len(), good_len);

    // Next healthy row (and a reopened continuation) appends cleanly with unique IDs.
    assert!(log.write_event(StampedEvent { ts_ns: 6, event: LensEvent::VmResumed { paused_ms: Some(10) } }));
    let next_seq = log.next_id();
    let mut reopened = LensLog::open_from_seq(&dir, "vm", 4096, next_seq).unwrap();
    assert!(reopened.write_event(StampedEvent { ts_ns: 7, event: LensEvent::VmPaused }));
    let text = fs::read_to_string(&path).unwrap();
    assert_eq!(text.lines().count(), 3, "{text}");
    assert_unique_ids(&text);

    // 5. If `ftruncate` fails after a partial write, both this writer and any sibling open handle
    // on the same file halt further appends; reopening repairs the partial tail cleanly.
    let mut sibling = LensLog::open(&dir, "vm", 4096).unwrap();
    let before_damaged = fs::metadata(&path).unwrap().len();
    assert!(!reopened.write_line_with(
        8,
        "vm.pause",
        "{\"state\":\"paused\"}",
        false,
        FLOCK_WAIT_LIMIT,
        || Ok(()),
        |f| f.seek(SeekFrom::End(0)),
        |bytes| {
            let mut f = OpenOptions::new().append(true).open(&path).unwrap();
            f.write_all(&bytes[..11]).unwrap();
            Err((11, io::Error::other("simulated short write")))
        },
        |_| Err(io::Error::new(ErrorKind::PermissionDenied, "ftruncate refused")),
    ));
    assert_eq!(fs::metadata(&path).unwrap().len(), before_damaged + 11);
    assert!(!reopened.write_event(StampedEvent { ts_ns: 9, event: LensEvent::VmPaused }));
    assert!(!sibling.write_event(StampedEvent { ts_ns: 10, event: LensEvent::VmPaused }));
    assert_eq!(fs::metadata(&path).unwrap().len(), before_damaged + 11);
    drop(reopened);
    drop(sibling);

    // Reopening trims the incomplete trailing fragment back to the last newline and resumes cleanly.
    let mut repaired = LensLog::open(&dir, "vm", 4096).unwrap();
    assert_eq!(fs::metadata(&path).unwrap().len(), before_damaged);
    assert!(repaired.write_event(StampedEvent { ts_ns: 11, event: LensEvent::VmPaused }));
    let final_text = fs::read_to_string(&path).unwrap();
    assert_eq!(final_text.lines().count(), 4, "{final_text}");
    assert_unique_ids(&final_text);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn truncation_marker_boundary_cases_emit_once_across_reopen_and_ordinary_crossings() {
    // Case A: marker fits BELOW high_rate_cap (rejected present was larger than the marker).
    // Reopening must still detect the existing marker and emit zero duplicates.
    let dir_a = temp_dir("trunc-below-cap");
    let mut log_a = LensLog::open(&dir_a, "vm", 2048)
        .unwrap()
        .with_rotation_mode(RotationMode::StopAtCap)
        .with_present_rollup(false)
        .with_present_cap(260);
    assert!(!log_a.write_event(StampedEvent {
        ts_ns: 1_700_000_000_000_000_000,
        event: LensEvent::GpuPresent {
            seq: 123_456_789,
            present_time: 1_700_000_000_000_000_000,
            slot: Some(0),
            width: 1920,
            height: 1080,
            zero_copy: false,
            gpu_ns: Some(16_666_667),
        },
    }));
    let len_after_marker = fs::metadata(dir_a.join(LENS_EVENTS_FILE)).unwrap().len();
    assert!(len_after_marker > 0 && len_after_marker < 260, "len={len_after_marker}");
    drop(log_a);
    let mut reopened_a = LensLog::open(&dir_a, "vm", 2048)
        .unwrap()
        .with_rotation_mode(RotationMode::StopAtCap)
        .with_present_rollup(false)
        .with_present_cap(260);
    assert!(!reopened_a.write_event(StampedEvent {
        ts_ns: 2,
        event: LensEvent::GpuPresent {
            seq: 2,
            present_time: 200,
            slot: Some(0),
            width: 1920,
            height: 1080,
            zero_copy: true,
            gpu_ns: None,
        },
    }));
    let text_a = fs::read_to_string(dir_a.join(LENS_EVENTS_FILE)).unwrap();
    assert_eq!(text_a.matches("\"kind\":\"log.reduced\"").count(), 1, "{text_a}");
    assert_unique_ids(&text_a);

    // Case B: ordinary vm.pause events cross high_rate_cap before any present arrives.
    // The first high-rate event must still emit exactly one truncation notice.
    let dir_b = temp_dir("trunc-ordinary-cross");
    let mut log_b = LensLog::open(&dir_b, "vm", 2048)
        .unwrap()
        .with_rotation_mode(RotationMode::StopAtCap)
        .with_present_rollup(false)
        .with_present_cap(200);
    assert!(log_b.write_event(StampedEvent { ts_ns: 1, event: LensEvent::VmPaused }));
    assert!(log_b.write_event(StampedEvent { ts_ns: 2, event: LensEvent::VmPaused }));
    assert!(fs::metadata(dir_b.join(LENS_EVENTS_FILE)).unwrap().len() >= 200);
    assert!(!log_b.write_event(StampedEvent {
        ts_ns: 3,
        event: LensEvent::GpuPresent {
            seq: 1,
            present_time: 100,
            slot: Some(0),
            width: 1920,
            height: 1080,
            zero_copy: true,
            gpu_ns: None,
        },
    }));
    let text_b = fs::read_to_string(dir_b.join(LENS_EVENTS_FILE)).unwrap();
    assert_eq!(text_b.matches("\"kind\":\"log.reduced\"").count(), 1, "{text_b}");
    assert_unique_ids(&text_b);

    // Case C: simulated process restart (clearing the in-process inode coordinator) after > 64 KiB
    // of diagnostic rows pushed the truncation notice outside the final 64 KiB window.
    let dir_c = temp_dir("trunc-restart-deep");
    let cap_c = 128 * 1024;
    let mut log_c = LensLog::open(&dir_c, "vm", cap_c)
        .unwrap()
        .with_rotation_mode(RotationMode::StopAtCap)
        .with_present_rollup(false)
        .with_present_cap(260);
    assert!(!log_c.write_event(StampedEvent {
        ts_ns: 1_700_000_000_000_000_000,
        event: LensEvent::GpuPresent {
            seq: 1,
            present_time: 1_700_000_000_000_000_000,
            slot: Some(0),
            width: 1920,
            height: 1080,
            zero_copy: false,
            gpu_ns: Some(16_666_667),
        },
    }));
    for i in 0..500u64 {
        assert!(log_c.write_event(StampedEvent {
            ts_ns: 10 + i,
            event: LensEvent::GpuFault {
                space: Some(i),
                stopped: false,
                reason: "guest_metal_internal",
                code: Some(6),
            },
        }));
    }
    let inode_c = log_c.file_identity();
    let next_c = log_c.next_id();
    assert!(fs::metadata(dir_c.join(LENS_EVENTS_FILE)).unwrap().len() > TAIL_INSPECT_BYTES + 4096);
    drop(log_c);
    // Clear the process-local table entry to simulate reopening in a fresh helper process.
    inode_table().lock().unwrap().remove(&inode_c);
    let mut restarted = LensLog::open_from_seq(&dir_c, "vm", cap_c, next_c)
        .unwrap()
        .with_rotation_mode(RotationMode::StopAtCap)
        .with_present_rollup(false)
        .with_present_cap(260);
    assert!(!restarted.write_event(StampedEvent {
        ts_ns: 999,
        event: LensEvent::GpuPresent {
            seq: 2,
            present_time: 200,
            slot: Some(0),
            width: 1920,
            height: 1080,
            zero_copy: true,
            gpu_ns: None,
        },
    }));
    let text_c = fs::read_to_string(dir_c.join(LENS_EVENTS_FILE)).unwrap();
    assert_eq!(text_c.matches("\"kind\":\"log.reduced\"").count(), 1, "{text_c}");
    assert_unique_ids(&text_c);

    // Case D: open-time flock timeout leaves marker state unknown; subsequent locked write retries
    // the scan under flock and does not emit a duplicate truncation notice.
    let next_d = restarted.next_id();
    drop(restarted);
    inode_table().lock().unwrap().remove(&inode_c);
    let holder = OpenOptions::new().read(true).append(true).open(dir_c.join(LENS_EVENTS_FILE)).unwrap();
    // SAFETY: `holder` stays open until unlocked below.
    assert_eq!(unsafe { libc::flock(holder.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) }, 0);
    let mut contended_open = LensLog::open_from_seq(&dir_c, "vm", cap_c, next_d)
        .unwrap()
        .with_rotation_mode(RotationMode::StopAtCap)
        .with_present_rollup(false)
        .with_present_cap(260);
    assert!(!contended_open.marker_scanned);
    // SAFETY: release lock so the locked write retries the scan cleanly.
    assert_eq!(unsafe { libc::flock(holder.as_raw_fd(), libc::LOCK_UN) }, 0);
    drop(holder);
    assert!(!contended_open.write_event(StampedEvent {
        ts_ns: 1000,
        event: LensEvent::GpuPresent {
            seq: 3,
            present_time: 300,
            slot: Some(0),
            width: 1920,
            height: 1080,
            zero_copy: true,
            gpu_ns: None,
        },
    }));
    let text_d = fs::read_to_string(dir_c.join(LENS_EVENTS_FILE)).unwrap();
    assert_eq!(text_d.matches("\"kind\":\"log.reduced\"").count(), 1, "{text_d}");
    assert_eq!(text_d.matches("\"kind\":\"log.full\"").count(), 0, "{text_d}");
    assert_unique_ids(&text_d);

    // Filling the log emits exactly one closing `log.full` line and stays within `max_bytes`.
    let dir_e = temp_dir("log-full-marker");
    let mut log_e = LensLog::open(&dir_e, "vm", 1024).unwrap().with_rotation_mode(RotationMode::StopAtCap);
    let mut emitted_faults = 0u64;
    for i in 1..=20u64 {
        if log_e.write_event(StampedEvent {
            ts_ns: i,
            event: LensEvent::GpuFault {
                space: Some(i),
                stopped: false,
                reason: "metal_page_fault",
                code: Some(1),
            },
        }) {
            emitted_faults += 1;
        }
    }
    assert!(emitted_faults >= 1, "expected at least one fault before log.full");
    let next_e = log_e.next_id();
    drop(log_e);
    let mut reopened_e = LensLog::open_from_seq(&dir_e, "vm", 1024, next_e)
        .unwrap()
        .with_rotation_mode(RotationMode::StopAtCap);
    assert!(!reopened_e.write_event(StampedEvent { ts_ns: 99, event: LensEvent::VmPaused }));
    let text_e = fs::read_to_string(dir_e.join(LENS_EVENTS_FILE)).unwrap();
    assert!(text_e.len() <= 1024, "len={}", text_e.len());
    assert_eq!(text_e.matches("\"kind\":\"log.full\"").count(), 1, "{text_e}");
    assert!(text_e.trim_end().ends_with("\"data\":{\"max_bytes\":1024}}"), "{text_e}");
    assert_unique_ids(&text_e);

    // Legacy `"layer":"truncated"` markers prevent duplicate `log.reduced` emission on reopen.
    let dir_f = temp_dir("legacy-truncated-marker");
    fs::write(
        dir_f.join(LENS_EVENTS_FILE),
        "{\"id\":\"h1-1\",\"ts_ns\":1,\"guest_ts_ns\":null,\"source\":\"host\",\"vm\":\"vm\",\"kind\":\"gpu.present\",\"pid\":null,\"proc\":null,\"data\":{\"layer\":\"truncated\",\"reason\":\"present_budget_reached\",\"present_budget_bytes\":120,\"max_file_bytes\":2048}}\n",
    )
    .unwrap();
    fs::set_permissions(dir_f.join(LENS_EVENTS_FILE), fs::Permissions::from_mode(0o600)).unwrap();
    let mut log_f = LensLog::open_from_seq(&dir_f, "vm", 2048, 2)
        .unwrap()
        .with_rotation_mode(RotationMode::StopAtCap)
        .with_present_rollup(false)
        .with_present_cap(120);
    assert!(!log_f.write_event(StampedEvent {
        ts_ns: 2,
        event: LensEvent::GpuPresent {
            seq: 1,
            present_time: 1,
            slot: Some(0),
            width: 640,
            height: 360,
            zero_copy: true,
            gpu_ns: None,
        },
    }));
    let text_f = fs::read_to_string(dir_f.join(LENS_EVENTS_FILE)).unwrap();
    assert_eq!(text_f.matches("\"kind\":\"log.reduced\"").count(), 0, "{text_f}");
    assert_eq!(text_f.matches("\"layer\":\"truncated\"").count(), 1, "{text_f}");

    fs::remove_dir_all(dir_a).unwrap();
    fs::remove_dir_all(dir_b).unwrap();
    fs::remove_dir_all(dir_c).unwrap();
    fs::remove_dir_all(dir_e).unwrap();
    fs::remove_dir_all(dir_f).unwrap();
}

#[test]
fn writer_validates_and_repairs_external_damaged_tail_under_flock() {
    let dir = temp_dir("external-tail");
    let path = dir.join(LENS_EVENTS_FILE);
    let mut log = LensLog::open(&dir, "vm", 4096).unwrap();
    assert!(log.write_event(StampedEvent { ts_ns: 1, event: LensEvent::VmPaused }));
    let good_len = fs::metadata(&path).unwrap().len();

    // Simulate another process leaving 13 partial bytes without updating our process-local table.
    let mut external = OpenOptions::new().append(true).open(&path).unwrap();
    external.write_all(b"{\"id\":\"broken").unwrap();
    drop(external);
    assert_eq!(fs::metadata(&path).unwrap().len(), good_len + 13);

    // If repair truncation is refused, this writer must skip rather than concatenate.
    assert!(!log.write_line_with(
        2,
        "vm.pause",
        "{\"state\":\"paused\"}",
        false,
        FLOCK_WAIT_LIMIT,
        || Ok(()),
        |f| f.seek(SeekFrom::End(0)),
        |_| panic!("must not append onto an unreparied damaged tail"),
        |_| Err(io::Error::new(ErrorKind::PermissionDenied, "truncate refused")),
    ));
    assert_eq!(fs::metadata(&path).unwrap().len(), good_len + 13);

    // Once truncation succeeds under flock, the fragment is trimmed and the next row is valid JSONL.
    assert!(log.write_event(StampedEvent { ts_ns: 3, event: LensEvent::VmResumed { paused_ms: Some(5) } }));
    let text = fs::read_to_string(&path).unwrap();
    assert_eq!(text.lines().count(), 2, "{text}");
    assert_unique_ids(&text);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn concurrent_writers_produce_valid_non_interleaved_lines() {
    let dir = temp_dir("concurrent");
    let handles: Vec<_> = (0..4)
        .map(|t| {
            let d = dir.clone();
            std::thread::spawn(move || {
                let mut log = LensLog::open(&d, &format!("vm-{t}"), DEFAULT_MAX_FILE_BYTES)
                    .unwrap()
                    .with_present_rollup(false);
                for i in 0..50u64 {
                    assert!(log.write_event(StampedEvent {
                        ts_ns: i + 1,
                        event: LensEvent::GpuPresent {
                            seq: i,
                            present_time: i * 16_000_000,
                            slot: Some((i % 4) as u32),
                            width: 1920,
                            height: 1080,
                            zero_copy: true,
                            gpu_ns: None,
                        },
                    }));
                }
            })
        })
        .collect();
    for h in handles {
        h.join().unwrap();
    }
    let text = fs::read_to_string(dir.join(LENS_EVENTS_FILE)).unwrap();
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 200);
    assert_unique_ids(&text);
    for line in lines {
        assert!(line.starts_with("{\"id\":\"h") && line.ends_with("}}"), "corrupt line: {line}");
        assert!(line.len() <= MAX_EVENT_LINE_BYTES);
    }
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn monotonic_raw_clock_is_non_decreasing() {
    let a = monotonic_raw_ns();
    let b = monotonic_raw_ns();
    assert!(a > 0 && b >= a, "a={a}, b={b}");
}

#[test]
fn ring2_rotation_and_one_second_rollup_preserve_spikes_and_late_faults() {
    let dir = temp_dir("ring2-rollup");
    let mut log = LensLog::open(&dir, "vm", 2048).unwrap();
    let mut mono = 1_000_000_000u64;
    for i in 0..120u64 {
        let delta = if i == 45 { 55_000_000 } else { 16_666_667 };
        mono += delta;
        assert!(log.write_event(StampedEvent {
            ts_ns: 1_700_000_000_000_000_000 + mono,
            event: LensEvent::GpuPresent {
                seq: i,
                present_time: mono,
                slot: Some(0),
                width: 1920,
                height: 1080,
                zero_copy: true,
                gpu_ns: None,
            },
        }));
    }
    for i in 0..12u64 {
        assert!(log.write_event(StampedEvent {
            ts_ns: 1_700_000_005_000_000_000 + i,
            event: LensEvent::GpuFault {
                space: Some(i),
                stopped: i == 11,
                reason: "late_fault",
                code: Some(3),
            },
        }));
    }
    drop(log);
    let active = fs::read_to_string(dir.join(LENS_EVENTS_FILE)).unwrap();
    let prev = fs::read_to_string(dir.join(LENS_EVENTS_PREVIOUS_FILE)).unwrap();
    assert!(active.len() <= 2048 && prev.len() <= 2048);
    assert!(!prev.is_empty(), "expected Ring2 rotation into .1.jsonl");
    let combined = format!("{prev}{active}");
    assert!(combined.contains("\"layer\":\"rollup\""));
    assert!(combined.contains("\"layer\":\"frame_done\""));
    assert!(active.contains("\"reason\":\"late_fault\""));
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn the_frames_before_a_fault_or_a_silence_are_written_first() {
    const MS: u64 = 1_000_000;
    let dir = temp_dir("frames-first");
    let mut log = LensLog::open(&dir, "vm", DEFAULT_MAX_FILE_BYTES).unwrap();
    let frames = |log: &mut LensLog, range: std::ops::RangeInclusive<u64>| {
        for seq in range {
            assert!(log.write_event(StampedEvent {
                ts_ns: seq,
                event: LensEvent::GpuPresent {
                    seq,
                    present_time: seq * 16 * MS,
                    slot: None,
                    width: 1,
                    height: 1,
                    zero_copy: true,
                    gpu_ns: None,
                },
            }));
        }
    };
    let fault = LensEvent::GpuFault { space: None, stopped: false, reason: "test", code: None };
    frames(&mut log, 0..=10);
    assert!(log.write_event(StampedEvent { ts_ns: 11, event: fault }));
    frames(&mut log, 11..=15);
    log.flush_rollup_if_over(500 * MS);
    log.flush_rollup_if_over(5_000 * MS);
    log.flush_rollup_if_over(9_000 * MS);
    let text = fs::read_to_string(dir.join(LENS_EVENTS_FILE)).unwrap();
    let rows: Vec<&str> = text.lines().collect();
    let wanted = ["\"count\":10,", "\"kind\":\"gpu.fault\"", "\"count\":5,"];
    assert_eq!(rows.len(), wanted.len(), "{text}");
    assert!(rows.iter().zip(wanted).all(|(row, wanted)| row.contains(wanted)), "{text}");
    drop(log);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn cross_process_vm_pause_resets_rollup_and_prevents_false_post_resume_spike() {
    let dir = temp_dir("cross-proc-pause");
    // Writer A: `guesthouse-pvg-host` with 1-second `gpu.present` rollups.
    let mut pvg = LensLog::open(&dir, "win11", DEFAULT_MAX_FILE_BYTES).unwrap();
    // Writer B: `guesthouse-host-mac` sharing the exact same file.
    let mut host = LensLog::open(&dir, "win11", DEFAULT_MAX_FILE_BYTES).unwrap();

    let ms = 1_000_000u64;
    let mut mono = 1_000 * ms;
    for i in 0..10u64 {
        mono += 16 * ms;
        assert!(pvg.write_event(StampedEvent {
            ts_ns: 1_700_000_000_000_000_000 + mono,
            event: LensEvent::GpuPresent {
                seq: i,
                present_time: mono,
                slot: Some(0),
                width: 1920,
                height: 1080,
                zero_copy: true,
                gpu_ns: None,
            },
        }));
    }

    // Host writes `vm.pause` (paused + resumed) directly to the shared file without notifying `pvg`.
    assert!(host.write_event(StampedEvent { ts_ns: 1_700_000_010_000_000_000, event: LensEvent::VmPaused }));
    assert!(host.write_event(StampedEvent {
        ts_ns: 1_700_000_610_000_000_000,
        event: LensEvent::VmResumed { paused_ms: Some(600_000) },
    }));

    // 10 minutes later, `pvg` receives the first post-resume frame: MUST NOT emit a false spike!
    mono += 600_000 * ms;
    assert!(pvg.write_event(StampedEvent {
        ts_ns: 1_700_000_610_001_000_000,
        event: LensEvent::GpuPresent {
            seq: 10,
            present_time: mono,
            slot: Some(0),
            width: 1920,
            height: 1080,
            zero_copy: true,
            gpu_ns: None,
        },
    }));
    // Follow-up steady frame 16 ms later is normal too.
    mono += 16 * ms;
    assert!(pvg.write_event(StampedEvent {
        ts_ns: 1_700_000_610_017_000_000,
        event: LensEvent::GpuPresent {
            seq: 11,
            present_time: mono,
            slot: Some(0),
            width: 1920,
            height: 1080,
            zero_copy: true,
            gpu_ns: None,
        },
    }));

    // Second pause where `pvg` writes a `gpu.vram` row AFTER `host` wrote `vm.pause` and BEFORE
    // the next `GpuPresent` arrives: intervening `gpu.vram` must still reset `pvg`'s rollup.
    assert!(host.write_event(StampedEvent { ts_ns: 1_700_000_700_000_000_000, event: LensEvent::VmPaused }));
    assert!(host.write_event(StampedEvent {
        ts_ns: 1_700_001_300_000_000_000,
        event: LensEvent::VmResumed { paused_ms: Some(600_000) },
    }));
    assert!(pvg.write_event(StampedEvent {
        ts_ns: 1_700_001_300_000_500_000,
        event: LensEvent::GpuVram {
            used_bytes: Some(1024),
            cap_bytes: None,
            recommended_max_bytes: None,
            footprint_bytes: None,
            hostmem_bytes: 0,
        },
    }));
    mono += 600_000 * ms;
    assert!(pvg.write_event(StampedEvent {
        ts_ns: 1_700_001_300_001_000_000,
        event: LensEvent::GpuPresent {
            seq: 12,
            present_time: mono,
            slot: Some(0),
            width: 1920,
            height: 1080,
            zero_copy: true,
            gpu_ns: None,
        },
    }));
    pvg.flush_rollup();

    let text = fs::read_to_string(dir.join(LENS_EVENTS_FILE)).unwrap();
    assert!(!text.contains("\"layer\":\"frame_done\""), "must not emit false post-resume spike: {text}");
    assert!(text.contains("\"kind\":\"vm.pause\""), "{text}");
    // Both pre-pause partial rollup windows (9 deltas before pause 1 and 1 delta flushed by
    // the intervening `gpu.vram` write after pause 2) must be emitted rather than dropped.
    assert_eq!(text.matches("\"layer\":\"rollup\"").count(), 2, "{text}");
    assert!(text.contains("\"count\":9"), "{text}");
    assert!(text.contains("\"count\":1"), "{text}");
    assert_unique_ids(&text);
    fs::remove_dir_all(dir).unwrap();
}
