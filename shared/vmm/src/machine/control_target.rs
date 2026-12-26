// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Runtime `VmControlTarget` implementation and async-signal-safe `SIGTERM`/`SIGINT` watcher
//! for `guesthouse-vmm`.

use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::Path;
use std::sync::atomic::{AtomicI32, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use crate::devices::{AcpiGed, Ged};
use crate::firmware::PFlashNvram;
use crate::hypervisor::hvf::VcpuManager;
use crate::machine::disks::pause::flush_disks;
use crate::machine::input::MachineInputRouter;
use crate::mem::GuestMemory;
use crate::pci::{AhciPci, GuesthouseBusPci, NvmePci, PvgFwdPci, XhciPci};
use crate::psci::ExitReason;
use crate::sandbox::SandboxReport;
use crate::storage::patience::{Aside, PAUSE_PATIENCE};
use crate::traits::{
    AccelStats, BlockStats, DiscError, PowerState, VmControlTarget, VmStatus, VmmGamepadState, VmmInputEvent,
};
use crate::virtio::VirtioBlkDevice;

static SIGNAL_PIPE_WR: AtomicI32 = AtomicI32::new(-1);

/// Sent through the pipe in place of a signal's number when the watcher is no longer needed. No signal has it.
const NO_SIGNAL: u8 = 0;

extern "C" fn handle_termination_signal(sig: libc::c_int) {
    let fd = SIGNAL_PIPE_WR.load(Ordering::Relaxed);
    if fd >= 0 {
        // Those this is installed for are far below 256.
        let byte = sig as u8;
        // SAFETY: `write(2)` is async-signal-safe and `fd` is non-blocking.
        unsafe {
            libc::write(fd, (&raw const byte).cast(), 1);
        }
    }
}

pub(super) struct MachineControlTarget {
    pub(super) vcpus: Arc<VcpuManager>,
    pub(super) ram: Arc<GuestMemory>,
    pub(super) ged: Arc<Ged>,
    pub(super) acpi_ged: Option<Arc<AcpiGed>>,
    pub(super) pflash1: Arc<PFlashNvram>,
    pub(super) nvme_primary: Option<Arc<NvmePci>>,
    pub(super) nvme_extras: Vec<Arc<NvmePci>>,
    pub(super) blk_devices: Vec<Arc<VirtioBlkDevice>>,
    pub(super) ahci: Option<Arc<AhciPci>>,
    pub(super) xhci: Option<Arc<XhciPci>>,
    pub(super) usb_helper: Option<Arc<guesthouse_bus_host::UsbHelperClient>>,
    pub(super) pvg_fwd: Option<Arc<PvgFwdPci>>,
    pub(super) guesthouse_bus: Option<Arc<GuesthouseBusPci>>,
    pub(super) input: MachineInputRouter,
    pub(super) mixer: Mutex<(u8, bool)>,
    pub(super) sandbox_report: Arc<OnceLock<SandboxReport>>,
}

// NVRAM can live on the same unresponsive host disk as a guest image. Start its
// sync alongside the disk flushes and give them a single pause budget.
fn flush_for_pause(
    patience: Duration,
    disks: impl FnOnce(Duration) -> Vec<String>,
    nvram: impl FnOnce() -> std::io::Result<()> + Send + 'static,
) -> Vec<String> {
    let start = Instant::now();
    let sync = Aside::default();
    let result = Arc::new(OnceLock::new());
    let answer = Arc::clone(&result);
    sync.run("pause-nvram", Duration::ZERO, move || {
        let _ = answer.set(nvram());
    });
    let mut errors = disks(patience.saturating_sub(start.elapsed()));
    sync.wait(patience.saturating_sub(start.elapsed()));
    match result.get() {
        Some(Ok(())) => {}
        Some(Err(e)) => errors.push(format!("flush NVRAM failed: {e}")),
        None => errors.push("flush NVRAM failed: the disk has not answered".into()),
    }
    errors
}

impl VmControlTarget for MachineControlTarget {
    fn status(&self) -> VmStatus {
        self.vcpus.status()
    }

    fn guest_ram_resident_bytes(&self) -> Option<u64> {
        self.ram.resident_bytes()
    }

    fn stop(&self) -> Result<(), String> {
        // 1. Synchronously pause all vCPUs.
        self.vcpus.stop()?;
        // 2. Flush all block devices and persistent UEFI NVRAM.
        let nvme = self.nvme_primary.iter().chain(&self.nvme_extras);
        let stick = self.xhci.as_ref().and_then(|x| x.stick.as_ref());
        let nvram = Arc::clone(&self.pflash1);
        let errors = flush_for_pause(
            PAUSE_PATIENCE,
            |patience| flush_disks(patience, nvme, &self.blk_devices, &[], stick, None, &|| None),
            move || nvram.sync(),
        );
        // 3. Notify Guesthouse-Bus and pvg-fwd that the VM is paused.
        if let Some(ref kb) = self.guesthouse_bus {
            kb.vm_state_change(false);
        }
        if let Some(ref pvg) = self.pvg_fwd {
            pvg.vm_state_change(false);
        }
        if !errors.is_empty() {
            return Err(format!("VM remains paused: {}", errors.join(", ")));
        }
        Ok(())
    }

    fn cont(&self) -> Result<(), String> {
        // Resync pvg-fwd and Guesthouse-Bus clocks strictly AFTER `vtimer_offset` is advanced for the paused
        // interval, and strictly BEFORE any vCPU runs and can compare them with its own.
        self.vcpus.cont_with(|| {
            if let Some(ref pvg) = self.pvg_fwd {
                pvg.vm_state_change(true);
            }
            if let Some(ref kb) = self.guesthouse_bus {
                kb.vm_state_change(true);
            }
        })
    }

    fn powerdown(&self) -> Result<(), String> {
        if let Some(ref ag) = self.acpi_ged {
            ag.trigger_powerdown();
        }
        self.ged.trigger_powerdown();
        Ok(())
    }

    fn reset(&self) -> Result<(), String> {
        self.vcpus.request_shutdown(ExitReason::Reset);
        Ok(())
    }

    fn quit(&self) {
        self.vcpus.request_shutdown(ExitReason::Quit);
    }

    fn send_key(&self, qcode: &str) -> Result<(), String> {
        self.input.send_key(qcode)
    }

    fn send_input(&self, events: &[VmmInputEvent]) -> Result<(), String> {
        self.input.send_input(events)
    }

    fn send_gamepad(&self, state: VmmGamepadState) -> Result<(), String> {
        let Some(ref xhci) = self.xhci else {
            return Err("xHCI controller is not attached".to_string());
        };
        xhci.update_gamepad(state)
    }

    fn block_stats(&self) -> BlockStats {
        let mut wr = 0u64;
        let mut rd = 0u64;
        if let Some(ref nvme) = self.nvme_primary {
            wr = nvme.wr_bytes();
            rd = nvme.rd_bytes();
        } else if let Some(primary) = self.blk_devices.first() {
            wr = primary.wr_bytes();
            rd = primary.rd_bytes();
        }
        let cd_rd = self
            .xhci
            .as_ref()
            .filter(|x| x.has_cdrom())
            .map(|x| x.cd_rd_bytes())
            .or_else(|| self.ahci.as_ref().map(|a| a.cd_rd_bytes()))
            .unwrap_or(0);
        BlockStats { hd_wr_bytes: wr, hd_rd_bytes: rd, cd_rd_bytes: cd_rd }
    }

    fn change_disc(&self, path: Option<&str>, force: bool) -> Result<(), String> {
        if let Some(ref xhci) = self.xhci
            && xhci.has_cdrom()
        {
            return xhci.change_disc(path.map(Path::new), force).map_err(|e| e.to_string());
        }
        let Some(ref ahci) = self.ahci else {
            return Err("disc drive is not attached".to_string());
        };
        ahci.change_disc(0, path.map(Path::new), force)
    }

    fn change_disc_fd(&self, fd: OwnedFd, force: bool) -> Result<(), DiscError> {
        if let Some(ref xhci) = self.xhci
            && xhci.has_cdrom()
        {
            return xhci.change_disc_fd(fd, force);
        }
        let Some(ref ahci) = self.ahci else {
            return Err(DiscError::Unsupported("disc drive is not attached".to_string()));
        };
        ahci.change_disc_fd(fd, force)
    }

    fn eject_disc(&self) -> Result<(), String> {
        if let Some(ref xhci) = self.xhci
            && xhci.has_cdrom()
        {
            return xhci.eject_disc(false).map_err(|e| e.to_string());
        }
        let Some(ref ahci) = self.ahci else {
            return Err("disc drive is not attached".to_string());
        };
        ahci.eject_disc(0, false)
    }

    fn usb_list(&self) -> Vec<String> {
        self.xhci.as_ref().map(|x| x.usb_list()).unwrap_or_default()
    }

    fn usb_attach(&self, device_id: &str, vendor_id: u16, product_id: u16) -> Result<(), String> {
        let (Some(xhci), Some(client)) = (self.xhci.as_ref(), self.usb_helper.as_ref()) else {
            return Err("USB passthrough is not enabled on this machine.".to_string());
        };
        xhci.attach_passthrough(client, device_id, vendor_id, product_id).map(|_| ())
    }

    fn usb_detach(&self, device_id: &str) -> Result<(), String> {
        let Some(xhci) = self.xhci.as_ref() else {
            return Err("USB passthrough is not enabled on this machine.".to_string());
        };
        xhci.detach_passthrough(device_id)
    }

    fn audio_mixer(&self, desired: Option<(u8, bool)>) -> Result<(u8, bool), String> {
        if let Some(ref kb) = self.guesthouse_bus
            && let Some(state) = kb.audio_mixer(desired)
        {
            return Ok(state);
        }
        let mut g = self.mixer.lock().unwrap();
        if let Some((lvl, muted)) = desired {
            *g = (lvl, muted);
        }
        Ok(*g)
    }

    fn accel_stats(&self) -> AccelStats {
        self.vcpus.accel_stats()
    }

    fn tso_enabled(&self) -> bool {
        self.vcpus.tso_enabled()
    }

    fn sandbox_status(&self) -> (&'static str, Vec<String>) {
        match self.sandbox_report.get() {
            Some(r) => (r.state, r.reasons.iter().map(|s| (*s).to_string()).collect()),
            None => ("unknown", Vec::new()),
        }
    }

    fn power_state(&self) -> Option<PowerState> {
        self.acpi_ged.as_ref().map(|ag| ag.power_state())
    }

    fn set_power_state(&self, state: PowerState) -> Result<PowerState, String> {
        let Some(ref ag) = self.acpi_ged else {
            return Err("power_state is not supported".to_owned());
        };
        Ok(ag.set_power_state(state))
    }
}

/// Ends the machine for a signal from outside and records the signal in `recorded` so teardown
/// can emit the signal marker as the final stderr line (even if stats or device shutdown logs run
/// after the signal arrives). A signal that arrives once shutdown is already under way changes
/// nothing about why the machine ended.
pub(super) fn end_for_signal(vcpus: &VcpuManager, recorded: &AtomicU8, sig: u8) {
    if !vcpus.psci().is_shutting_down() {
        let _ = recorded.compare_exchange(0, sig, Ordering::AcqRel, Ordering::Acquire);
    }
    vcpus.request_shutdown(ExitReason::Quit);
}

pub(super) fn signal_line(sig: u8) -> String {
    format!("guesthouse-vmm: terminating on signal {sig}")
}

/// Waits for the first SIGTERM or SIGINT. Later ones do nothing as long as this is there.
pub(super) struct SignalWatcher {
    write_fd: OwnedFd,
    thread: Option<thread::JoinHandle<()>>,
}

impl SignalWatcher {
    /// `on_signal` gets the signal's number, on a thread of its own.
    pub(super) fn install(on_signal: impl FnOnce(u8) + Send + 'static) -> Option<Self> {
        let mut fds = [0 as libc::c_int; 2];
        // SAFETY: valid 2-int array.
        if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
            return None;
        }
        // SAFETY: descriptors came from `pipe()`.
        let read_fd = unsafe { OwnedFd::from_raw_fd(fds[0]) };
        let write_fd = unsafe { OwnedFd::from_raw_fd(fds[1]) };
        unsafe {
            let flags = libc::fcntl(write_fd.as_raw_fd(), libc::F_GETFL);
            libc::fcntl(write_fd.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK);
            libc::fcntl(read_fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC);
            libc::fcntl(write_fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC);
        }
        let thread = thread::Builder::new()
            .name("signal-watch".into())
            .spawn(move || {
                let mut byte = [0u8; 1];
                loop {
                    // SAFETY: blocking read of 1 byte on owned read_fd.
                    let n = unsafe { libc::read(read_fd.as_raw_fd(), byte.as_mut_ptr().cast(), 1) };
                    if n < 0 {
                        if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                            continue;
                        }
                        break;
                    }
                    if n > 0 && byte[0] != NO_SIGNAL {
                        on_signal(byte[0]);
                    }
                    break;
                }
            })
            .ok()?;

        // Publish pipe fd and install handlers strictly AFTER thread spawn succeeds so a
        // failed spawn can never leave a closed fd published in `SIGNAL_PIPE_WR`.
        SIGNAL_PIPE_WR.store(write_fd.as_raw_fd(), Ordering::Release);
        // SAFETY: `handle_termination_signal` only calls async-signal-safe `write(2)`.
        unsafe {
            libc::signal(libc::SIGTERM, handle_termination_signal as *const () as libc::sighandler_t);
            libc::signal(libc::SIGINT, handle_termination_signal as *const () as libc::sighandler_t);
        }

        Some(Self { write_fd, thread: Some(thread) })
    }
}

impl Drop for SignalWatcher {
    fn drop(&mut self) {
        SIGNAL_PIPE_WR.store(-1, Ordering::Release);
        unsafe {
            libc::signal(libc::SIGTERM, libc::SIG_DFL);
            libc::signal(libc::SIGINT, libc::SIG_DFL);
        }
        let sentinel = [NO_SIGNAL];
        // SAFETY: non-blocking write to wake the watcher thread.
        let _ = unsafe { libc::write(self.write_fd.as_raw_fd(), sentinel.as_ptr().cast(), 1) };
        if let Some(h) = self.thread.take() {
            let _ = h.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pause_collects_disk_and_nvram_failures() {
        assert_eq!(PAUSE_PATIENCE, Duration::from_secs(20));
        let errors = flush_for_pause(
            PAUSE_PATIENCE,
            |_| vec!["flush NVMe 0 failed".into(), "flush virtio-blk 0 failed".into()],
            || Err(std::io::Error::other("no space left")),
        );
        assert_eq!(
            errors,
            ["flush NVMe 0 failed", "flush virtio-blk 0 failed", "flush NVRAM failed: no space left"]
        );
        assert!(flush_for_pause(PAUSE_PATIENCE, |_| Vec::new(), || Ok(())).is_empty());
    }

    #[test]
    fn a_signal_is_told_by_its_number_and_the_end_of_the_watch_is_none() {
        for sig in [libc::SIGTERM, libc::SIGINT] {
            let (tell, told) = std::sync::mpsc::channel();
            let watcher = SignalWatcher::install(move |sig| tell.send(sig).unwrap()).unwrap();
            // SAFETY: the handler for it has just been installed.
            assert_eq!(unsafe { libc::raise(sig) }, 0);
            assert_eq!(told.recv_timeout(Duration::from_secs(5)), Ok(sig as u8));
            // A second one doesn't end the process while the disks are still being saved.
            // SAFETY: as above.
            assert_eq!(unsafe { libc::raise(sig) }, 0);
            drop(watcher);
        }
        // SIGINT is 2, which is not to be taken for the end of the watch, nor that for a signal.
        let mut watcher = SignalWatcher::install(|sig| panic!("there was no signal, not {sig}")).unwrap();
        let thread = watcher.thread.take().unwrap();
        drop(watcher);
        thread.join().unwrap();
        assert_eq!(signal_line(15), "guesthouse-vmm: terminating on signal 15");
    }

    #[test]
    fn pause_returns_while_nvram_sync_is_still_waiting() {
        let (release, held) = std::sync::mpsc::channel();
        let errors = flush_for_pause(
            Duration::from_millis(20),
            |_| Vec::new(),
            move || {
                held.recv_timeout(Duration::from_secs(2)).unwrap();
                Ok(())
            },
        );
        release.send(()).unwrap();
        assert_eq!(errors, ["flush NVRAM failed: the disk has not answered"]);
    }
}
