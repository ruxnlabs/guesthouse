// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Randomized stress test for `X86PFlash` (ROM + file-backed SMM-only NVRAM) and the Q35/ICH9
//! SMM chipset (`SmmCoordinator`, `Q35HostBridge`, `Ich9LpcBridge`, `Ich9PmDevice`,
//! `ApmSmiPort`, and `FwCfg` `"etc/smi/*"` negotiation) with concurrent background flushing.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread;
use std::time::Instant;

use guesthouse_vmm::VmmError;
use guesthouse_vmm::arch::x86_64::{
    ApmSmiPort, Ich9LpcBridge, Ich9PmDevice, Q35HostBridge, SMI_FEATURE_BROADCAST, SmiInjector, SmiTarget,
    SmmCoordinator, SmmMemoryController, SmmMemoryLayout, X86PFlash, with_vcpu_smm_context,
};
use guesthouse_vmm::devices::FwCfg;
use guesthouse_vmm::devices::fw_cfg::FW_CFG_FILE_DIR;
use guesthouse_vmm::layout::RAM_BASE;
use guesthouse_vmm::mem::GuestMemory;
use guesthouse_vmm::pci::PciDevice;
use guesthouse_vmm::pio::PioDevice;
use guesthouse_vmm::traits::{IrqChip, MmioDevice, MsiMessage};

use crate::{Rng, WORKER_TIMEOUT};

const SECTOR_SIZE: usize = 4096;
const ROM_SECTORS: usize = 4;
const NVRAM_SECTORS: usize = 8;
const CANARY_SECTOR: usize = 7;
const LOW_RAM_SIZE: u64 = 256 << 20;

const MCH_EXT_TSEG: u16 = 0x50;
const MCH_SMRAM: u16 = 0x9d;
const MCH_ESMRAMC: u16 = 0x9e;
const D_OPEN: u64 = 0x40;
const D_CLS: u64 = 0x20;
const D_LCK: u64 = 0x10;
const G_SMRAME: u64 = 0x08;
const E_SMERR: u64 = 0x40;
const T_EN: u64 = 0x01;

const LPC_GEN_PMCON_1: u16 = 0xa0;
const SMI_LOCK: u64 = 0x10;
const PM_SMI_EN: u16 = 0x30;
const GBL_SMI_EN: u32 = 1 << 0;
const APMC_EN: u32 = 1 << 5;

const FW_CFG_DMA_CTL_READ: u32 = 0x02;
const FW_CFG_DMA_CTL_SELECT: u32 = 0x08;
const FW_CFG_DMA_CTL_WRITE: u32 = 0x10;
const REG_DMA_HI: u64 = 0x10;

struct NoopIrqChip;

impl IrqChip for NoopIrqChip {
    fn set_irq_line(&self, _irq: u32, _level: bool) -> Result<(), VmmError> {
        Ok(())
    }

    fn send_msi_message(&self, _msg: MsiMessage) -> Result<(), VmmError> {
        Ok(())
    }
}

struct FuzzSmmMemCtrl {
    fail_next: AtomicBool,
    apply_ok: AtomicU64,
    apply_err: AtomicU64,
    reset_calls: AtomicU64,
}

impl FuzzSmmMemCtrl {
    fn new() -> Self {
        Self {
            fail_next: AtomicBool::new(false),
            apply_ok: AtomicU64::new(0),
            apply_err: AtomicU64::new(0),
            reset_calls: AtomicU64::new(0),
        }
    }
}

impl SmmMemoryController for FuzzSmmMemCtrl {
    fn apply_smm_memory_map(&self, _layout: &SmmMemoryLayout) -> Result<(), VmmError> {
        if self.fail_next.swap(false, Ordering::AcqRel) {
            self.apply_err.fetch_add(1, Ordering::Relaxed);
            return Err(VmmError::Busy);
        }
        self.apply_ok.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    fn reset_smm_memory_map(&self, _layout: &SmmMemoryLayout) -> Result<(), VmmError> {
        self.reset_calls.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }
}

struct FuzzSmiInjector {
    current: AtomicU64,
    broadcast: AtomicU64,
}

impl FuzzSmiInjector {
    fn new() -> Self {
        Self { current: AtomicU64::new(0), broadcast: AtomicU64::new(0) }
    }
}

impl SmiInjector for FuzzSmiInjector {
    fn inject_smi(&self, target: SmiTarget) -> Result<(), VmmError> {
        match target {
            SmiTarget::CurrentVcpu => self.current.fetch_add(1, Ordering::Relaxed),
            SmiTarget::Broadcast => self.broadcast.fetch_add(1, Ordering::Relaxed),
        };
        Ok(())
    }
}

fn dma_exec(fw: &FwCfg, mem: &GuestMemory, desc_gpa: u64, ctrl: u32, len: u32, addr: u64) -> u32 {
    let mut req = [0u8; 16];
    req[0..4].copy_from_slice(&ctrl.to_be_bytes());
    req[4..8].copy_from_slice(&len.to_be_bytes());
    req[8..16].copy_from_slice(&addr.to_be_bytes());
    mem.write_bytes(desc_gpa, &req).unwrap();
    fw.write(REG_DMA_HI, 8, desc_gpa.swap_bytes());
    let mut st = [0u8; 4];
    mem.read_bytes(desc_gpa, &mut st).unwrap();
    u32::from_be_bytes(st)
}

fn find_fw_cfg_file(fw: &FwCfg, mem: &GuestMemory, wanted: &str) -> u16 {
    let desc = RAM_BASE + 0x100;
    let buf = RAM_BASE + 0x1000;
    assert_eq!(
        dma_exec(
            fw,
            mem,
            desc,
            (u32::from(FW_CFG_FILE_DIR) << 16) | FW_CFG_DMA_CTL_SELECT | FW_CFG_DMA_CTL_READ,
            4,
            buf
        ),
        0
    );
    let mut c = [0u8; 4];
    mem.read_bytes(buf, &mut c).unwrap();
    let count = u32::from_be_bytes(c) as usize;
    let total = 4 + count * 64;
    assert_eq!(
        dma_exec(
            fw,
            mem,
            desc,
            (u32::from(FW_CFG_FILE_DIR) << 16) | FW_CFG_DMA_CTL_SELECT | FW_CFG_DMA_CTL_READ,
            total as u32,
            buf,
        ),
        0
    );
    let mut dir = vec![0u8; total];
    mem.read_bytes(buf, &mut dir).unwrap();
    for i in 0..count {
        let e = &dir[4 + i * 64..4 + (i + 1) * 64];
        let sel = u16::from_be_bytes([e[4], e[5]]);
        let nul = e[8..].iter().position(|&b| b == 0).unwrap();
        if std::str::from_utf8(&e[8..8 + nul]).unwrap() == wanted {
            return sel;
        }
    }
    panic!("fw_cfg entry {wanted} not found");
}

fn read_flash_slice(flash: &X86PFlash, offset: u64, len: usize) -> Vec<u8> {
    let mut out = vec![0u8; len];
    for (i, b) in out.iter_mut().enumerate() {
        *b = flash.read(offset + i as u64, 1) as u8;
    }
    out
}

fn reset_flash_to_array(nvram: &X86PFlash, base: u64) {
    // An out-of-bounds write exits any multi-step command phase (`Buffer`/`Count`/`Erase`/`Confirm`),
    // followed by `0xff` returning the state machine to `Phase::Array`.
    nvram.write((NVRAM_SECTORS * SECTOR_SIZE) as u64, 1, 0xff);
    nvram.write(base, 1, 0xff);
}

pub fn run(rounds: u64, seed: u64) {
    let mut rng = Rng::new(seed);
    let dir = tempfile::tempdir().unwrap();
    let rom_path = dir.path().join("OVMF_CODE.fd");
    let nvram_path = dir.path().join("OVMF_VARS.fd");

    let rom_orig: Vec<u8> =
        (0..ROM_SECTORS * SECTOR_SIZE).map(|i| (i as u8).wrapping_mul(29) ^ 0x5a).collect();
    std::fs::write(&rom_path, &rom_orig).unwrap();
    std::fs::write(&nvram_path, vec![0xffu8; NVRAM_SECTORS * SECTOR_SIZE]).unwrap();

    let rom = X86PFlash::open_rom(&rom_path).unwrap();
    let nvram = Arc::new(X86PFlash::open_nvram(&nvram_path, true).unwrap());

    // Plant a known canary in sector 7 from inside SMM. Non-SMM writes must never alter it.
    let canary_base = (CANARY_SECTOR * SECTOR_SIZE) as u64;
    let canary_bytes = *b"SMM-ONLY-CANARY-PROTECTED-32BYTE";
    with_vcpu_smm_context(0, true, || {
        for (i, &b) in canary_bytes.iter().enumerate() {
            nvram.write(canary_base + i as u64, 1, 0x40);
            nvram.write(canary_base + i as u64, 1, u64::from(b));
        }
        nvram.write(canary_base, 1, 0xff);
    });
    nvram.flush().unwrap();

    let mem = Arc::new(GuestMemory::new_shm(RAM_BASE, 1 << 20).unwrap());
    let fw_cfg = Arc::new(FwCfg::new(2, Arc::clone(&mem)));
    let mem_ctrl = Arc::new(FuzzSmmMemCtrl::new());
    let smi_inj = Arc::new(FuzzSmiInjector::new());
    let smm = Arc::new(SmmCoordinator::new(
        Arc::clone(&mem_ctrl) as Arc<dyn SmmMemoryController>,
        Arc::clone(&smi_inj) as Arc<dyn SmiInjector>,
        LOW_RAM_SIZE,
    ));
    smm.install_fw_cfg(&fw_cfg);

    let mch = Q35HostBridge::new_with_smm(Arc::clone(&smm));
    let lpc = Ich9LpcBridge::new_with_smm(Arc::clone(&smm));
    let poweroffs = Arc::new(AtomicU64::new(0));
    let po = Arc::clone(&poweroffs);
    let pm = Ich9PmDevice::new_with_smm(
        Arc::new(NoopIrqChip),
        Arc::new(move || {
            po.fetch_add(1, Ordering::Relaxed);
        }),
        Some(Arc::clone(&smm)),
    );
    let apm = ApmSmiPort::new(Arc::clone(&smm));

    let sel_req = find_fw_cfg_file(&fw_cfg, &mem, "etc/smi/requested-features");
    let sel_ok = find_fw_cfg_file(&fw_cfg, &mem, "etc/smi/features-ok");

    // Background flusher thread competing with guest SMM CFI programming.
    let stop_flush = Arc::new(AtomicBool::new(false));
    let bg_flushes = Arc::new(AtomicU64::new(0));
    let flusher = {
        let nv = Arc::clone(&nvram);
        let stop = Arc::clone(&stop_flush);
        let cnt = Arc::clone(&bg_flushes);
        thread::Builder::new()
            .name("pflash-flusher".into())
            .spawn(move || {
                while !stop.load(Ordering::Acquire) {
                    nv.flush().expect("background pflash flush failed");
                    cnt.fetch_add(1, Ordering::Relaxed);
                    thread::yield_now();
                }
            })
            .unwrap()
    };

    let mut smm_programs = 0u64;
    let mut smm_erases = 0u64;
    let mut smm_buf_writes = 0u64;
    let mut smram_locks = 0u64;
    let mut smi_negotiations = 0u64;
    let mut mch_locked = false;
    let mut smi_locked_gbl: Option<u32> = None;

    // Cap disk-flushing erase/buffer cycles so runtime stays under a second while hitting
    // every CFI transition and concurrent flush interaction.
    let mut flash_sync_ops = 0u64;
    let work_rounds = (rounds * 3 / 10).max(150);
    let min_bg_flushes = (work_rounds / 600).clamp(3, 10);
    let reset_stride = (work_rounds / 6).clamp(25, 200);
    let deadline = Instant::now() + WORKER_TIMEOUT;
    let mut step = 0u64;

    while step < work_rounds
        || (bg_flushes.load(Ordering::Relaxed) < min_bg_flushes && Instant::now() < deadline)
    {
        match rng.range(16) {
            0..=2 => {
                // SMM CFI operations on NVRAM sectors 0..CANARY_SECTOR.
                let sector = rng.range(CANARY_SECTOR);
                let base = (sector * SECTOR_SIZE) as u64;
                with_vcpu_smm_context((step & 1) as u32, true, || match rng.range(6) {
                    0..=1 => {
                        // Run of single-byte programs within one sector without a trailing 0xff
                        // commit so dirty sectors race the live background flusher; read back via
                        // non-SMM array view to check flash AND semantics without flushing.
                        reset_flash_to_array(&nvram, base);
                        let off = base + (rng.range(SECTOR_SIZE - 8) as u64);
                        let mut before = [0u8; 4];
                        let mut vals = [0u8; 4];
                        for j in 0..4usize {
                            before[j] = nvram.read(off + j as u64, 1) as u8;
                            vals[j] = rng.next() as u8;
                        }
                        for (j, &val) in vals.iter().enumerate() {
                            nvram.write(off + j as u64, 1, rng.pick(&[0x10u64, 0x40]));
                            nvram.write(off + j as u64, 1, u64::from(val));
                            smm_programs += 1;
                        }
                        with_vcpu_smm_context(1, false, || {
                            for j in 0..4usize {
                                let after = nvram.read(off + j as u64, 1) as u8;
                                assert_eq!(
                                    after,
                                    before[j] & vals[j],
                                    "pflash byte program did not AND new bits with existing flash byte"
                                );
                            }
                        });
                    }
                    2 if flash_sync_ops < 40 => {
                        // Sector erase (0x20 + 0xd0) and verify bytes reset to 0xff.
                        reset_flash_to_array(&nvram, base);
                        nvram.write(base, 1, 0x20);
                        nvram.write(base, 1, 0xd0);
                        nvram.write(base, 1, 0xff);
                        assert_eq!(nvram.read(base, 4), 0xffff_ffff, "erased sector did not read 0xff");
                        smm_erases += 1;
                        flash_sync_ops += 1;
                    }
                    3 if flash_sync_ops < 60 => {
                        // Buffered write (0xe8 + count + payload + 0xd0).
                        reset_flash_to_array(&nvram, base);
                        let count = rng.pick(&[3usize, 15, 31]);
                        let start = base + ((rng.range(16) * 256) as u64);
                        nvram.write(base, 1, 0xe8);
                        nvram.write(base, 1, count as u64);
                        for j in 0..=count {
                            nvram.write(start + j as u64, 1, rng.next() & 0xff);
                        }
                        nvram.write(base, 1, 0xd0);
                        smm_buf_writes += 1;
                        flash_sync_ops += 1;
                    }
                    4 => {
                        // Query / Identify / Status / Clear status / Read-Array + out-of-bounds.
                        let cmd = rng.pick(&[0x98u64, 0x90, 0x70, 0x50, 0xff, 0xf0, 0x20, 0xe8, 0xaa]);
                        let off = if rng.bool() {
                            base + rng.range(64) as u64
                        } else {
                            (NVRAM_SECTORS * SECTOR_SIZE + 8) as u64
                        };
                        nvram.write(off, rng.pick(&[1usize, 2, 4, 8]), cmd);
                        let _ = nvram.read(off, rng.pick(&[1usize, 2, 4, 8]));
                    }
                    _ => {
                        // Put flash into CFI query mode, then verify a non-SMM reader STILL sees Array!
                        reset_flash_to_array(&nvram, canary_base);
                        nvram.write(canary_base, 1, 0x98);
                        assert_eq!(nvram.read(0x10, 1), u64::from(b'Q'), "SMM CFI query did not return 'Q'");
                        with_vcpu_smm_context(1, false, || {
                            let seen = read_flash_slice(&nvram, canary_base, canary_bytes.len());
                            assert_eq!(
                                seen.as_slice(),
                                &canary_bytes,
                                "non-SMM reader did not see array bytes while SMM was in CFI query"
                            );
                        });
                        nvram.write(canary_base, 1, 0xff);
                    }
                });
            }
            3..=4 => {
                // Non-SMM tamper attempts on SMM-only NVRAM (including canary sector) and ROM writes.
                with_vcpu_smm_context(0, false, || {
                    let off = canary_base + (rng.range(canary_bytes.len()) as u64);
                    nvram.write(off, 1, 0x20);
                    nvram.write(off, 1, 0xd0);
                    nvram.write(off, 1, 0x40);
                    nvram.write(off, 1, 0x00);
                    let seen = read_flash_slice(&nvram, canary_base, canary_bytes.len());
                    assert_eq!(seen.as_slice(), &canary_bytes, "non-SMM write modified SMM-only NVRAM");

                    // ROM bank rejects writes too.
                    let rom_off = rng.range(ROM_SECTORS * SECTOR_SIZE) as u64;
                    rom.write(rom_off, 1, 0x20);
                    rom.write(rom_off, 1, 0xd0);
                    rom.write(rom_off, 1, 0xff);
                    assert_eq!(rom.read(rom_off, 1), u64::from(rom_orig[rom_off as usize]), "ROM mutated");
                });
            }
            5..=8 => {
                // Q35 MCH SMRAM / ESMRAMC / EXT_TSEG fuzzing + D_LCK permanence and remap-failure checks.
                let smram_before = mch.config_read(MCH_SMRAM, 1);
                let err_before = mem_ctrl.apply_err.load(Ordering::Relaxed);
                let inject_err = rng.range(10) == 0;
                if inject_err {
                    mem_ctrl.fail_next.store(true, Ordering::Release);
                }
                match rng.range(5) {
                    0 => {
                        let bits = rng.pick(&[
                            G_SMRAME,
                            G_SMRAME | D_OPEN,
                            G_SMRAME | D_CLS,
                            G_SMRAME | D_LCK,
                            G_SMRAME | D_LCK | D_OPEN,
                            0,
                        ]);
                        mch.config_write(MCH_SMRAM, 1, bits);
                    }
                    1 => {
                        let bits = rng.pick(&[T_EN, T_EN | 0x04, 0x06 | T_EN, E_SMERR, 0xff]);
                        mch.config_write(MCH_ESMRAMC, 1, bits);
                    }
                    2 => {
                        let ext = rng.pick(&[0u64, 1, 8, 16, 64, 0xffff]);
                        mch.config_write(MCH_EXT_TSEG, 2, ext);
                    }
                    3 => {
                        mch.config_write(0x60, 1, rng.next() & 1);
                    }
                    _ => {
                        let off = rng.range(252) as u16;
                        let sz = rng.pick(&[1usize, 2, 4]);
                        let _ = mch.config_read(off, sz);
                        mch.config_write(off, sz, rng.next());
                    }
                }
                mem_ctrl.fail_next.store(false, Ordering::Release);
                let cur_smram = mch.config_read(MCH_SMRAM, 1);
                if mem_ctrl.apply_err.load(Ordering::Relaxed) > err_before {
                    assert_eq!(
                        cur_smram, smram_before,
                        "Q35 MCH SMRAM register changed despite failed SMM memory remap"
                    );
                    assert_ne!(
                        mch.config_read(MCH_ESMRAMC, 1) & E_SMERR,
                        0,
                        "Q35 MCH did not latch E_SMERR after failed SMM memory remap"
                    );
                }
                if mch_locked {
                    assert_ne!(cur_smram & D_LCK, 0, "Q35 SMRAM D_LCK cleared without reset");
                    assert_eq!(cur_smram & D_OPEN, 0, "Q35 SMRAM D_OPEN set while D_LCK active");
                } else if cur_smram & D_LCK != 0 {
                    mch_locked = true;
                    smram_locks += 1;
                }
            }
            9..=11 => {
                // ICH9 LPC SMI_LOCK + PM SMI_EN / APM SW-SMI fuzzing + SMI_LOCK/APMC_EN invariants.
                match rng.range(8) {
                    0 => {
                        lpc.config_write(LPC_GEN_PMCON_1, 1, SMI_LOCK);
                        if smi_locked_gbl.is_none() {
                            smi_locked_gbl = Some(pm.pio_read(PM_SMI_EN, 4) & GBL_SMI_EN);
                        }
                    }
                    1..=2 => {
                        let val =
                            rng.pick(&[GBL_SMI_EN | APMC_EN, GBL_SMI_EN | APMC_EN, GBL_SMI_EN, APMC_EN, 0]);
                        pm.pio_write(PM_SMI_EN, 4, val);
                    }
                    3..=4 => {
                        // Write APM control 0xB2 and verify SW-SMI fires iff GBL_SMI_EN & APMC_EN.
                        let smi_en = pm.pio_read(PM_SMI_EN, 4);
                        let before_smis = smi_inj.current.load(Ordering::Relaxed)
                            + smi_inj.broadcast.load(Ordering::Relaxed);
                        apm.pio_write(0, 1, rng.pick(&[0x00u32, 0x01, 0xf0, 0xf1, 0x55]));
                        let after_smis = smi_inj.current.load(Ordering::Relaxed)
                            + smi_inj.broadcast.load(Ordering::Relaxed);
                        let expected_inc =
                            u64::from((smi_en & (GBL_SMI_EN | APMC_EN)) == (GBL_SMI_EN | APMC_EN));
                        assert_eq!(
                            after_smis,
                            before_smis + expected_inc,
                            "APM SW-SMI injection did not match SMI_EN=0x{smi_en:x}"
                        );
                        apm.pio_write(1, 1, rng.next() as u32 & 0xff);
                        let _ = apm.pio_read(0, 2);
                    }
                    5..=6 => {
                        // Random PM1 / SMI_STS / timer PIO accesses.
                        let off = rng.pick(&[0u16, 2, 4, 8, 0x30, 0x34]);
                        let sz = rng.pick(&[1usize, 2, 4]);
                        if rng.bool() {
                            let _ = pm.pio_read(off, sz);
                        } else {
                            pm.pio_write(off, sz, rng.next() as u32);
                        }
                    }
                    _ => {
                        // Clear SMI_STS W1C.
                        pm.pio_write(0x34, 4, 0xffff_ffff);
                    }
                }
                if let Some(expected_gbl) = smi_locked_gbl {
                    let actual_gbl = pm.pio_read(PM_SMI_EN, 4) & GBL_SMI_EN;
                    assert_eq!(actual_gbl, expected_gbl, "GBL_SMI_EN changed after SMI_LOCK was latched");
                }
            }
            12..=13 => {
                // Negotiate etc/smi/requested-features + read etc/smi/features-ok via fw_cfg DMA.
                let desc = RAM_BASE + 0x200;
                let buf = RAM_BASE + 0x300;
                let req_val = rng.pick(&[0u64, SMI_FEATURE_BROADCAST, 0x2, u64::MAX]);
                mem.write_bytes(buf, &req_val.to_le_bytes()).unwrap();
                let st = dma_exec(
                    &fw_cfg,
                    &mem,
                    desc,
                    (u32::from(sel_req) << 16) | FW_CFG_DMA_CTL_SELECT | FW_CFG_DMA_CTL_WRITE,
                    8,
                    buf,
                );
                assert_eq!(st, 0);
                let st = dma_exec(
                    &fw_cfg,
                    &mem,
                    desc,
                    (u32::from(sel_ok) << 16) | FW_CFG_DMA_CTL_SELECT | FW_CFG_DMA_CTL_READ,
                    1,
                    buf,
                );
                assert_eq!(st, 0);
                let mut ok_byte = [0u8; 1];
                mem.read_bytes(buf, &mut ok_byte).unwrap();
                if ok_byte[0] == 1 {
                    smi_negotiations += 1;
                }
            }
            _ => {
                // Full chipset + flash reset so D_LCK / SMI_LOCK / features-ok unlock cleanly.
                if step.is_multiple_of(reset_stride) || mch_locked || smi_locked_gbl == Some(0) {
                    mch.reset();
                    lpc.reset();
                    pm.reset();
                    apm.reset();
                    fw_cfg.reset();
                    mch_locked = false;
                    smi_locked_gbl = None;
                    assert!(smm.is_power_on_layout(), "SMM layout did not return to power-on on reset");
                }
            }
        }
        if step >= work_rounds {
            thread::yield_now();
        }
        step += 1;
    }

    // Exercise a per-sector program-vs-flush race without a trailing 0xff commit, then let the
    // live flusher finish without touching that sector again so a dropped re-dirty stays on disk.
    with_vcpu_smm_context(0, true, || {
        for sector in 0..CANARY_SECTOR {
            let base = (sector * SECTOR_SIZE) as u64;
            reset_flash_to_array(&nvram, base);
            nvram.write(base, 1, 0x20);
            nvram.write(base, 1, 0xd0);
            nvram.write(base, 1, 0xff);
        }
        let race_deadline = Instant::now() + WORKER_TIMEOUT;
        for sector in 0..CANARY_SECTOR {
            let base = (sector * SECTOR_SIZE) as u64;
            for off in 0..512u64 {
                nvram.write(base + off, 1, 0x40);
                nvram.write(base + off, 1, 0xaa ^ (off & 0xff));
            }
            // Wait for the live background flusher to finish any in-flight flush of this sector,
            // then compare disk vs array before another sector write can re-dirty or heal it.
            let done_at = bg_flushes.load(Ordering::Relaxed) + 2;
            while bg_flushes.load(Ordering::Relaxed) < done_at && Instant::now() < race_deadline {
                thread::yield_now();
            }
            nvram.flush().expect("sector race pflash flush failed");
            let array_now =
                with_vcpu_smm_context(0, false, || read_flash_slice(&nvram, 0, NVRAM_SECTORS * SECTOR_SIZE));
            let disk_now = std::fs::read(&nvram_path).unwrap();
            assert_eq!(
                disk_now, array_now,
                "backing NVRAM file diverged from flash array after concurrent flush race (sector {sector})"
            );
        }
    });

    stop_flush.store(true, Ordering::Release);
    flusher.join().unwrap();

    // Verify no concurrent program-vs-flush race left stale bytes in the backing NVRAM file.
    // Read via non-SMM context so we observe the in-memory array without triggering a 0xff commit.
    nvram.flush().expect("post-chaos pflash flush failed");
    let array_after_chaos =
        with_vcpu_smm_context(0, false, || read_flash_slice(&nvram, 0, NVRAM_SECTORS * SECTOR_SIZE));
    let disk_after_chaos = std::fs::read(&nvram_path).unwrap();
    assert_eq!(
        disk_after_chaos, array_after_chaos,
        "backing NVRAM file diverged from flash array after concurrent flush races"
    );

    let non_smm_rejections = nvram.rejected_non_smm_writes();
    let total_smis = smi_inj.current.load(Ordering::Relaxed) + smi_inj.broadcast.load(Ordering::Relaxed);
    let broadcast_smis = smi_inj.broadcast.load(Ordering::Relaxed);
    let remap_errs = mem_ctrl.apply_err.load(Ordering::Relaxed);
    let flushes = bg_flushes.load(Ordering::Relaxed);

    let min_prog = (work_rounds / 30).max(4);
    let min_erase = (work_rounds / 600).min(10);
    let min_buf = (work_rounds / 600).min(10);
    let min_non_smm = (work_rounds / 30).max(4);
    let min_locks = work_rounds / 1200;
    let min_smis = work_rounds / 300;
    let min_bcast = work_rounds / 1200;
    let min_neg = work_rounds / 1200;
    let min_remap_err = work_rounds / 1200;

    assert!(smm_programs >= min_prog, "too few SMM flash byte programs: {smm_programs} < {min_prog}");
    assert!(smm_erases >= min_erase, "too few SMM flash sector erases: {smm_erases} < {min_erase}");
    assert!(smm_buf_writes >= min_buf, "too few SMM flash buffer writes: {smm_buf_writes} < {min_buf}");
    assert!(
        non_smm_rejections >= min_non_smm,
        "too few rejected non-SMM writes: {non_smm_rejections} < {min_non_smm}"
    );
    assert!(flushes >= min_bg_flushes, "too few concurrent background flushes: {flushes} < {min_bg_flushes}");
    assert!(smram_locks >= min_locks, "too few SMRAM D_LCK transitions: {smram_locks} < {min_locks}");
    assert!(total_smis >= min_smis, "too few SW-SMI injections: {total_smis} < {min_smis}");
    assert!(
        broadcast_smis >= min_bcast,
        "too few broadcast SW-SMI injections: {broadcast_smis} < {min_bcast}"
    );
    assert!(
        smi_negotiations >= min_neg,
        "too few fw_cfg SMI feature negotiations: {smi_negotiations} < {min_neg}"
    );
    assert!(
        remap_errs >= min_remap_err,
        "too few injected MCH remap failures: {remap_errs} < {min_remap_err}"
    );

    // Deterministic post-reset verification.
    mem_ctrl.fail_next.store(false, Ordering::Release);
    mch.reset();
    lpc.reset();
    pm.reset();
    apm.reset();
    fw_cfg.reset();
    MmioDevice::reset(&*nvram);
    MmioDevice::reset(&rom);

    assert!(smm.is_power_on_layout(), "SMM layout not power-on after final reset");
    assert_eq!(mch.config_read(MCH_SMRAM, 1) & D_LCK, 0, "D_LCK stayed set after reset");
    assert_eq!(lpc.config_read(LPC_GEN_PMCON_1, 1) & SMI_LOCK, 0, "SMI_LOCK stayed set after reset");
    assert_eq!(read_flash_slice(&rom, 0, rom_orig.len()), rom_orig, "ROM image changed");

    // Verify NVRAM persistence across erase + buffer write + byte program + flush + reopen.
    let verify_sig = *b"POST-RESET-PFLASH-NVRAM-VERIFIED";
    with_vcpu_smm_context(0, true, || {
        nvram.write(canary_base, 1, 0x20);
        nvram.write(canary_base, 1, 0xd0);
        nvram.write(canary_base, 1, 0xe8);
        nvram.write(canary_base, 1, (verify_sig.len() - 1) as u64);
        for (i, &b) in verify_sig.iter().enumerate() {
            nvram.write(canary_base + i as u64, 1, u64::from(b));
        }
        nvram.write(canary_base, 1, 0xd0);
        nvram.write(canary_base, 1, 0xff);
    });
    nvram.flush().unwrap();
    assert_eq!(read_flash_slice(&nvram, canary_base, verify_sig.len()).as_slice(), &verify_sig);

    // Non-SMM write after reset must still be rejected.
    let rej_before = nvram.rejected_non_smm_writes();
    with_vcpu_smm_context(0, false, || {
        nvram.write(canary_base, 1, 0x40);
        nvram.write(canary_base, 1, 0x00);
    });
    assert!(nvram.rejected_non_smm_writes() > rej_before);
    assert_eq!(read_flash_slice(&nvram, canary_base, verify_sig.len()).as_slice(), &verify_sig);

    // Drop and reopen the file-backed NVRAM to verify durability on disk.
    drop(nvram);
    let reopened = X86PFlash::open_nvram(&nvram_path, true).unwrap();
    assert_eq!(
        read_flash_slice(&reopened, canary_base, verify_sig.len()).as_slice(),
        &verify_sig,
        "flushed NVRAM bytes did not persist across reopen"
    );

    // Post-reset SMM broadcast negotiation + lock + broadcast SW-SMI check.
    let desc = RAM_BASE + 0x200;
    let buf = RAM_BASE + 0x300;
    mem.write_bytes(buf, &SMI_FEATURE_BROADCAST.to_le_bytes()).unwrap();
    assert_eq!(
        dma_exec(
            &fw_cfg,
            &mem,
            desc,
            (u32::from(sel_req) << 16) | FW_CFG_DMA_CTL_SELECT | FW_CFG_DMA_CTL_WRITE,
            8,
            buf
        ),
        0
    );
    assert_eq!(
        dma_exec(
            &fw_cfg,
            &mem,
            desc,
            (u32::from(sel_ok) << 16) | FW_CFG_DMA_CTL_SELECT | FW_CFG_DMA_CTL_READ,
            1,
            buf
        ),
        0
    );
    let mut ok = [0u8; 1];
    mem.read_bytes(buf, &mut ok).unwrap();
    assert_eq!(ok[0], 1, "post-reset SMI broadcast negotiation failed");

    pm.pio_write(PM_SMI_EN, 4, GBL_SMI_EN | APMC_EN);
    lpc.config_write(LPC_GEN_PMCON_1, 1, SMI_LOCK);
    mch.config_write(MCH_SMRAM, 1, G_SMRAME | D_LCK);
    let bcast_before = smi_inj.broadcast.load(Ordering::Relaxed);
    apm.pio_write(0, 1, 0x42);
    assert_eq!(smi_inj.broadcast.load(Ordering::Relaxed), bcast_before + 1, "broadcast SW-SMI not injected");
    // Attempting to unlock D_LCK or clear GBL_SMI_EN must fail.
    mch.config_write(MCH_SMRAM, 1, G_SMRAME | D_OPEN);
    assert_ne!(mch.config_read(MCH_SMRAM, 1) & D_LCK, 0);
    pm.pio_write(PM_SMI_EN, 4, 0);
    assert_ne!(pm.pio_read(PM_SMI_EN, 4) & GBL_SMI_EN, 0);
    eprintln!(
        "platform_fuzz/pflash_smm: prog={smm_programs} erase={smm_erases} buf={smm_buf_writes} \
         non_smm_rej={non_smm_rejections} bg_flushes={flushes} locks={smram_locks} \
         smis={total_smis} bcast={broadcast_smis} neg={smi_negotiations} remap_err={remap_errs}"
    );
}
