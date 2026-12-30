// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Virtualized PCI configuration space and MSI/MSI-X capability/table state for VFIO PCI devices.
//!
//! Reads pass through to `VFIO_PCI_CONFIG_REGION_INDEX` (`pread64`), while Command (`0x04..0x06`),
//! BARs (`0x10..0x28`), Expansion ROM (`0x30..0x34`), Interrupt Line/Pin (`0x3c..0x3e`), Power
//! Management (`0x01`), PCIe (`0x10`), MSI (`0x05`), MSI-X (`0x11`), and extended capabilities
//! (`0x100..0xFFF`) are virtualized or hidden so guest accesses never disrupt physical host state
//! or expose invalid root-bus topology.

#![deny(unsafe_op_in_unsafe_fn)]

use std::io;
use std::os::fd::RawFd;
use std::sync::Mutex;

use super::caps::PCI_PM_CTRL_STATE_MASK;
pub use super::caps::{
    ParsedPciCaps, VfioMsiCap, VfioMsixCap, VfioMsixEntry, VfioPcieCap, VfioPmCap,
    parse_all_pci_capabilities, parse_all_pci_capabilities_with_root, parse_pci_capabilities,
};
use super::ioctl::{pread_exact, pwrite_all};
use crate::pci::bus::{BarDef, BarKind, PCI_COMMAND_INTX_DISABLE, PCI_COMMAND_MASTER, PCI_COMMAND_MEMORY};
use crate::pci::read_le_bytes;

const PCI_INT_LINE_OFFSET: u16 = 0x3c;
const PCI_INT_PIN_OFFSET: u16 = 0x3d;
const PCI_EXT_CFG_START: u16 = 0x100;

/// Abstraction over `VFIO_PCI_CONFIG_REGION_INDEX` `pread`/`pwrite` for unit testing.
pub trait ConfigBacking: Send + Sync {
    fn size(&self) -> u64;
    fn read(&self, offset: u16, buf: &mut [u8]) -> io::Result<()>;
    fn write(&self, offset: u16, buf: &[u8]) -> io::Result<()>;
}

/// Live VFIO PCI config space backed by `pread64`/`pwrite64` on the device cdev FD.
pub struct VfioFdConfig {
    dev_fd: RawFd,
    region_offset: u64,
    region_size: u64,
}

impl VfioFdConfig {
    pub const fn new(dev_fd: RawFd, region_offset: u64, region_size: u64) -> Self {
        Self { dev_fd, region_offset, region_size }
    }
}

impl ConfigBacking for VfioFdConfig {
    fn size(&self) -> u64 {
        self.region_size
    }

    fn read(&self, offset: u16, buf: &mut [u8]) -> io::Result<()> {
        let off = u64::from(offset);
        let end =
            off.checked_add(buf.len() as u64).ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
        if end > self.region_size {
            buf.fill(0xff);
            return Ok(());
        }
        pread_exact(self.dev_fd, self.region_offset + off, buf)
    }

    fn write(&self, offset: u16, buf: &[u8]) -> io::Result<()> {
        let off = u64::from(offset);
        let end =
            off.checked_add(buf.len() as u64).ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
        if end > self.region_size {
            return Ok(());
        }
        pwrite_all(self.dev_fd, self.region_offset + off, buf)
    }
}

/// What changed after a guest config write.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct ConfigWriteEffect {
    pub msi_changed: bool,
    pub msix_changed: bool,
    pub pm_transition: Option<(u8, u8)>,
    pub flr_requested: bool,
}

/// Discovered PCI BAR definitions from hardware config header + VFIO region sizes.
pub fn discover_bars(header: &[u8; 256], region_sizes: &[u64; 6]) -> Vec<BarDef> {
    let mut defs = Vec::new();
    let mut idx = 0usize;
    while idx < 6 {
        let raw_size = region_sizes[idx];
        if raw_size == 0 {
            idx += 1;
            continue;
        }
        let bar_off = 0x10 + idx * 4;
        let bar_val = u32::from_le_bytes([
            header[bar_off],
            header[bar_off + 1],
            header[bar_off + 2],
            header[bar_off + 3],
        ]);
        // Skip legacy PIO BARs (bit 0 == 1); PciBus handles MMIO BARs.
        if (bar_val & 0x1) != 0 {
            idx += 1;
            continue;
        }
        let is_64 = ((bar_val >> 1) & 0x3) == 0x2 && idx < 5;
        let prefetchable = (bar_val & 0x8) != 0;
        let aligned_size = raw_size.max(4096).next_power_of_two();
        let kind = if is_64 { BarKind::Mem64 { prefetchable } } else { BarKind::Mem32 };
        defs.push(BarDef { index: idx as u8, size: aligned_size, kind });
        idx += if is_64 { 2 } else { 1 };
    }
    defs
}

struct VirtualConfigState {
    int_line: u8,
    int_pin: u8,
    guest_command: u16,
    pm: Option<VfioPmCap>,
    pcie: Option<VfioPcieCap>,
    msi: Option<VfioMsiCap>,
    msix: Option<VfioMsixCap>,
}

/// Virtualized PCI configuration space backed by a physical VFIO config region.
pub struct VfioConfigSpace {
    backing: Box<dyn ConfigBacking>,
    state: Mutex<VirtualConfigState>,
}

impl VfioConfigSpace {
    /// Inspect the initial 256-byte PCI header assuming virtual root bus 0.
    pub fn new(backing: Box<dyn ConfigBacking>, has_intx: bool) -> io::Result<(Self, [u8; 256])> {
        Self::new_with_topology(backing, has_intx, true)
    }

    /// Inspect the initial 256-byte PCI header from `backing` and initialize virtualized
    /// capability state, waking physical hardware from D1-D3 back to D0 if needed.
    pub fn new_with_topology(
        backing: Box<dyn ConfigBacking>,
        has_intx: bool,
        on_root_bus: bool,
    ) -> io::Result<(Self, [u8; 256])> {
        let mut header = [0u8; 256];
        backing.read(0, &mut header)?;
        let caps = parse_all_pci_capabilities_with_root(&header, on_root_bus);
        if let Some(ref pm) = caps.pm {
            let pmcsr_off = usize::from(pm.offset) + 4;
            let hw_pmcsr = u16::from_le_bytes([header[pmcsr_off], header[pmcsr_off + 1]]);
            if (hw_pmcsr & PCI_PM_CTRL_STATE_MASK) != 0 {
                let d0_pmcsr = hw_pmcsr & !PCI_PM_CTRL_STATE_MASK;
                let _ = backing.write(pm.offset + 4, &d0_pmcsr.to_le_bytes());
            }
        }
        let hw_pin = header[PCI_INT_PIN_OFFSET as usize];
        let int_pin = if has_intx && hw_pin != 0 { 1 } else { 0 };
        let cfg = Self {
            backing,
            state: Mutex::new(VirtualConfigState {
                int_line: 0,
                int_pin,
                guest_command: 0,
                pm: caps.pm,
                pcie: caps.pcie,
                msi: caps.msi,
                msix: caps.msix,
            }),
        };
        Ok((cfg, header))
    }

    pub fn pm_snapshot(&self) -> Option<VfioPmCap> {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).pm.clone()
    }

    pub fn pcie_snapshot(&self) -> Option<VfioPcieCap> {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).pcie.clone()
    }

    pub fn pcie_cap_offset(&self) -> Option<u16> {
        self.pcie_snapshot().map(|pcie| pcie.offset)
    }

    pub fn msi_snapshot(&self) -> Option<VfioMsiCap> {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).msi.clone()
    }

    pub fn msix_snapshot(&self) -> Option<VfioMsixCap> {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).msix.clone()
    }

    pub fn guest_command(&self) -> u16 {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).guest_command
    }

    pub fn has_intx(&self) -> bool {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).int_pin != 0
    }

    /// Read `size` (`1`, `2`, or `4`) bytes of virtualized PCI configuration space.
    ///
    /// Extended config space (`0x100..0xFFF`) reads as `0` so raw AER/ACS/TPH/VSEC capabilities
    /// are never exposed to the guest without explicit emulation.
    /// Returns `0` for `0x04..=0x05` (Command) because [`crate::pci::PciBus`] ORs its own
    /// guest-managed Command register into those bytes.
    pub fn read(&self, offset: u16, size: usize) -> u64 {
        let n = size.clamp(1, 4);
        if offset >= PCI_EXT_CFG_START {
            return 0;
        }
        let mut buf = [0xffu8; 4];
        if self.backing.read(offset, &mut buf[..n]).is_err() {
            return read_le_bytes(&buf, 0, n);
        }

        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        for (i, byte_slot) in buf.iter_mut().take(n).enumerate() {
            let pos = offset.saturating_add(i as u16);
            if pos >= PCI_EXT_CFG_START {
                *byte_slot = 0;
                continue;
            }
            match pos {
                // PciBus owns guest-visible Command bits and ORs them onto what config_read returns.
                0x04 | 0x05 => *byte_slot = 0,
                // Single-function endpoint on virtual bus 0; clear multi-function bit 7.
                0x0e => *byte_slot &= !0x80,
                // BARs and Expansion ROM BAR are owned by PciBus.
                0x10..=0x27 | 0x30..=0x33 => *byte_slot = 0,
                PCI_INT_LINE_OFFSET => *byte_slot = state.int_line,
                PCI_INT_PIN_OFFSET => *byte_slot = state.int_pin,
                _ => {
                    if let Some(ref pm) = state.pm
                        && pos >= pm.offset
                        && pos < pm.offset + VfioPmCap::CAP_SIZE
                    {
                        *byte_slot = pm.read(pos - pm.offset, 1) as u8;
                    } else if let Some(ref pcie) = state.pcie
                        && pos >= pcie.offset
                        && pos < pcie.offset + pcie.cap_size
                    {
                        *byte_slot = pcie.read(pos - pcie.offset, 1) as u8;
                    } else if let Some(ref msi) = state.msi
                        && pos >= msi.offset
                        && pos < msi.offset + msi.size()
                    {
                        *byte_slot = msi.read(pos - msi.offset, 1) as u8;
                    } else if let Some(ref msix) = state.msix
                        && pos >= msix.offset
                        && pos < msix.offset + VfioMsixCap::CAP_SIZE
                    {
                        *byte_slot = msix.cap_read(pos - msix.offset, 1) as u8;
                    }
                }
            }
        }
        read_le_bytes(&buf, 0, n)
    }

    /// Handle a guest write to PCI config space (for registers outside `PciBus`'s Command/BARs).
    pub fn write(&self, offset: u16, size: usize, value: u64) -> ConfigWriteEffect {
        let n = size.clamp(1, 4);
        let val_bytes = value.to_le_bytes();
        let mut effect = ConfigWriteEffect::default();

        // Intercept virtualized registers and check if any byte should pass through to hardware.
        let mut passthrough_bytes = Vec::with_capacity(n);
        {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let mut pm_overlap = false;
            let mut pcie_overlap = false;
            let mut msi_overlap = false;
            let mut msix_overlap = false;
            for (i, &b) in val_bytes.iter().take(n).enumerate() {
                let pos = offset.saturating_add(i as u16);
                if pos >= PCI_EXT_CFG_START
                    || matches!(
                        pos,
                        0x00..=0x05 | 0x08..=0x0f | 0x10..=0x27 | 0x30..=0x34 | PCI_INT_PIN_OFFSET
                    )
                {
                    continue;
                }
                if pos == PCI_INT_LINE_OFFSET {
                    state.int_line = b;
                    continue;
                }
                if let Some(ref pm) = state.pm
                    && pos >= pm.offset
                    && pos < pm.offset + VfioPmCap::CAP_SIZE
                {
                    pm_overlap = true;
                    continue;
                }
                if let Some(ref pcie) = state.pcie
                    && pos >= pcie.offset
                    && pos < pcie.offset + pcie.cap_size
                {
                    pcie_overlap = true;
                    continue;
                }
                if let Some(ref msi) = state.msi
                    && pos >= msi.offset
                    && pos < msi.offset + msi.size()
                {
                    msi_overlap = true;
                    continue;
                }
                if let Some(ref msix) = state.msix
                    && pos >= msix.offset
                    && pos < msix.offset + VfioMsixCap::CAP_SIZE
                {
                    msix_overlap = true;
                    continue;
                }
                passthrough_bytes.push((pos, b));
            }
            if pm_overlap && let Some(ref mut pm) = state.pm {
                let start = offset.max(pm.offset);
                let end = offset.saturating_add(n as u16).min(pm.offset + VfioPmCap::CAP_SIZE);
                let shift = usize::from(start - offset) * 8;
                let sub_len = usize::from(end - start);
                effect.pm_transition = pm.write(start - pm.offset, sub_len, value >> shift);
            }
            if pcie_overlap && let Some(ref mut pcie) = state.pcie {
                let start = offset.max(pcie.offset);
                let end = offset.saturating_add(n as u16).min(pcie.offset + pcie.cap_size);
                let shift = usize::from(start - offset) * 8;
                let sub_len = usize::from(end - start);
                effect.flr_requested |= pcie.write(start - pcie.offset, sub_len, value >> shift);
            }
            if msi_overlap && let Some(ref mut msi) = state.msi {
                let start = offset.max(msi.offset);
                let end = offset.saturating_add(n as u16).min(msi.offset + msi.size());
                let shift = usize::from(start - offset) * 8;
                let sub_len = usize::from(end - start);
                effect.msi_changed = msi.write(start - msi.offset, sub_len, value >> shift);
            }
            if msix_overlap && let Some(ref mut msix) = state.msix {
                let start = offset.max(msix.offset);
                let end = offset.saturating_add(n as u16).min(msix.offset + VfioMsixCap::CAP_SIZE);
                let shift = usize::from(start - offset) * 8;
                let sub_len = usize::from(end - start);
                effect.msix_changed = msix.cap_write(start - msix.offset, sub_len, value >> shift);
            }
        }

        // Forward remaining non-virtualized standard config bytes to hardware.
        if passthrough_bytes.len() == n {
            let _ = self.backing.write(offset, &val_bytes[..n]);
        } else {
            for (pos, b) in passthrough_bytes {
                let _ = self.backing.write(pos, &[b]);
            }
        }
        effect
    }

    /// Synchronize physical PCI Command register (`0x04`) with guest `command` (`MEMORY`,
    /// `MASTER`, and `INTX_DISABLE` forced on whenever MSI or MSI-X is active).
    pub fn apply_command(&self, command: u16) {
        let msi_or_msix_active = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.guest_command = command;
            state.msi.as_ref().is_some_and(|m| m.enabled) || state.msix.as_ref().is_some_and(|m| m.enabled)
        };
        let mut raw = [0u8; 2];
        if self.backing.read(0x04, &mut raw).is_err() {
            return;
        }
        let hw_cmd = u16::from_le_bytes(raw);
        let managed = PCI_COMMAND_MEMORY | PCI_COMMAND_MASTER | PCI_COMMAND_INTX_DISABLE;
        let mut next = (hw_cmd & !managed) | (command & (PCI_COMMAND_MEMORY | PCI_COMMAND_MASTER));
        if msi_or_msix_active || (command & PCI_COMMAND_INTX_DISABLE) != 0 {
            next |= PCI_COMMAND_INTX_DISABLE;
        }
        if next != hw_cmd {
            let _ = self.backing.write(0x04, &next.to_le_bytes());
        }
    }

    /// Handle an MMIO read targeting the virtualized MSI-X table or PBA if `(bar, offset)` matches.
    pub fn try_msix_bar_read(&self, bar: u8, offset: u64, size: usize) -> Option<u64> {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let msix = state.msix.as_ref()?;
        if let Some(rel) = msix.table_contains(bar, offset) {
            return Some(msix.table_read(rel, size));
        }
        if msix.pba_contains(bar, offset).is_some() {
            return Some(0);
        }
        None
    }

    /// Handle an MMIO write targeting the virtualized MSI-X table or PBA.
    /// Returns `Some(Some(vec_idx))` if a table entry changed, `Some(None)` if handled with no
    /// change (or read-only PBA write), or `None` if `(bar, offset)` is outside MSI-X regions.
    pub fn try_msix_bar_write(&self, bar: u8, offset: u64, size: usize, value: u64) -> Option<Option<u16>> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let msix = state.msix.as_mut()?;
        if let Some(rel) = msix.table_contains(bar, offset) {
            return Some(msix.table_write(rel, size, value));
        }
        if msix.pba_contains(bar, offset).is_some() {
            return Some(None);
        }
        None
    }

    /// Reset all virtualized config, PM, PCIe, and MSI/MSI-X state to power-on defaults.
    pub fn reset(&self) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.int_line = 0;
        state.guest_command = 0;
        if let Some(ref mut pm) = state.pm {
            pm.reset();
        }
        if let Some(ref mut pcie) = state.pcie {
            pcie.reset();
        }
        if let Some(ref mut msi) = state.msi {
            msi.reset();
        }
        if let Some(ref mut msix) = state.msix {
            msix.reset();
        }
    }
}
