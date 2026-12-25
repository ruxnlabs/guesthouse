// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1

use super::*;
use crate::pci::ecam::PciEcamDevice;

struct OptionRomTestDevice {
    bdf: PciBdf,
    header: [u8; 64],
    rom: Vec<u8>,
    rom_size: u32,
}

impl OptionRomTestDevice {
    fn new(bdf: PciBdf, rom_size: u32) -> Self {
        let mut header = [0u8; 64];
        header[0x00..0x02].copy_from_slice(&0x1af4u16.to_le_bytes());
        header[0x02..0x04].copy_from_slice(&0x10f1u16.to_le_bytes());
        header[0x0a] = 0x80;
        header[0x0b] = 0x03;

        let mut rom = vec![0u8; 512];
        // Standard PCI Option ROM signature 0x55 0xAA + PCIR header.
        rom[0] = 0x55;
        rom[1] = 0xaa;
        rom[24..26].copy_from_slice(&0x001cu16.to_le_bytes());
        rom[0x1c..0x20].copy_from_slice(b"PCIR");
        rom[0x100..0x108].copy_from_slice(&0xdead_beef_cafe_babeu64.to_le_bytes());

        Self { bdf, header, rom, rom_size }
    }
}

impl PciDevice for OptionRomTestDevice {
    fn bdf(&self) -> PciBdf {
        self.bdf
    }

    fn config_read(&self, offset: u16, size: usize) -> u64 {
        crate::pci::read_le_bytes(&self.header, usize::from(offset), size)
    }

    fn config_write(&self, _offset: u16, _size: usize, _val: u64) {}

    fn bar_defs(&self) -> &[BarDef] {
        &[]
    }

    fn bar_read(&self, _bar: u8, _offset: u64, _size: usize) -> u64 {
        0
    }

    fn bar_write(&self, _bar: u8, _offset: u64, _size: usize, _val: u64) {}

    fn rom_size(&self) -> u32 {
        self.rom_size
    }

    fn rom_read(&self, offset: u64, size: usize) -> u64 {
        crate::pci::read_le_bytes(&self.rom, offset as usize, size)
    }

    fn reset(&self) {}
}

#[test]
fn expansion_rom_bar_sizing_enable_relocation_and_read_dispatch() {
    let bus = Arc::new(PciBus::new());
    let bdf = PciBdf::new(0, 0x10, 0);
    let rom_size = 0x1_0000u32; // 64 KiB
    let dev = Arc::new(OptionRomTestDevice::new(bdf, rom_size));
    bus.add_device(dev).unwrap();

    let ecam = bus.ecam_device();
    let mmio32 = bus.mmio32_device();
    let rom_reg_off = PciEcamDevice::encode_offset(bdf, 0x30);
    let cmd_off = PciEcamDevice::encode_offset(bdf, 0x04);

    // Pre-allocated base is inside PCIE_MMIO32, 64 KiB aligned, and initially disabled (bit 0 = 0).
    let initial_reg = ecam.read(rom_reg_off, 4) as u32;
    assert_eq!(initial_reg & 1, 0);
    assert!(u64::from(initial_reg) >= PCIE_MMIO32_BASE);
    assert_eq!(initial_reg % rom_size, 0);
    assert_eq!(bus.mapped_rom_ipa(bdf), None);

    // Standard PCI Expansion ROM size probe (0xFFFF_F800): returns ~(rom_size - 1) | 0.
    ecam.write(rom_reg_off, 4, 0xffff_f800);
    assert_eq!(ecam.read(rom_reg_off, 4) as u32, !(rom_size - 1));
    assert_eq!(bus.mapped_rom_ipa(bdf), None);

    // Size probe with bit 0 set (0xFFFF_FFFF): returns ~(rom_size - 1) | 1, never mapped.
    ecam.write(cmd_off, 2, u64::from(PCI_COMMAND_MEMORY));
    ecam.write(rom_reg_off, 4, 0xffff_ffff);
    assert_eq!(ecam.read(rom_reg_off, 4) as u32, (!(rom_size - 1)) | 1);
    assert_eq!(bus.mapped_rom_ipa(bdf), None);

    // Program base without enable bit -> still inactive.
    let addr1 = PCIE_MMIO32_BASE + 0x0010_0000;
    ecam.write(rom_reg_off, 4, addr1);
    assert_eq!(bus.mapped_rom_ipa(bdf), None);
    assert_eq!(mmio32.read(addr1 - PCIE_MMIO32_BASE, 2), 0);

    // Set enable bit (bit 0 = 1) with PCI_COMMAND_MEMORY disabled -> still inactive.
    ecam.write(cmd_off, 2, 0);
    ecam.write(rom_reg_off, 4, addr1 | 1);
    assert_eq!(bus.mapped_rom_ipa(bdf), None);
    assert_eq!(mmio32.read(addr1 - PCIE_MMIO32_BASE, 2), 0);

    // Enable PCI_COMMAND_MEMORY -> ROM becomes active and readable at addr1!
    ecam.write(cmd_off, 2, u64::from(PCI_COMMAND_MEMORY));
    assert_eq!(bus.mapped_rom_ipa(bdf), Some(addr1));
    let rel1 = addr1 - PCIE_MMIO32_BASE;
    assert_eq!(mmio32.read(rel1, 1), 0x55);
    assert_eq!(mmio32.read(rel1 + 1, 1), 0xaa);
    assert_eq!(mmio32.read(rel1, 2), 0xaa55);
    assert_eq!(mmio32.read(rel1 + 0x1c, 4), u64::from(u32::from_le_bytes(*b"PCIR")));
    assert_eq!(mmio32.read(rel1 + 0x100, 8), 0xdead_beef_cafe_babe);

    // Writes to ROM aperture are ignored (ROM is read-only).
    mmio32.write(rel1, 4, 0x1234_5678);
    assert_eq!(mmio32.read(rel1, 2), 0xaa55);

    // Dynamic relocation while enabled.
    let addr2 = PCIE_MMIO32_BASE + 0x0020_0000;
    ecam.write(rom_reg_off, 4, addr2 | 1);
    assert_eq!(bus.mapped_rom_ipa(bdf), Some(addr2));
    assert_eq!(mmio32.read(rel1, 2), 0);
    assert_eq!(mmio32.read(addr2 - PCIE_MMIO32_BASE, 2), 0xaa55);

    // Disable via bit 0 = 0 (as EDK2 PciBusDxe does after copying the ROM).
    ecam.write(rom_reg_off, 4, addr2);
    assert_eq!(bus.mapped_rom_ipa(bdf), None);
    assert_eq!(mmio32.read(addr2 - PCIE_MMIO32_BASE, 2), 0);

    // Re-enable and verify reset_all() disables ROM cleanly.
    ecam.write(rom_reg_off, 4, addr2 | 1);
    assert_eq!(bus.mapped_rom_ipa(bdf), Some(addr2));
    bus.reset_all();
    assert_eq!(bus.mapped_rom_ipa(bdf), None);
    assert_eq!(ecam.read(rom_reg_off, 4) & 1, 0);
}

#[test]
fn expansion_rom_rejects_invalid_sizes() {
    let bus = PciBus::new();
    assert!(bus.add_device(Arc::new(OptionRomTestDevice::new(PciBdf::new(0, 1, 0), 2048))).is_err());
    assert!(bus.add_device(Arc::new(OptionRomTestDevice::new(PciBdf::new(0, 2, 0), 6000))).is_err());
}

#[test]
fn lock_free_mmio_bar_dispatch_handles_concurrent_relocations_safely() {
    use std::sync::atomic::{AtomicBool, AtomicU64};

    struct AtomicBarTestDevice {
        bdf: PciBdf,
        bars: [BarDef; 1],
        reg: AtomicU64,
    }

    impl PciDevice for AtomicBarTestDevice {
        fn bdf(&self) -> PciBdf {
            self.bdf
        }
        fn config_read(&self, _offset: u16, _size: usize) -> u64 {
            0
        }
        fn config_write(&self, _offset: u16, _size: usize, _val: u64) {}
        fn bar_defs(&self) -> &[BarDef] {
            &self.bars
        }
        fn bar_read(&self, bar: u8, offset: u64, _size: usize) -> u64 {
            if bar == 0 && offset == 0x10 { self.reg.load(Ordering::Acquire) } else { 0 }
        }
        fn bar_write(&self, bar: u8, offset: u64, _size: usize, val: u64) {
            if bar == 0 && offset == 0x10 {
                self.reg.store(val, Ordering::Release);
            }
        }
        fn reset(&self) {
            self.reg.store(0, Ordering::Release);
        }
    }

    let bus = Arc::new(PciBus::new());
    let bdf = PciBdf::new(0, 3, 0);
    let dev = Arc::new(AtomicBarTestDevice {
        bdf,
        bars: [BarDef { index: 0, size: 0x10000, kind: BarKind::Mem32 }],
        reg: AtomicU64::new(0),
    });
    bus.add_device(dev).unwrap();

    let ecam = bus.ecam_device();
    let addr_a = PCIE_MMIO32_BASE + 0x0010_0000;
    let addr_b = PCIE_MMIO32_BASE + 0x0020_0000;
    ecam.write(PciEcamDevice::encode_offset(bdf, 0x10), 4, addr_a);
    ecam.write(PciEcamDevice::encode_offset(bdf, 0x04), 2, u64::from(PCI_COMMAND_MEMORY));

    let done = Arc::new(AtomicBool::new(false));
    let start = Arc::new(std::sync::Barrier::new(5));
    let mut readers = Vec::new();
    for t in 0..4u64 {
        let b = Arc::clone(&bus);
        let d = Arc::clone(&done);
        let s = Arc::clone(&start);
        readers.push(std::thread::spawn(move || {
            s.wait();
            let mut ops = 0u64;
            while !d.load(Ordering::Relaxed) || ops < 64 {
                let target = if (ops + t).is_multiple_of(2) { addr_a } else { addr_b };
                b.mmio_write(target + 0x10, 4, 0x55aa_0000 | (ops & 0xffff));
                let _ = b.mmio_read(target + 0x10, 4);
                ops += 1;
            }
            assert!(ops >= 64);
        }));
    }

    // Start relocations only once all 4 reader threads are running concurrently.
    start.wait();
    for i in 0..64u32 {
        let next = if i % 2 == 0 { addr_b } else { addr_a };
        ecam.write(PciEcamDevice::encode_offset(bdf, 0x10), 4, next);
        assert_eq!(bus.mapped_bar_ipa(bdf, 0), Some(next));
        std::thread::yield_now();
    }

    done.store(true, Ordering::Relaxed);
    for h in readers {
        h.join().unwrap();
    }
    assert_eq!(bus.mmio_read(addr_a + 0x10, 4) & 0xffff_0000, 0x55aa_0000);
    assert_eq!(bus.live_snapshot_count(), 1);
}

#[test]
fn t_pci_1_bar_toggle_reclamation_leaves_single_live_snapshot() {
    struct SimpleBarDev {
        bdf: PciBdf,
        bars: [BarDef; 1],
    }

    impl PciDevice for SimpleBarDev {
        fn bdf(&self) -> PciBdf {
            self.bdf
        }
        fn config_read(&self, _offset: u16, _size: usize) -> u64 {
            0
        }
        fn config_write(&self, _offset: u16, _size: usize, _val: u64) {}
        fn bar_defs(&self) -> &[BarDef] {
            &self.bars
        }
        fn bar_read(&self, _bar: u8, _offset: u64, _size: usize) -> u64 {
            0x1234
        }
        fn bar_write(&self, _bar: u8, _offset: u64, _size: usize, _val: u64) {}
        fn reset(&self) {}
    }

    let bus = Arc::new(PciBus::new());
    let bdf = PciBdf::new(0, 4, 0);
    bus.add_device(Arc::new(SimpleBarDev {
        bdf,
        bars: [BarDef { index: 0, size: 0x10000, kind: BarKind::Mem32 }],
    }))
    .unwrap();

    let ecam = bus.ecam_device();
    let cmd_off = PciEcamDevice::encode_offset(bdf, 0x04);
    let bar0_off = PciEcamDevice::encode_offset(bdf, 0x10);
    let addr_a = PCIE_MMIO32_BASE + 0x0010_0000;
    let addr_b = PCIE_MMIO32_BASE + 0x0020_0000;
    ecam.write(bar0_off, 4, addr_a);

    assert_eq!(bus.live_snapshot_count(), 1);
    for i in 0..100_000u32 {
        if i % 2 == 0 {
            ecam.write(cmd_off, 2, u64::from(PCI_COMMAND_MEMORY));
        } else {
            ecam.write(cmd_off, 2, 0);
        }
        if i % 10 == 0 {
            let next = if (i / 10) % 2 == 0 { addr_b } else { addr_a };
            ecam.write(bar0_off, 4, next);
        }
    }
    assert_eq!(bus.live_snapshot_count(), 1);
}

#[test]
fn overlapping_bar_and_rom_placements_are_rejected() {
    use std::sync::atomic::AtomicU64;

    struct TaggedBarDev {
        bdf: PciBdf,
        bars: Vec<BarDef>,
        tag: u64,
        rom_size: u32,
        map_calls: AtomicU64,
    }

    impl PciDevice for TaggedBarDev {
        fn bdf(&self) -> PciBdf {
            self.bdf
        }
        fn config_read(&self, _offset: u16, _size: usize) -> u64 {
            0
        }
        fn config_write(&self, _offset: u16, _size: usize, _val: u64) {}
        fn bar_defs(&self) -> &[BarDef] {
            &self.bars
        }
        fn bar_read(&self, bar: u8, _offset: u64, _size: usize) -> u64 {
            (self.tag << 8) | u64::from(bar)
        }
        fn bar_write(&self, _bar: u8, _offset: u64, _size: usize, _val: u64) {}
        fn on_bar_mapped(&self, _bar: u8, _ipa: u64) -> bool {
            self.map_calls.fetch_add(1, Ordering::Relaxed);
            true
        }
        fn rom_size(&self) -> u32 {
            self.rom_size
        }
        fn rom_read(&self, _offset: u64, _size: usize) -> u64 {
            0xaa55
        }
        fn reset(&self) {}
    }

    let bus = Arc::new(PciBus::new());
    let bdf_a = PciBdf::new(0, 5, 0);
    let bdf_b = PciBdf::new(0, 6, 0);
    let dev_a = Arc::new(TaggedBarDev {
        bdf: bdf_a,
        bars: vec![
            BarDef { index: 0, size: 0x20000, kind: BarKind::Mem32 },
            BarDef { index: 2, size: 0x10000, kind: BarKind::Mem32 },
        ],
        tag: 0xaa,
        rom_size: 0x10000,
        map_calls: AtomicU64::new(0),
    });
    let dev_b = Arc::new(TaggedBarDev {
        bdf: bdf_b,
        bars: vec![BarDef { index: 0, size: 0x10000, kind: BarKind::Mem32 }],
        tag: 0xbb,
        rom_size: 0,
        map_calls: AtomicU64::new(0),
    });
    bus.add_device(dev_a.clone()).unwrap();
    bus.add_device(dev_b.clone()).unwrap();

    let ecam = bus.ecam_device();
    let base = PCIE_MMIO32_BASE + 0x0040_0000;

    // Map dev_a BAR 0 at base..base+0x20000, and attempt to overlap dev_a BAR 2 at base+0x10000.
    ecam.write(PciEcamDevice::encode_offset(bdf_a, 0x10), 4, base);
    ecam.write(PciEcamDevice::encode_offset(bdf_a, 0x18), 4, base + 0x10000);
    ecam.write(PciEcamDevice::encode_offset(bdf_a, 0x30), 4, base | 1);
    ecam.write(PciEcamDevice::encode_offset(bdf_a, 0x04), 2, u64::from(PCI_COMMAND_MEMORY));

    assert_eq!(bus.mapped_bar_ipa(bdf_a, 0), Some(base));
    assert_eq!(bus.mapped_bar_ipa(bdf_a, 2), None);
    assert_eq!(bus.mapped_rom_ipa(bdf_a), None);
    assert_eq!(dev_a.map_calls.load(Ordering::Relaxed), 1);
    assert_eq!(bus.mmio_read(base, 4), 0xaa00);

    // Attempt to map dev_b BAR 0 overlapping the upper half of dev_a BAR 0 -> rejected!
    ecam.write(PciEcamDevice::encode_offset(bdf_b, 0x10), 4, base + 0x10000);
    ecam.write(PciEcamDevice::encode_offset(bdf_b, 0x04), 2, u64::from(PCI_COMMAND_MEMORY));
    assert_eq!(bus.mapped_bar_ipa(bdf_b, 0), None);
    assert_eq!(dev_b.map_calls.load(Ordering::Relaxed), 0);
    assert_eq!(bus.mmio_read(base + 0x10000, 4), 0xaa00);

    // Adjacent non-overlapping placement at base+0x20000 succeeds.
    ecam.write(PciEcamDevice::encode_offset(bdf_b, 0x10), 4, base + 0x20000);
    assert_eq!(bus.mapped_bar_ipa(bdf_b, 0), Some(base + 0x20000));
    assert_eq!(dev_b.map_calls.load(Ordering::Relaxed), 1);
    assert_eq!(bus.mmio_read(base + 0x20000, 4), 0xbb00);

    // Moving dev_b BAR 0 onto dev_a BAR 0 unmaps dev_b BAR 0 and rejects the overlap.
    ecam.write(PciEcamDevice::encode_offset(bdf_b, 0x10), 4, base);
    assert_eq!(bus.mapped_bar_ipa(bdf_b, 0), None);
    assert_eq!(bus.mmio_read(base + 0x20000, 4), 0);
    assert_eq!(bus.mmio_read(base, 4), 0xaa00);
}

#[test]
fn live_pci_bar_swap_across_devices_and_sibling_bars_reconciles_deferred_bars() {
    struct SwapDev {
        bdf: PciBdf,
        bars: Vec<BarDef>,
        tag: u64,
    }
    impl PciDevice for SwapDev {
        fn bdf(&self) -> PciBdf {
            self.bdf
        }
        fn bar_defs(&self) -> &[BarDef] {
            &self.bars
        }
        fn config_read(&self, _reg: u16, _size: usize) -> u64 {
            0
        }
        fn config_write(&self, _reg: u16, _size: usize, _val: u64) {}
        fn bar_read(&self, bar: u8, _offset: u64, _size: usize) -> u64 {
            (self.tag << 8) | u64::from(bar)
        }
        fn bar_write(&self, _bar: u8, _offset: u64, _size: usize, _val: u64) {}
        fn reset(&self) {}
    }

    let bus = Arc::new(PciBus::new());
    let bdf_a = PciBdf::new(0, 1, 0);
    let bdf_b = PciBdf::new(0, 5, 0);
    let dev_a = Arc::new(SwapDev {
        bdf: bdf_a,
        bars: vec![
            BarDef { index: 0, size: 0x4000, kind: BarKind::Mem32 },
            BarDef { index: 2, size: 0x4000, kind: BarKind::Mem32 },
        ],
        tag: 0x11,
    });
    let dev_b = Arc::new(SwapDev {
        bdf: bdf_b,
        bars: vec![BarDef { index: 0, size: 0x4000, kind: BarKind::Mem32 }],
        tag: 0x55,
    });
    bus.add_device(dev_a).unwrap();
    bus.add_device(dev_b).unwrap();

    let ecam = bus.ecam_device();
    let addr0 = PCIE_MMIO32_BASE;
    let addr1 = PCIE_MMIO32_BASE + 0x8000;
    let addr2 = PCIE_MMIO32_BASE + 0x1_0000;

    // Initial EDK2 layout: dev_a BAR0=addr1, BAR2=addr2; dev_b BAR0=addr0 (both MEM enabled).
    ecam.write(PciEcamDevice::encode_offset(bdf_a, 0x10), 4, addr1);
    ecam.write(PciEcamDevice::encode_offset(bdf_a, 0x18), 4, addr2);
    ecam.write(PciEcamDevice::encode_offset(bdf_a, 0x04), 2, u64::from(PCI_COMMAND_MEMORY));
    ecam.write(PciEcamDevice::encode_offset(bdf_b, 0x10), 4, addr0);
    ecam.write(PciEcamDevice::encode_offset(bdf_b, 0x04), 2, u64::from(PCI_COMMAND_MEMORY));
    assert_eq!(bus.mapped_bar_ipa(bdf_a, 0), Some(addr1));
    assert_eq!(bus.mapped_bar_ipa(bdf_b, 0), Some(addr0));

    // Step 1 (Linux reassign): move dev_a BAR0 onto addr0 while dev_b still holds addr0.
    // dev_a BAR0 is deferred (never overlaps dev_b), vacating addr1.
    ecam.write(PciEcamDevice::encode_offset(bdf_a, 0x10), 4, addr0);
    assert_eq!(bus.mapped_bar_ipa(bdf_a, 0), None);
    assert_eq!(bus.mapped_bar_ipa(bdf_b, 0), Some(addr0));
    assert_eq!(bus.mmio_read(addr0, 4), 0x5500);

    // Step 2: move dev_b BAR0 onto addr1 -> vacates addr0 -> deferred dev_a BAR0 reconciles!
    ecam.write(PciEcamDevice::encode_offset(bdf_b, 0x10), 4, addr1);
    assert_eq!(bus.mapped_bar_ipa(bdf_b, 0), Some(addr1));
    assert_eq!(bus.mapped_bar_ipa(bdf_a, 0), Some(addr0));
    assert_eq!(bus.mmio_read(addr0, 4), 0x1100);
    assert_eq!(bus.mmio_read(addr1, 4), 0x5500);

    // Sibling BAR swap on dev_a (BAR0 addr0 <-> BAR2 addr2) while MEM enabled:
    ecam.write(PciEcamDevice::encode_offset(bdf_a, 0x10), 4, addr2);
    assert_eq!(bus.mapped_bar_ipa(bdf_a, 0), None);
    assert_eq!(bus.mapped_bar_ipa(bdf_a, 2), Some(addr2));
    ecam.write(PciEcamDevice::encode_offset(bdf_a, 0x18), 4, addr0);
    assert_eq!(bus.mapped_bar_ipa(bdf_a, 0), Some(addr2));
    assert_eq!(bus.mapped_bar_ipa(bdf_a, 2), Some(addr0));
    assert_eq!(bus.mmio_read(addr2, 4), 0x1100);
    assert_eq!(bus.mmio_read(addr0, 4), 0x1102);
}

#[test]
fn ipa36_pci_bus_places_64bit_bars_inside_36bit_window_and_rejects_above_limit() {
    struct Pref64Dev(PciBdf, [BarDef; 1]);
    impl PciDevice for Pref64Dev {
        fn bdf(&self) -> PciBdf {
            self.0
        }
        fn config_read(&self, _reg: u16, _size: usize) -> u64 {
            0
        }
        fn config_write(&self, _reg: u16, _size: usize, _value: u64) {}
        fn bar_defs(&self) -> &[BarDef] {
            &self.1
        }
        fn bar_read(&self, _bar: u8, _offset: u64, _size: usize) -> u64 {
            0xfeed_face
        }
        fn bar_write(&self, _bar: u8, _offset: u64, _size: usize, _val: u64) {}
        fn reset(&self) {}
    }

    let layout = crate::layout::IpaLayout::IPA36;
    let bus = Arc::new(PciBus::with_layout(layout));
    let bdf = PciBdf::new(0, 3, 0);
    bus.add_device(Arc::new(Pref64Dev(
        bdf,
        [BarDef { index: 4, size: 0x10_0000, kind: BarKind::Mem64 { prefetchable: true } }],
    )))
    .unwrap();
    let ecam = bus.ecam_device();
    let lo = ecam.read(PciEcamDevice::encode_offset(bdf, 0x20), 4) as u32 & !0xf;
    let hi = ecam.read(PciEcamDevice::encode_offset(bdf, 0x24), 4) as u32;
    let assigned = (u64::from(hi) << 32) | u64::from(lo);
    assert_eq!(assigned, layout.pcie_mmio64_base);
    ecam.write(PciEcamDevice::encode_offset(bdf, 0x04), 2, u64::from(PCI_COMMAND_MEMORY));
    assert_eq!(bus.mapped_bar_ipa(bdf, 4), Some(layout.pcie_mmio64_base));
    assert_eq!(bus.mmio64_device().read(0, 4), 0xfeed_face);

    // Moving BAR 4 past the 36-bit IPA limit must not map.
    let oob = layout.ipa_limit;
    ecam.write(PciEcamDevice::encode_offset(bdf, 0x20), 4, u64::from(oob as u32));
    ecam.write(PciEcamDevice::encode_offset(bdf, 0x24), 4, u64::from((oob >> 32) as u32));
    assert_eq!(bus.mapped_bar_ipa(bdf, 4), None);
}

/// A device with one 64-bit BAR 2 that writes down where it is mapped (`true`) and unmapped (`false`).
struct Bar64Dev {
    bars: [BarDef; 1],
    moves: Mutex<Vec<(bool, u64)>>,
}

impl PciDevice for Bar64Dev {
    fn bdf(&self) -> PciBdf {
        PciBdf::new(0, 7, 0)
    }
    fn config_read(&self, _offset: u16, _size: usize) -> u64 {
        0
    }
    fn config_write(&self, _offset: u16, _size: usize, _val: u64) {}
    fn bar_defs(&self) -> &[BarDef] {
        &self.bars
    }
    fn bar_read(&self, _bar: u8, _offset: u64, _size: usize) -> u64 {
        0
    }
    fn bar_write(&self, _bar: u8, _offset: u64, _size: usize, _val: u64) {}
    fn on_bar_mapped(&self, _bar: u8, ipa: u64) -> bool {
        self.moves.lock().unwrap().push((true, ipa));
        true
    }
    fn on_bar_unmapped(&self, _bar: u8, old_ipa: u64) -> bool {
        self.moves.lock().unwrap().push((false, old_ipa));
        true
    }
    fn reset(&self) {}
}

/// The device above on a bus of its own, decoding memory, with its BAR 2 at the returned address.
fn bus_with_bar64(size: u64) -> (Arc<PciBus>, Arc<Bar64Dev>, u64) {
    let bus = Arc::new(PciBus::new());
    let kind = BarKind::Mem64 { prefetchable: true };
    let dev = Arc::new(Bar64Dev { bars: [BarDef { index: 2, size, kind }], moves: Mutex::default() });
    bus.add_device(dev.clone()).unwrap();
    bus.config_write(dev.bdf(), 0x04, 2, u64::from(PCI_COMMAND_MEMORY));
    let ipa = bus.mapped_bar_ipa(dev.bdf(), 2).unwrap();
    assert_eq!(std::mem::take(&mut *dev.moves.lock().unwrap()), [(true, ipa)]);
    (bus, dev, ipa)
}

const BAR2_LO: u16 = 0x18;
const BAR2_HI: u16 = 0x1c;

#[test]
fn sizing_a_64bit_bar_a_dword_at_a_time_never_maps_it_at_half_an_address() {
    // Below and above 4 GiB, where the upper dword takes part in the size.
    for size in [0x1_0000, 64 << 20, 256 << 20, 16u64 << 30] {
        for ones in [0xffff_ffffu64, 0xffff_fff0] {
            let (bus, dev, ipa) = bus_with_bar64(size);
            let bdf = dev.bdf();
            let write = |reg, value| bus.config_write(bdf, reg, 4, value);
            let mapped = || bus.mapped_bar_ipa(bdf, 2);
            let size_of = |lo: u64, hi: u64| (!((hi << 32) | (lo & !0xf))).wrapping_add(1);
            let (lo, hi) = (ipa & 0xffff_ffff, ipa >> 32);

            // Linux: each dword is sized and put back before the next.
            write(BAR2_LO, ones);
            let size_lo = bus.config_read(bdf, BAR2_LO, 4);
            assert_eq!(mapped(), None, "size {size:#x}, lower dword");
            write(BAR2_LO, lo);
            assert_eq!(mapped(), Some(ipa));
            write(BAR2_HI, 0xffff_ffff);
            let size_hi = bus.config_read(bdf, BAR2_HI, 4);
            assert_eq!(mapped(), None, "size {size:#x}, upper dword");
            write(BAR2_HI, hi);
            assert_eq!(mapped(), Some(ipa));
            assert_eq!(size_of(size_lo, size_hi), size);

            // Others size both dwords at once, and put them back in either order.
            for [first, second] in [[(BAR2_LO, lo), (BAR2_HI, hi)], [(BAR2_HI, hi), (BAR2_LO, lo)]] {
                write(BAR2_LO, ones);
                write(BAR2_HI, 0xffff_ffff);
                write(first.0, first.1);
                assert_eq!(mapped(), None);
                // Switching decoding off and on in between doesn't end the probe.
                bus.config_write(bdf, 0x04, 2, 0);
                bus.config_write(bdf, 0x04, 2, u64::from(PCI_COMMAND_MEMORY));
                assert_eq!(mapped(), None);
                write(second.0, second.1);
                assert_eq!(mapped(), Some(ipa));
            }

            // The device has seen its own address alone, and every map was undone before the next.
            let moves = dev.moves.lock().unwrap();
            assert!(!moves.is_empty());
            for (i, &(on, at)) in moves.iter().enumerate() {
                assert_eq!((on, at), (i % 2 == 1, ipa), "size {size:#x}, move {i}");
            }
        }
    }
}

#[test]
fn a_64bit_bar_may_lie_where_its_lower_dword_looks_like_a_size_mask() {
    // The last place below a multiple of 4 GiB: what a probe of the lower dword reads back.
    for (size, lo) in [(64u64 << 20, 0xfc00_0000u64), (256 << 20, 0xf000_0000), (0x1_0000, 0xffff_0000)] {
        let (bus, dev, first) = bus_with_bar64(size);
        let bdf = dev.bdf();
        let place = |ipa: u64| {
            bus.config_write(bdf, BAR2_LO, 4, (ipa & 0xffff_ffff) | 0xc);
            bus.config_write(bdf, BAR2_HI, 4, ipa >> 32);
        };
        for hi in [first >> 32, 0x81, 0xff] {
            let ipa = (hi << 32) | lo;
            place(ipa);
            assert_eq!(bus.mapped_bar_ipa(bdf, 2), Some(ipa), "size {size:#x}");
            assert_eq!(dev.moves.lock().unwrap().last(), Some(&(true, ipa)));
        }
        // It is still there after a probe that puts the same address back.
        bus.config_write(bdf, BAR2_LO, 4, 0xffff_ffff);
        assert_eq!(bus.mapped_bar_ipa(bdf, 2), None);
        bus.config_write(bdf, BAR2_LO, 4, lo);
        assert_eq!(bus.mapped_bar_ipa(bdf, 2), Some((0xff << 32) | lo));
    }
}

#[test]
fn a_reset_ends_a_probe() {
    let (bus, dev, ipa) = bus_with_bar64(64 << 20);
    bus.config_write(dev.bdf(), BAR2_LO, 4, 0xffff_ffff);
    bus.reset_all();
    bus.config_write(dev.bdf(), 0x04, 2, u64::from(PCI_COMMAND_MEMORY));
    assert_eq!(bus.mapped_bar_ipa(dev.bdf(), 2), Some(ipa));
}

#[test]
fn a_write_to_read_only_bits_alone_does_not_make_a_probe_of_an_address() {
    // Where the writable half of the lower dword is all ones.
    let (bus, dev, first) = bus_with_bar64(0x1_0000);
    let bdf = dev.bdf();
    let ipa = (first >> 32 << 32) | 0xffff_0000;
    let mapped = || bus.mapped_bar_ipa(bdf, 2);
    bus.config_write(bdf, BAR2_LO, 4, ipa & 0xffff_ffff);
    assert_eq!(mapped(), Some(ipa));
    dev.moves.lock().unwrap().clear();
    bus.config_write(bdf, BAR2_LO, 2, 0xffff);
    for lane in 0..2 {
        bus.config_write(bdf, BAR2_LO + lane, 1, 0xff);
    }
    // Switching decoding goes through the same decision.
    assert_eq!(mapped(), Some(ipa));
    assert!(dev.moves.lock().unwrap().is_empty());
    bus.config_write(bdf, 0x04, 2, 0);
    bus.config_write(bdf, 0x04, 2, u64::from(PCI_COMMAND_MEMORY));
    assert_eq!(mapped(), Some(ipa));

    // A probe of the whole dword is one, and so is one in halves. Both end with the address, even if
    // its upper half goes first and looks the same.
    let ones = |reg, size| bus.config_write(bdf, reg, size, 0xffff_ffff);
    let whole: &dyn Fn() = &|| ones(BAR2_LO, 4);
    let halves: &dyn Fn() = &|| {
        ones(BAR2_LO, 2);
        ones(BAR2_LO + 2, 2);
    };
    for probe in [whole, halves] {
        probe();
        assert_eq!(mapped(), None);
        assert_eq!(bus.config_read(bdf, BAR2_LO, 4), 0xffff_000c);
        bus.config_write(bdf, BAR2_LO + 2, 2, 0xffff);
        bus.config_write(bdf, BAR2_LO, 2, 0);
        assert_eq!(mapped(), Some(ipa));
    }
    ones(BAR2_HI, 4);
    assert_eq!(mapped(), None);
    bus.config_write(bdf, BAR2_HI, 4, ipa >> 32);
    assert_eq!(mapped(), Some(ipa));
}

/// A device with BARs 0 and 2. Map and unmap of BAR 0 can be told to fail.
struct StubbornDev {
    bdf: PciBdf,
    bars: [BarDef; 2],
    map_fails: std::sync::atomic::AtomicBool,
    unmap_fails: std::sync::atomic::AtomicBool,
    /// Bar, whether it was a map, address.
    calls: Mutex<Vec<(u8, bool, u64)>>,
}

impl StubbornDev {
    fn on(bus: &PciBus, dev: u8) -> Arc<Self> {
        let bar = |index| BarDef { index, size: 0x1_0000, kind: BarKind::Mem32 };
        let dev = Arc::new(Self {
            bdf: PciBdf::new(0, dev, 0),
            bars: [bar(0), bar(2)],
            map_fails: false.into(),
            unmap_fails: false.into(),
            calls: Mutex::default(),
        });
        bus.add_device(dev.clone()).unwrap();
        dev
    }

    fn calls(&self) -> Vec<(u8, bool, u64)> {
        std::mem::take(&mut *self.calls.lock().unwrap())
    }
}

impl PciDevice for StubbornDev {
    fn bdf(&self) -> PciBdf {
        self.bdf
    }
    fn config_read(&self, _offset: u16, _size: usize) -> u64 {
        0
    }
    fn config_write(&self, _offset: u16, _size: usize, _val: u64) {}
    fn bar_defs(&self) -> &[BarDef] {
        &self.bars
    }
    fn bar_read(&self, bar: u8, _offset: u64, _size: usize) -> u64 {
        (u64::from(self.bdf.dev) << 8) | u64::from(bar)
    }
    fn bar_write(&self, _bar: u8, _offset: u64, _size: usize, _val: u64) {}
    fn on_bar_mapped(&self, bar: u8, ipa: u64) -> bool {
        self.calls.lock().unwrap().push((bar, true, ipa));
        bar != 0 || !self.map_fails.load(Ordering::Relaxed)
    }
    fn on_bar_unmapped(&self, bar: u8, old_ipa: u64) -> bool {
        self.calls.lock().unwrap().push((bar, false, old_ipa));
        bar != 0 || !self.unmap_fails.load(Ordering::Relaxed)
    }
    fn reset(&self) {}
}

const PLACE_1: u64 = PCIE_MMIO32_BASE + 0x40_0000;
const PLACE_2: u64 = PCIE_MMIO32_BASE + 0x50_0000;
const PLACE_3: u64 = PCIE_MMIO32_BASE + 0x60_0000;

/// Two such devices that decode memory, the first with its BAR 0 at `PLACE_1`.
fn two_stubborn_devices() -> (Arc<PciBus>, Arc<StubbornDev>, Arc<StubbornDev>) {
    let bus = Arc::new(PciBus::new());
    let (a, b) = (StubbornDev::on(&bus, 3), StubbornDev::on(&bus, 4));
    bus.config_write(a.bdf, 0x10, 4, PLACE_1);
    for dev in [&a, &b] {
        bus.config_write(dev.bdf, 0x04, 2, u64::from(PCI_COMMAND_MEMORY));
        dev.calls();
    }
    (bus, a, b)
}

#[test]
fn a_bar_that_could_not_be_unmapped_keeps_its_range() {
    let (bus, a, b) = two_stubborn_devices();
    let place = |dev: &StubbornDev, ipa: u64| bus.config_write(dev.bdf, 0x10, 4, ipa);
    let at = |dev: &StubbornDev| bus.mapped_bar_ipa(dev.bdf, 0);
    a.unmap_fails.store(true, Ordering::Relaxed);

    // The move stops where it is, and the one that waits for the range doesn't get it.
    place(&b, PLACE_1);
    assert_eq!(at(&b), None);
    b.calls();
    a.calls();
    place(&a, PLACE_2);
    assert_eq!((at(&a), at(&b)), (Some(PLACE_1), None));
    assert_eq!(a.calls(), [(0, false, PLACE_1)]);
    assert_eq!(b.calls(), []);
    assert_eq!(bus.mmio_read(PLACE_1, 4), 0x300);
    // Nor does a sibling, or anybody who asks again.
    bus.config_write(a.bdf, 0x18, 4, PLACE_1 + 0x1000);
    place(&b, PLACE_1);
    assert_eq!((at(&a), at(&b), bus.mapped_bar_ipa(a.bdf, 2)), (Some(PLACE_1), None, None));
    assert!(a.calls().iter().all(|&(_, is_map, _)| !is_map), "nothing of it was mapped");
    assert_eq!(b.calls(), []);
    // What it wanted to have is not taken by it.
    bus.config_write(b.bdf, 0x18, 4, PLACE_2);
    assert_eq!(bus.mapped_bar_ipa(b.bdf, 2), Some(PLACE_2));
    bus.config_write(b.bdf, 0x18, 4, PLACE_3);

    // Back in its old place, the device hears of it, although the bus never took it away.
    a.calls();
    place(&a, PLACE_1);
    assert_eq!(a.calls(), [(0, true, PLACE_1)]);
    place(&a, PLACE_1);
    assert_eq!(a.calls(), []);

    // As soon as it lets go, both are where they should be.
    place(&a, PLACE_2);
    a.unmap_fails.store(false, Ordering::Relaxed);
    a.calls();
    b.calls();
    place(&b, PLACE_1);
    assert_eq!((at(&a), at(&b)), (Some(PLACE_2), Some(PLACE_1)));
    assert_eq!(a.calls(), [(0, false, PLACE_1), (0, true, PLACE_2)]);
    assert_eq!(b.calls(), [(0, true, PLACE_1)]);
    assert_eq!(bus.mmio_read(PLACE_1, 4), 0x400);
    assert_eq!(bus.mmio_read(PLACE_2, 4), 0x300);
}

#[test]
fn a_bar_that_could_not_be_mapped_can_be_tried_again_and_leaves_its_range_to_others() {
    let (bus, a, b) = two_stubborn_devices();
    let place = |dev: &StubbornDev, ipa: u64| bus.config_write(dev.bdf, 0x10, 4, ipa);
    let at = |dev: &StubbornDev| bus.mapped_bar_ipa(dev.bdf, 0);
    b.map_fails.store(true, Ordering::Relaxed);
    place(&b, PLACE_2);
    assert_eq!(at(&b), None);
    assert_eq!(b.calls().last(), Some(&(0, true, PLACE_2)));
    assert_eq!(bus.mmio_read(PLACE_2, 4), 0);
    // The same address once more is another try.
    b.map_fails.store(false, Ordering::Relaxed);
    place(&b, PLACE_2);
    assert_eq!(at(&b), Some(PLACE_2));
    assert_eq!(b.calls(), [(0, true, PLACE_2)]);
    assert_eq!(bus.mmio_read(PLACE_2, 4), 0x400);

    // Two wait for the range of a's BAR 2. a's BAR 0 is the first to get it and can't be there, and so
    // the other one has it in the same step.
    place(&a, PLACE_3);
    bus.config_write(a.bdf, 0x18, 4, PLACE_1);
    place(&a, PLACE_1);
    place(&b, PLACE_1);
    assert_eq!((at(&a), at(&b)), (None, None));
    a.map_fails.store(true, Ordering::Relaxed);
    a.calls();
    b.calls();
    bus.config_write(a.bdf, 0x18, 4, PLACE_3);
    assert_eq!((at(&a), at(&b)), (None, Some(PLACE_1)));
    assert_eq!(a.calls(), [(2, false, PLACE_1), (0, true, PLACE_1), (2, true, PLACE_3)]);
    assert_eq!(b.calls(), [(0, true, PLACE_1)]);
    assert_eq!(bus.mmio_read(PLACE_1, 4), 0x400);
}

#[test]
fn a_reset_keeps_the_range_of_a_bar_that_could_not_be_unmapped() {
    let (bus, a, b) = two_stubborn_devices();
    a.unmap_fails.store(true, Ordering::Relaxed);
    bus.reset_all();
    assert_eq!(bus.mapped_bar_ipa(a.bdf, 0), Some(PLACE_1));
    assert_eq!(bus.mapped_bar_ipa(b.bdf, 0), None);
    bus.config_write(b.bdf, 0x10, 4, PLACE_1);
    bus.config_write(b.bdf, 0x04, 2, u64::from(PCI_COMMAND_MEMORY));
    assert_eq!(bus.mapped_bar_ipa(b.bdf, 0), None);
    a.unmap_fails.store(false, Ordering::Relaxed);
    bus.reset_all();
    assert_eq!(bus.mapped_bar_ipa(a.bdf, 0), None);
}
