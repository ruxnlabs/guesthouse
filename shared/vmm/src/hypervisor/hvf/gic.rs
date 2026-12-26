// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Apple Silicon `Hypervisor.framework` in-kernel ARM GICv3 controller (`GICD`, `GICR`, `GICM`).

use guesthouse_hvf_sys::{Gic, GicConfig, GicParams, Vm};

use crate::error::VmmError;
use crate::hypervisor::{IrqChip, MsiMessage};
use crate::layout::{
    GICD_BASE, GICD_SIZE, GICM_BASE, GICM_DOORBELL_IPA, GICM_SIZE, GICR_BASE, GICR_SIZE, MSI_INTID_BASE,
    MSI_INTID_COUNT,
};

/// Whether the host's GIC, with a redistributor for each of `num_vcpus`, fits where the guest's memory map and
/// its firmware tables say it is.
fn check_geometry(params: &GicParams, num_vcpus: u32) -> Result<(), VmmError> {
    if params.redistributor_region_size as u64 > GICR_SIZE {
        return Err(VmmError::NoResources);
    }
    if params.distributor_size as u64 > GICD_SIZE {
        return Err(VmmError::bad_argument("host GIC distributor is larger than its place"));
    }
    if params.msi_region_size as u64 > GICM_SIZE {
        return Err(VmmError::bad_argument("host GIC MSI region is larger than its place"));
    }
    let redistributors = (params.redistributor_size as u64).checked_mul(u64::from(num_vcpus));
    if redistributors.is_none_or(|size| size > params.redistributor_region_size as u64) {
        return Err(VmmError::bad_argument(format!("host GIC has no room for {num_vcpus} vCPUs")));
    }
    for (what, base, alignment) in [
        ("GICD_BASE", GICD_BASE, params.distributor_base_alignment),
        ("GICR_BASE", GICR_BASE, params.redistributor_base_alignment),
        ("GICM_BASE", GICM_BASE, params.msi_region_base_alignment),
    ] {
        if alignment > 0 && !base.is_multiple_of(alignment as u64) {
            return Err(VmmError::bad_argument(format!("{what} misaligned for host GIC")));
        }
    }
    let spis = u64::from(params.spi_intid_base)
        ..u64::from(params.spi_intid_base) + u64::from(params.spi_intid_count);
    let msis = u64::from(MSI_INTID_BASE)..u64::from(MSI_INTID_BASE) + u64::from(MSI_INTID_COUNT);
    if msis.start < spis.start || msis.end > spis.end {
        return Err(VmmError::bad_argument(format!("MSI INTIDs {msis:?} are not all SPIs ({spis:?}) here")));
    }
    Ok(())
}

/// Only what a guest has aimed at the doorbell is an MSI, and only to an INTID that is one. A table entry that
/// the guest hasn't filled in yet has address 0, and must not fire whatever its data happens to name.
fn check_msi(msg: MsiMessage, doorbell: u64, (base, count): (u32, u32)) -> Result<(), VmmError> {
    if msg.address != doorbell {
        return Err(VmmError::bad_argument(format!("MSI to {:#x}, not to the doorbell", msg.address)));
    }
    if msg.data.checked_sub(base).is_none_or(|index| index >= count) {
        return Err(VmmError::bad_argument(format!("MSI intid {} is not one", msg.data)));
    }
    Ok(())
}

/// Live Apple `Hypervisor.framework` GICv3 controller implementing lock-free [`IrqChip`].
pub struct GicController {
    gic: Gic,
    params: GicParams,
    msi_doorbell_ipa: u64,
    msi_intid_base: u32,
    msi_intid_count: u32,
}

impl GicController {
    /// Create the VM's in-kernel GICv3 device using the fixed 40-bit IPA layout:
    /// - `GICD` at `0x0800_0000` (64 KiB)
    /// - `GICM` at `0x0802_0000` (64 KiB, SPIs `256..511`, doorbell `0x0802_0040`)
    /// - `GICR` at `0x0A00_0000` (32 MiB)
    ///
    /// Must be invoked after [`Vm::create`] and before creating any of the VM's `num_vcpus` vCPUs.
    pub fn create(vm: &Vm, num_vcpus: u32) -> Result<Self, VmmError> {
        let params = GicParams::query()?;
        check_geometry(&params, num_vcpus)?;

        let mut cfg = GicConfig::new()?;
        cfg.set_distributor_base(GICD_BASE)?;
        cfg.set_redistributor_base(GICR_BASE)?;
        cfg.set_msi_region_base(GICM_BASE)?;
        cfg.set_msi_interrupt_range(MSI_INTID_BASE, MSI_INTID_COUNT)?;

        let gic = vm.create_gic(&cfg)?;
        Ok(Self {
            gic,
            params,
            msi_doorbell_ipa: GICM_DOORBELL_IPA,
            msi_intid_base: MSI_INTID_BASE,
            msi_intid_count: MSI_INTID_COUNT,
        })
    }

    /// Underlying `hv_gic` handle.
    pub fn raw(&self) -> &Gic {
        &self.gic
    }

    /// Host-reported GICv3 geometry and reserved PPI INTIDs.
    pub const fn params(&self) -> GicParams {
        self.params
    }

    /// Guest physical address of `GICM_SET_SPI_NSR` (`0x0802_0040`).
    pub const fn msi_doorbell_ipa(&self) -> u64 {
        self.msi_doorbell_ipa
    }

    /// First MSI INTID and count (`256`, `256`).
    pub const fn msi_range(&self) -> (u32, u32) {
        (self.msi_intid_base, self.msi_intid_count)
    }

    /// Reset GIC distributor, redistributors, and internal pending/active state.
    pub fn reset(&self) -> Result<(), VmmError> {
        self.gic.reset().map_err(VmmError::from)
    }
}

impl IrqChip for GicController {
    #[inline]
    fn set_irq_line(&self, irq: u32, level: bool) -> Result<(), VmmError> {
        self.gic.set_spi(irq, level).map_err(VmmError::from)
    }

    #[inline]
    fn send_msi_message(&self, msg: MsiMessage) -> Result<(), VmmError> {
        check_msi(msg, self.msi_doorbell_ipa, self.msi_range())?;
        self.gic.send_msi(self.msi_doorbell_ipa, msg.data).map_err(VmmError::from)
    }

    #[inline]
    fn pulse_irq_line(&self, irq: u32) -> Result<(), VmmError> {
        self.gic.set_spi(irq, true).map_err(VmmError::from)?;
        self.gic.set_spi(irq, false).map_err(VmmError::from)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What Apple's framework says of an M-series Mac.
    fn host() -> GicParams {
        GicParams {
            distributor_size: 0x1_0000,
            distributor_base_alignment: 0x1_0000,
            redistributor_region_size: 0x200_0000,
            redistributor_size: 0x2_0000,
            redistributor_base_alignment: 0x1_0000,
            msi_region_size: 0x1_0000,
            msi_region_base_alignment: 0x1_0000,
            spi_intid_base: 32,
            spi_intid_count: 988,
            intid_pmu: 23,
            intid_el1_virtual_timer: 27,
            intid_el1_physical_timer: 30,
            intid_maintenance: None,
            intid_el2_physical_timer: None,
        }
    }

    #[test]
    fn a_gic_that_does_not_fit_the_memory_map_is_refused() {
        type Change = fn(&mut GicParams);
        check_geometry(&host(), 64).unwrap();
        check_geometry(&host(), 256).unwrap();
        assert!(check_geometry(&host(), 257).is_err());
        let changes: [Change; 9] = [
            |gic| gic.distributor_size += 1,
            |gic| gic.msi_region_size += 1,
            |gic| gic.redistributor_region_size += 1,
            |gic| gic.redistributor_region_size = 3 * gic.redistributor_size,
            |gic| gic.distributor_base_alignment = 1 << 30,
            |gic| gic.redistributor_base_alignment = 1 << 30,
            |gic| gic.msi_region_base_alignment = 1 << 30,
            |gic| gic.spi_intid_base = MSI_INTID_BASE + 1,
            |gic| gic.spi_intid_count = MSI_INTID_BASE + MSI_INTID_COUNT - 32 - 1,
        ];
        for (index, change) in changes.into_iter().enumerate() {
            let mut gic = host();
            change(&mut gic);
            assert!(check_geometry(&gic, 4).is_err(), "change {index}");
        }
    }

    #[test]
    fn this_macs_gic_fits() {
        // Not every Mac that builds this has one that can be asked.
        if let Ok(params) = GicParams::query() {
            check_geometry(&params, 64).unwrap();
        }
    }

    #[test]
    fn only_an_msi_to_the_doorbell_with_an_intid_of_its_own_is_fired() {
        let range = (MSI_INTID_BASE, MSI_INTID_COUNT);
        let check = |address, data| check_msi(MsiMessage::new(8, address, data), GICM_DOORBELL_IPA, range);
        for data in [MSI_INTID_BASE, MSI_INTID_BASE + MSI_INTID_COUNT - 1] {
            check(GICM_DOORBELL_IPA, data).unwrap();
            for address in [0, GICM_BASE, GICM_DOORBELL_IPA + 4, GICM_DOORBELL_IPA | 1 << 32] {
                assert!(check(address, data).is_err(), "{address:#x}");
            }
        }
        for data in [0, 33, MSI_INTID_BASE - 1, MSI_INTID_BASE + MSI_INTID_COUNT, u32::MAX] {
            assert!(check(GICM_DOORBELL_IPA, data).is_err(), "{data}");
        }
    }
}
