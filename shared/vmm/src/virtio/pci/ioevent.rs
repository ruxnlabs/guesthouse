// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Optional kernel `ioeventfd` doorbell bindings for [`super::VirtioPciDevice`] BAR 4 notify writes.
//!
//! Registrations are active only while BAR 4 is mapped and the VirtIO device is activated
//! (`DRIVER_OK` until `STATUS = 0` or PCI reset). If the hypervisor lacks `ioeventfd` support
//! or a registration fails, partial entries are rolled back and userspace MMIO traps remain
//! active as a fallback.

use std::sync::{Arc, Mutex};

use super::{BAR4_ISR_OFF, BAR4_NOTIFY_OFF, NOTIFY_OFF_MULTIPLIER, VirtioDevice};
use crate::error::VmmError;
use crate::os::RawObject;
use crate::traits::{IoeventAddr, IoeventDataMatch, IoeventRegistry};

#[derive(Default)]
struct NotifyIoeventState {
    bar4_ipa: Option<u64>,
    active: bool,
    registered: Vec<(u64, RawObject)>,
}

/// Tracks active BAR 4 VirtIO notify `ioeventfd` registrations across BAR moves, resets,
/// re-activations, and teardown. Leaf lock: never acquires PCI or VirtIO lifecycle locks.
pub(super) struct NotifyIoeventBinding {
    ioevent: Option<Arc<dyn IoeventRegistry>>,
    state: Mutex<NotifyIoeventState>,
}

impl NotifyIoeventBinding {
    pub(super) fn new(ioevent: Option<Arc<dyn IoeventRegistry>>) -> Self {
        Self { ioevent, state: Mutex::default() }
    }

    pub(super) fn set_registry(&mut self, ioevent: Arc<dyn IoeventRegistry>) {
        if self.unbind_all() {
            self.ioevent = Some(ioevent);
        }
    }

    pub(super) fn on_bar4_mapped(&self, ipa: u64, backend: &dyn VirtioDevice) -> bool {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.bar4_ipa == Some(ipa) && (!st.active || !st.registered.is_empty()) {
            return true;
        }
        if !self.unbind_locked(&mut st) {
            // Keep the old registration tracked so the next transition retries removal.
            st.bar4_ipa = None;
            return true;
        }
        st.bar4_ipa = Some(ipa);
        if st.active {
            self.bind_locked(&mut st, ipa, backend);
        }
        true
    }

    pub(super) fn on_bar4_unmapped(&self, old_ipa: u64) -> bool {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.bar4_ipa == Some(old_ipa) {
            st.bar4_ipa = None;
        }
        self.unbind_locked(&mut st)
    }

    pub(super) fn activate(&self, backend: &dyn VirtioDevice) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.active = true;
        let Some(ipa) = st.bar4_ipa else { return };
        if !self.unbind_locked(&mut st) {
            return;
        }
        self.bind_locked(&mut st, ipa, backend);
    }

    pub(super) fn deactivate(&self) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.active = false;
        let _ = self.unbind_locked(&mut st);
    }

    pub(super) fn unbind_all(&self) -> bool {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.bar4_ipa = None;
        st.active = false;
        self.unbind_locked(&mut st)
    }

    fn bind_locked(&self, st: &mut NotifyIoeventState, ipa: u64, backend: &dyn VirtioDevice) {
        let Some(ref ioevent) = self.ioevent else { return };
        for q in 0..backend.num_queues() {
            let Some(fd) = backend.queue_ioevent_fd(q) else { continue };
            let offset = BAR4_NOTIFY_OFF + u64::from(q) * u64::from(NOTIFY_OFF_MULTIPLIER);
            if offset >= BAR4_ISR_OFF {
                eprintln!(
                    "guesthouse-vmm: virtio queue {q} notify offset {offset:#x} exceeds notify window; falling back to MMIO traps"
                );
                let _ = self.unbind_locked(st);
                return;
            }
            let Some(db_ipa) = ipa.checked_add(offset) else {
                eprintln!(
                    "guesthouse-vmm: virtio queue {q} notify IPA overflow at {ipa:#x} + {offset:#x}; falling back to MMIO traps"
                );
                let _ = self.unbind_locked(st);
                return;
            };
            match ioevent.register_ioevent(fd, IoeventAddr::Mmio(db_ipa), IoeventDataMatch::Any) {
                Ok(()) => st.registered.push((db_ipa, fd)),
                Err(VmmError::Unsupported(_)) => {
                    let _ = self.unbind_locked(st);
                    return;
                }
                Err(err) => {
                    eprintln!(
                        "guesthouse-vmm: virtio ioeventfd registration for queue {q} at {db_ipa:#x} failed ({err}); falling back to MMIO traps"
                    );
                    let _ = self.unbind_locked(st);
                    return;
                }
            }
        }
    }

    fn unbind_locked(&self, st: &mut NotifyIoeventState) -> bool {
        if let Some(ref ioevent) = self.ioevent {
            st.registered.retain(|&(addr, fd)| {
                if let Err(err) =
                    ioevent.unregister_ioevent(fd, IoeventAddr::Mmio(addr), IoeventDataMatch::Any)
                {
                    eprintln!("guesthouse-vmm: virtio ioeventfd removal at {addr:#x} failed: {err}");
                    return true;
                }
                false
            });
        }
        st.registered.is_empty()
    }
}

impl Drop for NotifyIoeventBinding {
    fn drop(&mut self) {
        self.unbind_all();
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;
    use crate::gic::FakeIrqSink;
    use crate::layout::{PCIE_MMIO64_BASE, RAM_BASE, host_page_size};
    use crate::mem::GuestMemory;
    use crate::pci::bus::{PCI_COMMAND_MEMORY, PciBdf, PciBus};
    use crate::pci::ecam::PciEcamDevice;
    use crate::traits::{FakeIoeventEntry, FakeIoeventRegistry, NoopIoeventRegistry};
    use crate::virtio::VIRTIO_COMMON_FEATURES;
    use crate::virtio::pci::{VirtioActivateContext, VirtioPciDevice};

    struct DoorbellVirtioBackend {
        fds: Vec<Option<RawObject>>,
        notifies: AtomicUsize,
    }

    impl DoorbellVirtioBackend {
        fn new(fds: Vec<Option<RawObject>>) -> Self {
            Self { fds, notifies: AtomicUsize::new(0) }
        }
    }

    impl VirtioDevice for DoorbellVirtioBackend {
        fn device_id(&self) -> u16 {
            1
        }
        fn pci_class(&self) -> u32 {
            0x02_00_00
        }
        fn device_features(&self) -> u64 {
            VIRTIO_COMMON_FEATURES
        }
        fn num_queues(&self) -> u16 {
            self.fds.len() as u16
        }
        fn queue_max_size(&self, _q: u16) -> u16 {
            16
        }
        fn read_config(&self, _offset: u64, data: &mut [u8]) {
            data.fill(0);
        }
        fn activate(&self, _ctx: VirtioActivateContext) {}
        fn notify_queue(&self, _queue_idx: u16) {
            self.notifies.fetch_add(1, Ordering::Relaxed);
        }
        fn reset(&self) {}
        fn queue_ioevent_fd(&self, queue: u16) -> Option<RawObject> {
            self.fds.get(usize::from(queue)).copied().flatten()
        }
    }

    #[cfg(unix)]
    fn raw_obj(n: i32) -> RawObject {
        n
    }

    #[cfg(windows)]
    fn raw_obj(n: i32) -> RawObject {
        n as RawObject
    }

    fn activate_driver(mmio64: &dyn crate::traits::MmioDevice, bar4_rel: u64) {
        mmio64.write(bar4_rel + 0x08, 4, 1);
        mmio64.write(bar4_rel + 0x0c, 4, 1); // VIRTIO_F_VERSION_1
        mmio64.write(bar4_rel + 0x14, 1, 0x0f); // DRIVER_OK
    }

    #[test]
    fn virtio_ioevent_tracks_activate_reset_relocation_unmap_and_drop() {
        let reg = Arc::new(FakeIoeventRegistry::new());
        let mem = Arc::new(GuestMemory::new_shm(RAM_BASE, 2 * host_page_size()).unwrap());
        let backend = Arc::new(DoorbellVirtioBackend::new(vec![None, Some(raw_obj(41))]));
        let bdf = PciBdf::new(0, 1, 0);
        let dev = Arc::new(
            VirtioPciDevice::new(bdf, backend, mem, Arc::new(FakeIrqSink::new())).with_ioevent(reg.clone()),
        );

        let bus = Arc::new(PciBus::new());
        bus.add_device(dev).unwrap();
        let ecam = bus.ecam_device();
        let mmio64 = bus.mmio64_device();

        let cmd_off = PciEcamDevice::encode_offset(bdf, 0x04);
        let bar4_lo = PciEcamDevice::encode_offset(bdf, 0x20);
        let bar4_hi = PciEcamDevice::encode_offset(bdf, 0x24);

        let base_a = PCIE_MMIO64_BASE + 0x0010_0000;
        let base_b = PCIE_MMIO64_BASE + 0x0020_0000;
        ecam.write(bar4_lo, 4, base_a & 0xffff_ffff);
        ecam.write(bar4_hi, 4, base_a >> 32);
        ecam.write(cmd_off, 2, u64::from(PCI_COMMAND_MEMORY));

        // Mapping BAR 4 before DRIVER_OK must not register doorbells prematurely.
        assert!(reg.entries().is_empty());

        // Activating registers queue 1 doorbell at BAR4 + 0x1004.
        activate_driver(mmio64.as_ref(), base_a - PCIE_MMIO64_BASE);
        assert_eq!(
            reg.entries(),
            vec![FakeIoeventEntry {
                fd: raw_obj(41),
                addr: IoeventAddr::Mmio(base_a + BAR4_NOTIFY_OFF + u64::from(NOTIFY_OFF_MULTIPLIER)),
                datamatch: IoeventDataMatch::Any,
            }]
        );

        // Live BAR 4 relocation while active moves the registration cleanly.
        ecam.write(bar4_lo, 4, base_b & 0xffff_ffff);
        assert_eq!(
            reg.entries(),
            vec![FakeIoeventEntry {
                fd: raw_obj(41),
                addr: IoeventAddr::Mmio(base_b + BAR4_NOTIFY_OFF + u64::from(NOTIFY_OFF_MULTIPLIER)),
                datamatch: IoeventDataMatch::Any,
            }]
        );

        // STATUS = 0 resets and unregisters, then re-activating (driver switch) re-registers.
        mmio64.write((base_b - PCIE_MMIO64_BASE) + 0x14, 1, 0);
        assert!(reg.entries().is_empty());
        activate_driver(mmio64.as_ref(), base_b - PCIE_MMIO64_BASE);
        assert_eq!(
            reg.entries(),
            vec![FakeIoeventEntry {
                fd: raw_obj(41),
                addr: IoeventAddr::Mmio(base_b + BAR4_NOTIFY_OFF + u64::from(NOTIFY_OFF_MULTIPLIER)),
                datamatch: IoeventDataMatch::Any,
            }]
        );

        // Disabling memory decoding unregisters; re-enabling while active re-registers.
        ecam.write(cmd_off, 2, 0);
        assert!(reg.entries().is_empty());
        ecam.write(cmd_off, 2, u64::from(PCI_COMMAND_MEMORY));
        assert_eq!(reg.entries().len(), 1);

        // Dropping the bus/device without explicit reset still cleans up.
        drop(ecam);
        drop(mmio64);
        drop(bus);
        assert!(reg.entries().is_empty());
    }

    #[test]
    fn virtio_ioevent_rolls_back_partial_failure_and_keeps_mmio_fallback() {
        struct FailSecondRegistry {
            inner: FakeIoeventRegistry,
            calls: AtomicUsize,
        }
        impl IoeventRegistry for FailSecondRegistry {
            fn register_ioevent(
                &self,
                fd: RawObject,
                addr: IoeventAddr,
                datamatch: IoeventDataMatch,
            ) -> Result<(), VmmError> {
                if self.calls.fetch_add(1, Ordering::SeqCst) == 1 {
                    return Err(VmmError::NoResources);
                }
                self.inner.register_ioevent(fd, addr, datamatch)
            }
            fn unregister_ioevent(
                &self,
                fd: RawObject,
                addr: IoeventAddr,
                datamatch: IoeventDataMatch,
            ) -> Result<(), VmmError> {
                self.inner.unregister_ioevent(fd, addr, datamatch)
            }
        }

        let reg =
            Arc::new(FailSecondRegistry { inner: FakeIoeventRegistry::new(), calls: AtomicUsize::new(0) });
        let mem = Arc::new(GuestMemory::new_shm(RAM_BASE, 2 * host_page_size()).unwrap());
        let backend = Arc::new(DoorbellVirtioBackend::new(vec![Some(raw_obj(10)), Some(raw_obj(11))]));
        let bdf = PciBdf::new(0, 2, 0);
        let dev = Arc::new(
            VirtioPciDevice::new(bdf, backend.clone(), mem.clone(), Arc::new(FakeIrqSink::new()))
                .with_ioevent(reg.clone()),
        );
        let bus = Arc::new(PciBus::new());
        bus.add_device(dev).unwrap();
        bus.ecam_device().write(PciEcamDevice::encode_offset(bdf, 0x04), 2, u64::from(PCI_COMMAND_MEMORY));
        let bar4_rel = bus.mapped_bar_ipa(bdf, 4).unwrap() - PCIE_MMIO64_BASE;
        let mmio64 = bus.mmio64_device();

        activate_driver(mmio64.as_ref(), bar4_rel);
        assert!(reg.inner.entries().is_empty(), "partial ioevent registration must roll back");

        // MMIO fallback still delivers queue notifications.
        mmio64.write(bar4_rel + BAR4_NOTIFY_OFF + u64::from(NOTIFY_OFF_MULTIPLIER), 2, 1);
        assert_eq!(backend.notifies.load(Ordering::Relaxed), 1);

        // NoopIoeventRegistry also falls back cleanly.
        let noop_dev = Arc::new(
            VirtioPciDevice::new(bdf, backend.clone(), mem, Arc::new(FakeIrqSink::new()))
                .with_ioevent(Arc::new(NoopIoeventRegistry)),
        );
        let bus2 = Arc::new(PciBus::new());
        bus2.add_device(noop_dev).unwrap();
        bus2.ecam_device().write(PciEcamDevice::encode_offset(bdf, 0x04), 2, u64::from(PCI_COMMAND_MEMORY));
        let rel2 = bus2.mapped_bar_ipa(bdf, 4).unwrap() - PCIE_MMIO64_BASE;
        activate_driver(bus2.mmio64_device().as_ref(), rel2);
        bus2.mmio64_device().write(rel2 + BAR4_NOTIFY_OFF + u64::from(NOTIFY_OFF_MULTIPLIER), 2, 1);
        assert_eq!(backend.notifies.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn failed_virtio_ioevent_removal_blocks_stale_rebind_and_retries_on_drop() {
        struct FlakyUnreg {
            inner: FakeIoeventRegistry,
            attempts: AtomicUsize,
        }
        impl IoeventRegistry for FlakyUnreg {
            fn register_ioevent(
                &self,
                fd: RawObject,
                addr: IoeventAddr,
                datamatch: IoeventDataMatch,
            ) -> Result<(), VmmError> {
                self.inner.register_ioevent(fd, addr, datamatch)
            }
            fn unregister_ioevent(
                &self,
                fd: RawObject,
                addr: IoeventAddr,
                datamatch: IoeventDataMatch,
            ) -> Result<(), VmmError> {
                if self.attempts.fetch_add(1, Ordering::SeqCst) < 2 {
                    return Err(VmmError::Busy);
                }
                self.inner.unregister_ioevent(fd, addr, datamatch)
            }
        }

        let reg = Arc::new(FlakyUnreg { inner: FakeIoeventRegistry::new(), attempts: AtomicUsize::new(0) });
        let backend = DoorbellVirtioBackend::new(vec![None, Some(raw_obj(51))]);
        let binding = NotifyIoeventBinding::new(Some(reg.clone()));
        let base_a = 0x10_0000_0000;
        let base_b = 0x20_0000_0000;
        assert!(binding.on_bar4_mapped(base_a, &backend));
        binding.activate(&backend);
        assert_eq!(reg.inner.entries().len(), 1);

        // First unmap fails -> reports false and retains the stale entry.
        assert!(!binding.on_bar4_unmapped(base_a));
        assert_eq!(reg.inner.entries().len(), 1);

        // Relocation retries removal (fails a second time) and refuses to double-register at base_b.
        assert!(binding.on_bar4_mapped(base_b, &backend));
        assert_eq!(reg.inner.entries().len(), 1);
        assert_eq!(
            reg.inner.entries()[0].addr,
            IoeventAddr::Mmio(base_a + BAR4_NOTIFY_OFF + u64::from(NOTIFY_OFF_MULTIPLIER))
        );

        // Drop retries removal a third time and succeeds.
        drop(binding);
        assert_eq!(reg.attempts.load(Ordering::SeqCst), 3);
        assert!(reg.inner.entries().is_empty());
    }
}
