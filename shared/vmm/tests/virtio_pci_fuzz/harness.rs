// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Shared VirtIO PCI harness, queue layout helpers, PRNG, and idle-CPU coordination for
//! `virtio_pci_fuzz`.

use std::env;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use guesthouse_vmm::gic::{FakeIrqSink, IrqEvent};
use guesthouse_vmm::layout::PCIE_MMIO64_BASE;
use guesthouse_vmm::mem::GuestMemory;
use guesthouse_vmm::pci::bus::{PCI_COMMAND_MASTER, PCI_COMMAND_MEMORY, PciBdf, PciBus};
use guesthouse_vmm::pci::ecam::PciEcamDevice;
use guesthouse_vmm::virtio::{VirtioDevice, VirtioPciDevice};

pub(crate) const DEFAULT_ROUNDS: u64 = 10_000;
pub(crate) const DEFAULT_SEED: u64 = 0xd1b5_4a32_d192_ed03;
pub(crate) const WORKER_TIMEOUT: Duration = Duration::from_secs(5);

pub(crate) const VRING_DESC_F_NEXT: u16 = 1;
pub(crate) const VRING_DESC_F_WRITE: u16 = 2;
pub(crate) const VRING_DESC_F_INDIRECT: u16 = 4;

pub(crate) fn setting(name: &str, default: u64) -> u64 {
    env::var(name).ok().and_then(|s| s.parse().ok()).unwrap_or(default)
}

pub(crate) struct Rng(u64);

impl Rng {
    pub(crate) fn new(seed: u64) -> Self {
        Self(if seed == 0 { DEFAULT_SEED } else { seed })
    }

    pub(crate) fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    pub(crate) fn range(&mut self, bound: usize) -> usize {
        (self.next() as usize) % bound
    }

    pub(crate) fn pick<T: Copy>(&mut self, items: &[T]) -> T {
        items[self.range(items.len())]
    }

    pub(crate) fn bool(&mut self) -> bool {
        (self.next() & 1) != 0
    }

    pub(crate) fn fill(&mut self, buf: &mut [u8]) {
        for chunk in buf.chunks_mut(8) {
            let v = self.next().to_le_bytes();
            chunk.copy_from_slice(&v[..chunk.len()]);
        }
    }
}

pub(crate) fn process_cpu_time() -> Duration {
    // SAFETY: zeroed `rusage` is a valid out-parameter for `getrusage(RUSAGE_SELF)`.
    let mut ru: libc::rusage = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut ru) };
    assert_eq!(rc, 0, "getrusage(RUSAGE_SELF) failed");
    let tv = |t: libc::timeval| Duration::new(t.tv_sec.max(0) as u64, (t.tv_usec.max(0) as u32) * 1000);
    tv(ru.ru_utime) + tv(ru.ru_stime)
}

/// Coordinates process-wide `getrusage(RUSAGE_SELF)` idle-CPU checks so parallel tests in this
/// binary do not pollute each other's idle measurement while actively fuzzing.
static IDLE_CPU_GATE: std::sync::RwLock<()> = std::sync::RwLock::new(());

pub(crate) fn active_fuzz_guard() -> std::sync::RwLockReadGuard<'static, ()> {
    IDLE_CPU_GATE.read().unwrap_or_else(|e| e.into_inner())
}

pub(crate) fn idle_cpu_check_guard() -> std::sync::RwLockWriteGuard<'static, ()> {
    IDLE_CPU_GATE.write().unwrap_or_else(|e| e.into_inner())
}

pub(crate) fn write_u16(mem: &GuestMemory, addr: u64, val: u16) {
    let _ = mem.write_bytes(addr, &val.to_le_bytes());
}

pub(crate) fn read_u16(mem: &GuestMemory, addr: u64) -> u16 {
    let mut b = [0u8; 2];
    mem.read_bytes(addr, &mut b).unwrap();
    u16::from_le_bytes(b)
}

pub(crate) struct QueueLayout {
    pub(crate) size: u16,
    pub(crate) desc: u64,
    pub(crate) avail: u64,
    pub(crate) used: u64,
    pub(crate) avail_idx: u16,
}

impl QueueLayout {
    pub(crate) fn new(base: u64, size: u16) -> Self {
        let desc = base;
        let avail = desc + u64::from(size) * 16;
        let used = (avail + 6 + u64::from(size) * 2 + 3) & !3;
        Self { size, desc, avail, used, avail_idx: 0 }
    }

    pub(crate) fn clear(&mut self, mem: &GuestMemory) {
        self.avail_idx = 0;
        let span = (self.used - self.desc) as usize + 6 + usize::from(self.size) * 8;
        mem.write_bytes(self.desc, &vec![0u8; span]).unwrap();
    }

    pub(crate) fn write_desc(&self, mem: &GuestMemory, idx: u16, addr: u64, len: u32, flags: u16, next: u16) {
        let off = self.desc + u64::from(idx) * 16;
        let mut raw = [0u8; 16];
        raw[0..8].copy_from_slice(&addr.to_le_bytes());
        raw[8..12].copy_from_slice(&len.to_le_bytes());
        raw[12..14].copy_from_slice(&flags.to_le_bytes());
        raw[14..16].copy_from_slice(&next.to_le_bytes());
        let _ = mem.write_bytes(off, &raw);
    }

    pub(crate) fn push_head(&mut self, mem: &GuestMemory, head: u16) {
        let slot = u64::from(self.avail_idx % self.size);
        write_u16(mem, self.avail + 4 + slot * 2, head);
        self.avail_idx = self.avail_idx.wrapping_add(1);
        write_u16(mem, self.avail + 2, self.avail_idx);
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn arm_used_event(&self, mem: &GuestMemory, event_idx: u16) {
        write_u16(mem, self.avail + 4 + u64::from(self.size) * 2, event_idx);
    }

    pub(crate) fn wait_used(&self, mem: &GuestMemory, expected: u16) -> (u32, u32) {
        let deadline = Instant::now() + WORKER_TIMEOUT;
        loop {
            let idx = read_u16(mem, self.used + 2);
            if idx.wrapping_sub(expected) < 0x8000 {
                let slot = u64::from(expected.wrapping_sub(1) % self.size);
                let id = mem.read_u32_le(self.used + 4 + slot * 8).unwrap();
                let len = mem.read_u32_le(self.used + 8 + slot * 8).unwrap();
                return (id, len);
            }
            assert!(Instant::now() < deadline, "virtqueue did not advance used.idx to {expected}");
            thread::sleep(Duration::from_millis(1));
        }
    }
}

pub(crate) struct VirtioHarness {
    pub(crate) bus: Arc<PciBus>,
    pub(crate) bdf: PciBdf,
    bar4_rel: u64,
    pub(crate) num_queues: u16,
    irq: Arc<FakeIrqSink>,
}

impl VirtioHarness {
    pub(crate) fn attach(
        bus: &Arc<PciBus>,
        bdf: PciBdf,
        backend: Arc<dyn VirtioDevice>,
        mem: &Arc<GuestMemory>,
    ) -> Self {
        let num_queues = backend.num_queues();
        let irq = Arc::new(FakeIrqSink::new());
        let pci = Arc::new(VirtioPciDevice::new(
            bdf,
            backend,
            Arc::clone(mem),
            Arc::clone(&irq) as Arc<dyn guesthouse_vmm::IrqChip>,
        ));
        bus.add_device(pci).unwrap();
        bus.ecam_device().write(
            PciEcamDevice::encode_offset(bdf, 0x04),
            2,
            u64::from(PCI_COMMAND_MEMORY | PCI_COMMAND_MASTER),
        );
        let bar4_rel = bus.mapped_bar_ipa(bdf, 4).unwrap() - PCIE_MMIO64_BASE;
        Self { bus: Arc::clone(bus), bdf, bar4_rel, num_queues, irq }
    }

    pub(crate) fn clear_irq(&self) {
        let _ = self.r(0x2000, 1); // reading ISR clears INTx assertion
        let _ = self.irq.take_events();
    }

    pub(crate) fn assert_irq_raised(&self, context: &str) {
        let events = self.irq.take_events();
        assert!(
            events.iter().any(|ev| matches!(ev, IrqEvent::Spi { level: true, .. } | IrqEvent::Msi { .. })),
            "missing interrupt for {context}: events={events:?}"
        );
        let _ = self.r(0x2000, 1);
        let _ = self.irq.take_events();
    }

    pub(crate) fn reenable_pci(&self) {
        self.bus.ecam_device().write(
            PciEcamDevice::encode_offset(self.bdf, 0x04),
            2,
            u64::from(PCI_COMMAND_MEMORY | PCI_COMMAND_MASTER),
        );
    }

    pub(crate) fn w(&self, off: u64, size: usize, val: u64) {
        self.bus.mmio64_device().write(self.bar4_rel + off, size, val);
    }

    pub(crate) fn r(&self, off: u64, size: usize) -> u64 {
        self.bus.mmio64_device().read(self.bar4_rel + off, size)
    }

    pub(crate) fn notify(&self, q: u16) {
        self.w(0x1000 + u64::from(q) * 4, 2, u64::from(q));
    }

    pub(crate) fn activate(&self, features: u64, queues: &[(u16, &QueueLayout)]) {
        self.w(0x14, 1, 0); // reset
        self.w(0x14, 1, 0x03); // ACKNOWLEDGE | DRIVER
        self.w(0x08, 4, 0);
        self.w(0x0c, 4, features & 0xffff_ffff);
        self.w(0x08, 4, 1);
        self.w(0x0c, 4, features >> 32);
        self.w(0x14, 1, 0x0b); // FEATURES_OK
        for &(q_idx, q) in queues {
            self.w(0x16, 2, u64::from(q_idx));
            self.w(0x18, 2, u64::from(q.size));
            self.w(0x20, 8, q.desc);
            self.w(0x28, 8, q.avail);
            self.w(0x30, 8, q.used);
            self.w(0x1c, 2, 1);
        }
        self.w(0x14, 1, 0x0f); // DRIVER_OK
    }
}
