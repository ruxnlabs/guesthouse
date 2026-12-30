// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! What a Linux host refuses before it makes a VM, beside what no host takes (`validate.rs`): options whose device
//! it doesn't have, and machines whose guest would never start and couldn't say why.

use super::{DiskController, MachineConfig, SmmMode};
use crate::psci::ExitReason;
use std::fs::File;
use std::io::Read;
use std::path::Path;

const NO_SETTINGS_FOR_SMM: &str = "--smm on needs --vars <vars.fd>: --code holds no firmware settings of its own, \
    and firmware built for SMM doesn't start without them. Firmware built without SMM takes --smm off";
const NO_SETTINGS: &str = "guesthouse-vmm: there is no --vars, and --code holds no firmware settings of its own. \
    Firmware built for SMM, as for Secure Boot, doesn't start without them. Other firmware forgets its settings \
    when the VM ends";

const SETTINGS_MISSING: &str = "there is no --vars, and firmware built for SMM doesn't start without it";

/// Refuses what this host can't do. What may work is only said, on standard error. Returns whether that was
/// that the firmware has no settings.
pub(super) fn check(cfg: &MachineConfig) -> Result<bool, String> {
    if let Some(why) = problem(cfg, cfg!(target_arch = "aarch64")) {
        return Err(why);
    }
    // ARM64 firmware always comes with its settings.
    if cfg!(target_arch = "x86_64")
        && cfg.kernel.is_none()
        && cfg.vars_path.as_os_str().is_empty()
        && !holds_settings(&cfg.code_path)
    {
        if cfg.smm == SmmMode::On {
            return Err(NO_SETTINGS_FOR_SMM.to_string());
        }
        crate::os::write_stderr_line(NO_SETTINGS);
        return Ok(true);
    }
    Ok(false)
}

/// The end of a VM that [`check`] said this of, with the likely cause beside what KVM says of a failure.
#[cfg_attr(not(target_arch = "x86_64"), allow(dead_code))]
pub(super) fn explained(end: ExitReason, settings_missing: bool) -> ExitReason {
    match end {
        ExitReason::Fatal(why) if settings_missing => {
            ExitReason::Fatal(format!("{why} ({SETTINGS_MISSING})"))
        }
        end => end,
    }
}

fn problem(cfg: &MachineConfig, arm64: bool) -> Option<String> {
    let missing = [("--pvg-socket", cfg.pvg_socket.is_some()), ("--pvg-rom", cfg.pvg_rom.is_some())];
    let asked: Vec<&str> = missing.iter().filter(|(_, asked)| *asked).map(|(name, _)| *name).collect();
    if !asked.is_empty() {
        return Some(format!("not there on Linux: {}", asked.join(", ")));
    }
    let boot_disk = cfg.disks.first().map(|disk| disk.effective_controller(cfg.disk_controller));
    // EDK2's driver makes two and gives the disk up if it can't. QEMU's controller has the same with one.
    // A kernel that is given is started without it looking for a disk.
    if cfg.disk_queues == 1 && cfg.kernel.is_none() && boot_disk == Some(DiskController::Nvme) {
        return Some(
            "--disk-queues 1 doesn't go with --code and an NVMe disk: UEFI firmware needs two queues and finds no \
             disk with one. Use --disk-queues 2 or more, or another --disk-controller"
                .to_string(),
        );
    }
    // The kernel is started with the device tree alone, and no firmware is there to hand it the ACPI tables.
    if arm64 && cfg.kernel.is_some() && cfg.code_path.as_os_str().is_empty() && cfg.acpi && cfg.tpm_enabled()
    {
        return Some(
            "a TPM needs --acpi 0 where --kernel starts without --code: the guest has only the device tree then, \
             which doesn't name a TPM that goes with --acpi 1"
                .to_string(),
        );
    }
    None
}

/// Whether this firmware file begins with its settings, as one that is code and settings in one does. One that
/// can't be read is refused elsewhere, by what is wrong with it.
fn holds_settings(code: &Path) -> bool {
    /// The kind of volume that settings are in, which is after sixteen zeros, and what marks a volume.
    const KIND: [u8; 16] =
        [0x8d, 0x2b, 0xf1, 0xff, 0x96, 0x76, 0x8b, 0x4c, 0xa9, 0x85, 0x27, 0x47, 0x07, 0x5b, 0x4f, 0x50];
    const KIND_AT: usize = 16;
    const MARK: &[u8] = b"_FVH";
    const MARK_AT: usize = 40;
    let mut start = [0; MARK_AT + MARK.len()];
    // A pipe would keep whoever opens it.
    if !code.symlink_metadata().is_ok_and(|found| found.is_file()) {
        return true;
    }
    let read = crate::os::open_nofollow(std::fs::OpenOptions::new().read(true), code)
        .and_then(|mut file: File| file.read_exact(&mut start));
    read.is_err() || (start[KIND_AT..].starts_with(&KIND) && start[MARK_AT..] == *MARK)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::machine::{DiskSpec, Machine};
    use std::path::PathBuf;

    fn with_firmware() -> MachineConfig {
        MachineConfig {
            code_path: "/fw/code.fd".into(),
            vars_path: "/vm/vars.fd".into(),
            ..Default::default()
        }
    }

    fn said(cfg: &MachineConfig, arm64: bool) -> String {
        problem(cfg, arm64).unwrap_or_default()
    }

    #[test]
    fn a_device_that_a_linux_host_does_not_have_is_refused_by_name() {
        let cfg = with_firmware();
        assert_eq!(said(&cfg, false), "");
        // Where the gh-bus goes is no such device.
        assert_eq!(said(&MachineConfig { pvg_slot: 7, ..cfg.clone() }, false), "");
        let pvg = MachineConfig {
            pvg_socket: Some("/run/pvg.sock".into()),
            pvg_rom: Some("/fw/pvg.rom".into()),
            ..cfg.clone()
        };
        for arm64 in [false, true] {
            assert_eq!(said(&pvg, arm64), "not there on Linux: --pvg-socket, --pvg-rom");
        }
        let camera = MachineConfig { camera_sock: Some("/run/camera.sock".into()), ..cfg };
        for arm64 in [false, true] {
            assert_eq!(said(&camera, arm64), "");
        }
    }

    #[test]
    fn firmware_is_not_left_alone_with_an_nvme_disk_it_can_not_start_from() {
        let disk = || vec![DiskSpec::from_path("/vm/disk.raw".into())];
        let nvme = MachineConfig {
            disks: disk(),
            disk_controller: DiskController::Nvme,
            disk_queues: 1,
            ..with_firmware()
        };
        for arm64 in [false, true] {
            assert!(said(&nvme, arm64).contains("--disk-queues 2 or more"));
        }
        for fine in [
            MachineConfig { disk_queues: 2, ..nvme.clone() },
            MachineConfig { disk_controller: DiskController::Virtio, ..nvme.clone() },
            MachineConfig { disks: Vec::new(), ..nvme.clone() },
            MachineConfig { kernel: Some("/bzImage".into()), ..nvme.clone() },
            MachineConfig { code_path: PathBuf::new(), kernel: Some("/bzImage".into()), ..nvme },
        ] {
            assert_eq!(said(&fine, false), "");
        }
    }

    #[test]
    fn an_arm64_kernel_without_firmware_is_not_given_a_tpm_it_can_not_find() {
        let direct = MachineConfig {
            kernel: Some("/Image".into()),
            acpi: true,
            tpm_builtin: true,
            ..Default::default()
        };
        assert!(said(&direct, true).contains("--acpi 0"));
        assert_eq!(said(&direct, false), "");
        assert_eq!(said(&MachineConfig { acpi: false, ..direct.clone() }, true), "");
        assert_eq!(said(&MachineConfig { tpm_builtin: false, ..direct.clone() }, true), "");
        assert_eq!(said(&MachineConfig { kernel: direct.kernel, ..with_firmware() }, true), "");
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn firmware_built_for_smm_is_not_started_without_settings() {
        let dir = tempfile::tempdir().unwrap();
        let write = |name: &str, kind: &[u8]| {
            let mut volume = vec![0; 4096];
            volume[16..16 + kind.len()].copy_from_slice(kind);
            volume[40..44].copy_from_slice(b"_FVH");
            let path = dir.path().join(name);
            std::fs::write(&path, volume).unwrap();
            path
        };
        let settings = b"\x8d\x2b\xf1\xff\x96\x76\x8b\x4c\xa9\x85\x27\x47\x07\x5b\x4f\x50";
        let both = write("OVMF.fd", settings);
        let code = write("OVMF_CODE.fd", b"another kind of.");
        let start = |code_path: &Path, vars: &str, smm| {
            check(&MachineConfig {
                guest: crate::machine::GuestOs::Windows,
                code_path: code_path.to_owned(),
                vars_path: vars.into(),
                smm,
                ..Default::default()
            })
        };
        assert!(start(&code, "", SmmMode::On).unwrap_err().contains("--vars"));
        // Whether this firmware is one of those can't be seen in it, and without SMM it starts.
        assert_eq!(start(&code, "", SmmMode::Auto), Ok(true));
        assert_eq!(start(&code, "", SmmMode::Off), Ok(true));
        assert_eq!(start(&code, "/vm/vars.fd", SmmMode::On), Ok(false));
        assert_eq!(start(&both, "", SmmMode::On), Ok(false));
        assert_eq!(start(&dir.path().join("missing.fd"), "", SmmMode::On), Ok(false));
    }

    #[test]
    fn a_vm_that_fails_without_firmware_settings_ends_by_saying_so() {
        let failed = || ExitReason::Fatal("vCPU 0 KVM_EXIT_INTERNAL_ERROR".into());
        let ExitReason::Fatal(why) = explained(failed(), true) else { panic!("another end") };
        assert!(why.starts_with("vCPU 0 KVM_EXIT_INTERNAL_ERROR (") && why.contains("--vars"), "{why}");
        assert_eq!(explained(failed(), false), failed());
        assert_eq!(explained(ExitReason::PowerOff, true), ExitReason::PowerOff);
    }

    #[test]
    fn a_machine_is_checked_before_it_is_made() {
        let cfg =
            MachineConfig { pvg_socket: Some("/run/pvg.sock".into()), pvg_hostmem_mb: 0, ..with_firmware() };
        assert!(Machine::run(cfg).unwrap_err().contains("not there on Linux"));
    }
}
