// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Virtualized PCI standard capabilities (PM, PCIe, MSI, and MSI-X) for VFIO PCI devices.

#![deny(unsafe_op_in_unsafe_fn)]

use crate::pci::msi::PCI_CAP_ID_MSI;
use crate::pci::msix::PCI_CAP_ID_MSIX;
use crate::pci::{read_le_bytes, write_le_bytes};

const PCI_STATUS_OFFSET: usize = 0x06;
const PCI_STATUS_CAP_LIST: u16 = 1 << 4;
const PCI_CAP_PTR_OFFSET: usize = 0x34;
const PCI_CAP_MIN_OFFSET: u16 = 0x40;
const PCI_MAX_CAPS: usize = 48;

pub(super) const PCI_CAP_ID_PM: u8 = 0x01;
pub(super) const PCI_CAP_ID_EXP: u8 = 0x10;

pub(super) const PCI_PM_CTRL_STATE_MASK: u16 = 0x0003;
const PCI_PM_CTRL_NO_SOFT_RESET: u16 = 1 << 3;
const PCI_PM_CTRL_PME_ENABLE: u16 = 1 << 8;
const PCI_PM_CAP_D1: u16 = 1 << 9;
const PCI_PM_CAP_D2: u16 = 1 << 10;

const PCI_EXP_FLAGS_VERS_MASK: u16 = 0x000f;
const PCI_EXP_FLAGS_TYPE_MASK: u16 = 0x00f0;
const PCI_EXP_FLAGS_TYPE_SHIFT: u16 = 4;
const PCI_EXP_FLAGS_SLOT: u16 = 1 << 8;
pub(super) const PCI_EXP_TYPE_ENDPOINT: u8 = 0x0;
pub(super) const PCI_EXP_TYPE_LEG_END: u8 = 0x1;
pub(super) const PCI_EXP_TYPE_RC_END: u8 = 0x9;
const PCI_EXP_DEVCAP_L0S_L1_LATENCY_MASK: u32 = 0x0fc0;
pub(super) const PCI_EXP_DEVCTL_BCR_FLR: u16 = 1 << 15;
const PCI_EXP_DEVSTA_CLEAR_MASK: u16 = 0x002f;
// Clear host fabric capabilities (LTR, TPH, 10-bit tag, OBFF, ExtFmt, EETLPPrefix).
const PCI_EXP_DEVCAP2_FABRIC_MASK: u32 =
    (1 << 11) | (3 << 12) | (3 << 16) | (3 << 18) | (1 << 20) | (1 << 21);

const MSI_CTRL_ENABLE: u16 = 1 << 0;
const MSI_CTRL_MMC_MASK: u16 = 0x7 << 1;
const MSI_CTRL_MMC_SHIFT: u16 = 1;
const MSI_CTRL_MME_MASK: u16 = 0x7 << 4;
const MSI_CTRL_MME_SHIFT: u16 = 4;
const MSI_CTRL_64BIT: u16 = 1 << 7;
const MSI_CTRL_PVM: u16 = 1 << 8;

const MSIX_CTRL_ENABLE: u16 = 1 << 15;
const MSIX_CTRL_FUNC_MASK: u16 = 1 << 14;
const MSIX_CTRL_SIZE_MASK: u16 = 0x07ff;
const MSIX_VEC_CTRL_MASKED: u32 = 1 << 0;

/// Discovered PCI MSI capability layout and virtualized register state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VfioMsiCap {
    pub offset: u16,
    pub next_cap: u8,
    pub is_64bit: bool,
    pub has_pvm: bool,
    pub mmc: u16,
    pub enabled: bool,
    pub mme: u16,
    pub msg_addr_lo: u32,
    pub msg_addr_hi: u32,
    pub msg_data: u16,
    pub mask_bits: u32,
}

impl VfioMsiCap {
    pub const fn size(&self) -> u16 {
        match (self.is_64bit, self.has_pvm) {
            (false, false) => 10,
            (false, true) => 20,
            (true, false) => 14,
            (true, true) => 24,
        }
    }

    pub const fn max_vectors(&self) -> u32 {
        let shift = if self.mmc > 5 { 5 } else { self.mmc };
        1u32 << shift
    }

    pub const fn enabled_vectors(&self) -> u32 {
        if !self.enabled {
            return 0;
        }
        let eff = if self.mme <= self.mmc { self.mme } else { self.mmc };
        let shift = if eff > 5 { 5 } else { eff };
        1u32 << shift
    }

    pub const fn msg_addr(&self) -> u64 {
        if self.is_64bit {
            ((self.msg_addr_hi as u64) << 32) | (self.msg_addr_lo as u64)
        } else {
            self.msg_addr_lo as u64
        }
    }

    pub const fn vector_data(&self, vector: u32) -> u32 {
        let count = self.enabled_vectors();
        if count == 0 {
            return self.msg_data as u32;
        }
        ((self.msg_data as u32) & !(count - 1)) | vector
    }

    pub const fn is_vector_masked(&self, vector: u32) -> bool {
        self.has_pvm && vector < 32 && ((self.mask_bits >> vector) & 1) != 0
    }

    fn ctrl_word(&self) -> u16 {
        let mut ctrl = (self.mmc << MSI_CTRL_MMC_SHIFT) & MSI_CTRL_MMC_MASK;
        if self.is_64bit {
            ctrl |= MSI_CTRL_64BIT;
        }
        if self.has_pvm {
            ctrl |= MSI_CTRL_PVM;
        }
        if self.enabled {
            ctrl |= MSI_CTRL_ENABLE;
        }
        ctrl |= (self.mme.min(self.mmc) << MSI_CTRL_MME_SHIFT) & MSI_CTRL_MME_MASK;
        ctrl
    }

    fn to_bytes(&self) -> [u8; 24] {
        let mut raw = [0u8; 24];
        raw[0] = PCI_CAP_ID_MSI;
        raw[1] = self.next_cap;
        raw[2..4].copy_from_slice(&self.ctrl_word().to_le_bytes());
        raw[4..8].copy_from_slice(&self.msg_addr_lo.to_le_bytes());
        if self.is_64bit {
            raw[8..12].copy_from_slice(&self.msg_addr_hi.to_le_bytes());
            raw[12..14].copy_from_slice(&self.msg_data.to_le_bytes());
            if self.has_pvm {
                raw[16..20].copy_from_slice(&self.mask_bits.to_le_bytes());
            }
        } else {
            raw[8..10].copy_from_slice(&self.msg_data.to_le_bytes());
            if self.has_pvm {
                raw[12..16].copy_from_slice(&self.mask_bits.to_le_bytes());
            }
        }
        raw
    }

    pub fn read(&self, rel_off: u16, size: usize) -> u64 {
        let raw = self.to_bytes();
        read_le_bytes(&raw[..usize::from(self.size())], usize::from(rel_off), size)
    }

    /// Apply a guest write to the MSI capability. Returns `true` if IRQ state changed.
    pub fn write(&mut self, rel_off: u16, size: usize, value: u64) -> bool {
        let cap_len = usize::from(self.size());
        let mut raw = self.to_bytes();
        let before = raw;
        write_le_bytes(&mut raw[..cap_len], usize::from(rel_off), size.min(4), value);

        let new_ctrl = u16::from_le_bytes([raw[2], raw[3]]);
        self.enabled = (new_ctrl & MSI_CTRL_ENABLE) != 0;
        self.mme = ((new_ctrl & MSI_CTRL_MME_MASK) >> MSI_CTRL_MME_SHIFT).min(self.mmc);
        self.msg_addr_lo = u32::from_le_bytes([raw[4], raw[5], raw[6], raw[7]]) & !0x3;
        if self.is_64bit {
            self.msg_addr_hi = u32::from_le_bytes([raw[8], raw[9], raw[10], raw[11]]);
            self.msg_data = u16::from_le_bytes([raw[12], raw[13]]);
            if self.has_pvm {
                let valid =
                    if self.max_vectors() >= 32 { u32::MAX } else { (1u32 << self.max_vectors()) - 1 };
                self.mask_bits = u32::from_le_bytes([raw[16], raw[17], raw[18], raw[19]]) & valid;
            }
        } else {
            self.msg_data = u16::from_le_bytes([raw[8], raw[9]]);
            if self.has_pvm {
                let valid =
                    if self.max_vectors() >= 32 { u32::MAX } else { (1u32 << self.max_vectors()) - 1 };
                self.mask_bits = u32::from_le_bytes([raw[12], raw[13], raw[14], raw[15]]) & valid;
            }
        }
        self.to_bytes() != before
    }

    pub fn reset(&mut self) {
        self.enabled = false;
        self.mme = 0;
        self.msg_addr_lo = 0;
        self.msg_addr_hi = 0;
        self.msg_data = 0;
        self.mask_bits = 0;
    }
}

/// One virtualized MSI-X table entry (`16` bytes in BAR MMIO space).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct VfioMsixEntry {
    pub msg_addr_lo: u32,
    pub msg_addr_hi: u32,
    pub msg_data: u32,
    pub vector_ctrl: u32,
}

impl Default for VfioMsixEntry {
    fn default() -> Self {
        Self { msg_addr_lo: 0, msg_addr_hi: 0, msg_data: 0, vector_ctrl: MSIX_VEC_CTRL_MASKED }
    }
}

impl VfioMsixEntry {
    #[inline]
    pub const fn addr(&self) -> u64 {
        ((self.msg_addr_hi as u64) << 32) | (self.msg_addr_lo as u64)
    }

    #[inline]
    pub const fn is_masked(&self) -> bool {
        (self.vector_ctrl & MSIX_VEC_CTRL_MASKED) != 0
    }
}

/// Discovered PCI MSI-X capability, virtualized table, and PBA layout.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VfioMsixCap {
    pub offset: u16,
    pub next_cap: u8,
    pub num_vectors: u16,
    pub table_bar: u8,
    pub table_offset: u32,
    pub pba_bar: u8,
    pub pba_offset: u32,
    pub enabled: bool,
    pub function_masked: bool,
    pub entries: Vec<VfioMsixEntry>,
}

impl VfioMsixCap {
    pub const CAP_SIZE: u16 = 12;

    pub const fn table_size(&self) -> u64 {
        (self.num_vectors as u64) * 16
    }

    pub const fn pba_size(&self) -> u64 {
        (self.num_vectors as u64).div_ceil(64) * 8
    }

    /// MSI-X table and PBA `(offset, size)` ranges located inside `bar`.
    pub fn holes_in_bar(&self, bar: u8) -> Vec<(u64, u64)> {
        let mut holes = Vec::new();
        if self.table_bar == bar && self.table_size() > 0 {
            holes.push((u64::from(self.table_offset), self.table_size()));
        }
        if self.pba_bar == bar && self.pba_size() > 0 {
            holes.push((u64::from(self.pba_offset), self.pba_size()));
        }
        holes
    }

    pub fn cap_read(&self, rel_off: u16, size: usize) -> u64 {
        let mut raw = [0u8; 12];
        raw[0] = PCI_CAP_ID_MSIX;
        raw[1] = self.next_cap;
        let mut ctrl = (self.num_vectors - 1) & MSIX_CTRL_SIZE_MASK;
        if self.enabled {
            ctrl |= MSIX_CTRL_ENABLE;
        }
        if self.function_masked {
            ctrl |= MSIX_CTRL_FUNC_MASK;
        }
        raw[2..4].copy_from_slice(&ctrl.to_le_bytes());
        raw[4..8].copy_from_slice(&(self.table_offset | u32::from(self.table_bar)).to_le_bytes());
        raw[8..12].copy_from_slice(&(self.pba_offset | u32::from(self.pba_bar)).to_le_bytes());
        read_le_bytes(&raw, usize::from(rel_off), size)
    }

    /// Apply a guest write to the MSI-X capability. Returns `true` if enable/mask changed.
    pub fn cap_write(&mut self, rel_off: u16, size: usize, value: u64) -> bool {
        let mut ctrl_word = (self.num_vectors - 1) & MSIX_CTRL_SIZE_MASK;
        if self.enabled {
            ctrl_word |= MSIX_CTRL_ENABLE;
        }
        if self.function_masked {
            ctrl_word |= MSIX_CTRL_FUNC_MASK;
        }
        let mut raw = [0u8; 12];
        raw[2..4].copy_from_slice(&ctrl_word.to_le_bytes());
        write_le_bytes(&mut raw, usize::from(rel_off), size.min(4), value);
        let next_ctrl = u16::from_le_bytes([raw[2], raw[3]]);
        let new_enabled = (next_ctrl & MSIX_CTRL_ENABLE) != 0;
        let new_func_masked = (next_ctrl & MSIX_CTRL_FUNC_MASK) != 0;
        let changed = new_enabled != self.enabled || new_func_masked != self.function_masked;
        self.enabled = new_enabled;
        self.function_masked = new_func_masked;
        changed
    }

    pub fn table_contains(&self, bar: u8, offset: u64) -> Option<u64> {
        if self.table_bar != bar {
            return None;
        }
        let start = u64::from(self.table_offset);
        let rel = offset.checked_sub(start)?;
        (rel < self.table_size()).then_some(rel)
    }

    pub fn pba_contains(&self, bar: u8, offset: u64) -> Option<u64> {
        if self.pba_bar != bar {
            return None;
        }
        let start = u64::from(self.pba_offset);
        let rel = offset.checked_sub(start)?;
        (rel < self.pba_size()).then_some(rel)
    }

    pub fn table_read(&self, table_rel: u64, size: usize) -> u64 {
        let idx = (table_rel / 16) as usize;
        let Some(entry) = self.entries.get(idx) else {
            return 0;
        };
        let mut raw = [0u8; 16];
        raw[0..4].copy_from_slice(&entry.msg_addr_lo.to_le_bytes());
        raw[4..8].copy_from_slice(&entry.msg_addr_hi.to_le_bytes());
        raw[8..12].copy_from_slice(&entry.msg_data.to_le_bytes());
        raw[12..16].copy_from_slice(&entry.vector_ctrl.to_le_bytes());
        read_le_bytes(&raw, (table_rel % 16) as usize, size)
    }

    /// Write to the virtualized MSI-X table. Returns `Some(vector_index)` if the entry changed.
    pub fn table_write(&mut self, table_rel: u64, size: usize, value: u64) -> Option<u16> {
        let idx = (table_rel / 16) as usize;
        let entry = self.entries.get_mut(idx)?;
        let before = *entry;
        let mut raw = [0u8; 16];
        raw[0..4].copy_from_slice(&entry.msg_addr_lo.to_le_bytes());
        raw[4..8].copy_from_slice(&entry.msg_addr_hi.to_le_bytes());
        raw[8..12].copy_from_slice(&entry.msg_data.to_le_bytes());
        raw[12..16].copy_from_slice(&entry.vector_ctrl.to_le_bytes());
        write_le_bytes(&mut raw, (table_rel % 16) as usize, size.min(8), value);
        entry.msg_addr_lo = u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]) & !0x3;
        entry.msg_addr_hi = u32::from_le_bytes([raw[4], raw[5], raw[6], raw[7]]);
        entry.msg_data = u32::from_le_bytes([raw[8], raw[9], raw[10], raw[11]]);
        entry.vector_ctrl = u32::from_le_bytes([raw[12], raw[13], raw[14], raw[15]]) & MSIX_VEC_CTRL_MASKED;
        (*entry != before).then_some(idx as u16)
    }

    pub fn reset(&mut self) {
        self.enabled = false;
        self.function_masked = false;
        for entry in &mut self.entries {
            *entry = VfioMsixEntry::default();
        }
    }
}

/// Virtualized PCI Power Management (`PCI_CAP_ID_PM`) capability.
///
/// Physical hardware stays in D0 for the lifetime of the VM so `vfio-pci` never zaps active
/// KVM Stage-2 BAR mappings or triggers a `NoSoftRst-` soft reset that clears `PCI_COMMAND`.
/// Guest reads always observe `No_Soft_Reset = 1` in `PMCSR`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VfioPmCap {
    pub offset: u16,
    pub next_cap: u8,
    pub pmc: u16,
    pub hw_no_soft_reset: bool,
    pub power_state: u8,
    pub pme_en: bool,
}

impl VfioPmCap {
    pub const CAP_SIZE: u16 = 8;

    fn to_bytes(&self) -> [u8; 8] {
        let mut raw = [0u8; 8];
        raw[0] = PCI_CAP_ID_PM;
        raw[1] = self.next_cap;
        raw[2..4].copy_from_slice(&self.pmc.to_le_bytes());
        let mut pmcsr =
            u16::from(self.power_state & PCI_PM_CTRL_STATE_MASK as u8) | PCI_PM_CTRL_NO_SOFT_RESET;
        if self.pme_en {
            pmcsr |= PCI_PM_CTRL_PME_ENABLE;
        }
        raw[4..6].copy_from_slice(&pmcsr.to_le_bytes());
        raw
    }

    pub fn read(&self, rel_off: u16, size: usize) -> u64 {
        let raw = self.to_bytes();
        read_le_bytes(&raw, usize::from(rel_off), size)
    }

    /// Apply a guest write to the PM capability. Returns `Some((old, new))` on a state change.
    pub fn write(&mut self, rel_off: u16, size: usize, value: u64) -> Option<(u8, u8)> {
        let mut raw = self.to_bytes();
        write_le_bytes(&mut raw, usize::from(rel_off), size.min(4), value);
        let new_pmcsr = u16::from_le_bytes([raw[4], raw[5]]);
        self.pme_en = (new_pmcsr & PCI_PM_CTRL_PME_ENABLE) != 0;
        let requested = (new_pmcsr & PCI_PM_CTRL_STATE_MASK) as u8;
        let supported = match requested {
            0 | 3 => true,
            1 => (self.pmc & PCI_PM_CAP_D1) != 0,
            2 => (self.pmc & PCI_PM_CAP_D2) != 0,
            _ => false,
        };
        let old = self.power_state;
        if supported && requested != old {
            self.power_state = requested;
            Some((old, requested))
        } else {
            None
        }
    }

    pub fn reset(&mut self) {
        self.power_state = 0;
        self.pme_en = false;
    }
}

/// Virtualized PCI Express (`PCI_CAP_ID_EXP`) capability.
///
/// Endpoints placed directly on virtual root bus 0 are presented as Root Complex Integrated
/// Endpoints (`RC_END`, `0x9`) with Link/Link2 registers, Slot flag, and L0s/L1 latency cleared
/// so Windows `pci.sys` never rejects an endpoint without an upstream Root Port.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VfioPcieCap {
    pub offset: u16,
    pub next_cap: u8,
    pub cap_size: u16,
    pub version: u8,
    pub hw_type: u8,
    pub virtual_type: u8,
    pub flags: u16,
    pub devcap: u32,
    pub devctl: u16,
    pub initial_devctl: u16,
    pub devsta: u16,
    pub lnkcap: u32,
    pub lnkctl: u16,
    pub lnksta: u16,
    pub devcap2: u32,
    pub devctl2: u16,
    pub lnkcap2: u32,
    pub lnkctl2: u16,
    pub lnksta2: u16,
}

impl VfioPcieCap {
    pub const fn is_rc_end(&self) -> bool {
        self.virtual_type == PCI_EXP_TYPE_RC_END
    }

    fn parse(header: &[u8; 256], offset: u16, next_cap: u8, max_len: usize, on_root_bus: bool) -> Self {
        let off = usize::from(offset);
        let read_u16 = |rel: usize| -> u16 {
            if rel + 2 <= max_len && off + rel + 2 <= header.len() {
                u16::from_le_bytes([header[off + rel], header[off + rel + 1]])
            } else {
                0
            }
        };
        let read_u32 = |rel: usize| -> u32 {
            if rel + 4 <= max_len && off + rel + 4 <= header.len() {
                u32::from_le_bytes([
                    header[off + rel],
                    header[off + rel + 1],
                    header[off + rel + 2],
                    header[off + rel + 3],
                ])
            } else {
                0
            }
        };

        let hw_flags = read_u16(2);
        let version = (hw_flags & PCI_EXP_FLAGS_VERS_MASK) as u8;
        let hw_type = ((hw_flags & PCI_EXP_FLAGS_TYPE_MASK) >> PCI_EXP_FLAGS_TYPE_SHIFT) as u8;
        let virtual_type = if on_root_bus && matches!(hw_type, PCI_EXP_TYPE_ENDPOINT | PCI_EXP_TYPE_LEG_END) {
            PCI_EXP_TYPE_RC_END
        } else {
            hw_type
        };
        let is_rc_end = virtual_type == PCI_EXP_TYPE_RC_END;
        let nominal_size = if version >= 2 { 0x3c } else { 0x14 };
        let cap_size = nominal_size.min(max_len).min(256 - off).max(12) as u16;

        let mut flags =
            (hw_flags & !PCI_EXP_FLAGS_TYPE_MASK) | (u16::from(virtual_type) << PCI_EXP_FLAGS_TYPE_SHIFT);
        if is_rc_end {
            flags &= !PCI_EXP_FLAGS_SLOT;
        }

        let mut devcap = read_u32(4);
        if is_rc_end {
            devcap &= !PCI_EXP_DEVCAP_L0S_L1_LATENCY_MASK;
        }
        let devctl = read_u16(8) & !PCI_EXP_DEVCTL_BCR_FLR;
        let devsta = read_u16(10) & !PCI_EXP_DEVSTA_CLEAR_MASK;
        let (lnkcap, lnkctl, lnksta) =
            if is_rc_end { (0, 0, 0) } else { (read_u32(12), read_u16(16), read_u16(18)) };
        let devcap2 = if cap_size >= 0x28 { read_u32(0x24) & !PCI_EXP_DEVCAP2_FABRIC_MASK } else { 0 };
        let (lnkcap2, lnkctl2, lnksta2) =
            if is_rc_end { (0, 0, 0) } else { (read_u32(0x2c), read_u16(0x30), read_u16(0x32)) };

        Self {
            offset,
            next_cap,
            cap_size,
            version,
            hw_type,
            virtual_type,
            flags,
            devcap,
            devctl,
            initial_devctl: devctl,
            devsta,
            lnkcap,
            lnkctl,
            lnksta,
            devcap2,
            devctl2: 0,
            lnkcap2,
            lnkctl2,
            lnksta2,
        }
    }

    fn to_bytes(&self) -> [u8; 60] {
        let mut raw = [0u8; 60];
        raw[0] = PCI_CAP_ID_EXP;
        raw[1] = self.next_cap;
        raw[2..4].copy_from_slice(&self.flags.to_le_bytes());
        raw[4..8].copy_from_slice(&self.devcap.to_le_bytes());
        raw[8..10].copy_from_slice(&self.devctl.to_le_bytes());
        raw[10..12].copy_from_slice(&self.devsta.to_le_bytes());
        raw[12..16].copy_from_slice(&self.lnkcap.to_le_bytes());
        raw[16..18].copy_from_slice(&self.lnkctl.to_le_bytes());
        raw[18..20].copy_from_slice(&self.lnksta.to_le_bytes());
        raw[0x24..0x28].copy_from_slice(&self.devcap2.to_le_bytes());
        raw[0x28..0x2a].copy_from_slice(&self.devctl2.to_le_bytes());
        raw[0x2c..0x30].copy_from_slice(&self.lnkcap2.to_le_bytes());
        raw[0x30..0x32].copy_from_slice(&self.lnkctl2.to_le_bytes());
        raw[0x32..0x34].copy_from_slice(&self.lnksta2.to_le_bytes());
        raw
    }

    pub fn read(&self, rel_off: u16, size: usize) -> u64 {
        let raw = self.to_bytes();
        read_le_bytes(&raw[..usize::from(self.cap_size)], usize::from(rel_off), size)
    }

    /// Apply a guest write to the virtualized PCIe capability. Returns `true` if FLR was requested.
    pub fn write(&mut self, rel_off: u16, size: usize, value: u64) -> bool {
        let cap_len = usize::from(self.cap_size);
        let mut raw = self.to_bytes();
        write_le_bytes(&mut raw[..cap_len], usize::from(rel_off), size.min(4), value);
        let new_devctl = u16::from_le_bytes([raw[8], raw[9]]);
        let flr = (new_devctl & PCI_EXP_DEVCTL_BCR_FLR) != 0;
        self.devctl = new_devctl & !PCI_EXP_DEVCTL_BCR_FLR;
        if self.cap_size >= 0x2a {
            self.devctl2 = u16::from_le_bytes([raw[0x28], raw[0x29]]);
        }
        if !self.is_rc_end() && self.cap_size >= 0x12 {
            self.lnkctl = u16::from_le_bytes([raw[16], raw[17]]);
        }
        flr
    }

    pub fn reset(&mut self) {
        self.devctl = self.initial_devctl;
        self.devctl2 = 0;
    }
}

/// Discovered PCI capabilities used by VFIO config virtualization.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ParsedPciCaps {
    pub pm: Option<VfioPmCap>,
    pub pcie: Option<VfioPcieCap>,
    pub msi: Option<VfioMsiCap>,
    pub msix: Option<VfioMsixCap>,
}

/// Walk the 256-byte standard PCI configuration header capability list and parse PM, PCIe,
/// MSI, and MSI-X capabilities, adapting endpoint topology when `on_root_bus` is true.
pub fn parse_all_pci_capabilities_with_root(header: &[u8; 256], on_root_bus: bool) -> ParsedPciCaps {
    let status = u16::from_le_bytes([header[PCI_STATUS_OFFSET], header[PCI_STATUS_OFFSET + 1]]);
    if (status & PCI_STATUS_CAP_LIST) == 0 {
        return ParsedPciCaps::default();
    }

    let mut visited = [false; 64];
    let mut cap_offsets = Vec::new();
    let mut ptr = header[PCI_CAP_PTR_OFFSET] & !0x3;
    let mut steps = 0usize;

    while ptr >= PCI_CAP_MIN_OFFSET as u8 && steps < PCI_MAX_CAPS {
        steps += 1;
        let slot = (ptr / 4) as usize;
        if visited[slot] {
            break;
        }
        visited[slot] = true;

        let off = usize::from(ptr);
        if off + 4 > header.len() {
            break;
        }
        cap_offsets.push(off);
        ptr = header[off + 1] & !0x3;
    }

    let mut caps = ParsedPciCaps::default();
    for &off in &cap_offsets {
        let cap_id = header[off];
        let next_cap = header[off + 1] & !0x3;
        let ctrl = u16::from_le_bytes([header[off + 2], header[off + 3]]);

        if cap_id == PCI_CAP_ID_PM && caps.pm.is_none() && off + 8 <= header.len() {
            let pmcsr = u16::from_le_bytes([header[off + 4], header[off + 5]]);
            caps.pm = Some(VfioPmCap {
                offset: off as u16,
                next_cap,
                pmc: ctrl,
                hw_no_soft_reset: (pmcsr & PCI_PM_CTRL_NO_SOFT_RESET) != 0,
                power_state: 0,
                pme_en: false,
            });
        } else if cap_id == PCI_CAP_ID_EXP && caps.pcie.is_none() && off + 12 <= header.len() {
            let next_higher =
                cap_offsets.iter().copied().filter(|&other| other > off).min().unwrap_or(header.len());
            let max_len = (next_higher - off).min(header.len() - off);
            caps.pcie = Some(VfioPcieCap::parse(header, off as u16, next_cap, max_len, on_root_bus));
        } else if cap_id == PCI_CAP_ID_MSI && caps.msi.is_none() {
            let mmc = ((ctrl & MSI_CTRL_MMC_MASK) >> MSI_CTRL_MMC_SHIFT).min(5);
            let is_64bit = (ctrl & MSI_CTRL_64BIT) != 0;
            let has_pvm = (ctrl & MSI_CTRL_PVM) != 0;
            caps.msi = Some(VfioMsiCap {
                offset: off as u16,
                next_cap,
                is_64bit,
                has_pvm,
                mmc,
                enabled: false,
                mme: 0,
                msg_addr_lo: 0,
                msg_addr_hi: 0,
                msg_data: 0,
                mask_bits: 0,
            });
        } else if cap_id == PCI_CAP_ID_MSIX && caps.msix.is_none() && off + 12 <= header.len() {
            let num_vectors = ((ctrl & MSIX_CTRL_SIZE_MASK) + 1).max(1);
            let table_bir =
                u32::from_le_bytes([header[off + 4], header[off + 5], header[off + 6], header[off + 7]]);
            let pba_bir =
                u32::from_le_bytes([header[off + 8], header[off + 9], header[off + 10], header[off + 11]]);
            caps.msix = Some(VfioMsixCap {
                offset: off as u16,
                next_cap,
                num_vectors,
                table_bar: (table_bir & 0x7) as u8,
                table_offset: table_bir & !0x7,
                pba_bar: (pba_bir & 0x7) as u8,
                pba_offset: pba_bir & !0x7,
                enabled: false,
                function_masked: false,
                entries: vec![VfioMsixEntry::default(); usize::from(num_vectors)],
            });
        }
    }

    caps
}

/// Walk the 256-byte standard PCI configuration header capability list assuming virtual root bus 0.
pub fn parse_all_pci_capabilities(header: &[u8; 256]) -> ParsedPciCaps {
    parse_all_pci_capabilities_with_root(header, true)
}

/// Walk the 256-byte standard PCI configuration header capability list and parse MSI / MSI-X.
pub fn parse_pci_capabilities(header: &[u8; 256]) -> (Option<VfioMsiCap>, Option<VfioMsixCap>) {
    let caps = parse_all_pci_capabilities(header);
    (caps.msi, caps.msix)
}
