// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! What waits for the disk of a virtio-blk device, and what doesn't.

use std::sync::Arc;
use std::thread;
use std::time::Duration;

use super::tests_perf::{BlkTestHarness, DATA_BASE, Q0_AVAIL};
use super::*;
use crate::storage::held_disk::{HeldDisk, SOON};

const A_WRITE: Option<(u64, u32, bool)> = Some((DATA_BASE, 4096, false));

pub(crate) fn blk_with_a_write_under_way(disk: &Arc<HeldDisk>) -> Arc<VirtioBlkDevice> {
    let mut h = BlkTestHarness::new(Arc::clone(disk) as _);
    h.queue_req(VIRTIO_BLK_T_OUT, 0, A_WRITE);
    h.kick();
    disk.wait_asked(1);
    h.blk
}

#[test]
fn a_pause_flushes_the_disk_after_the_write_it_is_at() {
    let disk = Arc::new(HeldDisk::default());
    let mut h = BlkTestHarness::new(Arc::clone(&disk) as _);
    thread::scope(|scope| {
        let hold = disk.hold();
        h.queue_req(VIRTIO_BLK_T_OUT, 0, A_WRITE);
        h.kick();
        disk.wait_asked(1);
        let pause = scope.spawn(|| h.blk.flush_sync(SOON));
        thread::sleep(Duration::from_millis(50));
        assert!(disk.flushes.lock().unwrap().is_empty(), "flushed with a write under way");
        drop(hold);
        pause.join().unwrap().unwrap();
    });
    assert_eq!(*disk.flushes.lock().unwrap(), [1]);
}

#[test]
fn a_pause_waits_for_a_write_the_device_has_not_even_looked_at() {
    let disk = Arc::new(HeldDisk::default());
    let mut h = BlkTestHarness::new(Arc::clone(&disk) as _);
    for nth in 1..=60 {
        h.queue_req(VIRTIO_BLK_T_OUT, 0, A_WRITE);
        h.kick();
        h.blk.flush_sync(SOON).unwrap();
        assert_eq!(disk.flushes.lock().unwrap().last(), Some(&nth));
        h.wait_used_delta(1);
    }
}

#[test]
fn a_restart_does_not_wait_for_a_dead_disk_and_no_guest_starts_before_it_has_answered() {
    let disk = Arc::new(HeldDisk::default());
    let mut h = BlkTestHarness::new(Arc::clone(&disk) as _);
    let hold = disk.hold();
    h.queue_req(VIRTIO_BLK_T_IN, 0, Some((DATA_BASE, 4096, true)));
    h.kick();
    disk.wait_asked(1);
    h.bus.reset_all();
    let why = h.bus.wait_quiet(Duration::from_millis(10)).unwrap_err();
    assert!(why.contains("disk held0 has not ended"), "{why}");
    assert!(h.blk.flush_sync(Duration::ZERO).is_err(), "a pause must not take the disk for flushed");
    drop(hold);
    h.bus.wait_quiet(SOON).unwrap();
    assert!(h.blk.workers.lock().unwrap().is_none());
}

#[test]
fn a_pause_does_not_wait_for_a_ring_with_an_entry_that_cannot_be_read() {
    let disk = Arc::new(HeldDisk::default());
    let mut h = BlkTestHarness::new(Arc::clone(&disk) as _);
    // Its index is the last of the guest's memory, and its entries come after it.
    let ring = h.mem.base_ipa() + h.mem.size() as u64 - 4;
    h.activate(ring);
    h.mem.write_bytes(ring + 2, &1u16.to_le_bytes()).unwrap();
    h.bus.mmio64_device().write(h.bar4_rel + 0x1000, 2, 0);
    h.blk.flush_sync(SOON).unwrap();
    assert_eq!(*disk.flushes.lock().unwrap(), [0]);

    h.activate(Q0_AVAIL);
    h.queue_req(VIRTIO_BLK_T_OUT, 0, A_WRITE);
    h.kick();
    h.wait_used_delta(1);
}

#[test]
#[cfg(target_os = "linux")]
fn disk_full_keeps_the_virtio_request_out_of_the_used_ring_until_continue() {
    use super::tests_perf::Q0_USED;
    use crate::virtio::queue::read_u16_le;
    let full = crate::storage::write_errors::space_tests::FullDisk::new();
    let mut h = BlkTestHarness::new(full.disk.clone());
    let _hold = full.hold();
    h.mem.write_bytes(DATA_BASE, &[0x33; 4096]).unwrap();
    h.queue_req(VIRTIO_BLK_T_OUT, 0, A_WRITE);
    h.kick();
    full.still_full();
    assert_eq!(read_u16_le(&h.mem, Q0_USED + 2).unwrap(), 0);
    assert!(h.blk.flush_sync(Duration::ZERO).is_err());
    h.mem.write_bytes(DATA_BASE, &[0xcc; 4096]).unwrap();
    full.resume(|| h.blk.flush_sync(SOON).map_err(|e| e.to_string()));
    assert_eq!(h.wait_used_delta(1), [0]);
    full.inner.check(4096, 0x33);
}

#[test]
#[cfg(target_os = "linux")]
fn a_reset_and_a_dma_exclusion_wait_for_every_write_in_a_ring_batch() {
    let Some(disk) = crate::storage::IoUringBlockBackend::for_queue_test() else {
        return crate::skipped::skipped("io_uring is unavailable");
    };
    let mut h = BlkTestHarness::new(disk.clone());
    let hold = disk.batches.hold();
    for i in 0..8 {
        h.queue_req(VIRTIO_BLK_T_OUT, i * 8, A_WRITE);
    }
    h.kick();
    disk.batches.wait_asked(1);
    assert_eq!(h.blk.active_pool_threads(), 0);
    assert!(h.blk.flush_sync(Duration::ZERO).is_err());
    let mem = h.mem.clone();
    thread::scope(|s| {
        let reset = s.spawn(|| h.reset());
        let exclude = s.spawn(|| mem.drain_inflight_dma());
        crate::storage::held_disk::until("SMRAM exclusion did not start", || mem.dma_drain_pending());
        assert!(!reset.is_finished());
        assert!(!exclude.is_finished());
        drop(hold);
    });
    assert_eq!(h.blk.wr_bytes(), 8 * 4096);
    h.blk.flush_sync(SOON).unwrap();
    assert_eq!(disk.sync_calls.load(Ordering::Acquire), 1);
}

#[test]
#[cfg(target_os = "linux")]
fn a_virtio_flush_between_batches_cannot_pass_the_first_write() {
    let Some(disk) = crate::storage::IoUringBlockBackend::for_queue_test() else {
        return crate::skipped::skipped("io_uring is unavailable");
    };
    let mut h = BlkTestHarness::new(disk.clone());
    let hold = disk.batches.hold();
    h.queue_req(VIRTIO_BLK_T_OUT, 0, A_WRITE);
    h.queue_req(VIRTIO_BLK_T_FLUSH, 0, None);
    h.queue_req(VIRTIO_BLK_T_OUT, 8, A_WRITE);
    h.kick();
    disk.batches.wait_asked(1);
    // A flush on another queue uses the controller's barrier even while
    // this queue has not yet been able to dispatch its own flush.
    assert!(!h.blk.workers.lock().unwrap().as_ref().unwrap().pool.has_written());
    assert_eq!(disk.sync_calls.load(Ordering::Acquire), 0);
    drop(hold);
    h.wait_used_delta(3);
    assert_eq!(h.blk.wr_bytes(), 8192);
    assert_eq!(disk.sync_calls.load(Ordering::Acquire), 1);
}

#[test]
#[cfg(target_os = "linux")]
fn ready_virtio_reads_interrupt_while_a_pool_read_is_still_pending() {
    let Some(disk) = HeldDisk::with_ring() else {
        return crate::skipped::skipped("io_uring is unavailable");
    };
    let mut h = BlkTestHarness::new(disk.clone());
    let hold = disk.hold();
    let _ = h.irq.take_events();
    h.queue_req(VIRTIO_BLK_T_IN, 0, Some((DATA_BASE, 65536, true)));
    for i in 0..16 {
        h.queue_req(VIRTIO_BLK_T_IN, i * 8, Some((DATA_BASE + 65536 + 4096 * i, 4096, true)));
    }
    h.kick();
    disk.wait_asked(1);
    h.wait_used_delta(16);
    crate::storage::held_disk::until("no interrupt before the large read", || {
        h.irq.take_events().iter().any(|e| matches!(e, crate::gic::IrqEvent::Spi { level: true, .. }))
    });
    drop(hold);
    h.wait_used_delta(1);
}
