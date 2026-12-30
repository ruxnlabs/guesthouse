// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Randomized stress test for Multi-Queue NVMe 1.4 (`NvmePci`) routed through `PciBus`.
//!
//! Exercises concurrent guest RAM mutation against Admin and I/O queue workers, live
//! deletion and recreation of active I/O queues (`Delete I/O SQ`/`CQ`) while I/O is in
//! flight, multi-page PRP2 transfers, `sync` (pause/flush) mid-I/O, `EIO`/`ENOSPC`
//! backend errors, and controller/bus resets.

use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use guesthouse_vmm::gic::FakeIrqSink;
use guesthouse_vmm::layout::{INTID_PCIE_INTA, RAM_BASE};
use guesthouse_vmm::mem::GuestMemory;
use guesthouse_vmm::pci::{NvmePci, NvmePciConfig, PciBdf, PciDevice};
use guesthouse_vmm::virtio::{BlockBackend, RamSwapBackend};

use crate::{
    DEFAULT_ROUNDS, DEFAULT_SEED, FaultyBlockBackend, PciHarness, RAM_SIZE, RamMutator, Rng, WORKER_TIMEOUT,
    fill_half_random_ram, mutate_ram, setting,
};

const NVME_ASQ: u64 = RAM_BASE + 0x1_0000;
const NVME_ACQ: u64 = RAM_BASE + 0x1_1000;
const NVME_IOSQ1: u64 = RAM_BASE + 0x1_2000;
const NVME_IOCQ1: u64 = RAM_BASE + 0x1_3000;
const NVME_IOSQ2: u64 = RAM_BASE + 0x1_4000;
const NVME_IOCQ2: u64 = RAM_BASE + 0x1_5000;
const NVME_BUF: u64 = RAM_BASE + 0x2_0000;
const NVME_BUF2: u64 = RAM_BASE + 0x2_1000;
const NVME_READ_BUF: u64 = RAM_BASE + 0x2_2000;

#[allow(clippy::too_many_arguments)]
fn write_nvme_sqe(
    mem: &GuestMemory,
    addr: u64,
    opcode: u8,
    cid: u16,
    nsid: u32,
    prp1: u64,
    prp2: u64,
    cdw10: u32,
    cdw11: u32,
    cdw12: u32,
) {
    let mut sqe = [0u8; 64];
    sqe[0] = opcode;
    sqe[2..4].copy_from_slice(&cid.to_le_bytes());
    sqe[4..8].copy_from_slice(&nsid.to_le_bytes());
    sqe[24..32].copy_from_slice(&prp1.to_le_bytes());
    sqe[32..40].copy_from_slice(&prp2.to_le_bytes());
    sqe[40..44].copy_from_slice(&cdw10.to_le_bytes());
    sqe[44..48].copy_from_slice(&cdw11.to_le_bytes());
    sqe[48..52].copy_from_slice(&cdw12.to_le_bytes());
    let _ = mem.write_bytes(addr, &sqe);
}

fn wait_cqe_raw(mem: &GuestMemory, cq_gpa: u64, slot: u64, expected_cid: u16, label: &str) -> u32 {
    let deadline = Instant::now() + WORKER_TIMEOUT;
    let dw3 = loop {
        let v = mem.read_u32_le(cq_gpa + slot * 16 + 12).unwrap();
        if (v & (1 << 16)) != 0 {
            break v;
        }
        assert!(Instant::now() < deadline, "NVMe {label} timed out after fuzz + reset");
        thread::sleep(Duration::from_millis(1));
    };
    assert_eq!((dw3 & 0xffff) as u16, expected_cid, "unexpected NVMe CQE cid for {label}");
    dw3
}

fn wait_cqe(mem: &GuestMemory, cq_gpa: u64, slot: u64, expected_cid: u16, label: &str) {
    let dw3 = wait_cqe_raw(mem, cq_gpa, slot, expected_cid, label);
    assert_eq!(dw3 >> 17, 0, "NVMe {label} returned error status {dw3:#x}");
}

fn write_nvme_templates(mem: &GuestMemory, rng: &mut Rng) {
    // Admin SQE 0..=3: Create I/O CQ 1, SQ 1, CQ 2, SQ 2.
    write_nvme_sqe(mem, NVME_ASQ, 0x05, 1, 0, NVME_IOCQ1, 0, 0x000f_0001, 0x0000_0001, 0);
    write_nvme_sqe(mem, NVME_ASQ + 64, 0x01, 2, 0, NVME_IOSQ1, 0, 0x000f_0001, 0x0001_0001, 0);
    write_nvme_sqe(mem, NVME_ASQ + 128, 0x05, 3, 0, NVME_IOCQ2, 0, 0x000f_0002, 0x0000_0001, 0);
    write_nvme_sqe(mem, NVME_ASQ + 192, 0x01, 4, 0, NVME_IOSQ2, 0, 0x000f_0002, 0x0002_0001, 0);
    // Admin SQE 4..=5: Delete I/O SQ 2, Delete I/O CQ 2 (exercised mid-flight!).
    write_nvme_sqe(mem, NVME_ASQ + 256, 0x00, 5, 0, 0, 0, 2, 0, 0);
    write_nvme_sqe(mem, NVME_ASQ + 320, 0x04, 6, 0, 0, 0, 2, 0, 0);
    // Admin SQE 6..=7: Re-create I/O CQ 2, SQ 2.
    write_nvme_sqe(mem, NVME_ASQ + 384, 0x05, 7, 0, NVME_IOCQ2, 0, 0x000f_0002, 0x0000_0001, 0);
    write_nvme_sqe(mem, NVME_ASQ + 448, 0x01, 8, 0, NVME_IOSQ2, 0, 0x000f_0002, 0x0002_0001, 0);
    for slot in 8..16u64 {
        let op = rng.pick(&[0x00u8, 0x01, 0x02, 0x04, 0x05, 0x06, 0x08, 0x09, 0x0a, 0x0c, 0xff]);
        write_nvme_sqe(
            mem,
            NVME_ASQ + slot * 64,
            op,
            slot as u16,
            rng.pick(&[0, 1, u32::MAX]),
            if rng.bool() { NVME_BUF } else { rng.interesting_u64() },
            if rng.bool() { NVME_BUF2 } else { 0 },
            rng.next() as u32,
            rng.next() as u32,
            0,
        );
    }
    // I/O SQEs on both SQ 1 and SQ 2: Read, Write, Flush, Write Zeroes, DSM (including 2-page PRP2).
    for (sq_gpa, cid_base) in [(NVME_IOSQ1, 100u16), (NVME_IOSQ2, 200u16)] {
        for slot in 0..16u64 {
            let op = rng.pick(&[0x00u8, 0x01, 0x02, 0x08, 0x09, 0xfe]);
            let multi_page = matches!(op, 0x01 | 0x02) && rng.range(3) == 0;
            let (prp1, prp2, nlb) = if multi_page {
                (NVME_BUF, NVME_BUF2, 15u32) // 16 sectors = 8 KiB across PRP1 + PRP2
            } else {
                (if rng.bool() { NVME_BUF } else { rng.interesting_u64() }, 0, (rng.next() & 0x7) as u32)
            };
            write_nvme_sqe(
                mem,
                sq_gpa + slot * 64,
                op,
                cid_base + slot as u16,
                1,
                prp1,
                prp2,
                (rng.next() & 0xff) as u32,
                0,
                nlb,
            );
        }
    }
}

#[test]
fn nvme_survives_random_mmio_config_concurrent_ram_queue_delete_errors_and_reset() {
    let _panics = crate::panic_guard::PanicGuard::install();
    let rounds = setting("FUZZ_ROUNDS", DEFAULT_ROUNDS);
    let seed = setting("FUZZ_SEED", DEFAULT_SEED) ^ 0x4e56_4d45;
    let mut rng = Rng::new(seed);

    let mem = Arc::new(GuestMemory::new(RAM_SIZE).unwrap());
    fill_half_random_ram(&mem, &mut rng);
    let raw_backend: Arc<dyn BlockBackend> = Arc::new(RamSwapBackend::new(256 << 10).unwrap());
    let lba_bytes = raw_backend.logical_block_size() as usize;
    let faulty_backend = Arc::new(FaultyBlockBackend::new(raw_backend));
    faulty_backend.set_mode(1);
    let nvme = Arc::new(NvmePci::new(
        NvmePciConfig {
            bdf: PciBdf::new(0, 1, 0),
            serial: "GH-NVME-FUZZ".to_string(),
            max_io_queues: 2,
            intx_intid: INTID_PCIE_INTA,
        },
        Arc::clone(&faulty_backend) as Arc<dyn BlockBackend>,
        Arc::clone(&mem),
        Arc::new(FakeIrqSink::new()),
    ));
    let harness = PciHarness::new(Arc::clone(&nvme) as Arc<dyn PciDevice>);
    let mutator = RamMutator::spawn(
        Arc::clone(&mem),
        seed ^ 0x9988,
        vec![NVME_BUF, NVME_BUF2, NVME_READ_BUF],
        vec![NVME_ASQ, NVME_ACQ, NVME_IOSQ1, NVME_IOCQ1, NVME_IOSQ2, NVME_IOCQ2],
    );

    let ctrl_regs: &[u64] = &[0x00, 0x08, 0x0c, 0x10, 0x14, 0x1c, 0x24, 0x28, 0x2c, 0x30, 0x34];
    let mut real_queue_deletes = 0u64;
    let mut mid_flight_deletes = 0u64;
    let mut sync_ok = 0u64;
    let mut sync_err = 0u64;
    let mut corrupt_rings = false;

    for round in 0..rounds {
        if round % 512 == 0 {
            mutator.pause();
            harness.reset_and_enable();
            let _ = mem.write_bytes(NVME_ACQ, &[0u8; 4096]);
            let _ = mem.write_bytes(NVME_IOCQ1, &[0u8; 4096]);
            let _ = mem.write_bytes(NVME_IOCQ2, &[0u8; 4096]);
            write_nvme_templates(&mem, &mut rng);
            harness.bar_write(0, 0x24, 4, 0x000f_000f);
            harness.bar_write(0, 0x28, 8, NVME_ASQ);
            harness.bar_write(0, 0x30, 8, NVME_ACQ);
            harness.bar_write(0, 0x14, 4, 1 | (6 << 16) | (4 << 20));
            harness.bar_write(0, 0x1000, 4, 4); // Create IO CQ1, SQ1, CQ2, SQ2
            corrupt_rings = ((round / 512) % 3) == 2;
            mutator.resume(corrupt_rings);
        } else if round % 4096 == 128 && mid_flight_deletes < 4 {
            // Deterministic mid-flight Delete I/O SQ 2 check: hold an SQ 2 write inside the
            // backend while issuing Delete I/O SQ 2, then verify Delete did not return early
            // and the deleted CQ 2 page is never modified after Delete I/O SQ completes.
            mutator.pause();
            faulty_backend.set_mode(0);
            harness.reset_and_enable();
            for page in [NVME_ASQ, NVME_ACQ, NVME_IOSQ1, NVME_IOCQ1, NVME_IOSQ2, NVME_IOCQ2] {
                let _ = mem.write_bytes(page, &[0u8; 4096]);
            }
            write_nvme_sqe(&mem, NVME_ASQ, 0x05, 1, 0, NVME_IOCQ1, 0, 0x000f_0001, 0x0000_0001, 0);
            write_nvme_sqe(&mem, NVME_ASQ + 64, 0x01, 2, 0, NVME_IOSQ1, 0, 0x000f_0001, 0x0001_0001, 0);
            write_nvme_sqe(&mem, NVME_ASQ + 128, 0x05, 3, 0, NVME_IOCQ2, 0, 0x000f_0002, 0x0000_0001, 0);
            write_nvme_sqe(&mem, NVME_ASQ + 192, 0x01, 4, 0, NVME_IOSQ2, 0, 0x000f_0002, 0x0002_0001, 0);
            write_nvme_sqe(&mem, NVME_ASQ + 256, 0x00, 0x55, 0, 0, 0, 2, 0, 0);
            write_nvme_sqe(&mem, NVME_ASQ + 320, 0x04, 0x56, 0, 0, 0, 2, 0, 0);
            harness.bar_write(0, 0x24, 4, 0x000f_000f);
            harness.bar_write(0, 0x28, 8, NVME_ASQ);
            harness.bar_write(0, 0x30, 8, NVME_ACQ);
            harness.bar_write(0, 0x14, 4, 1 | (6 << 16) | (4 << 20));
            harness.bar_write(0, 0x1000, 4, 4);
            for (slot, cid) in [(0, 1), (1, 2), (2, 3), (3, 4)] {
                wait_cqe(&mem, NVME_ACQ, slot, cid, "mid-flight setup Create IO queue");
            }

            // Submit 2 valid writes on SQ 2 while holding the first write inside `writev`.
            write_nvme_sqe(&mem, NVME_IOSQ2, 0x01, 0x201, 1, NVME_BUF, 0, 0, 0, 0);
            write_nvme_sqe(&mem, NVME_IOSQ2 + 64, 0x01, 0x202, 1, NVME_BUF, 0, 1, 0, 0);
            faulty_backend.arm_write_hold(Duration::from_millis(25));
            harness.bar_write(0, 0x1010, 4, 2); // SQ 2 tail = 2
            assert!(
                faulty_backend.wait_write_in_flight(WORKER_TIMEOUT),
                "NVMe SQ 2 worker did not enter writev before Delete I/O SQ"
            );

            harness.bar_write(0, 0x1000, 4, 5); // Admin Delete I/O SQ 2 while write is in flight
            wait_cqe(&mem, NVME_ACQ, 4, 0x55, "mid-flight Delete I/O SQ 2");
            let still_in_flight = faulty_backend.write_still_in_flight();
            let mut cq2_before = [0u8; 4096];
            mem.read_bytes(NVME_IOCQ2, &mut cq2_before).unwrap();
            faulty_backend.release_write_hold();
            thread::sleep(Duration::from_millis(if still_in_flight { 5 } else { 2 }));
            let mut cq2_after = [0u8; 4096];
            mem.read_bytes(NVME_IOCQ2, &mut cq2_after).unwrap();
            assert!(
                !still_in_flight,
                "NVMe Delete I/O SQ 2 returned while backend write was still in flight (cq2_changed={})",
                cq2_after != cq2_before
            );
            assert_eq!(
                cq2_after, cq2_before,
                "NVMe SQ 2 worker wrote to deleted CQ 2 after Delete I/O SQ 2 completed"
            );

            harness.bar_write(0, 0x1000, 4, 6); // Admin Delete I/O CQ 2
            wait_cqe(&mem, NVME_ACQ, 5, 0x56, "mid-flight Delete I/O CQ 2");
            mid_flight_deletes += 1;
            real_queue_deletes += 1;

            // Restore fuzz controller state and resume concurrent mutation.
            faulty_backend.set_mode(1);
            harness.reset_and_enable();
            let _ = mem.write_bytes(NVME_ACQ, &[0u8; 4096]);
            let _ = mem.write_bytes(NVME_IOCQ1, &[0u8; 4096]);
            let _ = mem.write_bytes(NVME_IOCQ2, &[0u8; 4096]);
            write_nvme_templates(&mem, &mut rng);
            harness.bar_write(0, 0x24, 4, 0x000f_000f);
            harness.bar_write(0, 0x28, 8, NVME_ASQ);
            harness.bar_write(0, 0x30, 8, NVME_ACQ);
            harness.bar_write(0, 0x14, 4, 1 | (6 << 16) | (4 << 20));
            harness.bar_write(0, 0x1000, 4, 4);
            mutator.resume(corrupt_rings);
        } else if round % 512 == 128 {
            // Live delete and recreate of SQ 2 / CQ 2 during fuzzing; count only real Delete CQEs.
            harness.ensure_mapped_bars();
            harness.bar_write(0, 0x1008, 4, 8); // SQ 1 tail
            harness.bar_write(0, 0x1010, 4, 8); // SQ 2 tail
            harness.bar_write(0, 0x1000, 4, 6); // Admin Delete SQ 2 + Delete CQ 2
            if !corrupt_rings && (harness.bar_read(0, 0x1c, 4) & 1) != 0 {
                let dw3 = mem.read_u32_le(NVME_ACQ + 4 * 16 + 12).unwrap_or(0);
                if (dw3 & (1 << 16)) != 0 && (dw3 & 0xffff) == 5 && (dw3 >> 17) == 0 {
                    real_queue_deletes += 1;
                }
            }
            harness.bar_write(0, 0x1000, 4, 8); // Re-create CQ 2 + SQ 2
        } else if round % 1024 == 384 {
            // Exercise pause/flush (`sync`) under both clean and error-injected backends.
            harness.ensure_mapped_bars();
            harness.bar_write(0, 0x1008, 4, 12);
            let mode = if rng.bool() { 0 } else { rng.pick(&[1, 2]) };
            faulty_backend.set_mode(mode);
            match nvme.sync(Duration::from_millis(200)) {
                Ok(()) => sync_ok += 1,
                Err(_) => sync_err += 1,
            }
            faulty_backend.set_mode(1);
        } else if round % 16 == 0 {
            harness.ensure_mapped_bars();
        }

        match rng.range(10) {
            0..=3 => {
                let db = rng.range(8) as u64;
                let rand_v = rng.next() & 0xffff;
                let val = rng.pick(&[0u64, 1, 2, 4, 8, 15, 16, rand_v]);
                harness.bar_write(0, 0x1000 + db * 4, 4, val);
            }
            4..=5 => {
                let reg = rng.pick(ctrl_regs);
                let rand_u64 = rng.next();
                let val = match reg {
                    0x14 => rng.pick(&[0, 1 | (6 << 16) | (4 << 20), (1 << 14), rand_u64]),
                    0x24 => rng.pick(&[0, 0x000f_000f, 0x00ff_00ff, rand_u64]),
                    0x28 => NVME_ASQ,
                    0x30 => NVME_ACQ,
                    _ => rng.interesting_u64(),
                };
                harness.bar_write(0, reg, rng.pick(&[4, 8]), val);
            }
            6 => {
                let off = if rng.bool() { rng.pick(ctrl_regs) } else { rng.next() & 0x1ffc };
                let _ = harness.bar_read(0, off, rng.pick(&[4, 8]));
            }
            7 => {
                // Include PCIe FLR (offset 0x58 bit 15), BAR probes, and MSI-X BAR 2 writes.
                if rng.bool() {
                    harness.fuzz_config_space(&mut rng, &[0x04, 0x44, 0x58, 0x92]);
                } else {
                    harness.bar_write(2, rng.next() & 0x1fc, 4, rng.interesting_u64());
                }
            }
            8 => mutate_ram(&mem, &mut rng, 0x3_0000),
            _ => write_nvme_templates(&mem, &mut rng),
        }
    }

    mutator.stop();
    faulty_backend.release_write_hold();
    let ram_mut_writes = mutator.writes();
    harness.assert_min_activity("NVMe", rounds);
    let min_nvme_ops = (rounds / 2000).max(10);
    let backend_ops = faulty_backend.ops();
    let backend_errs = faulty_backend.errors_injected();
    println!(
        "pci_device_fuzz[NVMe](rounds={rounds}): backend_ops={backend_ops} errs={backend_errs} \
         q_deletes={real_queue_deletes} mid_flight_deletes={mid_flight_deletes} \
         sync_ok={sync_ok} sync_err={sync_err} ram_mut={ram_mut_writes}"
    );
    assert!(
        backend_ops >= min_nvme_ops,
        "NVMe executed only {backend_ops} backend ops during fuzzing (min {min_nvme_ops})"
    );
    assert!(backend_errs >= 2, "NVMe saw only {backend_errs} injected backend errors");
    assert!(mid_flight_deletes >= 2, "NVMe performed only {mid_flight_deletes} mid-flight SQ deletions");
    assert!(real_queue_deletes >= 4, "NVMe completed only {real_queue_deletes} verified queue deletions");
    assert!(sync_ok >= 2 && sync_err >= 1, "NVMe sync coverage too narrow: ok={sync_ok} err={sync_err}");
    assert!(ram_mut_writes >= 100, "NVMe concurrent RAM mutator wrote only {ram_mut_writes} times");

    // Post-reset verification through PciBus: BAR sizing, Admin Identify, I/O queue create,
    // forced ENOSPC error CQE, clean Write + Flush + Read roundtrip, and clean queue delete.
    faulty_backend.set_mode(0);
    harness.reset_and_enable();
    harness.verify_bar_sizing();
    for page in [NVME_ASQ, NVME_ACQ, NVME_IOSQ1, NVME_IOCQ1, NVME_BUF, NVME_READ_BUF] {
        mem.write_bytes(page, &[0u8; 4096]).unwrap();
    }

    harness.bar_write(0, 0x24, 4, 0x000f_000f);
    harness.bar_write(0, 0x28, 8, NVME_ASQ);
    harness.bar_write(0, 0x30, 8, NVME_ACQ);
    harness.bar_write(0, 0x14, 4, 1 | (6 << 16) | (4 << 20));
    assert_eq!(harness.bar_read(0, 0x1c, 4) & 1, 1, "NVMe CSTS.RDY not set after fuzz + reset");

    // 1. Admin Identify Controller.
    write_nvme_sqe(&mem, NVME_ASQ, 0x06, 0x42, 0, NVME_BUF, 0, 1, 0, 0);
    harness.bar_write(0, 0x1000, 4, 1);
    wait_cqe(&mem, NVME_ACQ, 0, 0x42, "Admin Identify");
    let mut serial = [0u8; 20];
    mem.read_bytes(NVME_BUF + 4, &mut serial).unwrap();
    assert!(
        serial.starts_with(b"GH-NVME-FUZZ"),
        "unexpected NVMe serial after fuzz + reset: {:?}",
        String::from_utf8_lossy(&serial)
    );

    // 2. Admin Create I/O CQ 1 and Create I/O SQ 1.
    write_nvme_sqe(&mem, NVME_ASQ + 64, 0x05, 0x43, 0, NVME_IOCQ1, 0, 0x000f_0001, 0x0000_0001, 0);
    write_nvme_sqe(&mem, NVME_ASQ + 128, 0x01, 0x44, 0, NVME_IOSQ1, 0, 0x000f_0001, 0x0001_0001, 0);
    harness.bar_write(0, 0x1000, 4, 3);
    wait_cqe(&mem, NVME_ACQ, 1, 0x43, "Create I/O CQ 1");
    wait_cqe(&mem, NVME_ACQ, 2, 0x44, "Create I/O SQ 1");

    // 3. Forced ENOSPC I/O Write must return a non-zero NVMe error status instead of wedging.
    faulty_backend.set_mode(2);
    write_nvme_sqe(&mem, NVME_IOSQ1, 0x01, 0x100, 1, NVME_BUF, 0, 0, 0, 0);
    harness.bar_write(0, 0x1008, 4, 1);
    let err_dw3 = wait_cqe_raw(&mem, NVME_IOCQ1, 0, 0x100, "ENOSPC I/O Write");
    assert_ne!(err_dw3 >> 17, 0, "NVMe reported success on ENOSPC write");
    faulty_backend.set_mode(0);

    // 4. Clean I/O Write + Flush + I/O Read roundtrip on LBA 0.
    let mut expected = vec![0u8; lba_bytes];
    for (i, b) in expected.iter_mut().enumerate() {
        *b = (i.wrapping_mul(29).wrapping_add(0x5a) & 0xff) as u8;
    }
    expected[0..16].copy_from_slice(b"NVME_IO_OK_RESET");
    mem.write_bytes(NVME_BUF, &expected).unwrap();
    write_nvme_sqe(&mem, NVME_IOSQ1 + 64, 0x01, 0x101, 1, NVME_BUF, 0, 0, 0, 0);
    harness.bar_write(0, 0x1008, 4, 2);
    wait_cqe(&mem, NVME_IOCQ1, 1, 0x101, "I/O Write");

    nvme.sync(Duration::from_secs(2)).expect("NVMe sync failed after reset");

    write_nvme_sqe(&mem, NVME_IOSQ1 + 128, 0x02, 0x102, 1, NVME_READ_BUF, 0, 0, 0, 0);
    harness.bar_write(0, 0x1008, 4, 3);
    wait_cqe(&mem, NVME_IOCQ1, 2, 0x102, "I/O Read");

    let mut got = vec![0u8; lba_bytes];
    mem.read_bytes(NVME_READ_BUF, &mut got).unwrap();
    assert_eq!(got, expected, "NVMe I/O Read data mismatch after fuzz + reset");

    // 5. Clean Delete I/O SQ 1 + Delete I/O CQ 1 after active I/O.
    write_nvme_sqe(&mem, NVME_ASQ + 192, 0x00, 0x45, 0, 0, 0, 1, 0, 0);
    write_nvme_sqe(&mem, NVME_ASQ + 256, 0x04, 0x46, 0, 0, 0, 1, 0, 0);
    harness.bar_write(0, 0x1000, 4, 5);
    wait_cqe(&mem, NVME_ACQ, 3, 0x45, "Delete I/O SQ 1");
    wait_cqe(&mem, NVME_ACQ, 4, 0x46, "Delete I/O CQ 1");

    assert!(nvme.shutdown());
}
