// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! What waits for the disk of an NVMe controller, and what doesn't.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::thread;
use std::time::Duration;

use super::regs::*;
use super::tests::{
    ACQ_GPA, ASQ_GPA, IDENT_BUF_GPA, IO_SQ1_GPA, NvmeTestHarness, RD_DATA_BASE, WR_DATA_BASE,
};
use super::tests_perf::create_io_q1;
use crate::pci::bus::PciDevice;
use crate::storage::held_disk::{HeldDisk, SOON, until};

const QUEUE: u16 = 64;

fn controller(disk: &Arc<HeldDisk>) -> NvmeTestHarness {
    let mut h = NvmeTestHarness::with_backend(4, Arc::clone(disk) as _);
    h.enable_controller(0);
    create_io_q1(&mut h, QUEUE);
    h
}

/// Gives the controller its `nth` command, one alone.
fn give(h: &NvmeTestHarness, nth: u16, opcode: u8, gpa: u64) {
    h.write_sqe(IO_SQ1_GPA, nth % QUEUE, opcode, nth, 1, gpa, 0, 0, 0, 7, 0);
    h.reg_write(REG_DOORBELL_BASE + 8, 4, u64::from((nth + 1) % QUEUE));
}

#[test]
fn disabling_the_cache_waits_for_a_single_direct_write() {
    let disk = Arc::new(HeldDisk::default());
    let mut h = controller(&disk);
    let nvme = Arc::clone(&h.nvme);
    thread::scope(|scope| {
        let hold = disk.hold();
        give(&h, 0, IO_WRITE, WR_DATA_BASE);
        disk.wait_asked(1);
        let disable = scope.spawn(|| {
            h.submit_admin(ADM_SET_FEATURES, 0, 0, 0, u32::from(FID_VOLATILE_WRITE_CACHE), 0, 0, 0)
        });
        until("cache disable did not start", || !nvme.core.vwc_enabled.load(Ordering::Acquire));
        assert!(!disable.is_finished());
        drop(hold);
        assert_eq!(disable.join().unwrap(), (0, NVME_SUCCESS));
    });
    assert_eq!(*disk.flushes.lock().unwrap(), [1]);
    assert_eq!(h.reap_cqe(super::tests::IO_CQ1_GPA, 1, &mut 0, &mut 1, QUEUE), (0, 0, NVME_SUCCESS));
}

#[test]
fn a_pause_flushes_the_disk_after_the_write_it_is_at() {
    let disk = Arc::new(HeldDisk::default());
    let h = controller(&disk);
    thread::scope(|scope| {
        let hold = disk.hold();
        give(&h, 0, IO_WRITE, WR_DATA_BASE);
        disk.wait_asked(1);
        let pause = scope.spawn(|| h.nvme.sync(SOON));
        thread::sleep(Duration::from_millis(50));
        assert!(disk.flushes.lock().unwrap().is_empty(), "flushed with a write under way");
        drop(hold);
        pause.join().unwrap().unwrap();
    });
    assert_eq!(*disk.flushes.lock().unwrap(), [1]);
}

#[test]
fn a_pause_waits_for_a_write_the_controller_has_not_even_looked_at() {
    let disk = Arc::new(HeldDisk::default());
    let h = controller(&disk);
    // Never more than fit in the completion queue, which nobody reads here.
    for nth in 0..QUEUE - 2 {
        give(&h, nth, IO_WRITE, WR_DATA_BASE);
        h.nvme.sync(SOON).unwrap();
        assert_eq!(disk.flushes.lock().unwrap().last(), Some(&(u32::from(nth) + 1)));
    }
}

#[test]
fn a_pause_does_not_wait_for_a_guest_that_leaves_its_completion_queue_full() {
    let disk = Arc::new(HeldDisk::default());
    let h = controller(&disk);
    let room = QUEUE - 1;
    for nth in 0..room {
        give(&h, nth, IO_WRITE, WR_DATA_BASE);
        until("the write has not ended", || disk.written.load(Ordering::Acquire) == u32::from(nth) + 1);
    }
    // One write goes on to the disk and finds no room for its completion, and the next is not begun.
    give(&h, room, IO_WRITE, WR_DATA_BASE);
    h.nvme.sync(SOON).unwrap();
    assert_eq!(disk.flushes.lock().unwrap().last(), Some(&u32::from(QUEUE)));
}

#[test]
fn a_restart_does_not_wait_for_a_dead_disk_and_no_guest_starts_before_it_has_answered() {
    let disk = Arc::new(HeldDisk::default());
    let h = controller(&disk);
    let hold = disk.hold();
    give(&h, 0, IO_READ, RD_DATA_BASE);
    disk.wait_asked(1);
    h.bus.reset_all();
    let why = h.bus.wait_quiet(Duration::from_millis(10)).unwrap_err();
    assert!(why.contains("GH-TEST-001 has not ended"), "{why}");
    assert!(!h.nvme.is_quiet(), "a pause must not take the disk for flushed");
    drop(hold);
    h.bus.wait_quiet(SOON).unwrap();
    assert!(h.nvme.is_quiet());
    for register in [REG_CC, REG_CSTS, REG_AQA, REG_ASQ] {
        assert_eq!(h.nvme.bar_read(0, register, 4), 0, "register {register:#x}");
    }
}

#[test]
fn a_controller_says_that_it_is_off_only_after_its_last_request() {
    let disk = Arc::new(HeldDisk::default());
    let h = controller(&disk);
    let enabled = h.reg_read(REG_CC, 4);
    thread::scope(|scope| {
        let hold = disk.hold();
        give(&h, 0, IO_READ, RD_DATA_BASE);
        disk.wait_asked(1);
        scope.spawn(|| h.reg_write(REG_CC, 4, enabled & !u64::from(CC_EN)));
        until("nobody turns it off", || h.reg_read(REG_CC, 4) != enabled);
        thread::sleep(Duration::from_millis(50));
        assert_eq!(h.reg_read(REG_CSTS, 4), u64::from(CSTS_RDY), "off, and it still writes to guest memory");
        drop(hold);
    });
    assert_eq!(h.reg_read(REG_CSTS, 4), 0);
}

/// A guest's firmware can close memory a queue is in, as that of its system management mode.
#[test]
fn a_pause_does_not_wait_for_a_queue_whose_commands_cannot_be_read_any_more() {
    let disk = Arc::new(HeldDisk::default());
    let mut h = controller(&disk);
    give(&h, 0, IO_WRITE, WR_DATA_BASE);
    disk.wait_asked(1);
    h.write_sqe(IO_SQ1_GPA, 1, IO_WRITE, 1, 1, WR_DATA_BASE, 0, 0, 0, 7, 0);
    h.mem.set_smm_dma_exclusions(false, Some((IO_SQ1_GPA, 4096)));
    h.reg_write(REG_DOORBELL_BASE + 8, 4, 2);
    h.nvme.sync(SOON).unwrap();
    assert_eq!(*disk.flushes.lock().unwrap(), [1]);

    h.mem.set_smm_dma_exclusions(false, None);
    h.reg_write(REG_CC, 4, 0);
    h.mem.write_bytes(ACQ_GPA, &[0; 4096]).unwrap();
    h.enable_controller(0);
    create_io_q1(&mut h, QUEUE);
    give(&h, 0, IO_WRITE, WR_DATA_BASE);
    h.nvme.sync(SOON).unwrap();
    assert_eq!(*disk.flushes.lock().unwrap(), [1, 2]);
}

#[test]
fn an_admin_command_does_not_miss_the_room_that_another_processor_makes_as_it_finds_none() {
    const COMPLETIONS: u16 = 2;
    let mut h = NvmeTestHarness::new(4);
    // There is room for one completion at a time.
    (h.asq_size, h.acq_size) = (4, COMPLETIONS);
    h.enable_controller(0);
    let (bus, doorbells) = (Arc::clone(&h.bus), h.bus.mapped_bar_ipa(h.bdf, 0).unwrap() + REG_DOORBELL_BASE);
    let takes_the_first = move || thread::spawn(move || bus.mmio_write(doorbells + 4, 4, 1)).join().unwrap();
    *h.nvme.core.admin_full_hook.lock().unwrap() = Some(Box::new(takes_the_first));
    for cid in 0..2 {
        h.write_sqe(ASQ_GPA, cid, ADM_IDENTIFY, cid, 0, IDENT_BUF_GPA, 0, 1, 0, 0, 0);
    }
    h.reg_write(REG_DOORBELL_BASE, 4, 2);
    assert!(h.nvme.core.admin_full_hook.lock().unwrap().is_none(), "there was room all the time");
    let (mut head, mut phase) = (0, 1);
    for cid in 0..2 {
        assert_eq!(h.reap_cqe(ACQ_GPA, 0, &mut head, &mut phase, COMPLETIONS), (cid, 0, NVME_SUCCESS));
    }
}

#[test]
#[cfg(target_os = "linux")]
fn disk_full_keeps_the_nvme_write_and_its_fua_until_continue() {
    let full = crate::storage::write_errors::space_tests::FullDisk::new();
    let mut h = NvmeTestHarness::with_backend(4, full.disk.clone());
    let _hold = full.hold();
    h.enable_controller(0);
    create_io_q1(&mut h, QUEUE);
    h.write_sqe(IO_SQ1_GPA, 0, IO_WRITE, 0, 1, WR_DATA_BASE, 0, 0, 0, 7 | (1 << 30), 0);
    h.reg_write(REG_DOORBELL_BASE + 8, 4, 1);
    full.still_full();
    assert_eq!(h.nvme.wr_bytes(), 0);
    assert!(h.nvme.sync(Duration::ZERO).is_err());
    full.resume(|| h.nvme.sync(SOON).map_err(|e| e.to_string()));
    assert_eq!(h.reap_cqe(super::tests::IO_CQ1_GPA, 1, &mut 0, &mut 1, QUEUE), (0, 0, NVME_SUCCESS));
    assert_eq!(h.nvme.wr_bytes(), 4096);
    assert!(full.inner.flushes() >= 2);
}

#[test]
#[cfg(target_os = "linux")]
fn deleting_an_sq_waits_for_the_ring_and_the_last_fua() {
    let Some(disk) = crate::storage::IoUringBlockBackend::for_queue_test() else {
        return crate::skipped::skipped("io_uring is unavailable");
    };
    let mut h = NvmeTestHarness::with_backend(4, disk.clone());
    h.enable_controller(0);
    create_io_q1(&mut h, QUEUE);
    let hold = disk.batches.hold();
    for i in 0..8 {
        let flags = if i == 7 { 1 << 30 } else { 0 };
        h.write_sqe(IO_SQ1_GPA, i, IO_WRITE, i, 1, WR_DATA_BASE, 0, u32::from(i) * 8, 0, 7 | flags, 0);
    }
    h.reg_write(REG_DOORBELL_BASE + 8, 4, 8);
    disk.batches.wait_asked(1);
    let nvme = h.nvme.clone();
    thread::scope(|s| {
        let delete = s.spawn(|| h.submit_admin(ADM_DELETE_IO_SQ, 0, 0, 0, 1, 0, 0, 0));
        until("queue was not removed", || nvme.core.doorbell_snap.load().io_sqs[1].is_none());
        assert!(!delete.is_finished());
        assert!(nvme.sync(Duration::ZERO).is_err());
        assert_eq!(disk.sync_calls.load(Ordering::Acquire), 0);
        drop(hold);
        assert_eq!(delete.join().unwrap(), (0, NVME_SUCCESS));
    });
    assert_eq!(nvme.wr_bytes(), 8 * 4096);
    assert_eq!(disk.sync_calls.load(Ordering::Acquire), 1);
    assert_eq!(h.submit_admin(ADM_DELETE_IO_CQ, 0, 0, 0, 1, 0, 0, 0), (0, NVME_SUCCESS));
}

#[test]
#[cfg(target_os = "linux")]
fn a_small_cq_can_make_progress_while_a_batch_holds_the_last_slot() {
    let Some(disk) = crate::storage::IoUringBlockBackend::for_queue_test() else {
        return crate::skipped::skipped("io_uring is unavailable");
    };
    let mut h = NvmeTestHarness::with_backend(4, disk);
    h.enable_controller(0);
    let cq = super::tests::IO_CQ1_GPA;
    assert_eq!(
        h.submit_admin(ADM_CREATE_IO_CQ, 0, cq, 0, 1 | (1 << 16), 3 | (1 << 16), 0, 0).1,
        NVME_SUCCESS
    );
    assert_eq!(
        h.submit_admin(ADM_CREATE_IO_SQ, 0, IO_SQ1_GPA, 0, 1 | (63 << 16), 1 | (1 << 16), 0, 0).1,
        NVME_SUCCESS
    );
    for i in 0..8 {
        h.write_sqe(IO_SQ1_GPA, i, IO_READ, i, 1, RD_DATA_BASE, 0, 0, 0, 7, 0);
    }
    h.reg_write(REG_DOORBELL_BASE + 8, 4, 8);
    let (mut head, mut phase) = (0, 1);
    for i in 0..8 {
        assert_eq!(h.reap_cqe(cq, 1, &mut head, &mut phase, 2), (i, 0, NVME_SUCCESS));
    }
}

#[test]
#[cfg(target_os = "linux")]
fn ready_nvme_reads_interrupt_while_a_pool_read_is_still_pending() {
    use super::tests::{IO_CQ1_GPA, PRP_LIST1_GPA};
    use crate::layout::MSI_INTID_BASE;
    let Some(disk) = HeldDisk::with_ring() else {
        return crate::skipped::skipped("io_uring is unavailable");
    };
    let mut h = NvmeTestHarness::with_backend(4, disk.clone());
    h.enable_controller(0);
    h.enable_msix(&[(0, MSI_INTID_BASE), (1, MSI_INTID_BASE + 1)]);
    create_io_q1(&mut h, QUEUE);
    let hold = disk.hold();
    let _ = h.irq.take_events();
    for i in 1..16 {
        h.mem.write_u64_le(PRP_LIST1_GPA + (i - 1) * 8, RD_DATA_BASE + i * 4096).unwrap();
    }
    h.write_sqe(IO_SQ1_GPA, 0, IO_READ, 0, 1, RD_DATA_BASE, PRP_LIST1_GPA, 0, 0, 127, 0);
    for i in 1..=16 {
        let data = RD_DATA_BASE + 65536 + u64::from(i) * 4096;
        h.write_sqe(IO_SQ1_GPA, i, IO_READ, i, 1, data, 0, u32::from(i) * 8, 0, 7, 0);
    }
    h.reg_write(REG_DOORBELL_BASE + 8, 4, 17);
    disk.wait_asked(1);
    let (mut head, mut phase) = (0, 1);
    for _ in 0..16 {
        assert_eq!(h.reap_cqe(IO_CQ1_GPA, 1, &mut head, &mut phase, QUEUE).2, NVME_SUCCESS);
    }
    until("no interrupt before the large read", || {
        h.irq
            .take_events()
            .iter()
            .any(|e| matches!(e, crate::gic::IrqEvent::Msi { intid, .. } if *intid == MSI_INTID_BASE + 1))
    });
    drop(hold);
    assert_eq!(h.reap_cqe(IO_CQ1_GPA, 1, &mut head, &mut phase, QUEUE), (0, 0, NVME_SUCCESS));
}
