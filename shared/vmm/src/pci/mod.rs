// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! PCIe Root Complex, ECAM configuration space, lock-free MSI-X controller,
//! dynamic BAR relocation with Stage-2 SHM mapping, Multi-Queue NVMe 1.4 controller,
//! and native Guesthouse-Bus PCIe hub.

pub mod ahci;
pub mod bus;
pub mod ecam;
pub mod gpupv;
#[cfg_attr(windows, path = "guesthouse_bus_windows.rs")]
pub mod guesthouse_bus;
mod guesthouse_services;
pub mod hda;
#[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
pub(crate) mod irq;
pub mod msi;
pub mod msix;
#[cfg(target_os = "linux")]
pub mod nvfwd;
pub mod nvme;
#[cfg(unix)]
pub mod pvg_fwd;
pub mod xhci;

pub use ahci::{AhciConfig, AhciPci, CdromMedia};
pub use bus::{
    BarDef, BarKind, PCI_COMMAND_INTX_DISABLE, PCI_COMMAND_MASTER, PCI_COMMAND_MEMORY, PciBdf, PciBus,
    PciDevice, PciDummyFunc0, PciHostBridge,
};
pub use ecam::{PciEcamDevice, PciMmioWindow};
pub use gpupv::{
    GPUPV_RENDER_DEFAULT_DEVICE_ID, GPUPV_RENDER_DEFAULT_HOSTCAPS, GPUPV_RENDER_DEFAULT_LUID,
    GPUPV_RENDER_DEFAULT_VENDOR_ID, GPUPV_RENDER_DEFAULT_VERSION, GpupvRenderConfig, GpupvRenderPci,
};
pub use guesthouse_bus::GuesthouseBusPci;
#[cfg(unix)]
pub use guesthouse_bus::GuesthouseBusPciConfig;
pub use guesthouse_services::{parse_guesthouse_bus_services, parse_service_mask};
pub use hda::{HdaConfig, HdaPci, SoundEnd, SoundLink};
pub use msix::MsixState;
#[cfg(target_os = "linux")]
pub use nvfwd::{NvfwdProxyConfig, NvfwdProxyPci};
pub use nvme::{NvmePci, NvmePciConfig};
#[cfg(unix)]
pub use pvg_fwd::{PvgFwdConfig, PvgFwdPci};
#[cfg(windows)]
pub use xhci::CameraLink;
#[cfg(unix)]
pub use xhci::CameraSocketServer;
pub use xhci::{XhciConfig, XhciPci};

/// Read `size` (`1`, `2`, `4`, or `8`) little-endian bytes from `buf` at `offset`, zero-padded on OOB.
#[inline]
pub fn read_le_bytes(buf: &[u8], offset: usize, size: usize) -> u64 {
    let n = size.min(8);
    let mut tmp = [0u8; 8];
    for (i, slot) in tmp.iter_mut().take(n).enumerate() {
        if let Some(&b) = buf.get(offset.saturating_add(i)) {
            *slot = b;
        }
    }
    u64::from_le_bytes(tmp)
}

/// Write low `size` (`1`, `2`, `4`, or `8`) little-endian bytes of `value` into `buf` at `offset`.
#[inline]
pub fn write_le_bytes(buf: &mut [u8], offset: usize, size: usize, value: u64) {
    let n = size.min(8);
    let bytes = value.to_le_bytes();
    for (i, &b) in bytes.iter().take(n).enumerate() {
        if let Some(slot) = buf.get_mut(offset.saturating_add(i)) {
            *slot = b;
        }
    }
}
