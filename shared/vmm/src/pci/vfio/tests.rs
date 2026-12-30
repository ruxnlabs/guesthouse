// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Unit tests for VFIO / `iommufd` PCI passthrough (guest RAM-only DMA filtering, BAR mmap /
//! MSI-X hole splitting, PCI config/MSI/MSI-X virtualization, and IRQ state transitions).

use std::collections::BTreeMap;
use std::io;
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::sync::{Arc, Mutex};

use super::VfioPciDevice;
use super::bars::{
    BarMmapSlice, PreparedBarMmap, VfioBar, VfioMmapOwner, compute_bar_mmap_slices, parse_region_caps,
};
use super::config::{
    ConfigBacking, VfioConfigSpace, discover_bars, parse_all_pci_capabilities, parse_pci_capabilities,
};
use super::ioctl::{
    VFIO_IRQ_SET_ACTION_TRIGGER, VFIO_IRQ_SET_ACTION_UNMASK, VFIO_PCI_INTX_IRQ_INDEX, VFIO_PCI_MSI_IRQ_INDEX,
    VFIO_PCI_MSIX_IRQ_INDEX, VFIO_REGION_INFO_CAP_MSIX_MAPPABLE, VFIO_REGION_INFO_CAP_SPARSE_MMAP,
    VfioInfoCapHeader, VfioRegionInfoCapSparseMmap, VfioRegionSparseMmapArea, create_eventfd,
};
use super::iommufd::{DmaRamRegion, IommufdContainer, IommufdOps, select_dma_ram_regions_from_spans};
use super::irqs::{IrqModeSummary, VfioIrqBackend, VfioIrqCaps, VfioIrqManager, VfioIrqOps};
use crate::error::VmmError;
use crate::hypervisor::MsiMessage;
use crate::mem::GuestRamSpan;
use crate::pci::bus::{
    BarDef, BarKind, PCI_COMMAND_INTX_DISABLE, PCI_COMMAND_MASTER, PCI_COMMAND_MEMORY, PciBdf, PciBus,
    PciDevice,
};
use crate::pci::msi::PCI_CAP_ID_MSI;
use crate::pci::msix::PCI_CAP_ID_MSIX;
use crate::traits::Stage2Mapper;

const PAGE: u64 = 4096;

#[test]
fn dma_ram_filter_maps_split_ram_and_excludes_gpupv_gpio_and_mmio_apertures() {
    let low_base = 0x0000_0000u64;
    let low_size = 0x8000_0000usize; // 2 GiB
    let high_base = 0x1_0000_0000u64;
    let high_size = 0x8000_0000usize; // 2 GiB
    let host_lo = 0x7f00_0000_0000u64;
    let host_hi = host_lo + low_size as u64;

    let spans = [
        GuestRamSpan { gpa: low_base, mem_offset: 0, size: low_size, host_ptr: host_lo as *mut u8 },
        GuestRamSpan { gpa: high_base, mem_offset: low_size, size: high_size, host_ptr: host_hi as *mut u8 },
    ];

    // GPU-PV VMBus IOMEM / gpio aperture (1 TiB..1 TiB+64 GiB), GPU-PV arena, and PCI MMIO32/64.
    let gpupv_gpio = 0x100_0000_0000u64..0x110_0000_0000u64;
    let gpupv_arena = 0x110_0000_0000u64..0x120_0000_0000u64;
    let mmio32 = 0xc000_0000u64..0xfec0_0000u64;
    let mmio64 = 0x40_0000_0000u64..0xc0_0000_0000u64;

    let regions = select_dma_ram_regions_from_spans(
        &spans,
        &[gpupv_gpio.clone(), gpupv_arena.clone(), mmio32.clone(), mmio64.clone()],
        PAGE,
    )
    .unwrap();

    assert_eq!(
        regions,
        vec![
            DmaRamRegion { gpa: low_base, host_ptr: host_lo, size: low_size as u64 },
            DmaRamRegion { gpa: high_base, host_ptr: host_hi, size: high_size as u64 },
        ]
    );
    for region in &regions {
        assert!(region.end() <= gpupv_gpio.start || region.gpa >= gpupv_gpio.end);
        assert!(region.end() <= mmio32.start || region.gpa >= mmio32.end);
    }

    // Defense-in-depth: even if an excluded gpio/MMIO range falls inside a span, it is carved out.
    let carved_gpio = 0x1_2000_0000u64..0x1_3000_0000u64;
    let carved = select_dma_ram_regions_from_spans(&spans, std::slice::from_ref(&carved_gpio), PAGE).unwrap();
    assert_eq!(
        carved,
        vec![
            DmaRamRegion { gpa: low_base, host_ptr: host_lo, size: low_size as u64 },
            DmaRamRegion { gpa: high_base, host_ptr: host_hi, size: 0x2000_0000 },
            DmaRamRegion { gpa: carved_gpio.end, host_ptr: host_hi + 0x3000_0000, size: 0x5000_0000 },
        ]
    );
}

#[derive(Default)]
struct FakeIommufdLog {
    next_ioas: u32,
    mapped: Vec<(u32, DmaRamRegion)>,
    unmapped: Vec<(u32, DmaRamRegion)>,
    destroyed: Vec<u32>,
    bound: Vec<(RawFd, RawFd)>,
    attached: Vec<(RawFd, u32)>,
    detached: Vec<RawFd>,
    fail_map_at: Option<usize>,
}

struct FakeIommufdOps(Arc<Mutex<FakeIommufdLog>>);

impl IommufdOps for FakeIommufdOps {
    fn ioas_alloc(&self, _iommufd: RawFd) -> io::Result<u32> {
        let mut log = self.0.lock().unwrap();
        log.next_ioas += 1;
        Ok(log.next_ioas)
    }

    fn ioas_map(&self, _iommufd: RawFd, ioas_id: u32, region: DmaRamRegion) -> io::Result<()> {
        let mut log = self.0.lock().unwrap();
        if log.fail_map_at == Some(log.mapped.len()) {
            return Err(io::Error::from_raw_os_error(libc::ENOMEM));
        }
        log.mapped.push((ioas_id, region));
        Ok(())
    }

    fn ioas_unmap(&self, _iommufd: RawFd, ioas_id: u32, region: DmaRamRegion) -> io::Result<()> {
        self.0.lock().unwrap().unmapped.push((ioas_id, region));
        Ok(())
    }

    fn destroy(&self, _iommufd: RawFd, id: u32) -> io::Result<()> {
        self.0.lock().unwrap().destroyed.push(id);
        Ok(())
    }

    fn bind_device(&self, dev_fd: RawFd, iommufd: RawFd) -> io::Result<u32> {
        self.0.lock().unwrap().bound.push((dev_fd, iommufd));
        Ok(42)
    }

    fn attach_pt(&self, dev_fd: RawFd, pt_id: u32) -> io::Result<u32> {
        self.0.lock().unwrap().attached.push((dev_fd, pt_id));
        Ok(pt_id)
    }

    fn detach_pt(&self, dev_fd: RawFd) -> io::Result<()> {
        self.0.lock().unwrap().detached.push(dev_fd);
        Ok(())
    }
}

#[test]
fn iommufd_container_maps_rolls_back_binds_and_cleans_up_on_drop() {
    let fd = create_eventfd().unwrap();
    let raw_iommu = fd.as_raw_fd();
    let log = Arc::new(Mutex::new(FakeIommufdLog { fail_map_at: Some(1), ..Default::default() }));

    let container = IommufdContainer::with_ops(fd, Box::new(FakeIommufdOps(Arc::clone(&log)))).unwrap();
    assert_eq!(container.ioas_id(), 1);

    let r0 = DmaRamRegion { gpa: 0x0, host_ptr: 0x1000_0000, size: 0x10_0000 };
    let r1 = DmaRamRegion { gpa: 0x1_0000_0000, host_ptr: 0x1010_0000, size: 0x20_0000 };

    // Second region fails -> first region is rolled back cleanly.
    assert!(container.map_regions(&[r0, r1]).is_err());
    assert!(container.mapped_regions().is_empty());
    assert_eq!(log.lock().unwrap().unmapped, vec![(1, r0)]);

    // Succeed both regions and bind/attach a device FD.
    log.lock().unwrap().fail_map_at = None;
    log.lock().unwrap().mapped.clear();
    log.lock().unwrap().unmapped.clear();
    container.map_regions(&[r0, r1]).unwrap();
    assert_eq!(container.mapped_regions(), vec![r0, r1]);

    let dev_fd: OwnedFd = create_eventfd().unwrap();
    let dev_id = container.bind_and_attach_device(dev_fd.as_raw_fd()).unwrap();
    assert_eq!(dev_id, 42);
    container.detach_device(dev_fd.as_raw_fd()).unwrap();
    drop(container);

    let log = log.lock().unwrap();
    assert_eq!(log.bound, vec![(dev_fd.as_raw_fd(), raw_iommu)]);
    assert_eq!(log.attached, vec![(dev_fd.as_raw_fd(), 1)]);
    assert_eq!(log.detached, vec![dev_fd.as_raw_fd()]);
    assert_eq!(log.unmapped, vec![(1, r1), (1, r0)]);
    assert_eq!(log.destroyed, vec![1]);
}

#[test]
fn bar_mmap_slices_split_cleanly_around_msix_table_and_pba_pages() {
    // 64 KiB BAR with MSI-X table at 0x2000 (256B -> traps page 0x2000..0x3000) and
    // PBA at 0x8040 (8B -> traps page 0x8000..0x9000).
    let slices = compute_bar_mmap_slices(0x10000, true, &[], &[(0x2000, 256), (0x8040, 8)], PAGE);
    assert_eq!(
        slices,
        vec![
            BarMmapSlice { offset: 0x0000, size: 0x2000 },
            BarMmapSlice { offset: 0x3000, size: 0x5000 },
            BarMmapSlice { offset: 0x9000, size: 0x7000 },
        ]
    );

    // Non-mappable BAR returns empty slice list (100% pread/pwrite fallback).
    assert!(compute_bar_mmap_slices(0x10000, false, &[], &[], PAGE).is_empty());

    // Sub-page BAR (< 4096 bytes) has no full host page to mmap.
    assert!(compute_bar_mmap_slices(256, true, &[], &[], PAGE).is_empty());

    // Sparse mmap capability combined with an MSI-X hole inside one sparse area.
    let sparse = compute_bar_mmap_slices(
        0x10000,
        true,
        &[(0x0000, 0x6000), (0xa000, 0x4000)],
        &[(0x2000, 0x1000)],
        PAGE,
    );
    assert_eq!(
        sparse,
        vec![
            BarMmapSlice { offset: 0x0000, size: 0x2000 },
            BarMmapSlice { offset: 0x3000, size: 0x3000 },
            BarMmapSlice { offset: 0xa000, size: 0x4000 },
        ]
    );
}

#[test]
fn parse_region_caps_reads_sparse_mmap_and_msix_mappable_chain() {
    let mut buf = vec![0u8; 128];
    let cap1_off = 32usize;
    let cap2_off = 96usize;

    let sparse_cap = VfioRegionInfoCapSparseMmap {
        header: VfioInfoCapHeader { id: VFIO_REGION_INFO_CAP_SPARSE_MMAP, version: 1, next: cap2_off as u32 },
        nr_areas: 2,
        reserved: 0,
    };
    let a0 = VfioRegionSparseMmapArea { offset: 0x0, size: 0x2000 };
    let a1 = VfioRegionSparseMmapArea { offset: 0x4000, size: 0x4000 };
    let msix_cap = VfioInfoCapHeader { id: VFIO_REGION_INFO_CAP_MSIX_MAPPABLE, version: 1, next: 0 };

    // SAFETY: POD `#[repr(C)]` structs copied into pre-sized buffer.
    unsafe {
        std::ptr::copy_nonoverlapping(
            (&raw const sparse_cap).cast::<u8>(),
            buf.as_mut_ptr().add(cap1_off),
            size_of::<VfioRegionInfoCapSparseMmap>(),
        );
        let areas_off = cap1_off + size_of::<VfioRegionInfoCapSparseMmap>();
        std::ptr::copy_nonoverlapping(
            (&raw const a0).cast::<u8>(),
            buf.as_mut_ptr().add(areas_off),
            size_of::<VfioRegionSparseMmapArea>(),
        );
        std::ptr::copy_nonoverlapping(
            (&raw const a1).cast::<u8>(),
            buf.as_mut_ptr().add(areas_off + size_of::<VfioRegionSparseMmapArea>()),
            size_of::<VfioRegionSparseMmapArea>(),
        );
        std::ptr::copy_nonoverlapping(
            (&raw const msix_cap).cast::<u8>(),
            buf.as_mut_ptr().add(cap2_off),
            size_of::<VfioInfoCapHeader>(),
        );
    }

    let (areas, msix_mappable) = parse_region_caps(&buf, cap1_off as u32);
    assert_eq!(areas, vec![(0x0, 0x2000), (0x4000, 0x4000)]);
    assert!(msix_mappable);
}

struct MemConfigBacking(Arc<Mutex<Vec<u8>>>);

impl ConfigBacking for MemConfigBacking {
    fn size(&self) -> u64 {
        self.0.lock().unwrap().len() as u64
    }

    fn read(&self, offset: u16, buf: &mut [u8]) -> io::Result<()> {
        let mem = self.0.lock().unwrap();
        let start = usize::from(offset);
        for (i, slot) in buf.iter_mut().enumerate() {
            *slot = mem.get(start + i).copied().unwrap_or(0xff);
        }
        Ok(())
    }

    fn write(&self, offset: u16, buf: &[u8]) -> io::Result<()> {
        let mut mem = self.0.lock().unwrap();
        let start = usize::from(offset);
        for (i, &b) in buf.iter().enumerate() {
            if let Some(slot) = mem.get_mut(start + i) {
                *slot = b;
            }
        }
        Ok(())
    }
}

fn sample_xhci_config_header() -> Vec<u8> {
    let mut cfg = vec![0u8; 256];
    cfg[0x00..0x02].copy_from_slice(&0x1022u16.to_le_bytes()); // Vendor: AMD
    cfg[0x02..0x04].copy_from_slice(&0x149cu16.to_le_bytes()); // Device: xHCI
    // Physical command starts with MEMORY | MASTER set (must NOT leak through config_read!).
    cfg[0x04..0x06].copy_from_slice(&(PCI_COMMAND_MEMORY | PCI_COMMAND_MASTER).to_le_bytes());
    cfg[0x06..0x08].copy_from_slice(&(1u16 << 4).to_le_bytes()); // Status: CAP_LIST
    cfg[0x0e] = 0x80; // Multi-function bit set on host -> must be cleared for guest.
    // BAR0: 64-bit non-prefetchable MMIO, BAR2: 32-bit MMIO, BAR3: I/O port (ignored)
    cfg[0x10..0x14].copy_from_slice(&0x0000_0004u32.to_le_bytes());
    cfg[0x18..0x1c].copy_from_slice(&0x0000_0000u32.to_le_bytes());
    cfg[0x1c..0x20].copy_from_slice(&0x0000_0001u32.to_le_bytes());
    cfg[0x34] = 0x50; // Cap pointer -> MSI at 0x50 -> MSI-X at 0x70
    cfg[0x3d] = 0x02; // Host INTB# -> virtualized as INTA# (1)

    // MSI cap at 0x50: 64-bit + PVM, MMC = 3 (8 vectors), next = 0x70.
    cfg[0x50] = PCI_CAP_ID_MSI;
    cfg[0x51] = 0x70;
    let msi_ctrl: u16 = (3 << 1) | (1 << 7) | (1 << 8);
    cfg[0x52..0x54].copy_from_slice(&msi_ctrl.to_le_bytes());

    // MSI-X cap at 0x70: 8 vectors (table_size = 7), table in BAR0 @ 0x2000, PBA in BAR0 @ 0x3000.
    cfg[0x70] = PCI_CAP_ID_MSIX;
    cfg[0x71] = 0x00;
    cfg[0x72..0x74].copy_from_slice(&7u16.to_le_bytes());
    cfg[0x74..0x78].copy_from_slice(&0x0000_2000u32.to_le_bytes());
    cfg[0x78..0x7c].copy_from_slice(&0x0000_3000u32.to_le_bytes());
    cfg
}

fn read_raw_u16(raw: &Mutex<Vec<u8>>, offset: usize) -> u16 {
    let guard = raw.lock().unwrap();
    u16::from_le_bytes([guard[offset], guard[offset + 1]])
}

#[test]
fn config_virtualization_isolates_command_bars_msi_and_msix_from_hardware() {
    let raw = Arc::new(Mutex::new(sample_xhci_config_header()));
    let (cfg, header) = VfioConfigSpace::new(Box::new(MemConfigBacking(Arc::clone(&raw))), true).unwrap();

    // BAR discovery: BAR0 64-bit 64 KiB, BAR2 32-bit rounded from 512B to 4096B, I/O BAR3 skipped.
    let bars = discover_bars(&header, &[0x10000, 0, 512, 0x100, 0, 0]);
    assert_eq!(
        bars,
        vec![
            BarDef { index: 0, size: 0x10000, kind: BarKind::Mem64 { prefetchable: false } },
            BarDef { index: 2, size: 4096, kind: BarKind::Mem32 },
        ]
    );

    // Capabilities parsed cleanly.
    let (msi, msix) = parse_pci_capabilities(&header);
    let msi = msi.unwrap();
    let msix = msix.unwrap();
    assert_eq!((msi.offset, msi.max_vectors(), msi.is_64bit, msi.has_pvm), (0x50, 8, true, true));
    assert_eq!(
        (msix.offset, msix.num_vectors, msix.table_bar, msix.table_offset, msix.pba_offset),
        (0x70, 8, 0, 0x2000, 0x3000)
    );

    // Command reads 0 from device so PciBus controls guest Command without stuck physical bits.
    assert_eq!(cfg.read(0x04, 2), 0);
    // Multi-function bit 7 cleared on virtual bus 0.
    assert_eq!(cfg.read(0x0e, 1), 0);
    // Interrupt Pin normalized to INTA# (1).
    assert_eq!(cfg.read(0x3d, 1), 1);

    // Guest writes to MSI capability must NOT touch physical config bytes at 0x50..0x68.
    let eff = cfg.write(0x54, 4, 0xfee0_0000);
    assert!(eff.msi_changed);
    let eff = cfg.write(0x5c, 2, 0x0041);
    assert!(eff.msi_changed);
    let eff = cfg.write(0x52, 2, 1 | (2 << 4)); // enable + MME=2 (4 vectors)
    assert!(eff.msi_changed);
    assert_eq!(cfg.read(0x54, 4), 0xfee0_0000);
    assert_eq!(&raw.lock().unwrap()[0x54..0x58], &[0, 0, 0, 0], "MSI address must stay virtualized");

    // Guest writes to MSI-X capability and table must stay virtualized.
    let eff = cfg.write(0x72, 2, 1 << 15);
    assert!(eff.msix_changed);
    assert_eq!(cfg.read(0x72, 2) & (1 << 15), 1 << 15);
    assert_eq!(read_raw_u16(&raw, 0x72) & (1 << 15), 0);

    // Applying command with MSI-X active forces physical INTX_DISABLE on while syncing MEM|MASTER.
    cfg.apply_command(PCI_COMMAND_MEMORY | PCI_COMMAND_MASTER);
    let hw_cmd = read_raw_u16(&raw, 0x04);
    assert_eq!(hw_cmd, PCI_COMMAND_MEMORY | PCI_COMMAND_MASTER | PCI_COMMAND_INTX_DISABLE);

    // MSI-X table write updates entry 1 and unmasks it.
    assert_eq!(cfg.try_msix_bar_write(0, 0x2010, 8, 0xfee0_1000), Some(Some(1)));
    assert_eq!(cfg.try_msix_bar_write(0, 0x2018, 4, 0x0055), Some(Some(1)));
    assert_eq!(cfg.try_msix_bar_write(0, 0x201c, 4, 0), Some(Some(1)));
    assert_eq!(cfg.try_msix_bar_read(0, 0x2010, 8), Some(0xfee0_1000));
    assert_eq!(cfg.try_msix_bar_read(0, 0x2018, 4), Some(0x0055));
    assert_eq!(cfg.try_msix_bar_read(0, 0x201c, 4), Some(0));
    // PBA reads 0 and writes are ignored.
    assert_eq!(cfg.try_msix_bar_read(0, 0x3000, 8), Some(0));
    assert_eq!(cfg.try_msix_bar_write(0, 0x3000, 8, u64::MAX), Some(None));
    // Non-MSI-X BAR offset returns None so caller falls back to trapped pread/pwrite.
    assert_eq!(cfg.try_msix_bar_read(0, 0x0000, 4), None);
}

#[test]
fn pci_bus_integrates_bar_sizing_and_command_isolation_with_vfio_config() {
    struct DummyVfioBusDev {
        bdf: PciBdf,
        cfg: VfioConfigSpace,
        defs: Vec<BarDef>,
    }
    impl PciDevice for DummyVfioBusDev {
        fn bdf(&self) -> PciBdf {
            self.bdf
        }
        fn config_read(&self, offset: u16, size: usize) -> u64 {
            self.cfg.read(offset, size)
        }
        fn config_write(&self, offset: u16, size: usize, val: u64) {
            self.cfg.write(offset, size, val);
        }
        fn bar_defs(&self) -> &[BarDef] {
            &self.defs
        }
        fn bar_read(&self, _bar: u8, _offset: u64, _size: usize) -> u64 {
            0
        }
        fn bar_write(&self, _bar: u8, _offset: u64, _size: usize, _val: u64) {}
        fn on_command_changed(&self, command: u16) {
            self.cfg.apply_command(command);
        }
        fn reset(&self) {
            self.cfg.reset();
        }
    }

    let raw = Arc::new(Mutex::new(sample_xhci_config_header()));
    let (cfg, header) = VfioConfigSpace::new(Box::new(MemConfigBacking(Arc::clone(&raw))), true).unwrap();
    let defs = discover_bars(&header, &[0x10000, 0, 0, 0, 0, 0]);
    let bdf = PciBdf::new(0, 8, 0);
    let bus = PciBus::new();
    bus.add_device(Arc::new(DummyVfioBusDev { bdf, cfg, defs })).unwrap();

    // Guest sees Command == 0 initially despite physical hardware having MEM|MASTER set.
    assert_eq!(bus.config_read(bdf, 0x04, 2), 0);
    // BAR0 sizing probe returns 64 KiB 64-bit mask without writing hardware config.
    bus.config_write(bdf, 0x10, 4, u64::from(u32::MAX));
    assert_eq!(bus.config_read(bdf, 0x10, 4), 0xffff_0004);
    assert_eq!(u32::from_le_bytes(raw.lock().unwrap()[0x10..0x14].try_into().unwrap()), 0x0000_0004);
    // Enabling MEM|MASTER propagates to hardware Command register.
    bus.config_write(bdf, 0x04, 2, u64::from(PCI_COMMAND_MEMORY | PCI_COMMAND_MASTER));
    assert_eq!(bus.config_read(bdf, 0x04, 2), u64::from(PCI_COMMAND_MEMORY | PCI_COMMAND_MASTER));
    assert_eq!(read_raw_u16(&raw, 0x04), PCI_COMMAND_MEMORY | PCI_COMMAND_MASTER);
}

#[derive(Default)]
struct FakeIrqState {
    next_gsi: u32,
    msi_routes: BTreeMap<u32, MsiMessage>,
    irqfds: BTreeMap<(u32, RawFd), Option<RawFd>>,
    vfio_calls: Vec<(u32, u32, u32, Vec<RawFd>)>,
}

struct FakeIrqBackend(Arc<Mutex<FakeIrqState>>);

impl VfioIrqBackend for FakeIrqBackend {
    fn allocate_msi_gsi(&self, msg: MsiMessage) -> Result<u32, VmmError> {
        let mut st = self.0.lock().unwrap();
        let gsi = 100 + st.next_gsi;
        st.next_gsi += 1;
        st.msi_routes.insert(gsi, msg);
        Ok(gsi)
    }

    fn update_msi_gsi(&self, gsi: u32, msg: MsiMessage) -> Result<(), VmmError> {
        let mut st = self.0.lock().unwrap();
        st.msi_routes.insert(gsi, msg);
        Ok(())
    }

    fn free_msi_gsi(&self, gsi: u32) -> Result<(), VmmError> {
        self.0.lock().unwrap().msi_routes.remove(&gsi);
        Ok(())
    }

    fn register_irqfd(&self, fd: RawFd, gsi: u32) -> Result<(), VmmError> {
        self.0.lock().unwrap().irqfds.insert((gsi, fd), None);
        Ok(())
    }

    fn register_irqfd_resample(&self, fd: RawFd, resample_fd: RawFd, gsi: u32) -> Result<(), VmmError> {
        self.0.lock().unwrap().irqfds.insert((gsi, fd), Some(resample_fd));
        Ok(())
    }

    fn unregister_irqfd(&self, fd: RawFd, gsi: u32) -> Result<(), VmmError> {
        self.0.lock().unwrap().irqfds.remove(&(gsi, fd));
        Ok(())
    }
}

struct FakeVfioIrqOps(Arc<Mutex<FakeIrqState>>);

impl VfioIrqOps for FakeVfioIrqOps {
    fn set_irqs_none(&self, index: u32, action: u32) -> io::Result<()> {
        self.0.lock().unwrap().vfio_calls.push((index, 0, action, Vec::new()));
        Ok(())
    }

    fn set_irqs_eventfds(&self, index: u32, start: u32, action: u32, fds: &[RawFd]) -> io::Result<()> {
        self.0.lock().unwrap().vfio_calls.push((index, start, action, fds.to_vec()));
        Ok(())
    }
}

#[test]
fn irq_manager_switches_cleanly_between_intx_msi_msix_and_disable() {
    let state = Arc::new(Mutex::new(FakeIrqState::default()));
    let caps = VfioIrqCaps { intx_count: 1, msi_count: 4, msix_count: 4 };
    let mgr = VfioIrqManager::with_ops(
        PciBdf::new(0, 8, 0).requester_id(),
        16,
        caps,
        Arc::new(FakeIrqBackend(Arc::clone(&state))),
        Box::new(FakeVfioIrqOps(Arc::clone(&state))),
    );

    let header: [u8; 256] = sample_xhci_config_header().try_into().unwrap();
    let (mut msi, mut msix) = parse_pci_capabilities(&header);
    let msi = msi.as_mut().unwrap();
    let msix = msix.as_mut().unwrap();

    // 1. Enable INTx with trigger + resamplefd.
    assert_eq!(
        mgr.sync(false, Some(msi), Some(msix)).unwrap(),
        Some((IrqModeSummary::Disabled, IrqModeSummary::Intx))
    );
    assert_eq!(mgr.sync(false, Some(msi), Some(msix)).unwrap(), None);
    {
        let st = state.lock().unwrap();
        assert_eq!(st.irqfds.len(), 1);
        let (&(gsi, _trig), &resamp) = st.irqfds.iter().next().unwrap();
        assert_eq!(gsi, 16);
        assert!(resamp.is_some(), "INTx must register KVM_IRQFD with resamplefd");
        assert!(
            st.vfio_calls.iter().any(|c| c.0 == VFIO_PCI_INTX_IRQ_INDEX
                && c.2 == VFIO_IRQ_SET_ACTION_TRIGGER
                && c.3.len() == 1)
        );
        assert!(
            st.vfio_calls.iter().any(|c| c.0 == VFIO_PCI_INTX_IRQ_INDEX
                && c.2 == VFIO_IRQ_SET_ACTION_UNMASK
                && c.3.len() == 1)
        );
    }

    // 2. Switch to 2-vector MSI (disables INTx automatically).
    msi.enabled = true;
    msi.mme = 1; // 2 vectors
    msi.msg_addr_lo = 0xfee0_0000;
    msi.msg_data = 0x40;
    assert_eq!(
        mgr.sync(false, Some(msi), Some(msix)).unwrap(),
        Some((IrqModeSummary::Intx, IrqModeSummary::Msi(2)))
    );
    {
        let st = state.lock().unwrap();
        assert_eq!(st.msi_routes.len(), 2);
        assert_eq!(st.irqfds.len(), 2);
        assert!(st.vfio_calls.iter().any(|c| c.0 == VFIO_PCI_MSI_IRQ_INDEX && c.3.len() == 2));
        let datas: Vec<u32> = st.msi_routes.values().map(|m| m.data).collect();
        assert_eq!(datas, vec![0x40, 0x41]);
    }

    // 3. Update MSI address in place without tearing down eventfds.
    let calls_before = state.lock().unwrap().vfio_calls.len();
    msi.msg_addr_lo = 0xfee0_2000;
    assert_eq!(mgr.sync(false, Some(msi), Some(msix)).unwrap(), None);
    assert_eq!(state.lock().unwrap().vfio_calls.len(), calls_before);
    assert!(state.lock().unwrap().msi_routes.values().all(|m| m.address == 0xfee0_2000));

    // 4. Switch to MSI-X with vector 1 unmasked, vector 0 masked.
    msix.enabled = true;
    msix.entries[1].msg_addr_lo = 0xfee0_3000;
    msix.entries[1].msg_data = 0x77;
    msix.entries[1].vector_ctrl = 0; // unmasked
    assert_eq!(
        mgr.sync(false, Some(msi), Some(msix)).unwrap(),
        Some((IrqModeSummary::Msi(2), IrqModeSummary::Msix(1)))
    );
    {
        let st = state.lock().unwrap();
        assert_eq!(st.msi_routes.len(), 1);
        assert_eq!(st.irqfds.len(), 1);
        let msg = st.msi_routes.values().next().unwrap();
        assert_eq!((msg.address, msg.data), (0xfee0_3000, 0x77));
        let last = st.vfio_calls.last().unwrap();
        assert_eq!(last.0, VFIO_PCI_MSIX_IRQ_INDEX);
        assert_eq!(last.3.len(), 2);
        assert_eq!(last.3[0], -1, "masked MSI-X vector 0 passes fd = -1");
        assert!(last.3[1] >= 0, "unmasked MSI-X vector 1 passes live eventfd");
    }

    // 5. Disable everything -> zero leaked GSIs or irqfds.
    mgr.disable_all();
    assert!(state.lock().unwrap().msi_routes.is_empty());
    assert!(state.lock().unwrap().irqfds.is_empty());
}

fn sample_xhci_header_with_pm_and_pcie(hw_pmcsr: u16) -> Vec<u8> {
    let mut cfg = sample_xhci_config_header();
    cfg[0x34] = 0x40; // PM at 0x40 -> MSI at 0x50 -> MSI-X at 0x70 -> PCIe at 0x80

    // PM cap at 0x40: version 3, no D1/D2 support, next = 0x50.
    cfg[0x40] = 0x01;
    cfg[0x41] = 0x50;
    cfg[0x42..0x44].copy_from_slice(&0x0003u16.to_le_bytes());
    cfg[0x44..0x46].copy_from_slice(&hw_pmcsr.to_le_bytes());

    // Chain MSI-X -> PCIe at 0x80.
    cfg[0x71] = 0x80;
    cfg[0x80] = 0x10; // PCI_CAP_ID_EXP
    cfg[0x81] = 0x00;
    cfg[0x82..0x84].copy_from_slice(&0x0002u16.to_le_bytes()); // v2 endpoint
    cfg[0x88..0x8a].copy_from_slice(&0x0000u16.to_le_bytes()); // DevCtl
    cfg
}

#[test]
fn pm_capability_virtualizes_d3_and_no_soft_reset_without_touching_hardware() {
    // Hardware starts in D3hot (3) with NoSoftRst- (bit 3 = 0).
    let raw = Arc::new(Mutex::new(sample_xhci_header_with_pm_and_pcie(0x0003)));
    let (cfg, header) = VfioConfigSpace::new(Box::new(MemConfigBacking(Arc::clone(&raw))), true).unwrap();

    // Hardware must be woken to D0 during attach.
    assert_eq!(read_raw_u16(&raw, 0x44) & 0x3, 0, "physical hardware must wake to D0");

    let parsed = parse_all_pci_capabilities(&header);
    let pm = parsed.pm.expect("PM capability parsed");
    assert_eq!(pm.offset, 0x40);
    assert!(!pm.hw_no_soft_reset);
    assert_eq!(parsed.pcie.as_ref().map(|p| p.offset), Some(0x80));

    // Guest always sees D0 initially with NoSoftRst+ (bit 3 = 1).
    assert_eq!(cfg.read(0x44, 2), 0x0008);

    // Guest writes D3hot -> virtual state transitions, physical PMCSR stays in D0.
    let eff = cfg.write(0x44, 2, 0x0003);
    assert_eq!(eff.pm_transition, Some((0, 3)));
    assert_eq!(cfg.read(0x44, 2), 0x000b);
    assert_eq!(read_raw_u16(&raw, 0x44) & 0x3, 0, "physical PMCSR must remain in D0");

    // Unsupported D1/D2 writes are ignored when PMC does not advertise them.
    let eff = cfg.write(0x44, 2, 0x0001);
    assert_eq!(eff.pm_transition, None);
    assert_eq!(cfg.read(0x44, 2) & 0x3, 3);
    let eff = cfg.write(0x44, 2, 0x0002);
    assert_eq!(eff.pm_transition, None);
    assert_eq!(cfg.read(0x44, 2) & 0x3, 3);

    // Guest transitions D3hot -> D0.
    let eff = cfg.write(0x44, 2, 0x0000);
    assert_eq!(eff.pm_transition, Some((3, 0)));
    assert_eq!(cfg.read(0x44, 2), 0x0008);
}

#[test]
fn pcie_flr_write_is_intercepted_and_not_forwarded_to_hardware() {
    let raw = Arc::new(Mutex::new(sample_xhci_header_with_pm_and_pcie(0x0000)));
    let (cfg, _header) = VfioConfigSpace::new(Box::new(MemConfigBacking(Arc::clone(&raw))), true).unwrap();

    // Write DevCtl (PCIe cap 0x80 + 8 = 0x88) with FLR (bit 15) + MaxPayload/RelaxedOrd bit (0x0020).
    let eff = cfg.write(0x88, 2, 0x8020);
    assert!(eff.flr_requested);
    assert_eq!(cfg.read(0x88, 2), 0x0020, "DevCtl virtualized without latching FLR bit");
    assert_eq!(read_raw_u16(&raw, 0x88), 0x0000, "PCIe cap writes must not reach physical hardware");

    // Non-FLR DevCtl write updates virtualized DevCtl without requesting FLR or touching hardware.
    let eff = cfg.write(0x88, 2, 0x0040);
    assert!(!eff.flr_requested);
    assert_eq!(cfg.read(0x88, 2), 0x0040);
    assert_eq!(read_raw_u16(&raw, 0x88), 0x0000);
}

#[test]
fn pcie_endpoint_on_root_bus_becomes_rciep_and_zeros_link_regs() {
    // Mirror AMD Matisse 31:00.3 PCIe v2 Endpoint at 0x64 followed by MSI at 0xa0.
    let mut header = vec![0u8; 4096];
    header[0x00..0x02].copy_from_slice(&0x1022u16.to_le_bytes());
    header[0x02..0x04].copy_from_slice(&0x149cu16.to_le_bytes());
    header[0x06..0x08].copy_from_slice(&0x0010u16.to_le_bytes()); // Cap list
    header[0x34] = 0x64;

    // PCIe v2 Endpoint (type 0x0) with Slot bit (bit 8) set.
    header[0x64] = 0x10;
    header[0x65] = 0xa0;
    header[0x66..0x68].copy_from_slice(&0x0102u16.to_le_bytes());
    // DevCap: MPS=256 (1), L0s/L1 latency bits (0x0fc0), RBE (bit 15), FLR (bit 28).
    header[0x68..0x6c].copy_from_slice(&0x1000_8fc1u32.to_le_bytes());
    // DevCtl: RelaxedOrd (0x10) + NoSnoop (0x800).
    header[0x6c..0x6e].copy_from_slice(&0x0810u16.to_le_bytes());
    // DevSta: error + TransPend bits set -> cleared in virtual view.
    header[0x6e..0x70].copy_from_slice(&0x002fu16.to_le_bytes());
    // LnkCap, LnkCtl, LnkSta (16GT/s x16, ASPM L0s/L1).
    header[0x70..0x74].copy_from_slice(&0x0003_cf04u32.to_le_bytes());
    header[0x74..0x76].copy_from_slice(&0x0043u16.to_le_bytes());
    header[0x76..0x78].copy_from_slice(&0x1104u16.to_le_bytes());
    // DevCap2: completion timeout + LTR/TPH/10-bit tag/OBFF/ExtFmt/EETLPPrefix.
    header[0x88..0x8c].copy_from_slice(&0x003f_381fu32.to_le_bytes());
    header[0x8c..0x8e].copy_from_slice(&0x0400u16.to_le_bytes()); // DevCtl2
    // LnkCap2, LnkCtl2, LnkSta2.
    header[0x90..0x94].copy_from_slice(&0x0000_001eu32.to_le_bytes());
    header[0x94..0x96].copy_from_slice(&0x0004u16.to_le_bytes());
    header[0x96..0x98].copy_from_slice(&0x001fu16.to_le_bytes());

    // MSI at 0xa0 (next = 0).
    header[0xa0] = PCI_CAP_ID_MSI;
    header[0xa1] = 0x00;
    header[0xa2..0xa4].copy_from_slice(&0x0086u16.to_le_bytes());

    let raw = Arc::new(Mutex::new(header));
    let (cfg, _hdr) = VfioConfigSpace::new(Box::new(MemConfigBacking(Arc::clone(&raw))), true).unwrap();

    // Type rewritten 0x0 -> 0x9 (RC_END), Slot bit cleared, version 2 preserved.
    assert_eq!(cfg.read(0x66, 2), 0x0092);
    // L0s/L1 latency cleared; RBE + FLR + MPS preserved.
    assert_eq!(cfg.read(0x68, 4), 0x1000_8001);
    assert_eq!(cfg.read(0x6c, 2), 0x0810);
    assert_eq!(cfg.read(0x6e, 2), 0x0000);
    // Link/Link2 registers zeroed.
    assert_eq!(cfg.read(0x70, 4), 0);
    assert_eq!(cfg.read(0x74, 2), 0);
    assert_eq!(cfg.read(0x76, 2), 0);
    assert_eq!(cfg.read(0x90, 4), 0);
    assert_eq!(cfg.read(0x94, 2), 0);
    assert_eq!(cfg.read(0x96, 2), 0);
    // DevCap2 fabric bits cleared; DevCtl2 starts at 0 and is virtualized.
    assert_eq!(cfg.read(0x88, 4), 0x0000_001f);
    assert_eq!(cfg.read(0x8c, 2), 0x0000);
    let eff = cfg.write(0x8c, 2, 0x0010);
    assert!(!eff.flr_requested);
    assert_eq!(cfg.read(0x8c, 2), 0x0010);
    assert_eq!(read_raw_u16(&raw, 0x8c), 0x0400, "DevCtl2 write must not touch hardware");

    // Link writes are ignored and never forwarded to hardware.
    cfg.write(0x74, 2, 0x00ff);
    assert_eq!(cfg.read(0x74, 2), 0);
    assert_eq!(read_raw_u16(&raw, 0x74), 0x0043);

    // DevCtl FLR write triggers flr_requested without latching or forwarding.
    let eff = cfg.write(0x6c, 2, 0x8810);
    assert!(eff.flr_requested);
    assert_eq!(cfg.read(0x6c, 2), 0x0810);
    assert_eq!(read_raw_u16(&raw, 0x6c), 0x0810);

    // Reset restores initial DevCtl and clears DevCtl2.
    cfg.write(0x6c, 2, 0x0020);
    cfg.reset();
    assert_eq!(cfg.read(0x6c, 2), 0x0810);
    assert_eq!(cfg.read(0x8c, 2), 0x0000);
}

#[test]
fn extended_config_space_hidden_and_writes_blocked() {
    let mut header = vec![0u8; 4096];
    header[0x00..0x02].copy_from_slice(&0x1022u16.to_le_bytes());
    header[0x02..0x04].copy_from_slice(&0x149cu16.to_le_bytes());
    // VSEC at 0x100, AER at 0x150, ACS at 0x2a0, TPH at 0x370.
    header[0x100..0x104].copy_from_slice(&0x1501_000bu32.to_le_bytes());
    header[0x150..0x154].copy_from_slice(&0x2a02_0001u32.to_le_bytes());
    header[0x2a0..0x2a4].copy_from_slice(&0x3701_000du32.to_le_bytes());
    header[0x370..0x374].copy_from_slice(&0x0001_0017u32.to_le_bytes());

    let raw = Arc::new(Mutex::new(header));
    let (cfg, _hdr) = VfioConfigSpace::new(Box::new(MemConfigBacking(Arc::clone(&raw))), true).unwrap();

    for off in [0x100u16, 0x150, 0x2a0, 0x370, 0xffc] {
        assert_eq!(cfg.read(off, 4), 0, "extended cap at 0x{off:x} must read as 0");
        cfg.write(off, 4, 0xdead_beef);
    }
    // Cross-boundary read/write starting at 0xfe must mask bytes at 0x100+.
    assert_eq!(cfg.read(0xfe, 4), 0);
    cfg.write(0xfe, 4, 0xffff_0000);

    let guard = raw.lock().unwrap();
    assert_eq!(&guard[0x100..0x104], &0x1501_000bu32.to_le_bytes());
    assert_eq!(&guard[0x150..0x154], &0x2a02_0001u32.to_le_bytes());
    assert_eq!(&guard[0x2a0..0x2a4], &0x3701_000du32.to_le_bytes());
    assert_eq!(&guard[0x370..0x374], &0x0001_0017u32.to_le_bytes());
}

#[test]
fn pcie_cap_does_not_overlap_following_capability() {
    let mut header = vec![0u8; 256];
    header[0x00..0x02].copy_from_slice(&0x1022u16.to_le_bytes());
    header[0x02..0x04].copy_from_slice(&0x149cu16.to_le_bytes());
    header[0x06..0x08].copy_from_slice(&0x0010u16.to_le_bytes());
    header[0x34] = 0x64;

    // Compact PCIe v1 cap at 0x64 (20 bytes -> 0x78).
    header[0x64] = 0x10;
    header[0x65] = 0x78;
    header[0x66..0x68].copy_from_slice(&0x0001u16.to_le_bytes()); // v1 endpoint

    // MSI cap immediately after at 0x78.
    header[0x78] = PCI_CAP_ID_MSI;
    header[0x79] = 0x00;
    header[0x7a..0x7c].copy_from_slice(&0x0086u16.to_le_bytes());

    let raw = Arc::new(Mutex::new(header));
    let (cfg, hdr) = VfioConfigSpace::new(Box::new(MemConfigBacking(Arc::clone(&raw))), true).unwrap();
    let parsed = parse_all_pci_capabilities(&hdr);
    let pcie = parsed.pcie.expect("PCIe cap parsed");
    assert_eq!(pcie.cap_size, 0x14);
    assert_eq!(pcie.offset + pcie.cap_size, 0x78);

    // Reads/writes at 0x78 hit MSI, not PCIe.
    assert_eq!(cfg.read(0x78, 1), u64::from(PCI_CAP_ID_MSI));
    let eff = cfg.write(0x7a, 2, 0x0087);
    assert!(eff.msi_changed);
    assert_eq!(cfg.read(0x7a, 2), 0x0087);
}

#[derive(Default)]
struct FailingStage2State {
    fail_on_map: usize,
    maps: usize,
    mapped: Vec<(u64, usize)>,
    unmapped: Vec<(u64, usize)>,
}

struct FailingStage2(Mutex<FailingStage2State>);

impl Stage2Mapper for FailingStage2 {
    fn map(&self, _host_ptr: *mut u8, _ipa: u64, _size: usize, _writable: bool) -> Result<(), VmmError> {
        Ok(())
    }

    unsafe fn map_shared_slice(
        &self,
        _host_ptr: *mut u8,
        ipa: u64,
        size: usize,
        _writable: bool,
        _owner: Arc<dyn std::any::Any + Send + Sync>,
    ) -> Result<(), VmmError> {
        let mut st = self.0.lock().unwrap();
        st.maps += 1;
        if st.maps == st.fail_on_map {
            return Err(VmmError::NoResources);
        }
        st.mapped.push((ipa, size));
        Ok(())
    }

    fn unmap(&self, ipa: u64, size: usize) -> Result<(), VmmError> {
        self.0.lock().unwrap().unmapped.push((ipa, size));
        Ok(())
    }
}

#[test]
fn bar_stage2_map_failure_rolls_back_and_reports_error() {
    let memfd = unsafe { libc::memfd_create(c"vfio-bar-test".as_ptr(), libc::MFD_CLOEXEC) };
    assert!(memfd >= 0);
    // SAFETY: `memfd` is a freshly created anonymous file descriptor owned by this test.
    let file = unsafe { <std::fs::File as std::os::fd::FromRawFd>::from_raw_fd(memfd) };
    file.set_len(0x4000).unwrap();

    let m0 = Arc::new(VfioMmapOwner::map(file.as_raw_fd(), 0, 0x1000, true).unwrap());
    let m1 = Arc::new(VfioMmapOwner::map(file.as_raw_fd(), 0x2000, 0x1000, true).unwrap());
    let mut bar = VfioBar::prepare(
        file.as_raw_fd(),
        BarDef { index: 0, size: 0x4000, kind: BarKind::Mem64 { prefetchable: false } },
        &super::bars::VfioRegionMeta {
            index: 0,
            flags: 0,
            size: 0x4000,
            offset: 0,
            sparse_areas: Vec::new(),
            msix_mappable: false,
        },
        &[],
        PAGE,
    )
    .unwrap();
    bar.mmaps = vec![
        PreparedBarMmap { slice: BarMmapSlice { offset: 0x0000, size: 0x1000 }, writable: true, owner: m0 },
        PreparedBarMmap { slice: BarMmapSlice { offset: 0x2000, size: 0x1000 }, writable: true, owner: m1 },
    ];

    let stage2 = FailingStage2(Mutex::new(FailingStage2State { fail_on_map: 2, ..Default::default() }));
    let res = bar.map_into_stage2(0x8000_0000, &stage2);
    assert!(res.is_err());

    let st = stage2.0.lock().unwrap();
    assert_eq!(st.mapped, vec![(0x8000_0000, 0x1000)]);
    assert_eq!(st.unmapped, vec![(0x8000_0000, 0x1000)], "partial map must roll back");
}

#[test]
fn reset_all_does_not_rearm_intx_on_vfio_device() {
    let iommu_fd = create_eventfd().unwrap();
    let container =
        Arc::new(IommufdContainer::with_ops(iommu_fd, Box::new(FakeIommufdOps(Arc::default()))).unwrap());

    let raw = Arc::new(Mutex::new(sample_xhci_config_header()));
    let (cfg, header) = VfioConfigSpace::new(Box::new(MemConfigBacking(Arc::clone(&raw))), true).unwrap();
    let bar_defs = discover_bars(&header, &[0x10000, 0, 0, 0, 0, 0]);

    let irq_state = Arc::new(Mutex::new(FakeIrqState::default()));
    let caps = VfioIrqCaps { intx_count: 1, msi_count: 4, msix_count: 4 };
    let irqs = VfioIrqManager::with_ops(
        PciBdf::new(0, 8, 0).requester_id(),
        16,
        caps,
        Arc::new(FakeIrqBackend(Arc::clone(&irq_state))),
        Box::new(FakeVfioIrqOps(Arc::clone(&irq_state))),
    );

    let bdf = PciBdf::new(0, 8, 0);
    let dev = Arc::new(VfioPciDevice::new_for_test(
        bdf,
        create_eventfd().unwrap(),
        container,
        cfg,
        bar_defs,
        Arc::new(FailingStage2(Mutex::new(FailingStage2State::default()))),
        irqs,
    ));
    let bus = PciBus::new();
    bus.add_device(dev).unwrap();

    // Enabling MEM|MASTER arms INTx.
    bus.config_write(bdf, 0x04, 2, u64::from(PCI_COMMAND_MEMORY | PCI_COMMAND_MASTER));
    assert!(!irq_state.lock().unwrap().irqfds.is_empty());

    // Disabling INTx clears active irqfds.
    bus.config_write(
        bdf,
        0x04,
        2,
        u64::from(PCI_COMMAND_MEMORY | PCI_COMMAND_MASTER | PCI_COMMAND_INTX_DISABLE),
    );
    assert!(irq_state.lock().unwrap().irqfds.is_empty());

    // reset_all must not re-arm INTx via trailing on_command_changed(0).
    irq_state.lock().unwrap().vfio_calls.clear();
    bus.reset_all();
    {
        let st = irq_state.lock().unwrap();
        assert!(st.irqfds.is_empty(), "reset_all must leave INTx disarmed");
        assert!(
            !st.vfio_calls.iter().any(|c| c.0 == VFIO_PCI_INTX_IRQ_INDEX && !c.3.is_empty()),
            "reset_all must not register INTx eventfds: {:?}",
            st.vfio_calls
        );
    }

    // Subsequent guest enable after warm reset re-arms INTx normally.
    bus.config_write(bdf, 0x04, 2, u64::from(PCI_COMMAND_MEMORY | PCI_COMMAND_MASTER));
    assert!(!irq_state.lock().unwrap().irqfds.is_empty());
}
