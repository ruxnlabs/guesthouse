// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! ARM64 platform peripherals for `guesthouse-vmm`: PL011 UART, PL031 RTC,
//! QEMU-compatible `fw_cfg` MMIO+DMA, PL061 GPIO / DT powerdown, ACPI GED (`ACPI0013`),
//! and TCG PTP TPM 2.0 as CRB (`MSFT0101`) or TIS/FIFO (`tcg,tpm-tis-mmio`).

#[cfg(unix)]
pub(crate) mod accept_backoff;
pub mod acpi_ged;
pub mod capped_log;
#[cfg(target_os = "linux")]
mod connect;
pub mod fw_cfg;
pub mod ged;
#[cfg(target_os = "linux")]
pub mod gpupv;
#[cfg(any(target_os = "linux", windows))]
pub mod gpupv_ids;
#[cfg(windows)]
pub mod gpupv_windows;
pub mod hvsock;
pub mod log_writer;
pub mod netvsp;
pub mod pl011;
pub mod pl031;
pub mod ramfb;
pub mod tpm_crb;
pub mod tpm_tis;
#[cfg(windows)]
pub mod uefi_vars;
pub mod vmbus;

pub use acpi_ged::{ACPI_GED_EVT_PWRBTN, AcpiGed};
pub use fw_cfg::FwCfg;
pub use ged::Ged;
pub use pl011::Pl011;
pub use pl031::Pl031;
#[cfg(unix)]
pub use tpm_crb::SwtpmBackend;
#[cfg(windows)]
pub use tpm_crb::TpmProcess;
pub use tpm_crb::{
    BuiltinTpm2Backend, TPM_CRB_DATA_BUFFER_SIZE, TpmBackend, TpmCrb, TpmDevice, make_full_tpm_state,
};
pub use tpm_tis::{TPM_TIS_BUFFER_SIZE, TpmTis};
