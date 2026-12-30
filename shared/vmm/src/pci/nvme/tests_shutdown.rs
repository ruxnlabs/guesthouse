// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Asynchronous NVMe `CC.SHN` shutdown flush behavior under slow disks, errors, resets,
//! pauses, `--on-disk-full pause`, warm resets, VM teardown, and repeated notifications.

use std::io;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use super::regs::*;
use super::tests::{IO_SQ1_GPA, NvmeTestHarness, WR_DATA_BASE};
use super::tests_perf::create_io_q1;
use crate::pci::bus::PciDevice;
use crate::storage::BlockBackend;
use crate::storage::held_disk::{HeldDisk, SOON, until};

const QUEUE: u16 = 64;

fn controller(disk: &Arc<HeldDisk>) -> NvmeTestHarness {
    let mut h = NvmeTestHarness::with_backend(4, Arc::clone(disk) as _);
    h.enable_controller(0);
    create_io_q1(&mut h, QUEUE);
    h
}

fn give_write(h: &NvmeTestHarness, nth: u16) {
    h.write_sqe(IO_SQ1_GPA, nth % QUEUE, IO_WRITE, nth, 1, WR_DATA_BASE, 0, 0, 0, 7, 0);
    h.reg_write(REG_DOORBELL_BASE + 8, 4, u64::from((nth + 1) % QUEUE));
}

fn set_shn(h: &NvmeTestHarness, shn: u32) {
    let cc = (h.reg_read(REG_CC, 4) as u32 & !(CC_SHN_MASK << CC_SHN_SHIFT)) | (shn << CC_SHN_SHIFT);
    h.reg_write(REG_CC, 4, u64::from(cc));
}

/// Blocks each flush behind a gate. One that fails goes on failing, as a real image's do.
struct ScriptedFlushDisk {
    state: Mutex<FlushGate>,
    cv: Condvar,
    flushes_started: AtomicU32,
    flushes_finished: AtomicU32,
    fails: AtomicBool,
}

#[derive(Default)]
struct FlushGate {
    hold: bool,
    permits: u32,
}

impl ScriptedFlushDisk {
    fn new(hold: bool, fails: bool) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(FlushGate { hold, permits: 0 }),
            cv: Condvar::new(),
            flushes_started: AtomicU32::new(0),
            flushes_finished: AtomicU32::new(0),
            fails: AtomicBool::new(fails),
        })
    }

    fn set_hold(&self, hold: bool) {
        self.state.lock().unwrap().hold = hold;
        if !hold {
            self.cv.notify_all();
        }
    }

    fn release(&self) {
        self.set_hold(false);
    }

    fn release_one(&self) {
        self.state.lock().unwrap().permits += 1;
        self.cv.notify_one();
    }
}

impl BlockBackend for ScriptedFlushDisk {
    fn capacity_bytes(&self) -> u64 {
        4 << 20
    }
    fn logical_block_size(&self) -> u32 {
        512
    }
    fn physical_block_size(&self) -> u32 {
        4096
    }
    fn discard_granularity(&self) -> u32 {
        4096
    }
    fn writeback(&self) -> bool {
        true
    }
    fn read_only(&self) -> bool {
        false
    }
    fn serial(&self) -> &str {
        "scripted0"
    }
    unsafe fn readv(&self, _offset: u64, _slices: &mut [(*mut u8, usize)]) -> io::Result<()> {
        Ok(())
    }
    unsafe fn writev(&self, _offset: u64, _slices: &[(*const u8, usize)]) -> io::Result<()> {
        Ok(())
    }
    fn flush(&self) -> io::Result<()> {
        self.flushes_started.fetch_add(1, Ordering::AcqRel);
        let mut st = self.state.lock().unwrap();
        while st.hold && st.permits == 0 {
            st = self.cv.wait(st).unwrap();
        }
        if st.hold {
            st.permits -= 1;
        }
        drop(st);
        let failed = self.fails.load(Ordering::Acquire);
        self.flushes_finished.fetch_add(1, Ordering::AcqRel);
        if failed { Err(io::Error::from_raw_os_error(libc::EIO)) } else { Ok(()) }
    }
    fn discard(&self, _offset: u64, _len: u64) -> io::Result<()> {
        Ok(())
    }
    fn write_zeroes(&self, _offset: u64, _len: u64, _unmap: bool) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn shutdown_notification_returns_without_waiting_and_completes_only_after_the_flush() {
    let disk = Arc::new(HeldDisk::default());
    let h = controller(&disk);

    // Stage 1: pending write must finish before the shutdown flush runs, without blocking the vCPU.
    let hold_write = disk.hold();
    give_write(&h, 0);
    disk.wait_asked(1);

    let started = Instant::now();
    set_shn(&h, 1);
    assert!(started.elapsed() < Duration::from_secs(1), "CC.SHN blocked the vCPU thread");
    thread::sleep(Duration::from_millis(30));
    assert_eq!(h.reg_read(REG_CSTS, 4), u64::from(CSTS_RDY | CSTS_SHST_OCCURRING));
    assert!(disk.flushes.lock().unwrap().is_empty(), "flushed while write was still in flight");

    drop(hold_write);
    until("CSTS.SHST did not complete after write and flush", || {
        h.reg_read(REG_CSTS, 4) == u64::from(CSTS_RDY | CSTS_SHST_COMPLETE)
    });
    assert_eq!(*disk.flushes.lock().unwrap(), [1]);

    // Stage 2: slow host flush must keep CSTS.SHST at OCCURRING until the flush actually returns.
    let hold_flush = disk.hold_flushes();
    let started = Instant::now();
    set_shn(&h, 2);
    assert!(started.elapsed() < Duration::from_secs(1), "second CC.SHN blocked the vCPU thread");
    until("second shutdown flush did not start", || disk.flushes.lock().unwrap().len() == 2);
    thread::sleep(Duration::from_millis(30));
    assert_eq!(
        h.reg_read(REG_CSTS, 4),
        u64::from(CSTS_RDY | CSTS_SHST_OCCURRING),
        "CSTS.SHST reported complete while flush was still running"
    );

    drop(hold_flush);
    until("CSTS.SHST did not complete after slow flush", || {
        h.reg_read(REG_CSTS, 4) == u64::from(CSTS_RDY | CSTS_SHST_COMPLETE)
    });
    assert!(h.nvme.shutdown());
}

#[test]
fn shutdown_flushes_only_after_the_writes_that_a_worker_of_the_pool_still_has() {
    let disk = Arc::new(HeldDisk::default());
    let h = controller(&disk);
    let hold = disk.hold();
    // Two at once leave the queue's own fast path.
    for nth in 0..2 {
        h.write_sqe(IO_SQ1_GPA, nth, IO_WRITE, nth, 1, WR_DATA_BASE, 0, 0, u32::from(nth) * 8, 7, 0);
    }
    h.reg_write(REG_DOORBELL_BASE + 8, 4, 2);
    disk.wait_asked(1);

    set_shn(&h, 1);
    thread::sleep(Duration::from_millis(30));
    let flushed = disk.flushes.lock().unwrap().len();
    drop(hold);
    assert_eq!(flushed, 0, "flushed while a write was still in flight");
    until("the shutdown did not complete", || {
        h.reg_read(REG_CSTS, 4) == u64::from(CSTS_RDY | CSTS_SHST_COMPLETE)
    });
    assert!(h.nvme.shutdown());
}

#[test]
fn a_guest_waits_a_minute_for_the_flush_of_a_shutdown() {
    let h = NvmeTestHarness::with_backend(2, Arc::new(HeldDisk::default()) as _);
    let id = h.nvme.core.build_identify_controller();
    assert_eq!(id[88..92], 60_000_000u32.to_le_bytes());
}

#[test]
fn a_failed_shutdown_flush_latches_cfs_and_never_reports_clean_vm_shutdown() {
    let disk = ScriptedFlushDisk::new(true, true);
    let mut h = NvmeTestHarness::with_backend(2, Arc::clone(&disk) as _);
    h.enable_controller(0);

    set_shn(&h, 1);
    until("flush did not start", || disk.flushes_started.load(Ordering::Acquire) == 1);
    assert_eq!(h.reg_read(REG_CSTS, 4), u64::from(CSTS_RDY | CSTS_SHST_OCCURRING));

    disk.release();
    until("failed flush did not latch CFS", || {
        h.reg_read(REG_CSTS, 4) == u64::from(CSTS_RDY | CSTS_SHST_COMPLETE | CSTS_CFS)
    });
    assert!(!h.nvme.shutdown());
    assert_eq!(disk.flushes_finished.load(Ordering::Acquire), 2);
}

#[test]
fn controller_reset_during_shutdown_flush_does_not_block_and_ignores_stale_completion() {
    for fail_stale in [false, true] {
        let disk = ScriptedFlushDisk::new(true, fail_stale);
        let mut h = NvmeTestHarness::with_backend(2, Arc::clone(&disk) as _);
        h.enable_controller(0);

        set_shn(&h, 1);
        until("flush did not start", || disk.flushes_started.load(Ordering::Acquire) == 1);
        assert_eq!(h.reg_read(REG_CSTS, 4), u64::from(CSTS_RDY | CSTS_SHST_OCCURRING));

        // Reset CC.EN 1 -> 0 while the shutdown flush is still running on the worker.
        let started = Instant::now();
        h.reg_write(REG_CC, 4, 0);
        assert!(started.elapsed() < Duration::from_secs(1), "CC.EN=0 blocked on stale shutdown flush");
        assert_eq!(h.reg_read(REG_CSTS, 4), 0);

        // Re-enable before the stale flush returns and verify stale completion/error never leaks.
        h.enable_controller(0);
        assert_eq!(h.reg_read(REG_CSTS, 4), u64::from(CSTS_RDY));

        disk.release();
        until("stale flush did not finish", || disk.flushes_finished.load(Ordering::Acquire) == 1);
        until("worker did not go idle", || h.nvme.core.shutdown_flush.is_idle());
        assert_eq!(
            h.reg_read(REG_CSTS, 4),
            u64::from(CSTS_RDY),
            "stale flush (fail={fail_stale}) corrupted CSTS after reset"
        );
        assert_eq!(h.nvme.shutdown(), !fail_stale);
    }
}

#[test]
fn pause_during_shutdown_flush_waits_for_the_flush_before_claiming_quiet() {
    let disk = Arc::new(HeldDisk::default());
    let h = controller(&disk);
    let hold_flush = disk.hold_flushes();

    set_shn(&h, 1);
    until("flush did not start", || !disk.flushes.lock().unwrap().is_empty());
    assert!(!h.nvme.is_quiet(), "the disk counted as quiet during the CC.SHN flush");

    thread::scope(|scope| {
        let pause = scope.spawn(|| h.nvme.sync(SOON));
        thread::sleep(Duration::from_millis(30));
        assert!(!pause.is_finished(), "pause returned before CC.SHN flush finished");
        drop(hold_flush);
        pause.join().unwrap().unwrap();
    });
    assert_eq!(h.reg_read(REG_CSTS, 4), u64::from(CSTS_RDY | CSTS_SHST_COMPLETE));
    assert!(h.nvme.shutdown());
}

#[test]
fn warm_reset_waits_for_in_flight_shutdown_flush_and_clears_controller_state() {
    let disk = Arc::new(HeldDisk::default());
    let h = controller(&disk);
    let hold_flush = disk.hold_flushes();

    set_shn(&h, 1);
    until("flush did not start", || !disk.flushes.lock().unwrap().is_empty());

    h.bus.reset_all();
    let why = h.bus.wait_quiet(Duration::from_millis(20)).unwrap_err();
    assert!(why.contains("GH-TEST-001 has not ended"), "{why}");

    drop(hold_flush);
    h.bus.wait_quiet(SOON).unwrap();
    assert_eq!(h.nvme.bar_read(0, REG_CC, 4), 0);
    assert_eq!(h.nvme.bar_read(0, REG_CSTS, 4), 0);
    assert!(h.nvme.shutdown());
}

#[test]
fn vm_shutdown_joins_in_flight_shutdown_flush_before_returning() {
    let disk = ScriptedFlushDisk::new(true, false);
    let mut h = NvmeTestHarness::with_backend(2, Arc::clone(&disk) as _);
    h.enable_controller(0);

    set_shn(&h, 1);
    until("flush did not start", || disk.flushes_started.load(Ordering::Acquire) == 1);

    let nvme = Arc::clone(&h.nvme);
    thread::scope(|scope| {
        let end = scope.spawn(move || nvme.shutdown());
        thread::sleep(Duration::from_millis(30));
        assert!(!end.is_finished(), "VM shutdown returned while CC.SHN flush was still in flight");
        disk.release();
        assert!(end.join().unwrap());
    });
    assert_eq!(disk.flushes_finished.load(Ordering::Acquire), 2);
}

#[test]
fn two_shutdown_notifications_in_a_row_wait_for_the_second_flush_and_keep_first_error() {
    // 1. Normal (1) then abrupt (2) while the first flush is failing in flight:
    //    SHST must stay OCCURRING after the first flush and complete only after the second,
    //    preserving CFS from the first failure.
    let disk = ScriptedFlushDisk::new(true, true);
    let mut h = NvmeTestHarness::with_backend(2, Arc::clone(&disk) as _);
    h.enable_controller(0);

    set_shn(&h, 1);
    until("first flush did not start", || disk.flushes_started.load(Ordering::Acquire) == 1);
    let worker_id = h.nvme.core.shutdown_flush.worker_thread_id().expect("worker spawned");

    set_shn(&h, 2);
    assert_eq!(h.nvme.core.shutdown_flush.worker_thread_id(), Some(worker_id), "must reuse one worker");
    assert_eq!(h.reg_read(REG_CSTS, 4), u64::from(CSTS_RDY | CSTS_SHST_OCCURRING));

    // Release ONLY the first (failing) flush while holding the second: CFS latches immediately,
    // and SHST must remain OCCURRING until the second flush completes.
    disk.release_one();
    until("first flush did not finish", || disk.flushes_finished.load(Ordering::Acquire) == 1);
    until("second flush did not start", || disk.flushes_started.load(Ordering::Acquire) == 2);
    assert_eq!(
        h.reg_read(REG_CSTS, 4),
        u64::from(CSTS_RDY | CSTS_SHST_OCCURRING | CSTS_CFS),
        "first flush must not mark the second SHN complete"
    );

    disk.release();
    until("second flush did not complete", || disk.flushes_finished.load(Ordering::Acquire) == 2);
    until("SHST did not complete with CFS preserved", || {
        h.reg_read(REG_CSTS, 4) == u64::from(CSTS_RDY | CSTS_SHST_COMPLETE | CSTS_CFS)
    });
    assert!(!h.nvme.shutdown());
}

#[test]
fn clearing_and_re_triggering_shn_keeps_one_worker_and_ignores_the_earlier_flush() {
    let disk = ScriptedFlushDisk::new(true, false);
    let mut h = NvmeTestHarness::with_backend(2, Arc::clone(&disk) as _);
    h.enable_controller(0);

    // Start SHN=1, then clear SHN=0 while flush #1 is still running: SHST must stay 0 after #1 ends.
    set_shn(&h, 1);
    until("first flush did not start", || disk.flushes_started.load(Ordering::Acquire) == 1);
    let worker_id = h.nvme.core.shutdown_flush.worker_thread_id().expect("worker spawned");
    set_shn(&h, 0);
    assert_eq!(h.reg_read(REG_CSTS, 4), u64::from(CSTS_RDY));
    disk.release_one();
    until("first flush did not end", || disk.flushes_finished.load(Ordering::Acquire) == 1);
    until("worker did not go idle", || h.nvme.core.shutdown_flush.is_idle());
    assert_eq!(h.reg_read(REG_CSTS, 4), u64::from(CSTS_RDY), "cleared SHN must not turn COMPLETE");

    // Start SHN=1, then toggle 1 -> 0 -> 1 while flush #2 is still running: flush #2 finishing
    // must NOT mark the new SHN=1 complete; only flush #3 may set COMPLETE.
    set_shn(&h, 1);
    until("second flush did not start", || disk.flushes_started.load(Ordering::Acquire) == 2);
    for _ in 0..20 {
        set_shn(&h, 0);
        set_shn(&h, 1);
    }
    assert_eq!(h.nvme.core.shutdown_flush.worker_thread_id(), Some(worker_id));
    disk.release_one();
    until("second flush did not finish", || disk.flushes_finished.load(Ordering::Acquire) == 2);
    until("third flush did not start", || disk.flushes_started.load(Ordering::Acquire) == 3);
    assert_eq!(
        h.reg_read(REG_CSTS, 4),
        u64::from(CSTS_RDY | CSTS_SHST_OCCURRING),
        "stale flush completed re-triggered SHN early"
    );

    disk.release();
    until("final SHN did not complete", || {
        h.reg_read(REG_CSTS, 4) == u64::from(CSTS_RDY | CSTS_SHST_COMPLETE)
    });
    assert!(h.nvme.shutdown());
}

#[test]
#[cfg(target_os = "linux")]
fn shutdown_notification_does_not_block_the_vcpu_when_a_write_is_held_on_disk_full() {
    let full = crate::storage::write_errors::space_tests::FullDisk::new();
    let mut h = NvmeTestHarness::with_backend(4, full.disk.clone());
    let _hold = full.hold();
    h.enable_controller(0);
    create_io_q1(&mut h, QUEUE);

    give_write(&h, 0);
    full.wait();

    // Even with a write parked on `--on-disk-full pause`, `CC.SHN = 1` returns immediately so the
    // pause barrier can park vCPUs and never deadlocks.
    let started = Instant::now();
    set_shn(&h, 1);
    assert!(started.elapsed() < Duration::from_secs(1), "CC.SHN blocked behind disk-full write");
    assert_eq!(h.reg_read(REG_CSTS, 4), u64::from(CSTS_RDY | CSTS_SHST_OCCURRING));

    full.resume(|| h.nvme.sync(SOON).map_err(|e| e.to_string()));
    until("SHN did not complete after disk-full continue", || {
        h.reg_read(REG_CSTS, 4) == u64::from(CSTS_RDY | CSTS_SHST_COMPLETE)
    });
    assert!(full.inner.flushes() >= 1);
    assert!(h.nvme.shutdown());
}
