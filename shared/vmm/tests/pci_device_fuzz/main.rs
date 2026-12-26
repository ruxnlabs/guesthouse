// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Randomized stress tests for the PCI devices (`HdaPci`, `XhciPci`, `AhciPci`, `NvmePci`)
//! routed through [`PciBus`], [`PciEcamDevice`], and MMIO32/MMIO64 [`PciMmioWindow`]s.
//!
//! Each device receives random sequences of MMIO reads/writes via the bus windows, PCI
//! configuration writes (including Command toggles and 32/64-bit BAR sizing probes and
//! relocations via ECAM), guest RAM mutations, pauses (HDA), and bus resets. After fuzzing
//! and a final bus reset, each test verifies BAR probing through ECAM and runs a real
//! end-to-end command through the bus windows to prove its registers, bus mappings, and
//! background worker threads survived.
//!
//! `FUZZ_ROUNDS` controls how many steps each device executes, and `FUZZ_SEED` picks the
//! PRNG starting state.

#![cfg(unix)]

mod ahci;
mod hda;
mod nvme;
#[path = "../common/panic_guard.rs"]
pub mod panic_guard;
mod xhci;

use std::env;
use std::io::{self, Write};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use guesthouse_vmm::layout::RAM_BASE;
use guesthouse_vmm::mem::GuestMemory;
use guesthouse_vmm::pci::{
    BarDef, PCI_COMMAND_MASTER, PCI_COMMAND_MEMORY, PciBdf, PciBus, PciDevice, PciEcamDevice,
};
use guesthouse_vmm::traits::MmioDevice;
use guesthouse_vmm::virtio::BlockBackend;

pub const DEFAULT_ROUNDS: u64 = 200_000;
pub const DEFAULT_SEED: u64 = 0x9e37_79b9_7f4a_7c15;
pub const RAM_SIZE: usize = 2 << 20;
pub const WORKER_TIMEOUT: Duration = Duration::from_secs(5);

pub fn setting(name: &str, default: u64) -> u64 {
    env::var(name).ok().and_then(|s| s.parse().ok()).unwrap_or(default)
}

pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Self {
        Self(if seed == 0 { DEFAULT_SEED } else { seed })
    }

    #[allow(clippy::should_implement_trait)]
    pub fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    pub fn range(&mut self, bound: usize) -> usize {
        (self.next() as usize) % bound
    }

    pub fn pick<T: Copy>(&mut self, items: &[T]) -> T {
        items[self.range(items.len())]
    }

    pub fn bool(&mut self) -> bool {
        (self.next() & 1) != 0
    }

    pub fn fill(&mut self, buf: &mut [u8]) {
        for chunk in buf.chunks_mut(8) {
            let v = self.next().to_le_bytes();
            chunk.copy_from_slice(&v[..chunk.len()]);
        }
    }

    pub fn interesting_u64(&mut self) -> u64 {
        match self.range(16) {
            0 => 0,
            1 => 1,
            2 => u64::from(u8::MAX),
            3 => u64::from(u16::MAX),
            4 => u64::from(u32::MAX),
            5 => u64::MAX,
            6 => RAM_BASE + ((self.next() % (RAM_SIZE as u64)) & !0xf),
            7 => RAM_BASE + ((self.next() % 0x8_0000) & !0xfff),
            8 => RAM_BASE + (RAM_SIZE as u64) - 16,
            9 => 1u64 << (self.range(64)),
            _ => self.next(),
        }
    }
}

/// Wraps a [`BlockBackend`] with operation counters, injectable `ENOSPC`/`EIO` failures,
/// and an optional bounded write hold so callers can prove queue deletion waits for in-flight I/O.
pub struct FaultyBlockBackend {
    inner: Arc<dyn BlockBackend>,
    /// `0` = normal, `1` = intermittent `ENOSPC`/`EIO` every 7th op, `2` = fail every op with `ENOSPC`.
    mode: AtomicU8,
    ops: AtomicU64,
    flushes: AtomicU64,
    errors_injected: AtomicU64,
    hold_armed: AtomicBool,
    hold_ms: AtomicU64,
    in_flight_writes: AtomicUsize,
    hold_gate: Mutex<(bool, bool)>, // (entered, released)
    hold_cv: Condvar,
    read_hold_armed: AtomicBool,
    read_hold_ms: AtomicU64,
    read_hold_gate: Mutex<(bool, bool)>,
    read_hold_cv: Condvar,
}

impl FaultyBlockBackend {
    pub fn new(inner: Arc<dyn BlockBackend>) -> Self {
        Self {
            inner,
            mode: AtomicU8::new(0),
            ops: AtomicU64::new(0),
            flushes: AtomicU64::new(0),
            errors_injected: AtomicU64::new(0),
            hold_armed: AtomicBool::new(false),
            hold_ms: AtomicU64::new(0),
            in_flight_writes: AtomicUsize::new(0),
            hold_gate: Mutex::new((false, false)),
            hold_cv: Condvar::new(),
            read_hold_armed: AtomicBool::new(false),
            read_hold_ms: AtomicU64::new(0),
            read_hold_gate: Mutex::new((false, false)),
            read_hold_cv: Condvar::new(),
        }
    }

    pub fn arm_read_hold(&self, max_hold: Duration) {
        let mut g = self.read_hold_gate.lock().unwrap();
        *g = (false, false);
        self.read_hold_ms.store(max_hold.as_millis() as u64, Ordering::Release);
        self.read_hold_armed.store(true, Ordering::Release);
    }

    pub fn wait_read_in_flight(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut g = self.read_hold_gate.lock().unwrap();
        while !g.0 {
            let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                return false;
            };
            let (ng, res) = self.read_hold_cv.wait_timeout(g, rem).unwrap();
            g = ng;
            if res.timed_out() && !g.0 {
                return false;
            }
        }
        true
    }

    pub fn release_read_hold(&self) {
        self.read_hold_armed.store(false, Ordering::Release);
        let mut g = self.read_hold_gate.lock().unwrap();
        g.1 = true;
        self.read_hold_cv.notify_all();
    }

    pub fn arm_write_hold(&self, max_hold: Duration) {
        let mut g = self.hold_gate.lock().unwrap();
        *g = (false, false);
        self.hold_ms.store(max_hold.as_millis() as u64, Ordering::Release);
        self.hold_armed.store(true, Ordering::Release);
    }

    pub fn wait_write_in_flight(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut g = self.hold_gate.lock().unwrap();
        while !g.0 {
            let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                return false;
            };
            let (ng, res) = self.hold_cv.wait_timeout(g, rem).unwrap();
            g = ng;
            if res.timed_out() && !g.0 {
                return false;
            }
        }
        true
    }

    pub fn write_still_in_flight(&self) -> bool {
        self.in_flight_writes.load(Ordering::Acquire) > 0
    }

    pub fn release_write_hold(&self) {
        self.hold_armed.store(false, Ordering::Release);
        let mut g = self.hold_gate.lock().unwrap();
        g.1 = true;
        self.hold_cv.notify_all();
    }

    pub fn set_mode(&self, mode: u8) {
        self.mode.store(mode, Ordering::Release);
    }

    pub fn ops(&self) -> u64 {
        self.ops.load(Ordering::Relaxed)
    }

    pub fn flushes(&self) -> u64 {
        self.flushes.load(Ordering::Relaxed)
    }

    pub fn errors_injected(&self) -> u64 {
        self.errors_injected.load(Ordering::Relaxed)
    }

    fn record_and_maybe_fail(&self) -> io::Result<()> {
        let n = self.ops.fetch_add(1, Ordering::Relaxed);
        match self.mode.load(Ordering::Acquire) {
            0 => Ok(()),
            2 => {
                self.errors_injected.fetch_add(1, Ordering::Relaxed);
                Err(io::Error::from_raw_os_error(libc::ENOSPC))
            }
            _ => {
                if n.is_multiple_of(7) {
                    self.errors_injected.fetch_add(1, Ordering::Relaxed);
                    let errno = if (n / 7).is_multiple_of(2) { libc::ENOSPC } else { libc::EIO };
                    Err(io::Error::from_raw_os_error(errno))
                } else {
                    Ok(())
                }
            }
        }
    }
}

impl BlockBackend for FaultyBlockBackend {
    fn capacity_bytes(&self) -> u64 {
        self.inner.capacity_bytes()
    }
    fn logical_block_size(&self) -> u32 {
        self.inner.logical_block_size()
    }
    fn physical_block_size(&self) -> u32 {
        self.inner.physical_block_size()
    }
    fn discard_granularity(&self) -> u32 {
        self.inner.discard_granularity()
    }
    fn writeback(&self) -> bool {
        self.inner.writeback()
    }
    fn read_only(&self) -> bool {
        self.inner.read_only()
    }
    fn serial(&self) -> &str {
        self.inner.serial()
    }
    unsafe fn readv(&self, offset: u64, slices: &mut [(*mut u8, usize)]) -> io::Result<()> {
        if self.read_hold_armed.swap(false, Ordering::AcqRel) {
            let max_hold = Duration::from_millis(self.read_hold_ms.load(Ordering::Acquire));
            let deadline = Instant::now() + max_hold;
            let mut g = self.read_hold_gate.lock().unwrap();
            g.0 = true;
            self.read_hold_cv.notify_all();
            while !g.1 {
                let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                    break;
                };
                let (ng, res) = self.read_hold_cv.wait_timeout(g, rem).unwrap();
                g = ng;
                if res.timed_out() {
                    break;
                }
            }
        }
        self.record_and_maybe_fail()?;
        // SAFETY: forwarded directly to `inner` with caller's invariants.
        unsafe { self.inner.readv(offset, slices) }
    }
    unsafe fn writev(&self, offset: u64, slices: &[(*const u8, usize)]) -> io::Result<()> {
        struct InFlightGuard<'a>(&'a AtomicUsize);
        impl Drop for InFlightGuard<'_> {
            fn drop(&mut self) {
                self.0.fetch_sub(1, Ordering::AcqRel);
            }
        }
        self.in_flight_writes.fetch_add(1, Ordering::AcqRel);
        let _in_flight = InFlightGuard(&self.in_flight_writes);
        if self.hold_armed.swap(false, Ordering::AcqRel) {
            let max_hold = Duration::from_millis(self.hold_ms.load(Ordering::Acquire));
            let deadline = Instant::now() + max_hold;
            let mut g = self.hold_gate.lock().unwrap();
            g.0 = true;
            self.hold_cv.notify_all();
            while !g.1 {
                let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                    break;
                };
                let (ng, res) = self.hold_cv.wait_timeout(g, rem).unwrap();
                g = ng;
                if res.timed_out() {
                    break;
                }
            }
        }
        self.record_and_maybe_fail()?;
        // SAFETY: forwarded directly to `inner` with caller's invariants.
        unsafe { self.inner.writev(offset, slices) }
    }
    fn flush(&self) -> io::Result<()> {
        self.flushes.fetch_add(1, Ordering::Relaxed);
        self.record_and_maybe_fail()?;
        self.inner.flush()
    }
    fn discard(&self, offset: u64, len: u64) -> io::Result<()> {
        self.record_and_maybe_fail()?;
        self.inner.discard(offset, len)
    }
    fn write_zeroes(&self, offset: u64, len: u64, unmap: bool) -> io::Result<()> {
        self.record_and_maybe_fail()?;
        self.inner.write_zeroes(offset, len, unmap)
    }
}

struct MutatorInner {
    stop: AtomicBool,
    paused: AtomicBool,
    corrupt_rings: AtomicBool,
    gate: Mutex<()>,
    writes: AtomicU64,
}

/// Concurrent guest RAM mutator (same gated design as `vmbus_fuzz`) that provokes TOCTOU
/// and double-fetch races against PCI device DMA workers while staying paused across clean
/// epoch re-initializations and post-reset checks.
pub struct RamMutator {
    inner: Arc<MutatorInner>,
    handle: Mutex<Option<JoinHandle<()>>>,
}

impl RamMutator {
    pub fn spawn(mem: Arc<GuestMemory>, seed: u64, data_pages: Vec<u64>, ring_pages: Vec<u64>) -> Self {
        let inner = Arc::new(MutatorInner {
            stop: AtomicBool::new(false),
            paused: AtomicBool::new(true),
            corrupt_rings: AtomicBool::new(false),
            gate: Mutex::new(()),
            writes: AtomicU64::new(0),
        });
        let shared = Arc::clone(&inner);
        let handle = thread::Builder::new()
            .name("pci-ram-mut".into())
            .spawn(move || {
                let mut rng = Rng::new(seed);
                while !shared.stop.load(Ordering::Acquire) {
                    if shared.paused.load(Ordering::Acquire) {
                        thread::yield_now();
                        continue;
                    }
                    let _guard = shared.gate.lock().unwrap();
                    if shared.paused.load(Ordering::Acquire) || shared.stop.load(Ordering::Acquire) {
                        continue;
                    }
                    let corrupt_rings =
                        shared.corrupt_rings.load(Ordering::Acquire) && !ring_pages.is_empty();
                    for _ in 0..16 {
                        let pages = if corrupt_rings && rng.bool() { &ring_pages } else { &data_pages };
                        if pages.is_empty() {
                            break;
                        }
                        let page = pages[rng.range(pages.len())];
                        let off = if rng.bool() {
                            rng.pick(&[0u64, 4, 8, 12, 16, 24, 32, 40, 48, 64])
                        } else {
                            rng.next() & 0xffc
                        };
                        let rand_u32 = rng.next() as u32;
                        let val = rng.pick(&[
                            0u32,
                            1,
                            4,
                            16,
                            512,
                            2048,
                            4096,
                            0xffff,
                            0x8000_0001,
                            u32::MAX,
                            rand_u32,
                        ]);
                        if mem.write_u32_le(page + off, val).is_some() {
                            shared.writes.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                    drop(_guard);
                    if rng.range(4) == 0 {
                        thread::yield_now();
                    }
                }
            })
            .unwrap();
        Self { inner, handle: Mutex::new(Some(handle)) }
    }

    pub fn pause(&self) {
        self.inner.paused.store(true, Ordering::Release);
        let _guard = self.inner.gate.lock().unwrap();
    }

    pub fn resume(&self, corrupt_rings: bool) {
        self.inner.corrupt_rings.store(corrupt_rings, Ordering::Release);
        self.inner.paused.store(false, Ordering::Release);
    }

    pub fn writes(&self) -> u64 {
        self.inner.writes.load(Ordering::Relaxed)
    }

    pub fn stop(&self) {
        self.inner.stop.store(true, Ordering::Release);
        self.inner.paused.store(false, Ordering::Release);
        if let Some(h) = self.handle.lock().unwrap().take()
            && let Err(err) = h.join()
            && !thread::panicking()
        {
            std::panic::resume_unwind(err);
        }
    }
}

impl Drop for RamMutator {
    fn drop(&mut self) {
        self.stop();
    }
}

pub struct PciHarness {
    pub bus: Arc<PciBus>,
    ecam: Arc<dyn MmioDevice>,
    mmio32: Arc<dyn MmioDevice>,
    mmio64: Arc<dyn MmioDevice>,
    mmio32_base: u64,
    mmio32_end: u64,
    mmio64_base: u64,
    mmio64_end: u64,
    bdf: PciBdf,
    bars: Vec<BarDef>,
    init_bars: Vec<(u8, u16, u32, Option<u32>)>,
    mmio_writes: AtomicU64,
    mmio_write_hits: AtomicU64,
    mmio_reads: AtomicU64,
    mmio_read_hits: AtomicU64,
}

impl PciHarness {
    pub fn new(dev: Arc<dyn PciDevice>) -> Self {
        let bus = Arc::new(PciBus::new());
        let bdf = dev.bdf();
        let bars = dev.bar_defs().to_vec();
        bus.add_device(dev).expect("attach PCI device to bus");
        let ecam = bus.ecam_device();
        let mmio32 = bus.mmio32_device();
        let mmio64 = bus.mmio64_device();
        let (mmio32_base, mmio32_size) = bus.mmio32_window();
        let (mmio64_base, mmio64_size) = bus.mmio64_window();
        let init_bars = bars
            .iter()
            .map(|def| {
                let reg_lo = 0x10 + u16::from(def.index) * 4;
                let lo = ecam.read(PciEcamDevice::encode_offset(bdf, reg_lo), 4) as u32;
                let hi = def
                    .kind
                    .is_64bit()
                    .then(|| ecam.read(PciEcamDevice::encode_offset(bdf, reg_lo + 4), 4) as u32);
                (def.index, reg_lo, lo, hi)
            })
            .collect();
        let harness = Self {
            bus,
            ecam,
            mmio32,
            mmio64,
            mmio32_base,
            mmio32_end: mmio32_base + mmio32_size,
            mmio64_base,
            mmio64_end: mmio64_base + mmio64_size,
            bdf,
            bars,
            init_bars,
            mmio_writes: AtomicU64::new(0),
            mmio_write_hits: AtomicU64::new(0),
            mmio_reads: AtomicU64::new(0),
            mmio_read_hits: AtomicU64::new(0),
        };
        harness.enable_memory_and_master();
        harness
    }

    pub fn enable_memory_and_master(&self) {
        self.config_write(0x04, 2, u64::from(PCI_COMMAND_MEMORY | PCI_COMMAND_MASTER));
    }

    pub fn ensure_mapped_bars(&self) {
        let cmd = self.config_read(0x04, 2) as u16;
        let needed = PCI_COMMAND_MEMORY | PCI_COMMAND_MASTER;
        if (cmd & needed) != needed {
            self.enable_memory_and_master();
        }
        for &(index, reg_lo, orig_lo, orig_hi) in &self.init_bars {
            if self.bar_ipa(index).is_none() {
                self.config_write(reg_lo, 4, u64::from(orig_lo));
                if let Some(hi) = orig_hi {
                    self.config_write(reg_lo + 4, 4, u64::from(hi));
                }
            }
        }
    }

    pub fn assert_min_activity(&self, label: &str, rounds: u64) {
        let writes = self.mmio_writes.load(Ordering::Relaxed);
        let write_hits = self.mmio_write_hits.load(Ordering::Relaxed);
        let reads = self.mmio_reads.load(Ordering::Relaxed);
        let read_hits = self.mmio_read_hits.load(Ordering::Relaxed);
        println!(
            "pci_device_fuzz[{label}](rounds={rounds}): mmio_writes={write_hits}/{writes} ({:.1}%) mmio_reads={read_hits}/{reads}",
            if writes > 0 { (write_hits as f64) * 100.0 / (writes as f64) } else { 0.0 }
        );
        let min_hits = (rounds / 4).max(1);
        assert!(
            write_hits >= min_hits,
            "{label}: only {write_hits}/{writes} MMIO writes reached device (min {min_hits})"
        );
        assert!(
            write_hits * 100 >= writes * 80,
            "{label}: MMIO write hit rate too low ({write_hits}/{writes})"
        );
        assert!(
            reads == 0 || read_hits * 100 >= reads * 80,
            "{label}: MMIO read hit rate too low ({read_hits}/{reads})"
        );
    }

    pub fn reset_and_enable(&self) {
        self.bus.reset_all();
        self.enable_memory_and_master();
    }

    pub fn config_read(&self, reg: u16, size: usize) -> u64 {
        self.ecam.read(PciEcamDevice::encode_offset(self.bdf, reg), size)
    }

    pub fn config_write(&self, reg: u16, size: usize, val: u64) {
        self.ecam.write(PciEcamDevice::encode_offset(self.bdf, reg), size, val);
    }

    pub fn bar_ipa(&self, bar: u8) -> Option<u64> {
        self.bus.mapped_bar_ipa(self.bdf, bar)
    }

    pub fn bar_read(&self, bar: u8, off: u64, size: usize) -> u64 {
        self.mmio_reads.fetch_add(1, Ordering::Relaxed);
        let Some(ipa) = self.bar_ipa(bar) else {
            return match size {
                1 => 0xff,
                2 => 0xffff,
                4 => 0xffff_ffff,
                _ => u64::MAX,
            };
        };
        let addr = ipa.wrapping_add(off);
        if addr >= self.mmio32_base && addr < self.mmio32_end {
            self.mmio_read_hits.fetch_add(1, Ordering::Relaxed);
            self.mmio32.read(addr - self.mmio32_base, size)
        } else if addr >= self.mmio64_base && addr < self.mmio64_end {
            self.mmio_read_hits.fetch_add(1, Ordering::Relaxed);
            self.mmio64.read(addr - self.mmio64_base, size)
        } else {
            u64::MAX
        }
    }

    pub fn bar_write(&self, bar: u8, off: u64, size: usize, val: u64) {
        self.mmio_writes.fetch_add(1, Ordering::Relaxed);
        let Some(ipa) = self.bar_ipa(bar) else {
            return;
        };
        let addr = ipa.wrapping_add(off);
        if addr >= self.mmio32_base && addr < self.mmio32_end {
            self.mmio_write_hits.fetch_add(1, Ordering::Relaxed);
            self.mmio32.write(addr - self.mmio32_base, size, val);
        } else if addr >= self.mmio64_base && addr < self.mmio64_end {
            self.mmio_write_hits.fetch_add(1, Ordering::Relaxed);
            self.mmio64.write(addr - self.mmio64_base, size, val);
        }
    }

    /// Fuzzes PCI configuration space through ECAM, including Command register toggles,
    /// 32/64-bit BAR sizing probes (`0xffff_ffff`), and BAR relocations.
    pub fn fuzz_config_space(&self, rng: &mut Rng, hot_offsets: &[u16]) {
        match rng.range(6) {
            0 => {
                // Probe and restore or relocate one of the device's declared BARs.
                let def = self.bars[rng.range(self.bars.len())];
                let reg_lo = 0x10 + u16::from(def.index) * 4;
                let orig_lo = self.config_read(reg_lo, 4) as u32;
                let orig_hi = if def.kind.is_64bit() { self.config_read(reg_lo + 4, 4) as u32 } else { 0 };
                self.config_write(reg_lo, 4, u64::from(u32::MAX));
                if def.kind.is_64bit() && rng.bool() {
                    self.config_write(reg_lo + 4, 4, u64::from(u32::MAX));
                }
                let _ = self.config_read(reg_lo, 4);
                if def.kind.is_64bit() {
                    let _ = self.config_read(reg_lo + 4, 4);
                }
                match rng.range(5) {
                    0..=1 => {
                        // Restore original BAR address.
                        self.config_write(reg_lo, 4, u64::from(orig_lo));
                        if def.kind.is_64bit() {
                            self.config_write(reg_lo + 4, 4, u64::from(orig_hi));
                        }
                    }
                    2..=3 => {
                        // Relocate to another aligned address within the appropriate MMIO window.
                        let align = def.size.max(0x1_0000);
                        let (base, end) = if def.kind.is_prefetchable() {
                            (self.mmio64_base, self.mmio64_end)
                        } else {
                            (self.mmio32_base, self.mmio32_end)
                        };
                        let slots = ((end - base) / align).clamp(1, 64);
                        let new_ipa = base + (rng.next() % slots) * align;
                        self.config_write(reg_lo, 4, u64::from(new_ipa as u32));
                        if def.kind.is_64bit() {
                            self.config_write(reg_lo + 4, 4, new_ipa >> 32);
                        }
                    }
                    _ => {
                        // Leave probed briefly or write an arbitrary value to exercise unmapped handling.
                        self.config_write(reg_lo, 4, rng.interesting_u64());
                    }
                }
            }
            1 => {
                // Toggle PCI Command bits (memory decode, bus master, INTx disable).
                let rand_cmd = rng.next() & 0xffff;
                let cmd = rng.pick(&[
                    u64::from(PCI_COMMAND_MEMORY | PCI_COMMAND_MASTER),
                    u64::from(PCI_COMMAND_MEMORY | PCI_COMMAND_MASTER),
                    u64::from(PCI_COMMAND_MEMORY | PCI_COMMAND_MASTER | (1 << 10)),
                    u64::from(PCI_COMMAND_MEMORY),
                    0u64,
                    rand_cmd,
                ]);
                self.config_write(0x04, 2, cmd);
            }
            _ => {
                let off = if rng.bool() { rng.pick(hot_offsets) } else { (rng.next() as u16) & 0xfc };
                let size = rng.pick(&[1usize, 2, 4]);
                if rng.bool() {
                    let _ = self.config_read(off, size);
                } else {
                    self.config_write(off, size, rng.interesting_u64());
                }
            }
        }
    }

    /// Verifies that every declared BAR responds cleanly to a PCI sizing probe via ECAM
    /// and remains mapped at its original IPA after restoration.
    pub fn verify_bar_sizing(&self) {
        for &def in &self.bars {
            let before = self.bar_ipa(def.index).expect("BAR must be mapped after reset_and_enable");
            let reg_lo = 0x10 + u16::from(def.index) * 4;
            let orig_lo = self.config_read(reg_lo, 4) as u32;
            let orig_hi = if def.kind.is_64bit() { self.config_read(reg_lo + 4, 4) as u32 } else { 0 };

            if def.kind.is_64bit() {
                // Move a 64-bit BAR into the 64-bit window first so a half-probe (writing
                // 0xffff_ffff to the low dword alone) forms an in-window address that must
                // still be recognized as a sizing probe and unmapped.
                let probe_ipa = (self.mmio64_base + 0x10_0000) & !(def.size.max(0x1_0000) - 1);
                self.config_write(reg_lo, 4, u64::from(probe_ipa as u32));
                self.config_write(reg_lo + 4, 4, probe_ipa >> 32);
                assert_eq!(
                    self.bar_ipa(def.index),
                    Some(probe_ipa),
                    "64-bit BAR {} did not relocate into MMIO64 window",
                    def.index
                );
                self.config_write(reg_lo, 4, u64::from(u32::MAX));
                assert!(
                    self.bar_ipa(def.index).is_none(),
                    "64-bit BAR {} mapped at bogus address during low-dword sizing probe",
                    def.index
                );
                self.config_write(reg_lo + 4, 4, u64::from(u32::MAX));
            } else {
                self.config_write(reg_lo, 4, u64::from(u32::MAX));
            }
            assert!(
                self.bar_ipa(def.index).is_none(),
                "BAR {} must unmap while being sized via ECAM",
                def.index
            );
            let mask_lo = self.config_read(reg_lo, 4) as u32;
            let mask_hi = if def.kind.is_64bit() { self.config_read(reg_lo + 4, 4) as u32 } else { u32::MAX };
            let mask = (u64::from(mask_hi) << 32) | u64::from(mask_lo & !0xf);
            assert_eq!((!mask).wrapping_add(1), def.size, "BAR {} sizing mask mismatch via ECAM", def.index);

            self.config_write(reg_lo, 4, u64::from(orig_lo));
            if def.kind.is_64bit() {
                self.config_write(reg_lo + 4, 4, u64::from(orig_hi));
            }
            assert_eq!(
                self.bar_ipa(def.index),
                Some(before),
                "BAR {} did not return to original IPA after sizing probe",
                def.index
            );
        }
    }
}

pub fn fill_half_random_ram(mem: &GuestMemory, rng: &mut Rng) {
    let half = RAM_SIZE / 2;
    let mut junk = vec![0u8; 4096];
    let mut off = half as u64;
    while (off as usize) < RAM_SIZE {
        rng.fill(&mut junk);
        mem.write_bytes(RAM_BASE + off, &junk).unwrap();
        off += junk.len() as u64;
    }
}

pub fn mutate_ram(mem: &GuestMemory, rng: &mut Rng, structured_end: u64) {
    let base = if rng.bool() {
        RAM_BASE + (rng.next() % structured_end)
    } else {
        RAM_BASE + (RAM_SIZE as u64 / 2) + (rng.next() % (RAM_SIZE as u64 / 2 - 64))
    };
    let len = rng.pick(&[1usize, 2, 4, 8, 16, 32, 64]);
    let mut bytes = [0u8; 64];
    rng.fill(&mut bytes[..len]);
    let _ = mem.write_bytes(base & !0x3, &bytes[..len]);
}

pub fn make_iso(sectors: usize) -> (tempfile::NamedTempFile, Vec<u8>) {
    make_iso_tagged(sectors, b"FUZZ_CDROM_LBA0!", 31)
}

pub fn make_iso_tagged(
    sectors: usize,
    magic: &[u8; 16],
    stride: usize,
) -> (tempfile::NamedTempFile, Vec<u8>) {
    let mut data = vec![0u8; sectors * 2048];
    for (i, b) in data.iter_mut().enumerate() {
        *b = ((i.wrapping_mul(stride) ^ (i >> 8)) & 0xff) as u8;
    }
    data[0..16].copy_from_slice(magic);
    let mut tmp = tempfile::NamedTempFile::new().unwrap();
    tmp.write_all(&data).unwrap();
    tmp.flush().unwrap();
    (tmp, data)
}
