// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Linux KVM in-kernel interrupt controller (`KVM_IRQ_LINE`, `KVM_SIGNAL_MSI`, `KVM_IRQFD`)
//! implementing [`IrqChip`].

#[cfg(target_arch = "x86_64")]
use std::collections::BTreeMap;
use std::io;
use std::os::fd::{AsRawFd, RawFd};
use std::sync::Arc;
#[cfg(target_arch = "x86_64")]
use std::sync::Mutex;

#[cfg(target_arch = "x86_64")]
use kvm_bindings::{
    KVM_IRQ_ROUTING_HV_SINT, KVM_IRQ_ROUTING_IRQCHIP, KVM_IRQ_ROUTING_MSI, KVM_IRQCHIP_IOAPIC,
    KVM_IRQCHIP_PIC_MASTER, KVM_IRQCHIP_PIC_SLAVE, KVM_MAX_IRQ_ROUTES, KvmIrqRouting, kvm_irq_routing_entry,
    kvm_irq_routing_hv_sint, kvm_irq_routing_irqchip, kvm_irq_routing_msi,
};
use kvm_bindings::{
    KVM_IRQFD_FLAG_DEASSIGN, KVM_IRQFD_FLAG_RESAMPLE, KVM_MSI_VALID_DEVID, kvm_irqfd, kvm_msi,
};
use kvm_ioctls::VmFd;

use super::{kvm_err, kvm_iow};
use crate::error::VmmError;
use crate::hypervisor::{IrqChip, MsiMessage};

/// Linux `KVM_IRQFD = _IOW(KVMIO, 0x76, struct kvm_irqfd)`.
pub(crate) const KVM_IRQFD_IOCTL: libc::Ioctl = kvm_iow::<kvm_irqfd>(0x76);

#[cfg(target_arch = "x86_64")]
pub(super) const FIRST_SINT_GSI: u32 = 24;
#[cfg(target_arch = "x86_64")]
pub(super) const LEGACY_ROUTES: usize = 23 + 15;

/// KVM_SET_GSI_ROUTING replaces the entire table, including when enabling SynIC or VFIO MSI.
/// The PIT source drives both PIC IRQ0 and the IOAPIC pin advertised in the MADT.
/// Leave the PIC cascade (IRQ2) unrouted so pin 2 has just one source for EOI.
#[cfg(target_arch = "x86_64")]
pub(super) fn build_x86_irq_routing(sint_routes: &[(u32, u32, u8)]) -> Result<KvmIrqRouting, VmmError> {
    build_x86_irq_routing_with_msi(sint_routes, &BTreeMap::new(), false)
}

/// Build the full x86_64 KVM GSI routing table combining legacy PIC/IOAPIC pins (`0..24`),
/// optional Hyper-V SynIC SINT routes, and dynamic PCI MSI/MSI-X routes.
#[cfg(target_arch = "x86_64")]
pub(crate) fn build_x86_irq_routing_with_msi(
    sint_routes: &[(u32, u32, u8)],
    msi_routes: &BTreeMap<u32, MsiMessage>,
    supports_devid: bool,
) -> Result<KvmIrqRouting, VmmError> {
    use crate::arch::x86_64::GSI_PIT;

    let total = LEGACY_ROUTES + sint_routes.len() + msi_routes.len();
    if total > KVM_MAX_IRQ_ROUTES {
        return Err(VmmError::NoResources);
    }
    let mut entries = Vec::with_capacity(total);
    let mut add_pin = |gsi, irqchip, pin| {
        let mut entry = kvm_irq_routing_entry { gsi, type_: KVM_IRQ_ROUTING_IRQCHIP, ..Default::default() };
        entry.u.irqchip = kvm_irq_routing_irqchip { irqchip, pin };
        entries.push(entry);
    };
    for gsi in 0..FIRST_SINT_GSI {
        if gsi == 2 {
            continue;
        }
        add_pin(gsi, KVM_IRQCHIP_IOAPIC, if gsi == 0 { GSI_PIT } else { gsi });
        if gsi < 16 {
            let chip = if gsi < 8 { KVM_IRQCHIP_PIC_MASTER } else { KVM_IRQCHIP_PIC_SLAVE };
            add_pin(gsi, chip, gsi % 8);
        }
    }
    for &(gsi, vcpu, sint) in sint_routes {
        let mut entry = kvm_irq_routing_entry { gsi, type_: KVM_IRQ_ROUTING_HV_SINT, ..Default::default() };
        entry.u.hv_sint = kvm_irq_routing_hv_sint { vcpu, sint: u32::from(sint) };
        entries.push(entry);
    }
    for (&gsi, &msg) in msi_routes {
        let msi = build_kvm_msi(msg, supports_devid);
        let mut entry =
            kvm_irq_routing_entry { gsi, type_: KVM_IRQ_ROUTING_MSI, flags: msi.flags, ..Default::default() };
        let mut payload = kvm_irq_routing_msi {
            address_lo: msi.address_lo,
            address_hi: msi.address_hi,
            data: msi.data,
            ..Default::default()
        };
        payload.__bindgen_anon_1.devid = msi.devid;
        entry.u.msi = payload;
        entries.push(entry);
    }
    KvmIrqRouting::from_entries(&entries).map_err(|_| VmmError::NoResources)
}

#[cfg(target_arch = "x86_64")]
#[derive(Default)]
struct GsiRouterState {
    sint_routes: Vec<(u32, u32, u8)>,
    msi_routes: BTreeMap<u32, MsiMessage>,
}

#[cfg(target_arch = "x86_64")]
impl GsiRouterState {
    /// Allocate dynamic MSI/MSI-X GSIs from the top down so they stay clear of Hyper-V SynIC
    /// SINT routes (`FIRST_SINT_GSI + vp * 16 + sint`) installed later.
    fn allocate_gsi(&self) -> Option<u32> {
        (FIRST_SINT_GSI..KVM_MAX_IRQ_ROUTES as u32).rev().find(|&candidate| {
            !self.msi_routes.contains_key(&candidate)
                && !self.sint_routes.iter().any(|&(sint_gsi, _, _)| sint_gsi == candidate)
        })
    }
}

/// Shared x86_64 KVM GSI routing table coordinator merging legacy PIC/IOAPIC pins,
/// Hyper-V SynIC SINT routes, and dynamic VFIO MSI/MSI-X routes under one lock.
#[cfg(target_arch = "x86_64")]
pub struct KvmGsiRouter {
    vm_fd: Arc<VmFd>,
    irq_chip: KvmIrqChip,
    state: Mutex<GsiRouterState>,
}

#[cfg(target_arch = "x86_64")]
impl KvmGsiRouter {
    pub fn new(vm_fd: Arc<VmFd>, msi_devid: bool) -> Self {
        let irq_chip = KvmIrqChip::new(Arc::clone(&vm_fd), msi_devid);
        Self { vm_fd, irq_chip, state: Mutex::default() }
    }

    fn commit(&self, state: &GsiRouterState) -> Result<(), VmmError> {
        let table = build_x86_irq_routing_with_msi(
            &state.sint_routes,
            &state.msi_routes,
            self.irq_chip.supports_msi_devid(),
        )?;
        self.vm_fd.set_gsi_routing(&table).map_err(kvm_err)
    }

    /// Replace the Hyper-V SynIC SINT routes while preserving legacy and dynamic MSI routes.
    pub fn install_sint_routes(&self, routes: Vec<(u32, u32, u8)>) -> Result<(), VmmError> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let previous = std::mem::replace(&mut state.sint_routes, routes);
        if let Err(err) = self.commit(&state) {
            state.sint_routes = previous;
            return Err(err);
        }
        Ok(())
    }

    /// Allocate a free dynamic GSI, install an MSI route for `msg`, and commit to KVM.
    pub fn allocate_msi_gsi(&self, msg: MsiMessage) -> Result<u32, VmmError> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let gsi = state.allocate_gsi().ok_or(VmmError::NoResources)?;
        state.msi_routes.insert(gsi, msg);
        if let Err(err) = self.commit(&state) {
            state.msi_routes.remove(&gsi);
            return Err(err);
        }
        Ok(gsi)
    }

    /// Update an existing dynamic MSI GSI route in place.
    pub fn update_msi_gsi(&self, gsi: u32, msg: MsiMessage) -> Result<(), VmmError> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(&previous) = state.msi_routes.get(&gsi) else {
            return Err(VmmError::bad_argument(format!("MSI GSI {gsi} is not allocated")));
        };
        if previous == msg {
            return Ok(());
        }
        state.msi_routes.insert(gsi, msg);
        if let Err(err) = self.commit(&state) {
            state.msi_routes.insert(gsi, previous);
            return Err(err);
        }
        Ok(())
    }

    /// Release a previously allocated dynamic MSI GSI route.
    pub fn free_msi_gsi(&self, gsi: u32) -> Result<(), VmmError> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(previous) = state.msi_routes.remove(&gsi) else {
            return Ok(());
        };
        if let Err(err) = self.commit(&state) {
            state.msi_routes.insert(gsi, previous);
            return Err(err);
        }
        Ok(())
    }

    pub fn register_irqfd(&self, fd: RawFd, gsi: u32) -> Result<(), VmmError> {
        self.irq_chip.register_irqfd(fd, gsi)
    }

    pub fn register_irqfd_resample(&self, fd: RawFd, resample_fd: RawFd, gsi: u32) -> Result<(), VmmError> {
        self.irq_chip.register_irqfd_with_resample(fd, resample_fd, gsi)
    }

    pub fn unregister_irqfd(&self, fd: RawFd, gsi: u32) -> Result<(), VmmError> {
        self.irq_chip.unregister_irqfd(fd, gsi)
    }
}

/// Encode a [`MsiMessage`] into a kernel [`kvm_msi`] struct, setting `KVM_MSI_VALID_DEVID`
/// only when `msg.devid != 0` and the host KVM advertises `KVM_CAP_MSI_DEVID`.
#[inline]
pub fn build_kvm_msi(msg: MsiMessage, supports_devid: bool) -> kvm_msi {
    let use_devid = msg.devid != 0 && supports_devid;
    kvm_msi {
        address_lo: msg.address as u32,
        address_hi: (msg.address >> 32) as u32,
        data: msg.data,
        flags: if use_devid { KVM_MSI_VALID_DEVID } else { 0 },
        devid: if use_devid { msg.devid } else { 0 },
        pad: [0; 12],
    }
}

/// Encode a `kvm_irqfd` registration / deassignment request without taking ownership of `fd`.
pub fn build_kvm_irqfd(
    fd: RawFd,
    gsi: u32,
    deassign: bool,
    resample_fd: Option<RawFd>,
) -> Result<kvm_irqfd, VmmError> {
    if fd < 0 {
        return Err(VmmError::bad_argument(format!("invalid negative irqfd descriptor: {fd}")));
    }
    let mut flags = 0u32;
    if deassign {
        flags |= KVM_IRQFD_FLAG_DEASSIGN;
    }
    let resamplefd = match resample_fd {
        Some(rfd) => {
            if rfd < 0 {
                return Err(VmmError::bad_argument(format!("invalid negative resamplefd descriptor: {rfd}")));
            }
            flags |= KVM_IRQFD_FLAG_RESAMPLE;
            rfd as u32
        }
        None => 0,
    };
    Ok(kvm_irqfd { fd: fd as u32, gsi, flags, resamplefd, pad: [0; 16] })
}

/// Thread-safe Linux KVM [`IrqChip`] backed by `KVM_IRQ_LINE`, `KVM_SIGNAL_MSI`, and `KVM_IRQFD`.
pub struct KvmIrqChip {
    vm_fd: Arc<VmFd>,
    msi_devid: bool,
}

impl KvmIrqChip {
    /// Construct an interrupt controller wrapper for `vm_fd`.
    pub fn new(vm_fd: Arc<VmFd>, msi_devid: bool) -> Self {
        Self { vm_fd, msi_devid }
    }

    /// Whether `KVM_MSI_VALID_DEVID` will be set for MSIs with non-zero `devid`.
    #[inline]
    pub const fn supports_msi_devid(&self) -> bool {
        self.msi_devid
    }

    /// Register a level-triggered `irqfd` paired with a `resamplefd` (caller retains ownership of
    /// both file descriptors).
    pub fn register_irqfd_with_resample(
        &self,
        fd: RawFd,
        resample_fd: RawFd,
        gsi: u32,
    ) -> Result<(), VmmError> {
        let req = build_kvm_irqfd(fd, gsi, false, Some(resample_fd))?;
        self.ioctl_irqfd(&req)
    }

    fn ioctl_irqfd(&self, req: &kvm_irqfd) -> Result<(), VmmError> {
        // SAFETY: `self.vm_fd` is a live KVM VM descriptor and `req` is a properly initialized
        // `kvm_irqfd` struct passed by const pointer; the kernel does not take ownership of or
        // close the caller's `RawFd`.
        let rc = unsafe { libc::ioctl(self.vm_fd.as_raw_fd(), KVM_IRQFD_IOCTL, req) };
        if rc == 0 { Ok(()) } else { Err(VmmError::from(io::Error::last_os_error())) }
    }
}

impl IrqChip for KvmIrqChip {
    #[inline]
    fn set_irq_line(&self, gsi: u32, level: bool) -> Result<(), VmmError> {
        self.vm_fd.set_irq_line(gsi, level).map_err(kvm_err)
    }

    #[inline]
    fn send_msi_message(&self, msg: MsiMessage) -> Result<(), VmmError> {
        let msi = build_kvm_msi(msg, self.msi_devid);
        self.vm_fd.signal_msi(msi).map(|_| ()).map_err(kvm_err)
    }

    fn register_irqfd(&self, fd: RawFd, gsi: u32) -> Result<(), VmmError> {
        let req = build_kvm_irqfd(fd, gsi, false, None)?;
        self.ioctl_irqfd(&req)
    }

    fn unregister_irqfd(&self, fd: RawFd, gsi: u32) -> Result<(), VmmError> {
        let req = build_kvm_irqfd(fd, gsi, true, None)?;
        self.ioctl_irqfd(&req)
    }
}

#[cfg(all(test, target_arch = "x86_64"))]
mod tests {
    use super::*;

    #[test]
    fn allocate_gsi_allocates_top_down_and_avoids_sint_routes() {
        let mut state = GsiRouterState::default();
        let top = KVM_MAX_IRQ_ROUTES as u32 - 1;
        let msg = MsiMessage::new(0, 0xfee0_0000, 0x40);

        // First allocation starts at top, leaving FIRST_SINT_GSI.. free for SynIC SINTs.
        let gsi1 = state.allocate_gsi().unwrap();
        assert_eq!(gsi1, top);
        state.msi_routes.insert(gsi1, msg);

        // Existing SINT route at top - 1 is skipped.
        state.sint_routes.push((top - 1, 0, 2));
        let gsi2 = state.allocate_gsi().unwrap();
        assert_eq!(gsi2, top - 2);
        state.msi_routes.insert(gsi2, msg);

        // Filling the entire dynamic range returns None.
        for gsi in FIRST_SINT_GSI..KVM_MAX_IRQ_ROUTES as u32 {
            state.msi_routes.entry(gsi).or_insert(msg);
        }
        assert_eq!(state.allocate_gsi(), None);
    }
}
