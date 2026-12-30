// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! VFIO PCI interrupt controller wiring MSI-X, MSI, and INTx + resamplefd through
//! `eventfd` + `VFIO_DEVICE_SET_IRQS` + `KVM_IRQFD` + shared KVM GSI routing.

#![deny(unsafe_op_in_unsafe_fn)]

use std::io;
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::sync::Mutex;

use super::config::{VfioMsiCap, VfioMsixCap};
use super::ioctl::{
    VFIO_DEVICE_GET_IRQ_INFO, VFIO_DEVICE_SET_IRQS, VFIO_IRQ_SET_ACTION_TRIGGER, VFIO_IRQ_SET_ACTION_UNMASK,
    VFIO_IRQ_SET_DATA_EVENTFD, VFIO_IRQ_SET_DATA_NONE, VFIO_PCI_INTX_IRQ_INDEX, VFIO_PCI_MSI_IRQ_INDEX,
    VFIO_PCI_MSIX_IRQ_INDEX, VfioIrqInfo, VfioIrqSetHeader, create_eventfd, ioctl_mut, ioctl_ptr,
};
use crate::error::VmmError;
use crate::hypervisor::MsiMessage;

/// KVM GSI routing and `KVM_IRQFD` operations required by VFIO interrupt wiring.
pub trait VfioIrqBackend: Send + Sync {
    fn allocate_msi_gsi(&self, msg: MsiMessage) -> Result<u32, VmmError>;
    fn update_msi_gsi(&self, gsi: u32, msg: MsiMessage) -> Result<(), VmmError>;
    fn free_msi_gsi(&self, gsi: u32) -> Result<(), VmmError>;
    fn register_irqfd(&self, fd: RawFd, gsi: u32) -> Result<(), VmmError>;
    fn register_irqfd_resample(&self, fd: RawFd, resample_fd: RawFd, gsi: u32) -> Result<(), VmmError>;
    fn unregister_irqfd(&self, fd: RawFd, gsi: u32) -> Result<(), VmmError>;
}

#[cfg(target_arch = "x86_64")]
impl VfioIrqBackend for crate::hypervisor::kvm::KvmGsiRouter {
    fn allocate_msi_gsi(&self, msg: MsiMessage) -> Result<u32, VmmError> {
        crate::hypervisor::kvm::KvmGsiRouter::allocate_msi_gsi(self, msg)
    }

    fn update_msi_gsi(&self, gsi: u32, msg: MsiMessage) -> Result<(), VmmError> {
        crate::hypervisor::kvm::KvmGsiRouter::update_msi_gsi(self, gsi, msg)
    }

    fn free_msi_gsi(&self, gsi: u32) -> Result<(), VmmError> {
        crate::hypervisor::kvm::KvmGsiRouter::free_msi_gsi(self, gsi)
    }

    fn register_irqfd(&self, fd: RawFd, gsi: u32) -> Result<(), VmmError> {
        crate::hypervisor::kvm::KvmGsiRouter::register_irqfd(self, fd, gsi)
    }

    fn register_irqfd_resample(&self, fd: RawFd, resample_fd: RawFd, gsi: u32) -> Result<(), VmmError> {
        crate::hypervisor::kvm::KvmGsiRouter::register_irqfd_resample(self, fd, resample_fd, gsi)
    }

    fn unregister_irqfd(&self, fd: RawFd, gsi: u32) -> Result<(), VmmError> {
        crate::hypervisor::kvm::KvmGsiRouter::unregister_irqfd(self, fd, gsi)
    }
}

/// Low-level `VFIO_DEVICE_SET_IRQS` ioctl abstraction for unit tests.
pub(crate) trait VfioIrqOps: Send + Sync {
    fn set_irqs_none(&self, index: u32, action: u32) -> io::Result<()>;
    fn set_irqs_eventfds(&self, index: u32, start: u32, action: u32, fds: &[RawFd]) -> io::Result<()>;
}

/// Live `VFIO_DEVICE_SET_IRQS` implementation on a VFIO cdev descriptor.
pub(crate) struct SysVfioIrqOps {
    dev_fd: RawFd,
}

impl SysVfioIrqOps {
    pub const fn new(dev_fd: RawFd) -> Self {
        Self { dev_fd }
    }
}

impl VfioIrqOps for SysVfioIrqOps {
    fn set_irqs_none(&self, index: u32, action: u32) -> io::Result<()> {
        let mut req = VfioIrqSetHeader {
            argsz: size_of::<VfioIrqSetHeader>() as u32,
            flags: VFIO_IRQ_SET_DATA_NONE | action,
            index,
            start: 0,
            count: 0,
        };
        // SAFETY: `self.dev_fd` is a live VFIO device cdev and `req` has no trailing payload.
        unsafe { ioctl_mut(self.dev_fd, VFIO_DEVICE_SET_IRQS, &mut req) }
    }

    fn set_irqs_eventfds(&self, index: u32, start: u32, action: u32, fds: &[RawFd]) -> io::Result<()> {
        let hdr_bytes = size_of::<VfioIrqSetHeader>();
        let data_bytes = fds
            .len()
            .checked_mul(size_of::<i32>())
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "vfio irq fd list overflow"))?;
        let total_bytes = hdr_bytes
            .checked_add(data_bytes)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "vfio irq argsz overflow"))?;
        let argsz = u32::try_from(total_bytes)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "vfio irq argsz exceeds u32"))?;

        // `u32` backing guarantees 4-byte alignment for both `VfioIrqSetHeader` and trailing `i32`s.
        let mut buf = vec![0u32; total_bytes.div_ceil(size_of::<u32>())];
        let hdr = VfioIrqSetHeader {
            argsz,
            flags: VFIO_IRQ_SET_DATA_EVENTFD | action,
            index,
            start,
            count: fds.len() as u32,
        };
        let ptr = buf.as_mut_ptr().cast::<u8>();
        // SAFETY: `buf` is at least `hdr_bytes + data_bytes` bytes and 4-byte aligned.
        unsafe {
            std::ptr::copy_nonoverlapping((&raw const hdr).cast::<u8>(), ptr, hdr_bytes);
            if !fds.is_empty() {
                std::ptr::copy_nonoverlapping(fds.as_ptr().cast::<u8>(), ptr.add(hdr_bytes), data_bytes);
            }
            ioctl_ptr(self.dev_fd, VFIO_DEVICE_SET_IRQS, ptr)
        }
    }
}

/// Query `VFIO_DEVICE_GET_IRQ_INFO` for `index` (`INTX`, `MSI`, or `MSIX`).
pub fn query_irq_info(dev_fd: RawFd, index: u32) -> io::Result<VfioIrqInfo> {
    let mut info = VfioIrqInfo { argsz: size_of::<VfioIrqInfo>() as u32, index, ..Default::default() };
    // SAFETY: `dev_fd` is a live VFIO cdev and `info` matches `struct vfio_irq_info`.
    unsafe { ioctl_mut(dev_fd, VFIO_DEVICE_GET_IRQ_INFO, &mut info)? };
    Ok(info)
}

/// Supported interrupt vector counts reported by the host VFIO device.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct VfioIrqCaps {
    pub intx_count: u32,
    pub msi_count: u32,
    pub msix_count: u32,
}

impl VfioIrqCaps {
    pub fn probe(dev_fd: RawFd) -> Self {
        let count = |index| query_irq_info(dev_fd, index).map_or(0, |info| info.count);
        Self {
            intx_count: count(VFIO_PCI_INTX_IRQ_INDEX),
            msi_count: count(VFIO_PCI_MSI_IRQ_INDEX),
            msix_count: count(VFIO_PCI_MSIX_IRQ_INDEX),
        }
    }
}

struct ActiveVector {
    eventfd: OwnedFd,
    gsi: u32,
    msg: MsiMessage,
}

struct ActiveIntx {
    trigger_fd: OwnedFd,
    /// Kept alive so the resample `eventfd` stays open while INTx is armed.
    _resample_fd: OwnedFd,
    gsi: u32,
}

#[derive(Default)]
enum ActiveIrqMode {
    #[default]
    None,
    Intx(ActiveIntx),
    Msi(Vec<Option<ActiveVector>>),
    Msix {
        /// Number of vectors currently allocated in VFIO (`VFIO_PCI_MSIX_IRQ_INDEX`).
        vfio_count: usize,
        vectors: Vec<Option<ActiveVector>>,
    },
}

/// Compact summary of the active VFIO interrupt mode for transition logging.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum IrqModeSummary {
    Disabled,
    Intx,
    Msi(usize),
    Msix(usize),
}

fn active_summary(mode: &ActiveIrqMode) -> IrqModeSummary {
    match mode {
        ActiveIrqMode::None => IrqModeSummary::Disabled,
        ActiveIrqMode::Intx(_) => IrqModeSummary::Intx,
        ActiveIrqMode::Msi(vectors) => {
            IrqModeSummary::Msi(vectors.iter().filter(|slot| slot.is_some()).count())
        }
        ActiveIrqMode::Msix { vectors, .. } => {
            IrqModeSummary::Msix(vectors.iter().filter(|slot| slot.is_some()).count())
        }
    }
}

/// Manages active VFIO -> `eventfd` -> `KVM_IRQFD` interrupt wiring for one PCI device.
pub struct VfioIrqManager {
    devid: u32,
    intx_gsi: u32,
    caps: VfioIrqCaps,
    backend: std::sync::Arc<dyn VfioIrqBackend>,
    ops: Box<dyn VfioIrqOps>,
    mode: Mutex<ActiveIrqMode>,
}

impl VfioIrqManager {
    pub fn new(
        dev_fd: RawFd,
        devid: u32,
        intx_gsi: u32,
        caps: VfioIrqCaps,
        backend: std::sync::Arc<dyn VfioIrqBackend>,
    ) -> Self {
        Self::with_ops(devid, intx_gsi, caps, backend, Box::new(SysVfioIrqOps::new(dev_fd)))
    }

    pub(crate) fn with_ops(
        devid: u32,
        intx_gsi: u32,
        caps: VfioIrqCaps,
        backend: std::sync::Arc<dyn VfioIrqBackend>,
        ops: Box<dyn VfioIrqOps>,
    ) -> Self {
        Self { devid, intx_gsi, caps, backend, ops, mode: Mutex::new(ActiveIrqMode::None) }
    }

    /// Reconcile VFIO + KVM IRQ wiring with the current virtualized PCI state.
    /// Returns `Some((before, after))` when the active interrupt mode or vector count changed.
    pub fn sync(
        &self,
        intx_disabled: bool,
        msi: Option<&VfioMsiCap>,
        msix: Option<&VfioMsixCap>,
    ) -> Result<Option<(IrqModeSummary, IrqModeSummary)>, VmmError> {
        let mut mode = self.mode.lock().unwrap_or_else(|e| e.into_inner());
        let before = active_summary(&mode);
        let res = if let Some(msix_cap) = msix
            && msix_cap.enabled
            && self.caps.msix_count > 0
        {
            self.sync_msix(&mut mode, msix_cap)
        } else if let Some(msi_cap) = msi
            && msi_cap.enabled
            && self.caps.msi_count > 0
        {
            self.sync_msi(&mut mode, msi_cap)
        } else if !intx_disabled && self.caps.intx_count > 0 {
            self.sync_intx(&mut mode)
        } else {
            self.disable_current(&mut mode);
            Ok(())
        };
        res?;
        let after = active_summary(&mode);
        Ok((before != after).then_some((before, after)))
    }

    /// Tear down all active VFIO interrupts, `KVM_IRQFD` registrations, and dynamic MSI GSIs.
    pub fn disable_all(&self) {
        let mut mode = self.mode.lock().unwrap_or_else(|e| e.into_inner());
        self.disable_current(&mut mode);
    }

    fn disable_current(&self, mode: &mut ActiveIrqMode) {
        let prev = std::mem::take(mode);
        match prev {
            ActiveIrqMode::None => {}
            ActiveIrqMode::Intx(intx) => {
                let _ = self.ops.set_irqs_none(VFIO_PCI_INTX_IRQ_INDEX, VFIO_IRQ_SET_ACTION_TRIGGER);
                let _ = self.backend.unregister_irqfd(intx.trigger_fd.as_raw_fd(), intx.gsi);
            }
            ActiveIrqMode::Msi(vectors) => {
                let _ = self.ops.set_irqs_none(VFIO_PCI_MSI_IRQ_INDEX, VFIO_IRQ_SET_ACTION_TRIGGER);
                self.release_vectors(vectors);
            }
            ActiveIrqMode::Msix { vectors, .. } => {
                let _ = self.ops.set_irqs_none(VFIO_PCI_MSIX_IRQ_INDEX, VFIO_IRQ_SET_ACTION_TRIGGER);
                self.release_vectors(vectors);
            }
        }
    }

    fn release_vectors(&self, vectors: Vec<Option<ActiveVector>>) {
        for vec in vectors.into_iter().flatten() {
            let _ = self.backend.unregister_irqfd(vec.eventfd.as_raw_fd(), vec.gsi);
            let _ = self.backend.free_msi_gsi(vec.gsi);
        }
    }

    fn allocate_vector(&self, msg: MsiMessage) -> Result<ActiveVector, VmmError> {
        let eventfd = create_eventfd()?;
        let gsi = self.backend.allocate_msi_gsi(msg)?;
        if let Err(err) = self.backend.register_irqfd(eventfd.as_raw_fd(), gsi) {
            let _ = self.backend.free_msi_gsi(gsi);
            return Err(err);
        }
        Ok(ActiveVector { eventfd, gsi, msg })
    }

    fn sync_intx(&self, mode: &mut ActiveIrqMode) -> Result<(), VmmError> {
        if matches!(mode, ActiveIrqMode::Intx(_)) {
            return Ok(());
        }
        self.disable_current(mode);

        let trigger_fd = create_eventfd()?;
        let resample_fd = create_eventfd()?;
        self.backend.register_irqfd_resample(
            trigger_fd.as_raw_fd(),
            resample_fd.as_raw_fd(),
            self.intx_gsi,
        )?;

        if let Err(err) = self.ops.set_irqs_eventfds(
            VFIO_PCI_INTX_IRQ_INDEX,
            0,
            VFIO_IRQ_SET_ACTION_TRIGGER,
            &[trigger_fd.as_raw_fd()],
        ) {
            let _ = self.backend.unregister_irqfd(trigger_fd.as_raw_fd(), self.intx_gsi);
            return Err(VmmError::from(err));
        }
        if let Err(err) = self.ops.set_irqs_eventfds(
            VFIO_PCI_INTX_IRQ_INDEX,
            0,
            VFIO_IRQ_SET_ACTION_UNMASK,
            &[resample_fd.as_raw_fd()],
        ) {
            let _ = self.ops.set_irqs_none(VFIO_PCI_INTX_IRQ_INDEX, VFIO_IRQ_SET_ACTION_TRIGGER);
            let _ = self.backend.unregister_irqfd(trigger_fd.as_raw_fd(), self.intx_gsi);
            return Err(VmmError::from(err));
        }

        *mode = ActiveIrqMode::Intx(ActiveIntx { trigger_fd, _resample_fd: resample_fd, gsi: self.intx_gsi });
        Ok(())
    }

    fn sync_msi(&self, mode: &mut ActiveIrqMode, cap: &VfioMsiCap) -> Result<(), VmmError> {
        let count = cap.enabled_vectors().min(self.caps.msi_count) as usize;
        if count == 0 {
            self.disable_current(mode);
            return Ok(());
        }

        // Fast path: already in MSI mode with the exact same vector count and mask bitmap;
        // only address/data changed -> update KVM GSI routes in place without touching VFIO.
        if let ActiveIrqMode::Msi(vectors) = mode
            && vectors.len() == count
        {
            let mask_matches = (0..count).all(|i| {
                let want_active = !cap.is_vector_masked(i as u32);
                vectors[i].is_some() == want_active
            });
            if mask_matches {
                for (i, slot) in vectors.iter_mut().enumerate() {
                    if let Some(active) = slot {
                        let msg = MsiMessage::new(self.devid, cap.msg_addr(), cap.vector_data(i as u32));
                        if active.msg != msg {
                            self.backend.update_msi_gsi(active.gsi, msg)?;
                            active.msg = msg;
                        }
                    }
                }
                return Ok(());
            }
        }

        self.disable_current(mode);

        let mut vectors: Vec<Option<ActiveVector>> = Vec::with_capacity(count);
        let mut fds: Vec<RawFd> = Vec::with_capacity(count);
        for i in 0..count {
            if cap.is_vector_masked(i as u32) {
                vectors.push(None);
                fds.push(-1);
            } else {
                let msg = MsiMessage::new(self.devid, cap.msg_addr(), cap.vector_data(i as u32));
                match self.allocate_vector(msg) {
                    Ok(active) => {
                        fds.push(active.eventfd.as_raw_fd());
                        vectors.push(Some(active));
                    }
                    Err(err) => {
                        self.release_vectors(vectors);
                        return Err(err);
                    }
                }
            }
        }

        if let Err(err) =
            self.ops.set_irqs_eventfds(VFIO_PCI_MSI_IRQ_INDEX, 0, VFIO_IRQ_SET_ACTION_TRIGGER, &fds)
        {
            self.release_vectors(vectors);
            return Err(VmmError::from(err));
        }

        *mode = ActiveIrqMode::Msi(vectors);
        Ok(())
    }

    fn sync_msix(&self, mode: &mut ActiveIrqMode, cap: &VfioMsixCap) -> Result<(), VmmError> {
        let total = usize::from(cap.num_vectors).min(self.caps.msix_count as usize);
        if total == 0 {
            self.disable_current(mode);
            return Ok(());
        }

        if !matches!(mode, ActiveIrqMode::Msix { vectors, .. } if vectors.len() == total) {
            self.disable_current(mode);
            *mode = ActiveIrqMode::Msix { vfio_count: 0, vectors: (0..total).map(|_| None).collect() };
        }

        // Compute desired active state per vector (function mask silences all vectors).
        let desired = |idx: usize| -> Option<MsiMessage> {
            if cap.function_masked {
                return None;
            }
            let entry = cap.entries.get(idx)?;
            if entry.is_masked() {
                return None;
            }
            Some(MsiMessage::new(self.devid, entry.addr(), entry.msg_data))
        };

        let ActiveIrqMode::Msix { vfio_count, vectors } = mode else {
            unreachable!();
        };

        let mut needed_vfio_count = 0usize;
        let mut changed_indices = Vec::new();

        for (i, slot) in vectors.iter_mut().enumerate().take(total) {
            match (slot.as_mut(), desired(i)) {
                (Some(active), Some(msg)) => {
                    if active.msg != msg {
                        self.backend.update_msi_gsi(active.gsi, msg)?;
                        active.msg = msg;
                    }
                    needed_vfio_count = i + 1;
                }
                (None, Some(msg)) => {
                    let active = self.allocate_vector(msg)?;
                    *slot = Some(active);
                    changed_indices.push(i);
                    needed_vfio_count = i + 1;
                }
                (Some(_), None) => {
                    changed_indices.push(i);
                }
                (None, None) => {}
            }
        }

        // If every vector is masked (e.g. function-masked), disable VFIO MSI-X cleanly.
        if needed_vfio_count == 0 {
            if *vfio_count > 0 {
                let _ = self.ops.set_irqs_none(VFIO_PCI_MSIX_IRQ_INDEX, VFIO_IRQ_SET_ACTION_TRIGGER);
                *vfio_count = 0;
            }
            for slot in vectors.iter_mut() {
                if let Some(old) = slot.take() {
                    let _ = self.backend.unregister_irqfd(old.eventfd.as_raw_fd(), old.gsi);
                    let _ = self.backend.free_msi_gsi(old.gsi);
                }
            }
            return Ok(());
        }

        // Try incremental single-vector updates when VFIO already covers `needed_vfio_count`,
        // falling back to a full enable/resize pass if VFIO needs more vectors or rejects resize.
        let mut need_full_set = *vfio_count == 0 || needed_vfio_count > *vfio_count;
        if !need_full_set {
            for &i in &changed_indices {
                let fd = match desired(i) {
                    Some(_) => vectors[i].as_ref().map_or(-1, |v| v.eventfd.as_raw_fd()),
                    None => -1,
                };
                if self
                    .ops
                    .set_irqs_eventfds(VFIO_PCI_MSIX_IRQ_INDEX, i as u32, VFIO_IRQ_SET_ACTION_TRIGGER, &[fd])
                    .is_err()
                {
                    need_full_set = true;
                    break;
                }
                if fd < 0
                    && let Some(old) = vectors[i].take()
                {
                    let _ = self.backend.unregister_irqfd(old.eventfd.as_raw_fd(), old.gsi);
                    let _ = self.backend.free_msi_gsi(old.gsi);
                }
            }
        }

        if need_full_set {
            // Release any vectors transitioning to masked before programming the full slice.
            for &i in &changed_indices {
                if desired(i).is_none()
                    && let Some(old) = vectors[i].take()
                {
                    let _ = self.backend.unregister_irqfd(old.eventfd.as_raw_fd(), old.gsi);
                    let _ = self.backend.free_msi_gsi(old.gsi);
                }
            }
            if *vfio_count > 0 {
                let _ = self.ops.set_irqs_none(VFIO_PCI_MSIX_IRQ_INDEX, VFIO_IRQ_SET_ACTION_TRIGGER);
                *vfio_count = 0;
            }
            let fds: Vec<RawFd> = vectors[..needed_vfio_count]
                .iter()
                .map(|slot| slot.as_ref().map_or(-1, |v| v.eventfd.as_raw_fd()))
                .collect();
            self.ops
                .set_irqs_eventfds(VFIO_PCI_MSIX_IRQ_INDEX, 0, VFIO_IRQ_SET_ACTION_TRIGGER, &fds)
                .map_err(VmmError::from)?;
            *vfio_count = needed_vfio_count;
        }

        Ok(())
    }
}

impl Drop for VfioIrqManager {
    fn drop(&mut self) {
        self.disable_all();
    }
}
