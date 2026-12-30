// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Randomized stress test for AHCI 1.3.1 (SATA disk + ATAPI CD-ROM) routed through `PciBus`.
//!
//! Exercises concurrent guest RAM mutation against SATA and ATAPI workers, `EIO`/`ENOSPC`
//! backend errors and `sync_disk` (pause/flush) mid-I/O on SATA, and live CD-ROM disc swaps
//! and ejections mid-transfer on ATAPI.

use std::io::Write;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use guesthouse_vmm::gic::FakeIrqSink;
use guesthouse_vmm::layout::{INTID_PCIE_INTA, RAM_BASE};
use guesthouse_vmm::mem::GuestMemory;
use guesthouse_vmm::pci::{AhciConfig, AhciPci, PciBdf, PciDevice};
use guesthouse_vmm::virtio::{BlockBackend, BlockFlushMode, FileBlockBackend};

use crate::{
    DEFAULT_ROUNDS, DEFAULT_SEED, FaultyBlockBackend, PciHarness, RAM_SIZE, RamMutator, Rng, WORKER_TIMEOUT,
    fill_half_random_ram, make_iso, make_iso_tagged, mutate_ram, setting,
};

const AHCI_CLB: u64 = RAM_BASE + 0x1_0000;
const AHCI_FB: u64 = RAM_BASE + 0x1_1000;
const AHCI_CTBA: u64 = RAM_BASE + 0x1_2000;
const AHCI_DATA: u64 = RAM_BASE + 0x2_0000;

#[allow(clippy::too_many_arguments)]
fn write_ahci_cmd(
    mem: &GuestMemory,
    slot: u64,
    atapi: bool,
    write: bool,
    fis: &[u8; 20],
    acmd: &[u8; 16],
    buf_gpa: u64,
    bytes: u32,
) {
    let ctba = AHCI_CTBA + slot * 0x100;
    let prdtl = if bytes > 0 { 1u32 } else { 0 };
    let dw0 = 5u32 | (u32::from(atapi) << 5) | (u32::from(write) << 6) | (prdtl << 16);
    let hdr = AHCI_CLB + slot * 32;
    let _ = mem.write_u32_le(hdr, dw0);
    let _ = mem.write_u32_le(hdr + 4, 0);
    let _ = mem.write_u64_le(hdr + 8, ctba);
    let _ = mem.write_bytes(ctba, fis);
    let _ = mem.write_bytes(ctba + 0x40, acmd);
    if bytes > 0 {
        let _ = mem.write_u64_le(ctba + 0x80, buf_gpa);
        let _ = mem.write_u32_le(ctba + 0x88, 0);
        let _ = mem.write_u32_le(ctba + 0x8c, (bytes - 1) | (1 << 31));
    }
}

fn write_ahci_templates(mem: &GuestMemory, rng: &mut Rng, atapi: bool) {
    for slot in 0..4u64 {
        let mut fis = [0u8; 20];
        fis[0] = 0x27;
        fis[1] = 0x80;
        let mut acmd = [0u8; 16];
        let (cmd, write, bytes) = if atapi {
            let scsi = rng.pick(&[0x00u8, 0x12, 0x25, 0x28, 0x28, 0x43, 0x4a, 0xa8]);
            acmd[0] = scsi;
            acmd[8] = 1;
            (rng.pick(&[0xa0u8, 0xa0, 0xa1, 0x08, 0xe0]), false, if scsi == 0x28 { 2048 } else { 512 })
        } else {
            let ata = rng.pick(&[0x25u8, 0x35, 0xec, 0xea, 0xe7, 0xef, 0x06]);
            fis[12] = 1; // 1 sector
            (ata, ata == 0x35, 512)
        };
        fis[2] = cmd;
        write_ahci_cmd(mem, slot, atapi && cmd == 0xa0, write, &fis, &acmd, AHCI_DATA + slot * 0x1000, bytes);
    }
}

fn fuzz_ahci_controller(
    harness: &PciHarness,
    mem: &GuestMemory,
    rng: &mut Rng,
    rounds: u64,
    atapi: bool,
    mutator: &RamMutator,
    mut on_lifecycle: impl FnMut(u64, &mut Rng),
) {
    let port_regs: &[u64] = &[0x00, 0x04, 0x08, 0x0c, 0x10, 0x14, 0x18, 0x20, 0x2c, 0x30, 0x34, 0x38];
    let hba_regs: &[u64] = &[0x00, 0x04, 0x08, 0x0c, 0x10, 0x24, 0x28];

    for round in 0..rounds {
        if round % 512 == 0 {
            mutator.pause();
            harness.reset_and_enable();
            write_ahci_templates(mem, rng, atapi);
            harness.bar_write(5, 0x04, 4, (1 << 31) | (1 << 1));
            harness.bar_write(5, 0x100, 4, AHCI_CLB);
            harness.bar_write(5, 0x104, 4, AHCI_CLB >> 32);
            harness.bar_write(5, 0x108, 4, AHCI_FB);
            harness.bar_write(5, 0x10c, 4, AHCI_FB >> 32);
            harness.bar_write(5, 0x118, 4, (1 << 4) | 1);
            let corrupt_rings = ((round / 512) % 3) == 2;
            mutator.resume(corrupt_rings);
        } else if round % 512 == 256 {
            harness.ensure_mapped_bars();
            harness.bar_write(5, 0x138, 4, 0xf); // kick active commands right before lifecycle op
            on_lifecycle(round, rng);
        } else if round % 16 == 0 {
            harness.ensure_mapped_bars();
        }

        match rng.range(10) {
            0..=3 => {
                let reg = rng.pick(port_regs);
                let rand_u64 = rng.next();
                let val = match reg {
                    0x38 => rng.pick(&[1u64, 3, 0xf, rand_u64 & 0xffff_ffff]),
                    0x18 => rng.pick(&[0, 1, 1 << 4, (1 << 4) | 1, 1 << 3, rand_u64]),
                    0x2c => rng.pick(&[0, 1, 4, rand_u64]),
                    0x00 => AHCI_CLB,
                    0x04 => AHCI_CLB >> 32,
                    0x08 => AHCI_FB,
                    0x0c => AHCI_FB >> 32,
                    _ => rng.interesting_u64(),
                };
                harness.bar_write(5, 0x100 + reg, 4, val);
            }
            4..=5 => {
                let reg = rng.pick(hba_regs);
                let rand_u64 = rng.next();
                let val = if reg == 0x04 {
                    rng.pick(&[1 << 31, (1 << 31) | 2, 1, 0, rand_u64])
                } else {
                    rng.interesting_u64()
                };
                harness.bar_write(5, reg, 4, val);
            }
            6 => {
                let off = rng.next() & 0x3fc;
                let _ = harness.bar_read(5, off, rng.pick(&[1, 2, 4]));
            }
            7 => harness.fuzz_config_space(rng, &[0x04, 0x44, 0x52, 0x54, 0x90, 0x92]),
            8 => mutate_ram(mem, rng, 0x3_0000),
            _ => write_ahci_templates(mem, rng, atapi),
        }
    }
    mutator.pause();
    harness.assert_min_activity(if atapi { "AHCI-ATAPI" } else { "AHCI-SATA" }, rounds);
}

fn ahci_wait_slot0(harness: &PciHarness) {
    let deadline = Instant::now() + WORKER_TIMEOUT;
    while (harness.bar_read(5, 0x138, 4) & 1) != 0 {
        assert!(Instant::now() < deadline, "AHCI slot 0 did not complete after fuzz + reset");
        thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn ahci_survives_random_mmio_config_concurrent_ram_errors_disc_swap_and_reset() {
    let _panics = crate::panic_guard::PanicGuard::install();
    let rounds = setting("FUZZ_ROUNDS", DEFAULT_ROUNDS);
    let seed = setting("FUZZ_SEED", DEFAULT_SEED) ^ 0x4148_4349;
    let mut rng = Rng::new(seed);
    let mem = Arc::new(GuestMemory::new(RAM_SIZE).unwrap());
    fill_half_random_ram(&mem, &mut rng);

    // 3a. SATA disk controller with concurrent RAM mutation, EIO/ENOSPC errors, and sync_disk.
    let mut disk_file = tempfile::NamedTempFile::new().unwrap();
    let mut disk_bytes = vec![0u8; 256 << 10];
    disk_bytes[0..16].copy_from_slice(b"SATA_DISK_MAGIC!");
    disk_file.write_all(&disk_bytes).unwrap();
    disk_file.flush().unwrap();
    let raw_backend: Arc<dyn BlockBackend> = Arc::new(
        FileBlockBackend::open(
            disk_file.path(),
            "GH-SATA-FUZZ".to_string(),
            BlockFlushMode::None,
            false,
            false,
        )
        .unwrap(),
    );
    let faulty_backend = Arc::new(FaultyBlockBackend::new(raw_backend));
    faulty_backend.set_mode(1);
    let sata = Arc::new(
        AhciPci::with_disk(
            PciBdf::new(0, 3, 0),
            INTID_PCIE_INTA + 3,
            Arc::clone(&faulty_backend) as Arc<dyn BlockBackend>,
            Arc::clone(&mem),
            Arc::new(FakeIrqSink::new()),
        )
        .unwrap(),
    );
    let sata_bus = PciHarness::new(Arc::clone(&sata) as Arc<dyn PciDevice>);
    let sata_mutator = RamMutator::spawn(
        Arc::clone(&mem),
        seed ^ 0x5341_5441,
        vec![AHCI_DATA, AHCI_DATA + 0x1000, AHCI_DATA + 0x2000, AHCI_DATA + 0x3000],
        vec![AHCI_CLB, AHCI_FB, AHCI_CTBA],
    );
    let sata_rounds = rounds / 2 + 1;
    let mut sata_syncs = 0u64;
    fuzz_ahci_controller(&sata_bus, &mem, &mut rng, sata_rounds, false, &sata_mutator, |_, r| {
        if r.range(4) == 0 {
            faulty_backend.set_mode(2);
        }
        let _ = sata.sync_disk(Duration::from_millis(200));
        sata_syncs += 1;
        faulty_backend.set_mode(1);
    });
    sata_mutator.stop();
    let sata_ops = faulty_backend.ops();
    let sata_errs = faulty_backend.errors_injected();
    let sata_mut_writes = sata_mutator.writes();
    let min_sata_ops = (sata_rounds / 2000).max(5);
    println!(
        "pci_device_fuzz[AHCI-SATA](rounds={sata_rounds}): backend_ops={sata_ops} errs={sata_errs} \
         syncs={sata_syncs} ram_mut={sata_mut_writes}"
    );
    assert!(
        sata_ops >= min_sata_ops,
        "AHCI-SATA executed only {sata_ops} backend ops during fuzzing (min {min_sata_ops})"
    );
    assert!(sata_errs >= 2, "AHCI-SATA saw only {sata_errs} injected backend errors");
    assert!(sata_syncs >= 2, "AHCI-SATA ran only {sata_syncs} sync_disk calls");
    assert!(sata_mut_writes >= 100, "AHCI-SATA RAM mutator wrote only {sata_mut_writes} times");

    faulty_backend.set_mode(0);
    sata_bus.reset_and_enable();
    sata_bus.verify_bar_sizing();
    sata_bus.bar_write(5, 0x04, 4, (1 << 31) | (1 << 1));
    sata_bus.bar_write(5, 0x100, 4, AHCI_CLB);
    sata_bus.bar_write(5, 0x104, 4, AHCI_CLB >> 32);
    sata_bus.bar_write(5, 0x108, 4, AHCI_FB);
    sata_bus.bar_write(5, 0x10c, 4, AHCI_FB >> 32);
    sata_bus.bar_write(5, 0x118, 4, (1 << 4) | 1);

    // Forced ENOSPC WRITE DMA EXT must halt the port per AHCI 1.3.1 §6.2.2.1 (leaving PxCI
    // intact with PxIS.TFES and PxTFD.ERR set), then recover cleanly after PxCMD.ST cycle.
    let mut write_fis = [0u8; 20];
    write_fis[0] = 0x27;
    write_fis[1] = 0x80;
    write_fis[2] = 0x35; // WRITE DMA EXT
    write_fis[7] = 0x40; // LBA
    write_fis[12] = 1; // 1 sector
    let mut expected_sector = [0u8; 512];
    expected_sector[0..16].copy_from_slice(b"SATA_AFTER_RESET");
    mem.write_bytes(AHCI_DATA, &expected_sector).unwrap();
    write_ahci_cmd(&mem, 0, false, true, &write_fis, &[0u8; 16], AHCI_DATA, 512);
    faulty_backend.set_mode(2);
    sata_bus.bar_write(5, 0x138, 4, 1);
    let err_deadline = Instant::now() + WORKER_TIMEOUT;
    while (sata_bus.bar_read(5, 0x110, 4) & (1 << 30)) == 0 {
        assert!(Instant::now() < err_deadline, "AHCI PxIS.TFES did not fire on ENOSPC write");
        thread::sleep(Duration::from_millis(1));
    }
    assert_ne!(sata_bus.bar_read(5, 0x120, 4) & 1, 0, "AHCI PxTFD.ERR not set on ENOSPC write");
    assert_ne!(sata_bus.bar_read(5, 0x138, 4) & 1, 0, "AHCI PxCI bit 0 should remain set on fatal error");
    // AHCI error recovery: stop port (clear PxCMD.ST), clear PxIS, restart port.
    sata_bus.bar_write(5, 0x118, 4, 1 << 4);
    sata_bus.bar_write(5, 0x110, 4, 0xffff_ffff);
    sata_bus.bar_write(5, 0x118, 4, (1 << 4) | 1);
    faulty_backend.set_mode(0);

    // Clean WRITE DMA EXT + sync_disk + READ DMA EXT roundtrip on LBA 0.
    write_ahci_cmd(&mem, 0, false, true, &write_fis, &[0u8; 16], AHCI_DATA, 512);
    sata_bus.bar_write(5, 0x138, 4, 1);
    ahci_wait_slot0(&sata_bus);
    sata.sync_disk(Duration::from_secs(2)).expect("AHCI sync_disk failed after reset");

    let mut read_fis = [0u8; 20];
    read_fis[0] = 0x27;
    read_fis[1] = 0x80;
    read_fis[2] = 0x25; // READ DMA EXT
    read_fis[7] = 0x40; // LBA
    read_fis[12] = 1; // 1 sector
    mem.write_bytes(AHCI_DATA, &[0u8; 512]).unwrap();
    write_ahci_cmd(&mem, 0, false, false, &read_fis, &[0u8; 16], AHCI_DATA, 512);
    sata_bus.bar_write(5, 0x138, 4, 1);
    ahci_wait_slot0(&sata_bus);
    let mut got = [0u8; 512];
    mem.read_bytes(AHCI_DATA, &mut got).unwrap();
    assert_eq!(&got[0..16], b"SATA_AFTER_RESET", "SATA read mismatch after fuzz + reset");

    // Cancelling an in-flight read by clearing PxCMD.ST must prevent the worker from writing
    // into guest RAM that the guest reuses after the port stops.
    let reused_marker = [0x5au8; 512];
    mem.write_bytes(AHCI_DATA, &[0u8; 512]).unwrap();
    write_ahci_cmd(&mem, 0, false, false, &read_fis, &[0u8; 16], AHCI_DATA, 512);
    faulty_backend.arm_read_hold(Duration::from_secs(2));
    sata_bus.bar_write(5, 0x138, 4, 1);
    assert!(
        faulty_backend.wait_read_in_flight(WORKER_TIMEOUT),
        "AHCI read did not reach backend for cancellation check"
    );
    sata_bus.bar_write(5, 0x118, 4, 1 << 4); // clear PxCMD.ST to cancel slot 0
    mem.write_bytes(AHCI_DATA, &reused_marker).unwrap();
    faulty_backend.release_read_hold();
    sata.wait_quiet(WORKER_TIMEOUT).expect("AHCI worker did not settle after read cancellation");
    mem.read_bytes(AHCI_DATA, &mut got).unwrap();
    assert_eq!(got, reused_marker, "cancelled AHCI read overwrote guest RAM after PxCMD.ST cleared");

    // Cancelling an in-flight write and immediately restarting the port + reusing slot 0 for a
    // new held read must NOT allow the stale write completion to clear PxCI for the new slot 0.
    let mut reused_write = [0u8; 512];
    reused_write[0..16].copy_from_slice(b"SATA_REUSED_SLOT");
    mem.write_bytes(AHCI_DATA + 512, &reused_write).unwrap();
    sata_bus.bar_write(5, 0x118, 4, (1 << 4) | 1);
    write_ahci_cmd(&mem, 0, false, true, &write_fis, &[0u8; 16], AHCI_DATA + 512, 512);
    faulty_backend.arm_write_hold(Duration::from_secs(2));
    sata_bus.bar_write(5, 0x138, 4, 1);
    assert!(
        faulty_backend.wait_write_in_flight(WORKER_TIMEOUT),
        "AHCI write did not reach backend for stale-commit slot reuse check"
    );
    sata_bus.bar_write(5, 0x118, 4, 1 << 4); // clear PxCMD.ST to cancel slot 0 write
    sata_bus.bar_write(5, 0x118, 4, (1 << 4) | 1); // restart port BEFORE releasing cancelled write
    mem.write_bytes(AHCI_DATA, &[0u8; 512]).unwrap();
    write_ahci_cmd(&mem, 0, false, false, &read_fis, &[0u8; 16], AHCI_DATA, 512);
    faulty_backend.arm_read_hold(Duration::from_secs(2));
    sata_bus.bar_write(5, 0x138, 4, 1); // reuse slot 0 while cancelled write is still held

    faulty_backend.release_write_hold();
    let read_started = faulty_backend.wait_read_in_flight(WORKER_TIMEOUT);
    let ci_during_read = sata_bus.bar_read(5, 0x138, 4);
    faulty_backend.release_read_hold();
    assert!(read_started, "reused AHCI slot 0 read did not reach backend");
    assert_eq!(
        ci_during_read & 1,
        1,
        "cancelled AHCI write prematurely completed newly reused slot 0 (PxCI=0x{ci_during_read:x})"
    );
    ahci_wait_slot0(&sata_bus);
    mem.read_bytes(AHCI_DATA, &mut got).unwrap();
    assert_eq!(&got[0..16], b"SATA_REUSED_SLOT", "SATA read failed after cancellation + slot reuse");
    assert!(sata.shutdown_disk());

    // 3b. ATAPI CD-ROM controller with concurrent RAM mutation and mid-transfer disc swaps/ejects.
    let (iso_a, iso_a_bytes) = make_iso(16);
    let (iso_b, _iso_b_bytes) = make_iso_tagged(16, b"FUZZ_CDROM_SWAP!", 53);
    let cdrom = Arc::new(
        AhciPci::new(
            AhciConfig {
                bdf: PciBdf::new(0, 4, 0),
                intx_intid: INTID_PCIE_INTA,
                ports: vec![Some(iso_a.path().to_path_buf())],
            },
            Arc::clone(&mem),
            Arc::new(FakeIrqSink::new()),
        )
        .unwrap(),
    );
    let cdrom_bus = PciHarness::new(Arc::clone(&cdrom) as Arc<dyn PciDevice>);
    let atapi_mutator = RamMutator::spawn(
        Arc::clone(&mem),
        seed ^ 0x4154_4150,
        vec![AHCI_DATA, AHCI_DATA + 0x1000, AHCI_DATA + 0x2000, AHCI_DATA + 0x3000],
        vec![AHCI_CLB, AHCI_FB, AHCI_CTBA],
    );
    let cd_rounds = rounds / 2 + 1;
    let mut disc_swaps = 0u64;
    let mut disc_ejects = 0u64;
    fuzz_ahci_controller(&cdrom_bus, &mem, &mut rng, cd_rounds, true, &atapi_mutator, |round, r| {
        let force = r.bool();
        match (round / 512) % 3 {
            0 => {
                if cdrom.change_disc(0, Some(iso_b.path()), true).is_ok() {
                    disc_swaps += 1;
                }
            }
            1 => {
                if cdrom.eject_disc(0, force).is_ok() {
                    disc_ejects += 1;
                }
                let _ = cdrom.change_disc(0, Some(iso_a.path()), true);
                disc_swaps += 1;
            }
            _ => {
                if cdrom.change_disc(0, Some(iso_a.path()), force).is_ok() {
                    disc_swaps += 1;
                }
            }
        }
    });
    atapi_mutator.stop();
    let cd_bytes = cdrom.cd_rd_bytes();
    let atapi_mut_writes = atapi_mutator.writes();
    println!(
        "pci_device_fuzz[AHCI-ATAPI](rounds={cd_rounds}): cd_rd_bytes={cd_bytes} \
         swaps={disc_swaps} ejects={disc_ejects} ram_mut={atapi_mut_writes}"
    );
    assert!(cd_bytes >= 2048, "AHCI ATAPI read only {cd_bytes} B during fuzzing");
    assert!(disc_swaps >= 2, "AHCI ATAPI performed only {disc_swaps} disc swaps");
    assert!(atapi_mut_writes >= 100, "AHCI ATAPI RAM mutator wrote only {atapi_mut_writes} times");

    cdrom.change_disc(0, Some(iso_a.path()), true).expect("re-insert ISO A after fuzz");
    cdrom_bus.reset_and_enable();
    cdrom_bus.verify_bar_sizing();
    cdrom_bus.bar_write(5, 0x04, 4, (1 << 31) | (1 << 1));
    cdrom_bus.bar_write(5, 0x100, 4, AHCI_CLB);
    cdrom_bus.bar_write(5, 0x104, 4, AHCI_CLB >> 32);
    cdrom_bus.bar_write(5, 0x108, 4, AHCI_FB);
    cdrom_bus.bar_write(5, 0x10c, 4, AHCI_FB >> 32);
    cdrom_bus.bar_write(5, 0x118, 4, (1 << 4) | 1);

    let mut pkt_fis = [0u8; 20];
    pkt_fis[0] = 0x27;
    pkt_fis[1] = 0x80;
    pkt_fis[2] = 0xa0; // PACKET
    pkt_fis[3] = 0x01; // DMA
    let mut cdb = [0u8; 16];
    cdb[0] = 0x28; // READ(10) LBA 0, 1 sector
    cdb[8] = 1;
    mem.write_bytes(AHCI_DATA, &[0u8; 2048]).unwrap();
    write_ahci_cmd(&mem, 0, true, false, &pkt_fis, &cdb, AHCI_DATA, 2048);
    cdrom_bus.bar_write(5, 0x138, 4, 1);
    ahci_wait_slot0(&cdrom_bus);
    let mut got_cd = vec![0u8; 2048];
    mem.read_bytes(AHCI_DATA, &mut got_cd).unwrap();
    assert_eq!(&got_cd[..], &iso_a_bytes[0..2048], "AHCI CD-ROM read mismatch after fuzz + reset");
}
