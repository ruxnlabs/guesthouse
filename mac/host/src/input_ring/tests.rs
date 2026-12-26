// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Unit tests for `InputRingWriter` across Guesthouse-Bus BAR 4 and legacy shared-memory rings.

use super::test_support::{FakeBusInputServer, FakeRingServer};
use super::*;
use std::fs;
use std::thread;

#[test]
fn round_trip_events_wrap_around_and_dekker_wake() {
    let dir = tempfile::tempdir().unwrap();
    let ring_path = dir.path().join("input.ring");
    let server = FakeRingServer::create(
        ring_path.clone(),
        64,
        GH_INPUT_CAP_MOUSE | GH_INPUT_CAP_TABLET | GH_INPUT_CAP_KBD | GH_INPUT_CAP_VIRTIO,
    )
    .unwrap();

    let mut writer = InputRingWriter::open(&ring_path).unwrap();
    assert!(writer.has_mouse());
    assert!(writer.is_alive());
    assert_eq!(writer.capacity(), 64);

    // Push 200 events across multiple wrap-arounds of the 64-slot ring.
    let mut received = Vec::new();
    for i in 0..200i32 {
        assert!(writer.push(RingEvent::rel_xy(i, -i)).unwrap());
        if i % 32 == 31 || i == 199 {
            received.extend(server.drain(100));
        }
    }
    assert_eq!(received.len(), 200);
    for (i, ev) in received.iter().enumerate() {
        assert_eq!(ev.kind, KIND_REL_XY);
        assert_eq!(ev.code as i32, i as i32);
        assert_eq!(ev.value, -(i as i32));
    }
    assert_eq!(writer.dropped_full(), 0);
    assert_eq!(writer.events_consumed(), 200);
    // Only the first event in each burst while sleeping should have needed a wake byte.
    assert!(writer.wakes_sent() <= 20, "too many wakes: {}", writer.wakes_sent());
}

#[test]
fn dekker_suppresses_wakes_while_consumer_is_awake() {
    let dir = tempfile::tempdir().unwrap();
    let ring_path = dir.path().join("input.ring");
    let server = FakeRingServer::create(ring_path.clone(), 256, GH_INPUT_CAP_MOUSE).unwrap();
    let mut writer = InputRingWriter::open(&ring_path).unwrap();

    // Mark consumer awake (reader_sleeping = 0): producer must emit zero wake syscalls.
    server.header().reader_sleeping.store(0, Ordering::Release);
    for i in 0..100 {
        assert!(writer.push(RingEvent::abs_xy(i, i)).unwrap());
    }
    assert_eq!(writer.wakes_sent(), 0);
    assert_eq!(server.drain(0).len(), 100);
}

#[test]
fn full_ring_drops_gracefully_without_overwriting_unread_slots() {
    let dir = tempfile::tempdir().unwrap();
    let ring_path = dir.path().join("input.ring");
    let server = FakeRingServer::create(ring_path.clone(), 64, GH_INPUT_CAP_MOUSE).unwrap();
    let mut writer = InputRingWriter::open(&ring_path).unwrap();

    for i in 0..64 {
        assert!(writer.push(RingEvent::abs_xy(i, i)).unwrap());
    }
    assert!(!writer.push(RingEvent::abs_xy(999, 999)).unwrap());
    assert_eq!(writer.dropped_full(), 1);

    let drained = server.drain(0);
    assert_eq!(drained.len(), 64);
    assert_eq!(drained[0].code, 0);
    assert_eq!(drained[63].code, 63);
}

#[test]
fn malformed_ring_headers_are_rejected() {
    let dir = tempfile::tempdir().unwrap();

    // 1. Truncated file
    let p = dir.path().join("short.ring");
    fs::write(&p, vec![0u8; 128]).unwrap();
    assert!(InputRingWriter::open(&p).is_err());

    // 2. Bad magic
    let mut buf = vec![0u8; ring_bytes(64)];
    buf[0..4].copy_from_slice(&0xDEAD_BEEFu32.to_ne_bytes());
    buf[4..8].copy_from_slice(&GH_INPUT_VERSION.to_ne_bytes());
    buf[8..12].copy_from_slice(&64u32.to_ne_bytes());
    buf[12..16].copy_from_slice(&(GH_INPUT_ENTRY_SIZE as u32).to_ne_bytes());
    let p = dir.path().join("bad_magic.ring");
    fs::write(&p, &buf).unwrap();
    assert!(InputRingWriter::open(&p).is_err());

    // 3. Non-power-of-two capacity
    buf[0..4].copy_from_slice(&GH_INPUT_MAGIC.to_ne_bytes());
    buf[8..12].copy_from_slice(&100u32.to_ne_bytes());
    let p = dir.path().join("bad_cap.ring");
    fs::write(&p, &buf).unwrap();
    assert!(InputRingWriter::open(&p).is_err());

    // 4. Capacity larger than file size
    buf[8..12].copy_from_slice(&4096u32.to_ne_bytes());
    let p = dir.path().join("trunc_cap.ring");
    fs::write(&p, &buf).unwrap();
    assert!(InputRingWriter::open(&p).is_err());

    // 5. Wrong entry size
    buf[8..12].copy_from_slice(&64u32.to_ne_bytes());
    buf[12..16].copy_from_slice(&32u32.to_ne_bytes());
    let p = dir.path().join("bad_esize.ring");
    fs::write(&p, &buf).unwrap();
    assert!(InputRingWriter::open(&p).is_err());
}

#[test]
fn dead_server_is_detected_cleanly_without_sigpipe() {
    let dir = tempfile::tempdir().unwrap();
    let ring_path = dir.path().join("input.ring");
    let server = FakeRingServer::create(ring_path.clone(), 64, GH_INPUT_CAP_MOUSE).unwrap();
    let mut writer = InputRingWriter::open(&ring_path).unwrap();
    assert!(writer.is_alive());
    drop(server);
    assert!(!writer.is_alive());
    assert!(writer.push(RingEvent::rel_xy(1, 2)).is_err());
}

#[test]
fn concurrent_producer_consumer_loses_zero_events_across_threads() {
    let dir = tempfile::tempdir().unwrap();
    let ring_path = dir.path().join("input.ring");
    let server = FakeRingServer::create(ring_path.clone(), 512, GH_INPUT_CAP_MOUSE).unwrap();
    let mut writer = InputRingWriter::open(&ring_path).unwrap();

    let consumer = thread::spawn(move || {
        let mut got = 0usize;
        let mut sum_x = 0i64;
        let mut sum_y = 0i64;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while got < 10_000 && std::time::Instant::now() < deadline {
            for ev in server.drain(20) {
                if ev.kind == KIND_REL_XY {
                    got += 1;
                    sum_x += ev.code as i32 as i64;
                    sum_y += ev.value as i64;
                }
            }
        }
        (got, sum_x, sum_y)
    });

    for i in 1..=10_000i32 {
        while !writer.push(RingEvent::rel_xy(1, -2).with_ts(i as u32)).unwrap() {
            thread::yield_now();
        }
    }
    let (got, sum_x, sum_y) = consumer.join().unwrap();
    assert_eq!(got, 10_000);
    assert_eq!(sum_x, 10_000);
    assert_eq!(sum_y, -20_000);
}

#[test]
fn derives_ring_and_wake_paths() {
    assert_eq!(
        ring_path_for_qmp(Path::new("/s/Run/vm/vmm.sock")),
        Some(PathBuf::from("/s/Run/vm/guesthouse-input.shm"))
    );
    assert_eq!(
        ring_path_for_qmp(Path::new("/s/Run/vm/input.sock")),
        Some(PathBuf::from("/s/Run/vm/input.ring"))
    );
    assert_eq!(ring_path_for_qmp(Path::new("/s/Run/vm/rmhost-qmp.sock")), None);
    assert_eq!(wake_path_for_ring(Path::new("/s/Run/vm/input.ring")), PathBuf::from("/s/Run/vm/input.wake"));
    assert_eq!(
        wake_path_for_ring(Path::new("/s/Run/vm/guesthouse-input.shm")),
        PathBuf::from("/s/Run/vm/guesthouse-input.wake")
    );
}

#[test]
fn open_prefers_the_current_bus_then_the_old_bus_then_the_requested_qemu_ring() {
    let dir = tempfile::tempdir().unwrap();
    let current = dir.path().join("guesthouse-input.shm");
    let old = dir.path().join("kosm-input.shm");
    let qemu = dir.path().join("input.ring");
    let qemu_server = FakeRingServer::create(qemu.clone(), 64, 0).unwrap();
    let old_server = FakeBusInputServer::create(old.clone(), 64, 0).unwrap();
    let current_server = FakeBusInputServer::create(current.clone(), 64, 0).unwrap();

    for requested in [&current, &qemu] {
        let mut writer = InputRingWriter::open(requested).unwrap();
        assert_eq!(writer.ring_path, current);
        assert!(writer.push(RingEvent::sync()).unwrap());
    }
    assert_eq!(current_server.drain().len(), 2);
    assert_eq!(current_server.read_wake_bytes(), 1);
    drop(current_server);
    // A malformed primary ring is an error for a native caller, even if an old ring is present.
    fs::write(&current, b"truncated").unwrap();
    assert!(matches!(InputRingWriter::open(&current), Err(e) if e.kind() == io::ErrorKind::InvalidData));
    fs::remove_file(&current).unwrap();
    for requested in [&current, &qemu] {
        let mut writer = InputRingWriter::open(requested).unwrap();
        assert_eq!(writer.ring_path, old);
        assert!(writer.push(RingEvent::sync()).unwrap());
    }
    assert_eq!(old_server.drain().len(), 2);
    assert_eq!(old_server.read_wake_bytes(), 1);
    drop(old_server);
    assert!(InputRingWriter::open(&current).is_err());
    let mut writer = InputRingWriter::open(&qemu).unwrap();
    assert!(!writer.is_guesthouse_bus());
    assert!(writer.push(RingEvent::sync()).unwrap());
    assert_eq!(qemu_server.drain(0).len(), 1);
}

#[test]
fn open_for_qmp_attaches_bus_input_shm_directly_from_vmm_sock() {
    let dir = tempfile::tempdir().unwrap();
    let shm_path = dir.path().join(BUS_INPUT_SHM_FILE);
    let vmm_path = dir.path().join(crate::vmm::NATIVE_CONTROL_SOCKET);

    // Only guesthouse-input.shm exists (no legacy input.ring in run_dir).
    let server = FakeBusInputServer::create(
        shm_path,
        GH_BUS_INPUT_DEFAULT_CAPACITY,
        GH_INPUT_CAP_MOUSE | GH_INPUT_CAP_TABLET | GH_INPUT_CAP_KBD,
    )
    .unwrap();

    let mut writer = InputRingWriter::open_for_qmp(&vmm_path).unwrap();
    assert!(writer.is_guesthouse_bus());
    assert!(writer.has_mouse());
    assert!(writer.is_alive());
    assert!(writer.push(RingEvent::abs_xy(4096, 8192)).unwrap());

    let drained = server.drain();
    assert_eq!(drained.len(), 1);
    assert_eq!(drained[0].kind, KIND_ABS_XY);
    assert_eq!((drained[0].code, drained[0].value), (4096, 8192));
}

#[test]
fn prefers_guesthouse_bus_shm_ahead_of_legacy_ring_and_coalesces_irq_state() {
    let dir = tempfile::tempdir().unwrap();
    let legacy_path = dir.path().join("input.ring");
    let shm_path = dir.path().join(BUS_INPUT_SHM_FILE);
    let qmp_path = dir.path().join("input.sock");

    // Both legacy input.ring and guesthouse-input.shm exist in the same run_dir.
    let _legacy = FakeRingServer::create(legacy_path.clone(), 64, 0).unwrap();
    let server = FakeBusInputServer::create(
        shm_path.clone(),
        GH_BUS_INPUT_DEFAULT_CAPACITY,
        GH_INPUT_CAP_MOUSE | GH_INPUT_CAP_TABLET | GH_INPUT_CAP_KBD,
    )
    .unwrap();

    let mut writer = InputRingWriter::open(&legacy_path).unwrap();
    assert!(writer.is_guesthouse_bus(), "must prefer guesthouse-input.shm ahead of input.ring");
    assert!(writer.has_mouse(), "has_mouse must read caps bit 0 from svc_state[4..8]");
    assert!(writer.is_alive());
    assert_eq!(writer.capacity(), GH_BUS_INPUT_DEFAULT_CAPACITY);

    // open_for_qmp also picks guesthouse-input.shm directly.
    let writer_qmp = InputRingWriter::open_for_qmp(&qmp_path).unwrap();
    assert!(writer_qmp.is_guesthouse_bus());
    drop(writer_qmp);

    // Initial irq_state is ARMED (1): first push transitions ARMED -> FIRED (2) and fires 1 wake byte.
    assert_eq!(server.header().irq_state.load(Ordering::Acquire), GH_IRQ_ARMED);
    assert!(writer.push(RingEvent::rel_xy(17, -9)).unwrap());
    assert_eq!(server.header().irq_state.load(Ordering::Acquire), GH_IRQ_FIRED);
    assert_eq!(writer.wakes_sent(), 1);
    assert_eq!(server.read_wake_bytes(), 1);

    // Verify exact 16-byte RingEvent written at offset 4096 (slot 0).
    let ev0 = server.read_event_at(0);
    assert_eq!(ev0.kind, KIND_REL_XY);
    assert_eq!(ev0.code as i32, 17);
    assert_eq!(ev0.value, -9);

    // Subsequent pushes while irq_state == FIRED (2) must emit ZERO duplicate wake bytes.
    for i in 1..50i32 {
        assert!(writer.push(RingEvent::abs_xy(i as u32, (i * 2) as u32)).unwrap());
    }
    assert_eq!(writer.wakes_sent(), 1);
    assert_eq!(server.read_wake_bytes(), 0);

    let drained = server.drain();
    assert_eq!(drained.len(), 50);
    assert_eq!(writer.events_consumed(), 50);
    assert_eq!(writer.batches_drained(), 1);

    // Re-arming to ALWAYS (0) fires a wake on every push.
    server.header().irq_state.store(GH_IRQ_ALWAYS, Ordering::Release);
    assert!(writer.push(RingEvent::key(30, true, true)).unwrap());
    assert!(writer.push(RingEvent::key(30, false, true)).unwrap());
    assert_eq!(writer.wakes_sent(), 3);
    assert_eq!(server.read_wake_bytes(), 2);

    // Clearing mouse bit in svc_state[4..8] updates has_mouse() live.
    server.header().caps.store(GH_INPUT_CAP_TABLET, Ordering::Release);
    assert!(!writer.has_mouse());

    // Dropping server zeroes magic and unlinks guesthouse-input.shm -> is_alive() becomes false.
    drop(server);
    assert!(!writer.is_alive());
    assert!(writer.push(RingEvent::sync()).is_err());
}

#[test]
fn hi_res_wheel_capability_and_event_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    let shm_path = dir.path().join(BUS_INPUT_SHM_FILE);
    let server = FakeBusInputServer::create(
        shm_path.clone(),
        GH_BUS_INPUT_DEFAULT_CAPACITY,
        GH_INPUT_CAP_MOUSE | GH_INPUT_CAP_TABLET | GH_INPUT_CAP_KBD,
    )
    .unwrap();

    let mut writer = InputRingWriter::open_with_wake(&shm_path, &wake_path_for_ring(&shm_path)).unwrap();
    assert!(!writer.supports_hi_res_wheel());

    server.header().caps.store(
        GH_INPUT_CAP_MOUSE | GH_INPUT_CAP_TABLET | GH_INPUT_CAP_KBD | GH_INPUT_CAP_HI_RES_WHEEL,
        Ordering::Release,
    );
    assert!(writer.supports_hi_res_wheel());

    assert!(writer.push(RingEvent::wheel_hi_res(GH_INPUT_WHEEL_VERTICAL, 24)).unwrap());
    assert!(writer.push(RingEvent::wheel_hi_res(GH_INPUT_WHEEL_HORIZONTAL, -12)).unwrap());

    let drained = server.drain();
    assert_eq!(drained.len(), 2);
    assert_eq!(drained[0].kind, KIND_WHEEL_HI_RES);
    assert_eq!(drained[0].flags, GH_INPUT_FLAG_SYNC);
    assert_eq!((drained[0].code, drained[0].value), (GH_INPUT_WHEEL_VERTICAL, 24));
    assert_eq!(drained[1].kind, KIND_WHEEL_HI_RES);
    assert_eq!(drained[1].flags, GH_INPUT_FLAG_SYNC);
    assert_eq!((drained[1].code, drained[1].value), (GH_INPUT_WHEEL_HORIZONTAL, -12));
}

#[test]
fn try_push_batch_if_ready_is_atomic_for_zero_and_one_free_slot() {
    let dir = tempfile::tempdir().unwrap();
    let shm_path = dir.path().join(BUS_INPUT_SHM_FILE);
    let server = FakeBusInputServer::create(
        shm_path.clone(),
        64,
        GH_INPUT_CAP_MOUSE | GH_INPUT_CAP_TABLET | GH_INPUT_CAP_KBD,
    )
    .unwrap();
    let mut writer = InputRingWriter::open_with_wake(&shm_path, &wake_path_for_ring(&shm_path)).unwrap();
    let tap = [RingEvent::key(58, true, true), RingEvent::key(58, false, true)];

    // Fill 63 of 64 slots so exactly 1 free slot remains.
    for i in 0..63u32 {
        assert_eq!(writer.try_push_batch_if_ready(&[RingEvent::abs_xy(i, i)]).unwrap(), Some(1));
    }
    let _ = server.read_wake_bytes();
    server.header().irq_state.store(GH_IRQ_ARMED, Ordering::Release);

    // 1 free slot: 2-event key tap must NOT publish press without release.
    assert_eq!(writer.try_push_batch_if_ready(&tap).unwrap(), Some(0));
    assert_eq!(server.header().head.load(Ordering::Acquire), 63);
    assert_eq!(server.read_wake_bytes(), 1, "full rejection must still wake parked consumer");

    // Fill the last slot so 0 free slots remain.
    assert_eq!(writer.try_push_batch_if_ready(&[RingEvent::abs_xy(63, 63)]).unwrap(), Some(1));
    server.header().irq_state.store(GH_IRQ_ARMED, Ordering::Release);
    assert_eq!(writer.try_push_batch_if_ready(&tap).unwrap(), Some(0));
    assert_eq!(server.header().head.load(Ordering::Acquire), 64);
    assert_eq!(server.read_wake_bytes(), 1);

    // Once the consumer drains, the 2-event tap lands atomically.
    assert_eq!(server.drain().len(), 64);
    assert_eq!(writer.try_push_batch_if_ready(&tap).unwrap(), Some(2));
    let drained = server.drain();
    assert_eq!(drained.len(), 2);
    assert_eq!((drained[0].kind, drained[0].code, drained[0].value), (KIND_KEY, 58, 1));
    assert_eq!((drained[1].kind, drained[1].code, drained[1].value), (KIND_KEY, 58, 0));
}
