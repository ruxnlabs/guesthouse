// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Which registers the TPM of an ARM64 machine is behind.
//!
//! With ACPI it is the CRB, which Windows needs and the `TPM2` table describes. Without, a guest has only the device
//! tree, where Linux looks for the TIS and has no driver for a CRB. Both begin at the same address.

use std::sync::Arc;

use crate::devices::{
    BuiltinTpm2Backend, SwtpmBackend, TPM_CRB_DATA_BUFFER_SIZE, TPM_TIS_BUFFER_SIZE, TpmBackend, TpmCrb,
    TpmDevice, TpmTis,
};
use crate::layout::{TPM_CRB_BASE, TPM_CRB_SIZE, TPM_TIS_BASE, TPM_TIS_SIZE};
use crate::machine::MachineConfig;
use crate::mmio::MmioRouterBuilder;

pub(super) struct ArmTpm {
    pub(super) device: Arc<dyn TpmDevice>,
    base: u64,
    size: u64,
}

impl ArmTpm {
    /// The one `cfg` asks for, if any.
    pub(super) fn from_config(cfg: &MachineConfig) -> Result<Option<Self>, String> {
        let backend: Arc<dyn TpmBackend> = if let Some(sock) = &cfg.tpm_socket {
            let requested = if cfg.acpi { TPM_CRB_DATA_BUFFER_SIZE } else { TPM_TIS_BUFFER_SIZE };
            let swtpm = SwtpmBackend::connect_with_buffer_size(sock, requested);
            Arc::new(swtpm.map_err(|e| format!("connect --tpm-socket {}: {e}", sock.display()))?)
        } else if cfg.tpm_builtin {
            Arc::new(BuiltinTpm2Backend::try_new().map_err(|e| format!("init builtin TPM2: {e}"))?)
        } else {
            return Ok(None);
        };
        Ok(Some(Self::behind(cfg.acpi, backend)))
    }

    fn behind(acpi: bool, backend: Arc<dyn TpmBackend>) -> Self {
        if acpi {
            Self { device: Arc::new(TpmCrb::new(backend)), base: TPM_CRB_BASE, size: TPM_CRB_SIZE }
        } else {
            Self { device: Arc::new(TpmTis::new(backend)), base: TPM_TIS_BASE, size: TPM_TIS_SIZE }
        }
    }

    pub(super) fn register(&self, router: &mut MmioRouterBuilder) {
        router.register(self.base, self.size, self.device.clone());
    }

    /// Sends `TPM2_Startup(TPM_SU_CLEAR)` before vCPUs execute so ARM64 UEFI guests whose
    /// firmware does not initialize `MSFT0101` / `tcg,tpm-tis-mmio` observe an initialized TPM.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub(super) fn start_up(&self) {
        self.device.start_up();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dtb::{DtbConfig, build_guest_dtb};
    use crate::layout::IpaLayout;
    use crate::mmio::MmioRouter;

    /// The registers and the device tree must never disagree: a driver would take the one interface for the other.
    #[test]
    fn a_device_tree_guest_has_the_tis_and_an_acpi_guest_the_crb() {
        for (acpi, name) in [(false, "tpm-tis"), (true, "tpm-crb")] {
            let cfg = MachineConfig { acpi, tpm_builtin: true, ..MachineConfig::default() };
            let tpm = ArmTpm::from_config(&cfg).unwrap().unwrap();
            assert_eq!(tpm.device.name(), name);
            let mut router = MmioRouter::builder();
            tpm.register(&mut router);
            let mmio = router.build().unwrap();
            let interface_type = mmio.read(TPM_CRB_BASE + 0x30, 4).unwrap() & 0xF;
            assert_eq!(interface_type, u64::from(acpi));
            assert_eq!(mmio.read(TPM_TIS_BASE + 0x4000, 1), (!acpi).then_some(0x81));
            assert_eq!(mmio.read(TPM_TIS_BASE + TPM_TIS_SIZE, 1), None);

            let dtb = build_guest_dtb(&DtbConfig {
                num_vcpus: 1,
                ram_size: 1 << 30,
                bootargs: None,
                kaslr_seed: None,
                ipa_layout: IpaLayout::IPA40,
                el2: false,
                gic_maint_intid: None,
                el2_timer_intid: None,
                tpm_enabled: cfg.tpm_in_device_tree(),
            })
            .unwrap();
            let named = |what: &[u8]| dtb.windows(what.len()).any(|part| part == what);
            assert_eq!(named(b"tcg,tpm-tis-mmio\0"), !acpi);
            assert!(!named(b"tcg,tpm-crb"));
            assert!(tpm.device.shutdown());
        }
        let none = MachineConfig::default();
        assert!(ArmTpm::from_config(&none).unwrap().is_none() && !none.tpm_in_device_tree());
    }
}
