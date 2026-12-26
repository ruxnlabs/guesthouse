// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Randomized stress test for `FwCfg` (MMIO 64-bit & split 32-bit DMA, x86 `FwCfgPio`,
//! multi-chunk file-backed direct boot streaming, writable + re-entrant callbacks, malformed
//! DMA rejection, and concurrent guest-RAM mutation).

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Instant;

use guesthouse_vmm::arch::x86_64::FwCfgPio;
use guesthouse_vmm::devices::FwCfg;
use guesthouse_vmm::devices::fw_cfg::{
    FW_CFG_CMDLINE_DATA, FW_CFG_FILE_DIR, FW_CFG_ID, FW_CFG_INITRD_DATA, FW_CFG_KERNEL_DATA,
    FW_CFG_KERNEL_SIZE, FW_CFG_SIGNATURE,
};
use guesthouse_vmm::layout::RAM_BASE;
use guesthouse_vmm::mem::GuestMemory;
use guesthouse_vmm::pio::PioDevice;
use guesthouse_vmm::traits::MmioDevice;

use crate::{RamMutator, Rng, WORKER_TIMEOUT};

const RAM_SIZE: usize = 2 << 20;
const REG_DATA: u64 = 0x00;
const REG_SELECTOR: u64 = 0x08;
const REG_DMA_HI: u64 = 0x10;
const REG_DMA_LO: u64 = 0x14;

const DMA_CTL_ERROR: u32 = 0x01;
const DMA_CTL_READ: u32 = 0x02;
const DMA_CTL_SKIP: u32 = 0x04;
const DMA_CTL_SELECT: u32 = 0x08;
const DMA_CTL_WRITE: u32 = 0x10;

// > 64 KiB `FW_CFG_DMA_CHUNK_SIZE` so multi-chunk file streaming is always exercised.
const KERNEL_LEN: usize = 96 * 1024 + 137;
const INITRD_LEN: usize = 72 * 1024 + 53;

fn dma_exec(
    fw: &FwCfg,
    mem: &GuestMemory,
    desc_gpa: u64,
    ctrl: u32,
    len: u32,
    addr: u64,
    split: bool,
) -> u32 {
    let mut req = [0u8; 16];
    req[0..4].copy_from_slice(&ctrl.to_be_bytes());
    req[4..8].copy_from_slice(&len.to_be_bytes());
    req[8..16].copy_from_slice(&addr.to_be_bytes());
    mem.write_bytes(desc_gpa, &req).unwrap();
    if split {
        let hi = ((desc_gpa >> 32) as u32).swap_bytes();
        let lo = (desc_gpa as u32).swap_bytes();
        fw.write(REG_DMA_HI, 4, u64::from(hi));
        fw.write(REG_DMA_LO, 4, u64::from(lo));
    } else {
        fw.write(REG_DMA_HI, 8, desc_gpa.swap_bytes());
    }
    let mut st = [0u8; 4];
    mem.read_bytes(desc_gpa, &mut st).unwrap();
    u32::from_be_bytes(st)
}

fn find_file_selector(fw: &FwCfg, mem: &GuestMemory, name: &str) -> u16 {
    let desc = RAM_BASE + 0x100;
    let buf = RAM_BASE + 0x1000;
    assert_eq!(
        dma_exec(
            fw,
            mem,
            desc,
            (u32::from(FW_CFG_FILE_DIR) << 16) | DMA_CTL_SELECT | DMA_CTL_READ,
            4,
            buf,
            false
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
            (u32::from(FW_CFG_FILE_DIR) << 16) | DMA_CTL_SELECT | DMA_CTL_READ,
            total as u32,
            buf,
            false,
        ),
        0
    );
    let mut dir = vec![0u8; total];
    mem.read_bytes(buf, &mut dir).unwrap();
    for i in 0..count {
        let e = &dir[4 + i * 64..4 + (i + 1) * 64];
        let sel = u16::from_be_bytes([e[4], e[5]]);
        let nul = e[8..].iter().position(|&b| b == 0).unwrap();
        if std::str::from_utf8(&e[8..8 + nul]).unwrap() == name {
            return sel;
        }
    }
    panic!("fw_cfg file {name} not found");
}

pub fn run(rounds: u64, seed: u64) {
    let mut rng = Rng::new(seed);
    let mem = Arc::new(GuestMemory::new_shm(RAM_BASE, RAM_SIZE).unwrap());
    let dir = tempfile::tempdir().unwrap();
    let kernel_path = dir.path().join("vmlinuz");
    let initrd_path = dir.path().join("initrd.img");

    let mut kernel_bytes = vec![0u8; KERNEL_LEN];
    rng.fill(&mut kernel_bytes);
    let mut initrd_bytes = vec![0u8; INITRD_LEN];
    rng.fill(&mut initrd_bytes);
    std::fs::write(&kernel_path, &kernel_bytes).unwrap();
    std::fs::write(&initrd_path, &initrd_bytes).unwrap();

    let fw = Arc::new(FwCfg::new(4, Arc::clone(&mem)));
    fw.set_direct_boot(&kernel_path, Some(&initrd_path), Some("console=ttyS0 quiet")).unwrap();
    fw.set_bootorder(&["/pci@i0cf8/nvme@2/namespace@1".into()]);
    fw.add_string("opt/fuzz-ro", "readonly-static-payload");

    let rw_count = Arc::new(AtomicU64::new(0));
    let rw_bytes = Arc::new(AtomicU64::new(0));
    let rw_last = Arc::new(Mutex::new(Vec::<u8>::new()));
    {
        let cnt = Arc::clone(&rw_count);
        let bytes_cnt = Arc::clone(&rw_bytes);
        let last = Arc::clone(&rw_last);
        fw.add_writable_file(
            "opt/fuzz-rw",
            vec![0u8; 64],
            Arc::new(move |bytes: &[u8]| {
                cnt.fetch_add(1, Ordering::Relaxed);
                bytes_cnt.fetch_add(bytes.len() as u64, Ordering::Relaxed);
                *last.lock().unwrap() = bytes.to_vec();
            }),
        );
    }

    // Re-entrant callback verifies FwCfg releases its inner lock before invoking callbacks.
    let reentrant_count = Arc::new(AtomicU64::new(0));
    {
        let fw_weak = Arc::downgrade(&fw);
        let cnt = Arc::clone(&reentrant_count);
        let bytes_cnt = Arc::clone(&rw_bytes);
        fw.add_writable_file(
            "opt/fuzz-reentrant",
            vec![0u8; 16],
            Arc::new(move |bytes: &[u8]| {
                if let Some(dev) = fw_weak.upgrade() {
                    assert_eq!(dev.read(REG_DMA_HI, 8), u64::from_le_bytes(*b"QEMU CFG"));
                    cnt.fetch_add(1, Ordering::Relaxed);
                    bytes_cnt.fetch_add(bytes.len() as u64, Ordering::Relaxed);
                }
            }),
        );
    }

    let pio = FwCfgPio::new(Arc::clone(&fw));
    let sel_rw = find_file_selector(&fw, &mem, "opt/fuzz-rw");
    let sel_re = find_file_selector(&fw, &mem, "opt/fuzz-reentrant");
    let sel_ro = find_file_selector(&fw, &mem, "opt/fuzz-ro");

    let desc_gpa = RAM_BASE + 0x2000;
    let buf_gpa = RAM_BASE + 0x1_0000;
    let chaos_read_buf = RAM_BASE + 0x10_0000;
    // Focus concurrent RAM mutations on two hot descriptor pages so the mutator frequently races
    // live big-endian DMA descriptor fields (including the length word at +4).
    let chaos_pages = vec![RAM_BASE + 0x2000, RAM_BASE + 0x3000];
    let mutator = RamMutator::spawn(Arc::clone(&mem), seed ^ 0xdead_beef, chaos_pages);

    let mut dma_reads_ok = 0u64;
    let mut file_stream_reads = 0u64;
    let mut dma_writes_ok = 0u64;
    let mut dma_errors_checked = 0u64;
    let mut pio_reads_ok = 0u64;
    let mut resets = 0u64;

    // Phase 1: structured valid + invalid operations (mutator paused so assertions are exact).
    let structured_rounds = (rounds / 8).max(50);
    for _ in 0..structured_rounds {
        let split = rng.bool();
        match rng.range(10) {
            0..=2 => {
                // Valid DMA reads (including multi-chunk file streaming and skip+read).
                match rng.range(5) {
                    0 => {
                        let st = dma_exec(
                            &fw,
                            &mem,
                            desc_gpa,
                            (u32::from(FW_CFG_SIGNATURE) << 16) | DMA_CTL_SELECT | DMA_CTL_READ,
                            4,
                            buf_gpa,
                            split,
                        );
                        assert_eq!(st, 0);
                        let mut sig = [0u8; 4];
                        mem.read_bytes(buf_gpa, &mut sig).unwrap();
                        assert_eq!(&sig, b"QEMU");
                        dma_reads_ok += 1;
                    }
                    1 => {
                        let st = dma_exec(
                            &fw,
                            &mem,
                            desc_gpa,
                            (u32::from(FW_CFG_KERNEL_DATA) << 16) | DMA_CTL_SELECT | DMA_CTL_READ,
                            KERNEL_LEN as u32,
                            buf_gpa,
                            split,
                        );
                        assert_eq!(st, 0);
                        let mut head = [0u8; 16];
                        let mut tail = [0u8; 16];
                        mem.read_bytes(buf_gpa, &mut head).unwrap();
                        mem.read_bytes(buf_gpa + (KERNEL_LEN - 16) as u64, &mut tail).unwrap();
                        assert_eq!(&head, &kernel_bytes[..16]);
                        assert_eq!(&tail, &kernel_bytes[KERNEL_LEN - 16..]);
                        dma_reads_ok += 1;
                        file_stream_reads += 1;
                    }
                    2 => {
                        let skip = (rng.range(64 * 1024)) as u32;
                        let st = dma_exec(
                            &fw,
                            &mem,
                            desc_gpa,
                            (u32::from(FW_CFG_INITRD_DATA) << 16) | DMA_CTL_SELECT | DMA_CTL_SKIP,
                            skip,
                            0,
                            split,
                        );
                        assert_eq!(st, 0);
                        let st = dma_exec(&fw, &mem, desc_gpa, DMA_CTL_READ, 32, buf_gpa, split);
                        assert_eq!(st, 0);
                        let mut chunk = [0u8; 32];
                        mem.read_bytes(buf_gpa, &mut chunk).unwrap();
                        assert_eq!(&chunk, &initrd_bytes[skip as usize..skip as usize + 32]);
                        dma_reads_ok += 1;
                        file_stream_reads += 1;
                    }
                    3 => {
                        let st = dma_exec(
                            &fw,
                            &mem,
                            desc_gpa,
                            (u32::from(FW_CFG_CMDLINE_DATA) << 16) | DMA_CTL_SELECT | DMA_CTL_READ,
                            20,
                            buf_gpa,
                            split,
                        );
                        assert_eq!(st, 0);
                        dma_reads_ok += 1;
                    }
                    _ => {
                        let st = dma_exec(
                            &fw,
                            &mem,
                            desc_gpa,
                            (u32::from(FW_CFG_FILE_DIR) << 16) | DMA_CTL_SELECT | DMA_CTL_READ,
                            68,
                            buf_gpa,
                            split,
                        );
                        assert_eq!(st, 0);
                        dma_reads_ok += 1;
                    }
                }
            }
            3..=4 => {
                // Valid DMA writes to writable & re-entrant files.
                if rng.bool() {
                    let mut payload = [0u8; 64];
                    rng.fill(&mut payload);
                    mem.write_bytes(buf_gpa, &payload).unwrap();
                    let st = dma_exec(
                        &fw,
                        &mem,
                        desc_gpa,
                        (u32::from(sel_rw) << 16) | DMA_CTL_SELECT | DMA_CTL_WRITE,
                        64,
                        buf_gpa,
                        split,
                    );
                    assert_eq!(st, 0);
                    assert_eq!(rw_last.lock().unwrap().as_slice(), &payload);
                    dma_writes_ok += 1;
                } else {
                    let mut payload = [0u8; 16];
                    rng.fill(&mut payload);
                    mem.write_bytes(buf_gpa, &payload).unwrap();
                    let st = dma_exec(
                        &fw,
                        &mem,
                        desc_gpa,
                        (u32::from(sel_re) << 16) | DMA_CTL_SELECT | DMA_CTL_WRITE,
                        16,
                        buf_gpa,
                        split,
                    );
                    assert_eq!(st, 0);
                    dma_writes_ok += 1;
                }
            }
            5..=7 => {
                // Malformed DMA descriptors: MUST return DMA_CTL_ERROR.
                let (ctrl, len, addr) = match rng.range(7) {
                    0 => (
                        (u32::from(FW_CFG_SIGNATURE) << 16) | DMA_CTL_SELECT | DMA_CTL_READ | DMA_CTL_WRITE,
                        4,
                        buf_gpa,
                    ),
                    1 => (
                        (u32::from(FW_CFG_SIGNATURE) << 16) | DMA_CTL_SELECT | DMA_CTL_READ | DMA_CTL_SKIP,
                        4,
                        buf_gpa,
                    ),
                    2 => (
                        (u32::from(FW_CFG_SIGNATURE) << 16) | DMA_CTL_SELECT | DMA_CTL_READ | 0x0000_0100,
                        4,
                        buf_gpa,
                    ),
                    3 => ((0x7fffu32 << 16) | DMA_CTL_SELECT | DMA_CTL_READ, 4, buf_gpa),
                    4 => ((u32::from(sel_ro) << 16) | DMA_CTL_SELECT | DMA_CTL_WRITE, 8, buf_gpa),
                    5 => ((u32::from(sel_rw) << 16) | DMA_CTL_SELECT | DMA_CTL_WRITE, 65, buf_gpa),
                    _ => (
                        (u32::from(FW_CFG_SIGNATURE) << 16) | DMA_CTL_SELECT | DMA_CTL_READ,
                        33 << 20,
                        buf_gpa,
                    ),
                };
                let st = dma_exec(&fw, &mem, desc_gpa, ctrl, len, addr, split);
                assert_eq!(
                    st, DMA_CTL_ERROR,
                    "malformed fw_cfg DMA (ctrl=0x{ctrl:08x}, len={len}) did not return ERROR (got 0x{st:08x})"
                );
                dma_errors_checked += 1;
            }
            8 => {
                // PIO selector + data byte streaming + PIO DMA signature check.
                pio.pio_write(0, 2, u32::from(FW_CFG_SIGNATURE));
                let sig = [
                    pio.pio_read(1, 1) as u8,
                    pio.pio_read(1, 1) as u8,
                    pio.pio_read(1, 1) as u8,
                    pio.pio_read(1, 1) as u8,
                ];
                assert_eq!(&sig, b"QEMU");
                assert_eq!(pio.pio_read(4, 4), u32::from_le_bytes(*b"QEMU"));
                assert_eq!(pio.pio_read(8, 4), u32::from_le_bytes(*b" CFG"));
                pio_reads_ok += 1;
            }
            _ => {
                // Periodic reset inside structured phase.
                if resets < 6 {
                    fw.reset();
                    resets += 1;
                }
            }
        }
    }

    // Phase 2: concurrent RAM mutator chaos against MMIO, PIO, and live big-endian DMA execution.
    let rw_bytes_before_chaos = rw_bytes.load(Ordering::Relaxed);
    mutator.resume();
    let chaos_rounds = (rounds / 4).max(100);
    let min_mut_writes = (chaos_rounds / 10).clamp(50, 500);
    let min_chaos_write_bytes = (chaos_rounds * 2).clamp(128, 4_096);
    let min_chaos_read_bytes = (chaos_rounds * 2).clamp(128, 4_096);
    let reset_stride = (chaos_rounds / 5).clamp(25, 500);
    let deadline = Instant::now() + WORKER_TIMEOUT;
    let mut chaos_read_bytes = 0u64;
    let mut step = 0u64;
    while step < chaos_rounds
        || ((mutator.writes() < min_mut_writes
            || rw_bytes.load(Ordering::Relaxed) - rw_bytes_before_chaos < min_chaos_write_bytes
            || chaos_read_bytes < min_chaos_read_bytes)
            && Instant::now() < deadline)
    {
        match rng.range(6) {
            0..=1 => {
                // Trigger DMA on a descriptor inside the live mutated pages; write a valid
                // big-endian descriptor before most triggers so real reads/writes actually race
                // concurrent mutator writes to its control and length fields.
                let d_gpa =
                    RAM_BASE + 0x2000 + (rng.range(2) as u64) * 0x1000 + rng.pick(&[0u64, 16, 32, 48]);
                let valid_read_len = if rng.range(4) != 0 {
                    let (sel, ctl, len, target) = rng.pick(&[
                        (sel_rw, DMA_CTL_WRITE, 64u32, buf_gpa),
                        (sel_re, DMA_CTL_WRITE, 16u32, buf_gpa),
                        (FW_CFG_FILE_DIR, DMA_CTL_READ, 128u32, chaos_read_buf),
                        (FW_CFG_KERNEL_DATA, DMA_CTL_READ, 128u32, chaos_read_buf),
                    ]);
                    if ctl == DMA_CTL_READ {
                        let _ = mem.write_u64_le(chaos_read_buf, u64::MAX);
                    }
                    let mut req = [0u8; 16];
                    req[0..4].copy_from_slice(&((u32::from(sel) << 16) | DMA_CTL_SELECT | ctl).to_be_bytes());
                    req[4..8].copy_from_slice(&len.to_be_bytes());
                    req[8..16].copy_from_slice(&target.to_be_bytes());
                    let _ = mem.write_bytes(d_gpa, &req);
                    (ctl == DMA_CTL_READ).then_some(u64::from(len))
                } else {
                    None
                };
                if rng.bool() {
                    fw.write(REG_DMA_HI, 8, d_gpa.swap_bytes());
                } else {
                    pio.pio_write(4, 4, ((d_gpa >> 32) as u32).swap_bytes());
                    pio.pio_write(8, 4, (d_gpa as u32).swap_bytes());
                }
                if let Some(len) = valid_read_len
                    && mem.read_u64_le(chaos_read_buf) != Some(u64::MAX)
                {
                    chaos_read_bytes += len;
                }
            }
            2 => {
                let sel = rng.pick(&[
                    FW_CFG_SIGNATURE,
                    FW_CFG_ID,
                    FW_CFG_KERNEL_SIZE,
                    FW_CFG_FILE_DIR,
                    sel_rw,
                    sel_re,
                    sel_ro,
                    0x7fff,
                ]);
                fw.write(REG_SELECTOR, rng.pick(&[1usize, 2, 4]), u64::from(sel.swap_bytes()));
                let _ = fw.read(REG_DATA, rng.pick(&[1usize, 2, 4, 8]));
            }
            3 => {
                let off = rng.pick(&[0u64, 4, 8, 12, 16, 20, 24]);
                let sz = rng.pick(&[0usize, 1, 2, 4, 8]);
                if rng.bool() {
                    let _ = fw.read(off, sz);
                } else {
                    fw.write(off, sz, rng.next());
                }
            }
            4 => {
                let off = rng.pick(&[0u16, 1, 2, 4, 8, 12]);
                let sz = rng.pick(&[1usize, 2, 4]);
                if rng.bool() {
                    let _ = pio.pio_read(off, sz);
                } else {
                    pio.pio_write(off, sz, rng.next() as u32);
                }
            }
            _ => {
                if step.is_multiple_of(reset_stride) {
                    fw.reset();
                    resets += 1;
                }
            }
        }
        if step >= chaos_rounds {
            thread::yield_now();
        }
        step += 1;
    }
    mutator.pause();
    let mutator_writes = mutator.writes();
    let chaos_write_bytes = rw_bytes.load(Ordering::Relaxed) - rw_bytes_before_chaos;
    mutator.stop();

    let min_dma_reads = (structured_rounds / 10).max(5);
    let min_file_reads = (structured_rounds / 100).max(1);
    let min_dma_writes = (structured_rounds / 25).max(2);
    let min_dma_errs = (structured_rounds / 16).max(3);
    let min_pio_reads = (structured_rounds / 25).max(2);
    let min_resets = (structured_rounds / 500).clamp(2, 5);
    assert!(dma_reads_ok >= min_dma_reads, "too few fw_cfg DMA reads: {dma_reads_ok} < {min_dma_reads}");
    assert!(
        file_stream_reads >= min_file_reads,
        "too few file-backed DMA stream reads: {file_stream_reads} < {min_file_reads}"
    );
    assert!(dma_writes_ok >= min_dma_writes, "too few fw_cfg DMA writes: {dma_writes_ok} < {min_dma_writes}");
    assert!(
        rw_count.load(Ordering::Relaxed) + reentrant_count.load(Ordering::Relaxed) >= min_dma_writes,
        "too few writable callback invocations"
    );
    assert!(
        dma_errors_checked >= min_dma_errs,
        "too few malformed DMA error checks: {dma_errors_checked} < {min_dma_errs}"
    );
    assert!(pio_reads_ok >= min_pio_reads, "too few FwCfgPio checks: {pio_reads_ok} < {min_pio_reads}");
    assert!(
        mutator_writes >= min_mut_writes,
        "too few concurrent RAM mutator writes: {mutator_writes} < {min_mut_writes}"
    );
    assert!(
        chaos_write_bytes >= min_chaos_write_bytes,
        "too few real fw_cfg DMA write bytes in chaos phase: {chaos_write_bytes} < {min_chaos_write_bytes}"
    );
    assert!(
        chaos_read_bytes >= min_chaos_read_bytes,
        "too few real fw_cfg DMA read bytes in chaos phase: {chaos_read_bytes} < {min_chaos_read_bytes}"
    );
    assert!(resets >= min_resets, "too few fw_cfg resets: {resets} < {min_resets}");

    // Phase 3: deterministic post-reset verification.
    // Write a non-zero pattern right before reset so reset's zeroing is guaranteed to be observed.
    mem.write_bytes(buf_gpa, &[0x5au8; 64]).unwrap();
    assert_eq!(
        dma_exec(
            &fw,
            &mem,
            desc_gpa,
            (u32::from(sel_rw) << 16) | DMA_CTL_SELECT | DMA_CTL_WRITE,
            64,
            buf_gpa,
            false
        ),
        0
    );
    fw.reset();
    assert_eq!(fw.read(REG_DMA_HI, 8), u64::from_le_bytes(*b"QEMU CFG"));
    assert_eq!(pio.pio_read(4, 4), u32::from_le_bytes(*b"QEMU"));
    assert_eq!(pio.pio_read(8, 4), u32::from_le_bytes(*b" CFG"));

    // Writable file contents must be zeroed by reset.
    assert_eq!(
        dma_exec(
            &fw,
            &mem,
            desc_gpa,
            (u32::from(sel_rw) << 16) | DMA_CTL_SELECT | DMA_CTL_READ,
            64,
            buf_gpa,
            false
        ),
        0
    );
    let mut after_reset = [0xeeu8; 64];
    mem.read_bytes(buf_gpa, &mut after_reset).unwrap();
    assert_eq!(after_reset, [0u8; 64], "FwCfg::reset did not clear writable file contents");

    // Full multi-chunk kernel read must match byte-for-byte.
    assert_eq!(
        dma_exec(
            &fw,
            &mem,
            desc_gpa,
            (u32::from(FW_CFG_KERNEL_DATA) << 16) | DMA_CTL_SELECT | DMA_CTL_READ,
            KERNEL_LEN as u32,
            buf_gpa,
            true,
        ),
        0
    );
    let mut readback = vec![0u8; KERNEL_LEN];
    mem.read_bytes(buf_gpa, &mut readback).unwrap();
    assert_eq!(readback, kernel_bytes, "post-reset kernel DMA read mismatch");

    // Fresh writable file roundtrip + callback delivery.
    let fresh: Vec<u8> = (0..64u8).map(|i| i ^ 0xa5).collect();
    mem.write_bytes(buf_gpa, &fresh).unwrap();
    let cb_before = rw_count.load(Ordering::Relaxed);
    assert_eq!(
        dma_exec(
            &fw,
            &mem,
            desc_gpa,
            (u32::from(sel_rw) << 16) | DMA_CTL_SELECT | DMA_CTL_WRITE,
            64,
            buf_gpa,
            false
        ),
        0
    );
    assert_eq!(rw_count.load(Ordering::Relaxed), cb_before + 1);
    assert_eq!(rw_last.lock().unwrap().as_slice(), fresh.as_slice());

    // Oversized DMA padding (> 32 MiB) must fail cleanly without stalling.
    assert_eq!(
        dma_exec(
            &fw,
            &mem,
            desc_gpa,
            (u32::from(FW_CFG_SIGNATURE) << 16) | DMA_CTL_SELECT | DMA_CTL_READ,
            33 << 20,
            buf_gpa,
            false,
        ),
        DMA_CTL_ERROR
    );
    eprintln!(
        "platform_fuzz/fw_cfg: dma_rd={dma_reads_ok} file_rd={file_stream_reads} dma_wr={dma_writes_ok} \
         chaos_rd_b={chaos_read_bytes} chaos_wr_b={chaos_write_bytes} err_chk={dma_errors_checked} \
         pio={pio_reads_ok} mut_wr={mutator_writes} resets={resets}"
    );
}
