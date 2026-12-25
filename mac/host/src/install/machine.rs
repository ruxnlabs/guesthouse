// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! The machine an install makes: its folder and `machine.json`, written before anything is
//! downloaded so the library shows it from the start. The disk and the firmware are the make-disk
//! step's.

use super::plan::Guest;
use crate::create;
use crate::store::MACHINE_FILE;
use std::fs;
use std::path::Path;

/// What a new machine is given unless the person chose otherwise: 8 GB for Windows, whose Setup
/// is slow on less, and what Ubuntu, Debian and Fedora need for a desktop. Processors as
/// `default_cores` says.
pub fn default_sizes(guest: Guest, host_cores: u32) -> (u32, u64, u64) {
    let cores = default_cores(host_cores);
    match guest {
        Guest::Windows => (cores, 8192, 64),
        Guest::GamingLinux => {
            (cores, super::gaming_linux::DEFAULT_RAM_MB, super::gaming_linux::DEFAULT_DISK_GB)
        }
        Guest::Ubuntu | Guest::Debian | Guest::Fedora => (cores, 4096, 32),
    }
}

/// Suggested sizing for the 1-click Gaming Linux appliance: 8 GiB RAM (clamped to half host RAM on
/// smaller Macs, min 4 GiB) and 64 GiB sparse disk for FEX RootFS + DXVK/vkd3d-proton + games.
pub fn gaming_linux_sizes(host_cores: u32, host_memory_mb: u64) -> (u32, u32, u32) {
    let (cores, memory, disk) = default_sizes(Guest::GamingLinux, host_cores);
    (cores.max(2), (host_memory_mb / 2048).clamp(4, memory / 1024) as u32, disk as u32)
}

/// Leave at least half the Mac's RAM for macOS at the suggested size on 8–16 GiB Macs.
/// The UI refuses installation when even 4 GiB would leave less than 2 GiB for macOS.
pub fn windows_sizes(host_cores: u32, host_memory_mb: u64) -> (u32, u32, u32) {
    let (cores, memory, disk) = default_sizes(Guest::Windows, host_cores);
    (cores.max(2), (host_memory_mb / 2048).clamp(4, memory / 1024) as u32, disk as u32)
}

/// Use the desktop defaults for Linux, leaving at least half the memory on small Macs.
/// The same suggestion works for an ARM64 installer supplied by the user.
pub fn linux_sizes(host_cores: u32, host_memory_mb: u64) -> (u32, u32, u32) {
    let (cores, memory, disk) = default_sizes(Guest::Ubuntu, host_cores);
    (cores, (host_memory_mb / 2048).clamp(2, memory / 1024) as u32, disk as u32)
}

/// Half the Mac's processors, an even number as the app's choices are, at least 4 (all of a
/// smaller Mac's) and at most 8: an install on 4 of a big Mac's processors took twice as long
/// as the lab's on 8. The app's `InstallGuest.cores` says the same.
pub fn default_cores(host_cores: u32) -> u32 {
    let half = (host_cores / 2) & !1;
    host_cores.clamp(1, 4).max(half.min(8))
}

/// Makes the machine's folder and file, and returns its id. The name must be free and not empty.
pub fn create_machine(
    machines: &Path,
    name: &str,
    guest: Guest,
    cores: u32,
    memory_mb: u64,
) -> Result<String, String> {
    create_machine_in(machines, name, guest, cores, memory_mb, None)
}

/// New Windows 11 machines default persistent vTPM 2.0 ON whenever `swtpm` is available,
/// while keeping Secure Boot OFF so Windows' test-signed drivers (`testsigning`) keep loading.
pub fn default_tpm_for_guest(guest: Guest, swtpm_available: bool) -> bool {
    guest == Guest::Windows && swtpm_available
}

/// Makes the machine's folder and file, optionally placing its main disk inside `disk_folder`.
pub fn create_machine_in(
    machines: &Path,
    name: &str,
    guest: Guest,
    cores: u32,
    memory_mb: u64,
    disk_folder: Option<&Path>,
) -> Result<String, String> {
    let tpm = default_tpm_for_guest(guest, crate::security::swtpm_available(false));
    create_machine_with_tpm(machines, name, guest, cores, memory_mb, disk_folder, tpm)
}

/// Makes the machine's folder and file with an explicit initial `tpm` setting (leaving Secure
/// Boot OFF and Windows `testsigning` untouched).
pub fn create_machine_with_tpm(
    machines: &Path,
    name: &str,
    guest: Guest,
    cores: u32,
    memory_mb: u64,
    disk_folder: Option<&Path>,
    tpm: bool,
) -> Result<String, String> {
    if let Some(problem) = create::name_problem(machines, None, name) {
        return Err(problem);
    }
    let clean_dir = disk_folder.filter(|p| !p.as_os_str().is_empty());
    if let Some(dir) = clean_dir
        && let Some(problem) = crate::extra_disks::disk_folder_problem(machines, dir)
    {
        return Err(problem);
    }
    let id = create::pick_id(machines, name)?;
    let custom_disk = clean_dir
        .map(|dir| dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf()).join(format!("{id}.img")));
    if let Some(ref target) = custom_disk
        && target.exists()
    {
        return Err(format!("A disk image already exists at {}", target.display()));
    }
    let folder = machines.join(&id);
    fs::create_dir_all(&folder).map_err(|e| format!("Cannot make {}: {e}", folder.display()))?;
    crate::backup::exclude_machine_paths(&folder, None);
    let disk_entry = custom_disk.as_ref().map_or_else(|| "disk.img".to_string(), |p| p.display().to_string());
    let mut settings = serde_json::json!({
        "name": name.trim(),
        "kind": guest.machine_kind(),
        "cores": cores,
        "memory_mb": memory_mb,
        "disk": disk_entry,
        "firmware_code": "code.fd",
        "firmware_vars": "vars.fd",
        "clipboard": true,
    });
    apply_guest_defaults(&mut settings, guest);
    if tpm {
        settings["tpm"] = true.into();
        settings["secure_boot"] = false.into();
    }
    if let Some(dir) = clean_dir {
        let real_dir = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
        settings["disk_folder"] = real_dir.display().to_string().into();
    }
    fs::write(
        folder.join(MACHINE_FILE),
        serde_json::to_string_pretty(&settings).expect("settings are JSON") + "\n",
    )
    .map_err(|e| format!("Cannot write {MACHINE_FILE}: {e}"))?;
    Ok(id)
}

/// Applies guest-profile hardware and boot defaults to a fresh or reset `machine.json` object.
pub(crate) fn apply_guest_defaults(settings: &mut serde_json::Value, guest: Guest) {
    if guest == Guest::GamingLinux {
        settings["tso"] = true.into();
        settings["memory_give_back"] = true.into();
        settings["host_swap_mb"] = super::gaming_linux::DEFAULT_HOST_SWAP_MB.into();
        settings["system_disk_virtio"] = true.into();
        settings["boot_kernel"] = super::gaming_linux::DIRECT_BOOT_KERNEL.into();
        settings["boot_initrd"] = super::gaming_linux::DIRECT_BOOT_INITRD.into();
        settings["boot_command_line"] = super::gaming_linux::DIRECT_BOOT_CMDLINE.into();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store;

    #[test]
    fn a_machine_is_made_with_the_files_it_will_have_and_its_name_is_kept_unique() {
        let root = std::env::temp_dir().join(format!("gh-install-machine-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let machines = root.join("Machines");
        fs::create_dir_all(&machines).unwrap();
        let id = create_machine(&machines, "Windows 11", Guest::Windows, 4, 6144).unwrap();
        assert_eq!(id, "windows-11");
        let listing = store::list(&machines).unwrap();
        let machine = &listing.machines[0];
        assert_eq!((machine.name.as_str(), machine.kind.as_str()), ("Windows 11", "windows"));
        assert!(machine.startable);
        assert!(
            create_machine(&machines, "Windows 11", Guest::Windows, 4, 6144)
                .unwrap_err()
                .contains("already exists")
        );
        assert!(create_machine(&machines, " ", Guest::Ubuntu, 4, 4096).is_err());
        assert_eq!(
            store::find(&machines, &create_machine(&machines, "Ubuntu", Guest::Ubuntu, 2, 4096).unwrap())
                .unwrap()
                .kind,
            "linux"
        );
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn the_sizes_follow_the_design_and_the_macs_processors() {
        assert_eq!(linux_sizes(2, 4096), (2, 2, 32));
        assert_eq!(linux_sizes(8, 8192), (4, 4, 32));
        assert_eq!(linux_sizes(16, 32768), (8, 4, 32));
        assert_eq!(windows_sizes(8, 8192), (4, 4, 64));
        assert_eq!(windows_sizes(10, 16384), (4, 8, 64));
        assert_eq!(windows_sizes(16, 32768), (8, 8, 64));
        assert_eq!(default_sizes(Guest::Windows, 10), (4, 8192, 64));
        assert_eq!(default_cores(12), 6);
        assert_eq!(default_cores(14), 6);
        assert_eq!(default_cores(18), 8, "an M5 Max: eight, not all eighteen");
        assert_eq!(default_cores(32), 8);
        assert_eq!(default_cores(8), 4);
        assert_eq!(default_sizes(Guest::Ubuntu, 2), (2, 4096, 32));
    }

    #[test]
    fn windows_11_defaults_persistent_tpm_on_with_secure_boot_off_when_swtpm_available() {
        assert!(default_tpm_for_guest(Guest::Windows, true));
        assert!(!default_tpm_for_guest(Guest::Windows, false));
        assert!(!default_tpm_for_guest(Guest::Ubuntu, true));
        assert!(!default_tpm_for_guest(Guest::Fedora, true));

        let root = tempfile::tempdir_in("/tmp").unwrap();
        let machines = root.path().join("Machines");
        fs::create_dir_all(&machines).unwrap();

        let id =
            create_machine_with_tpm(&machines, "Windows 11", Guest::Windows, 4, 8192, None, true).unwrap();
        let machine = store::find(&machines, &id).unwrap();
        assert!(machine.tpm, "new Windows 11 VM must enable persistent vTPM 2.0");
        assert!(!machine.secure_boot, "Secure Boot must stay OFF to preserve Windows testsigning");
        assert!(machine.launch.as_ref().unwrap().tpm_state.is_some());
        assert!(machine.launch.as_ref().unwrap().tpm_socket.is_some());
    }
}
