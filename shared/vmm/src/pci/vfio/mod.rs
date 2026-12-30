// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Linux VFIO cdev + `iommufd` PCI passthrough device for `guesthouse-vmm`.
//!
//! Attaches pre-opened `/dev/iommu` and `/dev/vfio/devices/vfioN` descriptors handed across exec
//! (zero filesystem opens inside the jailed VMM), maps guest RAM only into `iommufd`, exposes
//! BARs via KVM memslots split around trapped MSI-X pages (with `pread`/`pwrite` fallback), and
//! routes MSI-X, MSI, and INTx + resamplefd interrupts through `KVM_IRQFD`.

#![deny(unsafe_op_in_unsafe_fn)]

pub mod bars;
pub mod caps;
pub mod config;
pub mod ioctl;
pub mod iommufd;
pub mod irqs;
#[cfg(test)]
mod tests;

use std::os::fd::{AsRawFd, OwnedFd};
use std::sync::Arc;

use bars::{VfioBar, query_region_info};
use config::{VfioConfigSpace, VfioFdConfig, discover_bars};
use ioctl::{
    VFIO_DEVICE_FLAGS_PCI, VFIO_DEVICE_FLAGS_RESET, VFIO_DEVICE_GET_INFO, VFIO_DEVICE_RESET,
    VFIO_PCI_BAR0_REGION_INDEX, VFIO_PCI_BAR5_REGION_INDEX, VFIO_PCI_CONFIG_REGION_INDEX,
    VFIO_PCI_ROM_REGION_INDEX, VfioDeviceInfo, ioctl_mut, ioctl_none, pread_exact,
};
pub use iommufd::{
    DmaRamRegion, IommufdContainer, select_dma_ram_regions, select_dma_ram_regions_from_spans,
};
pub use irqs::{IrqModeSummary, VfioIrqBackend, VfioIrqCaps, VfioIrqManager};

use crate::error::VmmError;
use crate::os::host_page_size;
use crate::pci::bus::{BarDef, PCI_COMMAND_INTX_DISABLE, PCI_COMMAND_MEMORY, PciBdf, PciDevice};
use crate::traits::Stage2Mapper;

/// One physical PCI device passed through to the guest via VFIO cdev + `iommufd`.
pub struct VfioPciDevice {
    bdf: PciBdf,
    dev_fd: OwnedFd,
    container: Arc<IommufdContainer>,
    supports_reset: bool,
    config: VfioConfigSpace,
    bar_defs: Vec<BarDef>,
    bars: [Option<VfioBar>; 6],
    rom_size: u32,
    rom_region_offset: u64,
    rom_region_size: u64,
    stage2: Arc<dyn Stage2Mapper>,
    irqs: VfioIrqManager,
}

impl VfioPciDevice {
    /// Bind a pre-opened `/dev/vfio/devices/vfioN` cdev descriptor to `container`, inspect its
    /// PCI config space, BARs, and IRQ capabilities, and pre-`mmap` all mappable BAR sub-ranges.
    pub fn attach(
        bdf: PciBdf,
        dev_fd: OwnedFd,
        container: Arc<IommufdContainer>,
        intx_gsi: u32,
        stage2: Arc<dyn Stage2Mapper>,
        irq_backend: Arc<dyn VfioIrqBackend>,
    ) -> Result<Self, VmmError> {
        let raw_fd = dev_fd.as_raw_fd();
        let _dev_id = container.bind_and_attach_device(raw_fd)?;

        let init = (|| -> Result<Self, VmmError> {
            let mut info = VfioDeviceInfo { argsz: size_of::<VfioDeviceInfo>() as u32, ..Default::default() };
            // SAFETY: `raw_fd` is a bound VFIO cdev and `info` matches `struct vfio_device_info`.
            unsafe { ioctl_mut(raw_fd, VFIO_DEVICE_GET_INFO, &mut info)? };
            if (info.flags & VFIO_DEVICE_FLAGS_PCI) == 0 {
                return Err(VmmError::unsupported("VFIO device is not a PCI device"));
            }
            let supports_reset = (info.flags & VFIO_DEVICE_FLAGS_RESET) != 0;
            let irq_caps = VfioIrqCaps::probe(raw_fd);

            // Reset device to a clean state before inspecting BARs/config if supported.
            if supports_reset {
                // SAFETY: `raw_fd` is bound and advertises `VFIO_DEVICE_FLAGS_RESET`.
                let _ = unsafe { ioctl_none(raw_fd, VFIO_DEVICE_RESET) };
            }

            let cfg_meta = query_region_info(raw_fd, VFIO_PCI_CONFIG_REGION_INDEX)?;
            let cfg_backing = Box::new(VfioFdConfig::new(raw_fd, cfg_meta.offset, cfg_meta.size));
            let (config, header) =
                VfioConfigSpace::new_with_topology(cfg_backing, irq_caps.intx_count > 0, bdf.bus == 0)?;

            let mut region_metas = Vec::with_capacity(6);
            let mut region_sizes = [0u64; 6];
            for idx in VFIO_PCI_BAR0_REGION_INDEX..=VFIO_PCI_BAR5_REGION_INDEX {
                let meta = query_region_info(raw_fd, idx)?;
                region_sizes[idx as usize] = meta.size;
                region_metas.push(meta);
            }

            let bar_defs = discover_bars(&header, &region_sizes);
            let msix_snapshot = config.msix_snapshot();
            let page_size = host_page_size() as u64;

            let mut bars: [Option<VfioBar>; 6] = [None, None, None, None, None, None];
            for &def in &bar_defs {
                let idx = usize::from(def.index);
                let holes = msix_snapshot.as_ref().map(|m| m.holes_in_bar(def.index)).unwrap_or_default();
                let bar = VfioBar::prepare(raw_fd, def, &region_metas[idx], &holes, page_size)?;
                bars[idx] = Some(bar);
            }

            let (rom_size, rom_region_offset, rom_region_size) =
                match query_region_info(raw_fd, VFIO_PCI_ROM_REGION_INDEX) {
                    Ok(rom) if rom.size > 0 && rom.is_readable() => {
                        let aligned = u32::try_from(rom.size.max(4096).next_power_of_two()).unwrap_or(0);
                        (aligned, rom.offset, rom.size)
                    }
                    _ => (0, 0, 0),
                };

            let irqs = VfioIrqManager::new(raw_fd, bdf.requester_id(), intx_gsi, irq_caps, irq_backend);

            let bars_summary: Vec<String> = bar_defs
                .iter()
                .map(|def| {
                    let mmaps = bars[usize::from(def.index)].as_ref().map_or(0, |bar| bar.mmaps.len());
                    format!("{}:0x{:x}({mmaps})", def.index, def.size)
                })
                .collect();
            let pm_summary = config
                .pm_snapshot()
                .map(|pm| format!("0x{:x}(hw_no_soft_rst={})", pm.offset, pm.hw_no_soft_reset));
            let pcie_summary = config.pcie_snapshot().map(|pcie| {
                format!(
                    "0x{:x}(v{},hw=0x{:x}->0x{:x})",
                    pcie.offset, pcie.version, pcie.hw_type, pcie.virtual_type
                )
            });
            eprintln!(
                "guesthouse-vmm: vfio {:02x}:{:02x}.{} attached: reset={} bars=[{}] irq_caps=(intx={},msi={},msix={}) pm={} pcie={}",
                bdf.bus,
                bdf.dev,
                bdf.func,
                supports_reset,
                bars_summary.join(","),
                irq_caps.intx_count,
                irq_caps.msi_count,
                irq_caps.msix_count,
                pm_summary.as_deref().unwrap_or("none"),
                pcie_summary.as_deref().unwrap_or("none"),
            );

            Ok(Self {
                bdf,
                dev_fd,
                container: Arc::clone(&container),
                supports_reset,
                config,
                bar_defs,
                bars,
                rom_size,
                rom_region_offset,
                rom_region_size,
                stage2,
                irqs,
            })
        })();

        if init.is_err() {
            let _ = container.detach_device(raw_fd);
        }
        init
    }

    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new_for_test(
        bdf: PciBdf,
        dev_fd: OwnedFd,
        container: Arc<IommufdContainer>,
        config: VfioConfigSpace,
        bar_defs: Vec<BarDef>,
        stage2: Arc<dyn Stage2Mapper>,
        irqs: VfioIrqManager,
    ) -> Self {
        Self {
            bdf,
            dev_fd,
            container,
            supports_reset: false,
            config,
            bar_defs,
            bars: [None, None, None, None, None, None],
            rom_size: 0,
            rom_region_offset: 0,
            rom_region_size: 0,
            stage2,
            irqs,
        }
    }

    fn sync_irqs(&self) {
        let cmd = self.config.guest_command();
        let intx_disabled = (cmd & PCI_COMMAND_INTX_DISABLE) != 0 || !self.config.has_intx();
        let msi = self.config.msi_snapshot();
        let msix = self.config.msix_snapshot();
        match self.irqs.sync(intx_disabled, msi.as_ref(), msix.as_ref()) {
            Ok(Some((from, to))) => {
                eprintln!(
                    "guesthouse-vmm: vfio {:02x}:{:02x}.{}: irq mode {from:?} -> {to:?}",
                    self.bdf.bus, self.bdf.dev, self.bdf.func
                );
            }
            Ok(None) => {}
            Err(err) => {
                eprintln!(
                    "guesthouse-vmm: vfio {:02x}:{:02x}.{}: irq sync failed: {err}",
                    self.bdf.bus, self.bdf.dev, self.bdf.func
                );
            }
        }
    }

    fn issue_flr(&self) {
        if self.supports_reset {
            // SAFETY: `self.dev_fd` is a bound VFIO device advertising `VFIO_DEVICE_FLAGS_RESET`.
            if let Err(err) = unsafe { ioctl_none(self.dev_fd.as_raw_fd(), VFIO_DEVICE_RESET) } {
                eprintln!(
                    "guesthouse-vmm: vfio {:02x}:{:02x}.{}: VFIO_DEVICE_RESET failed: {err}",
                    self.bdf.bus, self.bdf.dev, self.bdf.func
                );
            }
        }
    }
}

impl PciDevice for VfioPciDevice {
    fn bdf(&self) -> PciBdf {
        self.bdf
    }

    fn config_read(&self, offset: u16, size: usize) -> u64 {
        self.config.read(offset, size)
    }

    fn config_write(&self, offset: u16, size: usize, val: u64) {
        let effect = self.config.write(offset, size, val);
        let mut resync = effect.msi_changed || effect.msix_changed;
        if let Some((old, new)) = effect.pm_transition {
            eprintln!(
                "guesthouse-vmm: vfio {:02x}:{:02x}.{}: virtualized PM state D{old} -> D{new}",
                self.bdf.bus, self.bdf.dev, self.bdf.func
            );
            if new == 0 {
                resync = true;
            }
        }
        if effect.flr_requested {
            eprintln!(
                "guesthouse-vmm: vfio {:02x}:{:02x}.{}: guest PCIe FLR",
                self.bdf.bus, self.bdf.dev, self.bdf.func
            );
            self.irqs.disable_all();
            self.issue_flr();
            resync = true;
        }
        if resync {
            self.config.apply_command(self.config.guest_command());
            self.sync_irqs();
        }
    }

    fn bar_defs(&self) -> &[BarDef] {
        &self.bar_defs
    }

    fn bar_read(&self, bar: u8, offset: u64, size: usize) -> u64 {
        if let Some(val) = self.config.try_msix_bar_read(bar, offset, size) {
            return val;
        }
        let Some(Some(slot)) = self.bars.get(usize::from(bar)) else {
            return 0;
        };
        slot.read_trapped(self.dev_fd.as_raw_fd(), offset, size)
    }

    fn bar_write(&self, bar: u8, offset: u64, size: usize, val: u64) {
        if let Some(changed_vec) = self.config.try_msix_bar_write(bar, offset, size, val) {
            if changed_vec.is_some() {
                self.sync_irqs();
            }
            return;
        }
        let Some(Some(slot)) = self.bars.get(usize::from(bar)) else {
            return;
        };
        slot.write_trapped(self.dev_fd.as_raw_fd(), offset, size, val);
    }

    fn on_bar_mapped(&self, bar: u8, ipa: u64) -> bool {
        let Some(Some(slot)) = self.bars.get(usize::from(bar)) else {
            return true;
        };
        let was_mapped = slot.is_mapped_at(ipa);
        match slot.map_into_stage2(ipa, self.stage2.as_ref()) {
            Ok(n) if !was_mapped => {
                eprintln!(
                    "guesthouse-vmm: vfio {:02x}:{:02x}.{}: BAR {bar} mapped at 0x{ipa:x} (mmaps={n})",
                    self.bdf.bus, self.bdf.dev, self.bdf.func
                );
            }
            Ok(_) => {}
            Err(err) => {
                eprintln!(
                    "guesthouse-vmm: vfio {:02x}:{:02x}.{}: BAR {bar} Stage-2 map at 0x{ipa:x} failed ({err}); falling back to trapped MMIO",
                    self.bdf.bus, self.bdf.dev, self.bdf.func
                );
            }
        }
        // Keep the BAR active on PciBus so trapped pread/pwrite serves MMIO if Stage-2 mapping failed.
        true
    }

    fn on_bar_unmapped(&self, bar: u8, old_ipa: u64) -> bool {
        let Some(Some(slot)) = self.bars.get(usize::from(bar)) else {
            return true;
        };
        slot.unmap_from_stage2(old_ipa, self.stage2.as_ref())
    }

    fn on_command_changed(&self, command: u16) {
        let prev = self.config.guest_command();
        self.config.apply_command(command);
        if command != prev {
            if (command & PCI_COMMAND_MEMORY) != 0
                && (prev & PCI_COMMAND_MEMORY) == 0
                && let Some(Some(bar0)) = self.bars.first()
            {
                let dword0 = bar0.read_trapped(self.dev_fd.as_raw_fd(), 0, 4) as u32;
                eprintln!(
                    "guesthouse-vmm: vfio {:02x}:{:02x}.{}: cmd 0x{prev:04x} -> 0x{command:04x} bar0[0]=0x{dword0:08x}",
                    self.bdf.bus, self.bdf.dev, self.bdf.func
                );
            } else {
                eprintln!(
                    "guesthouse-vmm: vfio {:02x}:{:02x}.{}: cmd 0x{prev:04x} -> 0x{command:04x}",
                    self.bdf.bus, self.bdf.dev, self.bdf.func
                );
            }
            self.sync_irqs();
        }
    }

    fn rom_size(&self) -> u32 {
        self.rom_size
    }

    fn rom_read(&self, offset: u64, size: usize) -> u64 {
        let n = size.clamp(1, 8);
        let Some(end) = offset.checked_add(n as u64) else {
            return 0;
        };
        if end > self.rom_region_size {
            return 0;
        }
        let mut buf = [0u8; 8];
        if pread_exact(self.dev_fd.as_raw_fd(), self.rom_region_offset + offset, &mut buf[..n]).is_err() {
            return 0;
        }
        u64::from_le_bytes(buf)
    }

    fn reset(&self) {
        self.irqs.disable_all();
        self.config.reset();
        self.config.apply_command(0);
        self.issue_flr();
    }
}

impl Drop for VfioPciDevice {
    fn drop(&mut self) {
        self.irqs.disable_all();
        for bar in self.bars.iter().flatten() {
            bar.unmap_if_mapped(self.stage2.as_ref());
        }
        self.issue_flr();
        let _ = self.container.detach_device(self.dev_fd.as_raw_fd());
    }
}
