// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! An image server can report a writeback error once, then accept the next flush.

use super::*;
use crate::storage::held_disk::until;
use crate::storage::write_errors::{DiskErrors, space_tests::write};

fn full() -> FaultAction {
    FaultAction::ErrorOnce { kind: CMD_FLUSH, code: libc::ENOSPC as u32 }
}

#[test]
fn host_pause_and_last_saves_report_a_full_image_without_asking_for_another_pause() {
    use crate::virtio::VirtioBlkDevice;
    use std::sync::atomic::AtomicBool;

    let (ours, _, server) =
        start_fault_server(MockExport::default(), vec![0; 64 * 1024], vec![full(), full()]);
    let image = NbdBackend::connect_image(ours, "image".into(), false).unwrap();
    let errors = DiskErrors::for_machine(true);
    let disk = errors.watch(0, Arc::new(image));
    let space = errors.space.as_ref().unwrap();
    let asked = Arc::new(AtomicBool::new(false));
    let _watch = space
        .watch({
            let asked = asked.clone();
            move || {
                asked.store(true, Ordering::Release);
                false
            }
        })
        .unwrap();
    let device = VirtioBlkDevice::new(disk, 1);
    let error = device.flush_sync(Duration::from_secs(1)).unwrap_err();
    assert_eq!(error.raw_os_error(), Some(libc::ENOSPC));
    assert!(!device.shutdown());
    assert!(!asked.load(Ordering::Acquire));
    assert!(space.flush_warning().is_some());
    assert!(space.reason().is_none());
    drop(device);
    server.join().unwrap();
}

#[test]
fn an_image_flush_waits_for_explicit_continue_and_never_promises_the_missing_writes() {
    let (ours, stats, server) =
        start_fault_server(MockExport::default(), vec![0; 64 * 1024], vec![full(), full()]);
    let image = NbdBackend::connect_image(ours, "image".into(), false).unwrap();
    let errors = DiskErrors::for_machine(true);
    let disk = errors.watch(3, Arc::new(image));
    let space = errors.space.as_ref().unwrap();
    let _watch = space.watch(|| true).unwrap();
    write(disk.as_ref(), 42).unwrap();
    let flushing = {
        let disk = disk.clone();
        thread::spawn(move || disk.flush())
    };
    until("NBD flush", || space.parked() || flushing.is_finished());
    assert!(!flushing.is_finished(), "the guest already got the error");
    let reason = space.reason().unwrap();
    assert_eq!(reason["disks"][0]["disk"], 3);
    assert_eq!(reason["disks"][0]["operation"], "flush");
    assert!(!space.reset(true));
    let advice = errors.flush_time().unwrap_err();
    assert_eq!(space.held_message(), Some(advice.as_str()));
    assert!(advice.contains("errors") && advice.contains("start it again"), "{advice}");
    let flushes = || stats.requests.lock().unwrap().iter().filter(|(k, _, _)| *k == CMD_FLUSH).count();
    let resume = |auto| space.continue_with(auto, || disk.flush().map_err(|e| e.to_string()), || ());
    assert_eq!(resume(true).unwrap_err(), advice);
    assert_eq!(flushes(), 1);
    assert_eq!(resume(false).unwrap_err(), advice);
    assert_eq!(flushes(), 2);
    assert!(!flushing.is_finished());
    resume(false).unwrap();
    assert!(space.reason().is_none());
    assert!(space.held_message().is_none());
    assert_eq!(space.flush_warning(), Some(advice.as_str()));
    assert_eq!(flushing.join().unwrap().unwrap_err().raw_os_error(), Some(libc::ENOSPC));
    assert_eq!(serde_json::json!(errors.snapshot())[0]["operation"], "flush");
    assert!(!last_flush(disk.as_ref()), "the next fsync cannot prove the first one saved anything");
    assert!(flushes() >= 4);
    drop(disk);
    server.join().unwrap();
}

#[test]
fn shutdown_and_a_failed_park_release_the_image_flush_without_claiming_success() {
    for park in [true, false] {
        let (ours, _, server) = start_fault_server(MockExport::default(), vec![0; 64 * 1024], vec![full()]);
        let image = NbdBackend::connect_image(ours, "image".into(), false).unwrap();
        let errors = DiskErrors::for_machine(true);
        let disk = errors.watch(0, Arc::new(image));
        let space = errors.space.as_ref().unwrap();
        let watch = space.watch(move || park).unwrap();
        let flushing = {
            let disk = disk.clone();
            thread::spawn(move || disk.flush())
        };
        until("NBD flush", || space.parked() || flushing.is_finished());
        assert_eq!(space.parked(), park);
        drop(watch);
        assert!(flushing.join().unwrap().is_err());
        assert!(!last_flush(disk.as_ref()));
        drop(disk);
        server.join().unwrap();
    }
}

#[test]
fn an_nbd_partition_flush_never_requests_an_image_pause() {
    let export = MockExport { min_block: 512, ..Default::default() };
    let (ours, _, server) = start_fault_server(export, vec![0; 64 * 1024], vec![full()]);
    let errors = DiskErrors::for_machine(true);
    let part = NbdBackend::connect(ours, "part".into()).unwrap();
    let disk = errors.watch(0, Arc::new(part));
    let space = errors.space.unwrap();
    let _watch = space.watch(|| false).unwrap();
    assert_eq!(disk.flush().unwrap_err().raw_os_error(), Some(libc::ENOSPC));
    assert!(space.reason().is_none());
    assert!(!last_flush(disk.as_ref()));
    drop(disk);
    server.join().unwrap();
}

#[test]
fn an_unsaved_image_cannot_trap_another_disks_retried_write_behind_a_failed_barrier() {
    use crate::storage::write_errors::space_tests::ShortDisk;
    let (ours, _, server) = start_fault_server(MockExport::default(), vec![0; 64 * 1024], vec![full()]);
    let image = NbdBackend::connect_image(ours, "image".into(), false).unwrap();
    let errors = DiskErrors::for_machine(true);
    let first = errors.watch(0, Arc::new(image));
    let short = Arc::new(ShortDisk::default());
    let second = errors.watch(1, short.clone());
    let space = errors.space.unwrap();
    let _watch = space.watch(|| true).unwrap();
    let flushing = {
        let disk = first.clone();
        thread::spawn(move || disk.flush())
    };
    let writing = thread::spawn(move || write(second.as_ref(), 9));
    until("two disks", || space.parked() && space.reason().unwrap()["disks"].as_array().unwrap().len() == 2);
    short.make_room();
    let why = space.continue_with(false, || first.flush().map_err(|e| e.to_string()), || panic!("resumed"));
    assert!(why.unwrap_err().contains("Earlier writes may be lost"));
    assert!(flushing.join().unwrap().is_err());
    writing.join().unwrap().unwrap();
    short.check(4096, 9);
    assert!(space.continue_with(true, || panic!("automatic"), || ()).is_err());
    space.continue_with(false, || panic!("the same barrier cannot succeed"), || ()).unwrap();
    assert!(!last_flush(first.as_ref()));
    drop(first);
    server.join().unwrap();
}
