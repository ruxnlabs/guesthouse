// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Duplicating a stopped machine using APFS copy-on-write clones.
//!
//! Disk images and firmware files are cloned (`clonefile` on APFS, falling back to byte copy off
//! APFS), while host-specific settings (shared folders, remote view port, install discs, port
//! forwards) are stripped and the copy gets a MAC address that no other machine has, so it can
//! safely run alongside the original and its other copies.

use crate::create::{self, CODE_FILE, DISK_FILE, VARS_FILE};
use crate::network::{self, NetworkMode};
use crate::snapshots::refuse_unless_stopped;
use crate::store::{self, MACHINE_FILE};
use crate::throwaway::DELETE_WHEN_STOPPED;
use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::io::{self, Read};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;

const DROP_KEYS: &[&str] = &[
    "disk_folder",
    "shared_folder",
    "mac_folders",
    "share_drive",
    "share_quarantine",
    "shared_folder_read_only",
    "shared_folder_virtiofs",
    "shared_folder_virtiofs_cache_ms",
    "shared_folder_virtiofs_write",
    "shared_folder_virtiofs_project",
    "allow_remote_view",
    "remote_port",
    "start_with_pc",
    // Preserve `allow_mcp` so throwaways made for `ruxn-mcp` remain usable, while stripping
    // exec/admin/folder/size-limit opt-ins that must be granted per machine.
    "allow_mcp_exec",
    "allow_mcp_admin",
    "mcp_folders",
    "mcp_cp_max_mib",
    "installer",
    "installer_kernel",
    "installer_initrd",
    "installer_command_line",
    "answer_disc",
    "stick",
    // A duplicate gets its own screen service and control socket.
    "frames",
    "qmp",
    // A key older versions wrote; its file is not copied.
    "option_rom",
];

/// Clones stopped machine `id` into a new machine named `name` and returns its id.
/// When `throwaway_copy` is true, the copy is marked as a throwaway that deletes itself after its
/// run stops. `duplicate_with_options` tells the two apart.
pub fn duplicate(machines: &Path, id: &str, name: &str, throwaway_copy: bool) -> Result<String, String> {
    duplicate_with_options(machines, id, name, throwaway_copy, throwaway_copy)
}

/// Clones stopped machine `id` into a new machine named `name` and returns its id. A `throwaway`
/// copy forgets what each run wrote; with `delete_when_stopped` it is also gone after its first
/// run, which only a throwaway may be.
pub fn duplicate_with_options(
    machines: &Path,
    id: &str,
    name: &str,
    throwaway: bool,
    delete_when_stopped: bool,
) -> Result<String, String> {
    let source = store::find(machines, id)?;
    let effective_throwaway = throwaway || source.throwaway;
    if delete_when_stopped && !effective_throwaway {
        return Err("Only a throwaway copy can delete itself when it stops.".into());
    }
    refuse_unless_stopped(machines, &source)?;
    let launch = source
        .launch
        .as_ref()
        .ok_or_else(|| format!("{} has no firmware files in {MACHINE_FILE}.", source.name))?;
    if let Some(problem) = create::name_problem(machines, None, name) {
        return Err(problem);
    }
    let new_id = create::pick_id(machines, name)?;
    let dest = machines.join(&new_id);
    fs::create_dir_all(machines).map_err(|e| format!("Cannot make {}: {e}", machines.display()))?;
    fs::create_dir(&dest).map_err(|e| format!("Cannot make {}: {e}", dest.display()))?;

    let result = populate_copy(&source, launch, &dest, name.trim(), effective_throwaway, delete_when_stopped);
    if result.is_err() {
        let _ = fs::remove_dir_all(&dest);
    } else {
        crate::backup::exclude_machine_paths(&dest, None);
        clone_pipeline_archives_if_present(machines, &source.id, &new_id);
    }
    result.map(|()| new_id)
}

/// Best-effort APFS CoW copy of any pre-warmed GPU-family-keyed `kosm-pipelines.mtl4archive`
/// files from the source VM into the duplicate's own per-VM folder so clones start with warm
/// Metal 4 pipelines while keeping strict per-VM sandbox isolation.
fn clone_pipeline_archives_if_present(machines: &Path, src_id: &str, dst_id: &str) {
    let Some(support) = machines.parent() else {
        return;
    };
    let kosm_machines = support.join("kosm").join("machines");
    let src_root = kosm_machines.join(src_id);
    let Ok(src_meta) = fs::symlink_metadata(&src_root) else {
        return;
    };
    if !src_meta.file_type().is_dir() {
        return;
    }
    let Ok(entries) = fs::read_dir(&src_root) else {
        return;
    };
    let euid = unsafe { libc::geteuid() };
    let dst_root = kosm_machines.join(dst_id);
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(key) = name.to_str() else {
            continue;
        };
        if key == "metal-cache" || key.starts_with('.') || key.contains('/') {
            continue;
        }
        let key_dir = entry.path();
        if !fs::symlink_metadata(&key_dir).is_ok_and(|m| m.file_type().is_dir()) {
            continue;
        }
        let src_archive = key_dir.join("kosm-pipelines.mtl4archive");
        let Ok(file) = OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW).open(&src_archive) else {
            continue;
        };
        let Ok(meta) = file.metadata() else {
            continue;
        };
        if !meta.is_file() || meta.uid() != euid || meta.len() == 0 {
            continue;
        }
        drop(file);
        let dst_dir = dst_root.join(key);
        if fs::DirBuilder::new().recursive(true).mode(0o700).create(&dst_dir).is_err() {
            continue;
        }
        let tmp = dst_dir.join(format!(".clone.{}.tmp", std::process::id()));
        let _ = fs::remove_file(&tmp);
        if create::clone_or_copy(&src_archive, &tmp).is_ok() {
            let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600));
            if fs::rename(&tmp, dst_dir.join("kosm-pipelines.mtl4archive")).is_err() {
                let _ = fs::remove_file(&tmp);
            }
        }
    }
}

fn populate_copy(
    source: &store::Machine,
    launch: &crate::launch::Launch,
    dest: &Path,
    new_name: &str,
    throwaway: bool,
    delete_when_stopped: bool,
) -> Result<(), String> {
    let mut files: Vec<(&Path, &str)> = vec![
        (&launch.disk, DISK_FILE),
        (&launch.firmware_code, CODE_FILE),
        (&launch.firmware_vars, VARS_FILE),
    ];
    if let Some(rom) = &launch.kosm_rom {
        files.push((rom, crate::launch::KOSM_ROM_FILE));
    }
    for (from, target) in files {
        create::clone_or_copy(from, &dest.join(target))
            .map_err(|e| format!("Cannot copy {} for the duplicate: {e}", from.display()))?;
    }
    let source_tpm = Path::new(&source.folder).join(crate::security::TPM_DIR);
    if source_tpm.is_dir() {
        crate::security::copy_tpm_state(&source_tpm, &dest.join(crate::security::TPM_DIR))?;
    }
    let source_screen_mode = Path::new(&source.folder).join(store::SCREEN_MODE_FILE);
    copy_regular_file_if_present(&source_screen_mode, &dest.join(store::SCREEN_MODE_FILE))?;
    let raw = store::read_settings(&Path::new(&source.folder).join(MACHINE_FILE))
        .map_err(|e| format!("Cannot read {MACHINE_FILE}: {e}"))?;
    let mut settings: serde_json::Value =
        serde_json::from_str(&raw).map_err(|e| format!("{MACHINE_FILE} is not valid: {e}"))?;
    // Each copied entry keeps every key of the source's own (its controller, and any a newer
    // version wrote); only the file it names is the copy's.
    let stored =
        settings.get("extra_disks").and_then(serde_json::Value::as_array).cloned().unwrap_or_default();
    if stored.len() != source.extra_disks.len() {
        return Err("The extra disk list changed while copying.".into());
    }
    let mut cloned_extras = Vec::with_capacity(source.extra_disks.len());
    for (idx, (extra, mut entry)) in source.extra_disks.iter().zip(stored).enumerate() {
        let filename = format!("extra-{}.img", idx + 1);
        create::clone_or_copy(Path::new(&extra.path), &dest.join(&filename))
            .map_err(|e| format!("Cannot copy extra disk {} for the duplicate: {e}", idx + 1))?;
        let Some(object) = entry.as_object_mut() else {
            return Err(format!("extra_disks[{idx}] in {MACHINE_FILE} must be a JSON object."));
        };
        object.insert("path".into(), filename.into());
        cloned_extras.push(entry);
    }

    let Some(map) = settings.as_object_mut() else {
        return Err(format!("{MACHINE_FILE} must be a JSON object."));
    };

    map.insert("name".into(), new_name.into());
    map.insert("disk".into(), DISK_FILE.into());
    map.insert("firmware_code".into(), CODE_FILE.into());
    map.insert("firmware_vars".into(), VARS_FILE.into());
    if cloned_extras.is_empty() {
        map.remove("extra_disks");
    } else {
        map.insert("extra_disks".into(), serde_json::Value::Array(cloned_extras));
    }
    for key in DROP_KEYS {
        map.remove(*key);
    }
    if !matches!(map.get("network"), Some(serde_json::Value::Object(_))) {
        map.insert("network".into(), serde_json::json!({ "mode": NetworkMode::Nat.name() }));
    }
    if let Some(serde_json::Value::Object(net)) = map.get_mut("network") {
        net.remove("forwards");
        net.remove("port_forwards");
        let old_mac = net.get("mac").and_then(|v| v.as_str()).filter(|s| !s.is_empty());
        let is_offline = net.get("mode").and_then(|v| v.as_str()) == Some(NetworkMode::None.name());
        // Without one of its own every copy would have the default address.
        if old_mac.is_some() || !is_offline {
            let taken = taken_macs(dest.parent(), old_mac);
            net.insert("mac".into(), network::new_mac(taken.iter().map(String::as_str)).into());
        }
    }
    if throwaway {
        map.insert("throwaway".into(), true.into());
    }
    if delete_when_stopped {
        // Write the marker before publishing machine.json so no listing sees an unmarked copy.
        fs::write(dest.join(DELETE_WHEN_STOPPED), b"waiting\n")
            .map_err(|e| format!("Cannot write {DELETE_WHEN_STOPPED}: {e}"))?;
    }

    create::write_settings(dest, &settings).map_err(|e| format!("Cannot write {MACHINE_FILE}: {e}"))
}

/// The MAC addresses that a new machine in `machines` can't have, as `network::new_mac` writes them.
fn taken_macs(machines: Option<&Path>, source: Option<&str>) -> HashSet<String> {
    let all = machines.and_then(|folder| store::list(folder).ok()).unwrap_or_default().machines;
    let configured = all.iter().filter_map(|machine| machine.network.mac.as_deref());
    configured.chain(source).map(|mac| network::read_mac(mac).unwrap_or_else(|| mac.to_lowercase())).collect()
}

fn copy_regular_file_if_present(src: &Path, dst: &Path) -> Result<(), String> {
    let mut file = match OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW).open(src) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(format!("Cannot open {} for the duplicate: {e}", src.display())),
    };
    let meta =
        file.metadata().map_err(|e| format!("Cannot inspect {} for the duplicate: {e}", src.display()))?;
    if !meta.is_file() {
        return Err(format!("{} is not a regular file.", src.display()));
    }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)
        .map_err(|e| format!("Cannot read {} for the duplicate: {e}", src.display()))?;
    fs::write(dst, bytes).map_err(|e| format!("Cannot copy {} for the duplicate: {e}", dst.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU32, Ordering};

    struct Scratch(PathBuf);

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn scratch() -> Scratch {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let name = format!("gh-dup-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed));
        let path = std::env::temp_dir().join(name);
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        Scratch(path)
    }

    #[test]
    fn duplicate_clones_files_sanitizes_host_settings_and_marks_throwaway_copy() {
        let root = scratch();
        let machines = root.0.join("Machines");
        let src = machines.join("win");
        fs::create_dir_all(src.join("Snapshots")).unwrap();
        fs::write(src.join(DISK_FILE), b"disk payload").unwrap();
        fs::write(src.join(CODE_FILE), b"code").unwrap();
        fs::write(src.join(VARS_FILE), b"vars").unwrap();
        fs::write(src.join("share.key"), b"secretkey").unwrap();
        fs::write(src.join(store::SCREEN_MODE_FILE), b"1920x1080@60\n").unwrap();
        fs::write(
            src.join(MACHINE_FILE),
            serde_json::json!({
                "name": "Windows 11",
                "kind": "windows",
                "cores": 4,
                "memory_mb": 6144,
                "disk": DISK_FILE,
                "firmware_code": CODE_FILE,
                "firmware_vars": VARS_FILE,
                "shared_folder": root.0.join("Shared"),
                "mac_folders": {"enabled": true},
                "share_drive": "G",
                "share_quarantine": true,
                "shared_folder_read_only": true,
                "shared_folder_virtiofs_write": {"path": root.0.join("Shared"), "device": 1, "inode": 2},
                "shared_folder_virtiofs_project": {"path": root.0.join("Shared"), "device": 1, "inode": 2},
                "allow_remote_view": true,
                "remote_port": 5990,
                "start_with_pc": true,
                "allow_mcp": true,
                "allow_mcp_exec": true,
                "allow_mcp_admin": true,
                "mcp_cp_max_mib": 128,
                "mcp_folders": [{"name": "proj", "path": root.0.join("Shared"), "mode": "read_write"}],
                "network": { "mode": "nat", "mac": "52:54:00:11:22:33", "forwards": [{"protocol": "tcp", "host": 8080, "guest": 80}] }
            })
            .to_string(),
        )
        .unwrap();

        let copy_id = duplicate(&machines, "win", "Windows 11 Copy", false).unwrap();
        let copy = store::find(&machines, &copy_id).unwrap();
        assert_eq!(copy.name, "Windows 11 Copy");
        assert!(!copy.remote_view);
        assert_eq!(copy.remote_port, None);
        assert_eq!(copy.shared_folder, None);
        assert!(!copy.start_with_pc);
        assert!(copy.allow_mcp);
        assert!(!copy.allow_mcp_exec);
        assert!(!copy.allow_mcp_admin);
        assert!(copy.mcp_folders.is_empty());
        assert_eq!(copy.mcp_cp_max_mib, None);
        assert!(!copy.throwaway);
        assert!(!copy.delete_when_stopped);
        assert!(!machines.join(&copy_id).join("Snapshots").exists());
        assert!(!machines.join(&copy_id).join("share.key").exists());
        assert_eq!(
            fs::read_to_string(machines.join(&copy_id).join(store::SCREEN_MODE_FILE)).unwrap(),
            "1920x1080@60\n"
        );
        let raw_copy: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(machines.join(&copy_id).join(MACHINE_FILE)).unwrap())
                .unwrap();
        assert!(raw_copy["network"]["forwards"].is_null());
        assert!(raw_copy.get("shared_folder_virtiofs_write").is_none());
        assert!(raw_copy.get("mac_folders").is_none());
        assert!(raw_copy.get("share_drive").is_none());
        assert!(raw_copy.get("share_quarantine").is_none());
        assert!(raw_copy.get("shared_folder_virtiofs_project").is_none());
        assert_eq!(raw_copy["allow_mcp"], true);
        assert!(raw_copy.get("allow_mcp_exec").is_none());
        assert!(raw_copy.get("allow_mcp_admin").is_none());
        assert!(raw_copy.get("mcp_folders").is_none());
        assert!(raw_copy.get("mcp_cp_max_mib").is_none());
        assert_ne!(raw_copy["network"]["mac"].as_str(), Some("52:54:00:11:22:33"));

        let temp_id = duplicate(&machines, "win", "Temp Copy", true).unwrap();
        let temp = store::find(&machines, &temp_id).unwrap();
        assert!(temp.throwaway);
        assert!(temp.delete_when_stopped);

        let kept_id = duplicate_with_options(&machines, "win", "Kept", true, false).unwrap();
        let kept = store::find(&machines, &kept_id).unwrap();
        assert!(kept.throwaway && !kept.delete_when_stopped);
        // Copying a throwaway inherits throwaway even when the caller passes false.
        let inherited_id = duplicate_with_options(&machines, &kept_id, "Inherited", false, false).unwrap();
        let inherited = store::find(&machines, &inherited_id).unwrap();
        assert!(inherited.throwaway && !inherited.delete_when_stopped);
        assert!(duplicate_with_options(&machines, "win", "Neither", false, true).is_err());
        assert!(!machines.join("neither").exists());
        let macs = [&copy_id, &temp_id, &kept_id, &inherited_id]
            .map(|id| store::find(&machines, id).unwrap().network.mac);
        assert!(macs.iter().all(Option::is_some));
        assert_eq!(macs.iter().collect::<HashSet<_>>().len(), macs.len());
    }

    #[test]
    fn duplicate_of_default_created_machine_without_network_object_gets_unique_macs() {
        let root = scratch();
        let machines = root.0.join("Machines");
        let assets = root.0.join("Assets");
        fs::create_dir_all(&assets).unwrap();
        fs::write(assets.join("disk.img"), b"disk").unwrap();
        fs::write(assets.join("code.fd"), b"code").unwrap();
        fs::write(assets.join("vars.fd"), b"vars").unwrap();
        let base_id = create::create(
            &machines,
            &create::NewMachine {
                name: "Fresh".into(),
                cores: 2,
                memory_mb: 2048,
                disk: assets.join("disk.img"),
                firmware_code: assets.join("code.fd"),
                firmware_vars: assets.join("vars.fd"),
                disk_folder: None,
                host_memory_mb: 16384,
                host_cores: 8,
            },
        )
        .unwrap();
        let raw_base: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(machines.join(&base_id).join(MACHINE_FILE)).unwrap())
                .unwrap();
        assert!(raw_base.get("network").is_none(), "freshly created machine omits network object");

        let copy1 = duplicate(&machines, &base_id, "Fresh Copy 1", false).unwrap();
        let copy2 = duplicate(&machines, &base_id, "Fresh Copy 2", false).unwrap();
        let mac1 = store::find(&machines, &copy1).unwrap().network.mac;
        let mac2 = store::find(&machines, &copy2).unwrap().network.mac;
        assert!(mac1.is_some() && mac2.is_some());
        assert_ne!(mac1, mac2);
        assert_ne!(mac1.as_deref(), Some(network::DEFAULT_MAC));
        assert_ne!(mac2.as_deref(), Some(network::DEFAULT_MAC));
    }

    #[test]
    fn only_a_machine_that_is_offline_goes_without_a_mac_of_its_own() {
        let root = scratch();
        let machines = root.0.join("Machines");
        let modes = [("nat", None), ("bridged", None), ("none", None), ("none", Some("52:54:00:0A:0B:0C"))];
        for (index, (mode, mac)) in modes.into_iter().enumerate() {
            let id = format!("vm{index}");
            let folder = machines.join(&id);
            fs::create_dir_all(&folder).unwrap();
            for file in [DISK_FILE, CODE_FILE, VARS_FILE] {
                fs::write(folder.join(file), b"x").unwrap();
            }
            let mut settings = serde_json::json!({
                "name": id, "kind": "linux", "cores": 2, "memory_mb": 2048, "disk": DISK_FILE,
                "firmware_code": CODE_FILE, "firmware_vars": VARS_FILE,
                "network": { "mode": mode, "bridge_interface": "en0" }
            });
            if let Some(mac) = mac {
                settings["network"]["mac"] = mac.into();
            }
            fs::write(folder.join(MACHINE_FILE), settings.to_string()).unwrap();
            let copy = duplicate(&machines, &id, &format!("{id} copy"), false).unwrap();
            let copied = store::find(&machines, &copy).unwrap().network;
            assert_eq!(copied.mode.name(), mode);
            assert_eq!(copied.mac.is_some(), mode != "none" || mac.is_some(), "{mode} {mac:?}");
            assert_ne!(copied.mac.as_deref(), Some(network::DEFAULT_MAC));
            assert!(mac.is_none_or(|old| copied.mac.as_deref() != Some(&*old.to_lowercase())));
        }
        assert!(taken_macs(Some(&machines), None).contains("52:54:00:0a:0b:0c"));
    }

    #[test]
    fn duplicate_rejects_taken_name() {
        let root = scratch();
        let machines = root.0.join("Machines");
        let src = machines.join("win");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join(DISK_FILE), b"disk").unwrap();
        fs::write(src.join(CODE_FILE), b"code").unwrap();
        fs::write(src.join(VARS_FILE), b"vars").unwrap();
        fs::write(
            src.join(MACHINE_FILE),
            serde_json::json!({
                "name": "Windows 11",
                "kind": "windows",
                "cores": 4,
                "memory_mb": 6144,
                "disk": DISK_FILE,
                "firmware_code": CODE_FILE,
                "firmware_vars": VARS_FILE
            })
            .to_string(),
        )
        .unwrap();
        assert!(duplicate(&machines, "win", "Windows 11", false).unwrap_err().contains("already exists"));
    }

    #[test]
    fn duplicate_succeeds_without_screen_mode() {
        let root = scratch();
        let machines = root.0.join("Machines");
        let src = machines.join("win");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join(DISK_FILE), b"disk").unwrap();
        fs::write(src.join(CODE_FILE), b"code").unwrap();
        fs::write(src.join(VARS_FILE), b"vars").unwrap();
        fs::write(
            src.join(MACHINE_FILE),
            serde_json::json!({
                "name": "Windows 11",
                "kind": "windows",
                "cores": 4,
                "memory_mb": 6144,
                "disk": DISK_FILE,
                "firmware_code": CODE_FILE,
                "firmware_vars": VARS_FILE
            })
            .to_string(),
        )
        .unwrap();

        let copy_id = duplicate(&machines, "win", "No Screen Mode", false).unwrap();
        assert!(!machines.join(&copy_id).join(store::SCREEN_MODE_FILE).exists());
    }

    #[test]
    fn duplicate_refuses_symlink_screen_mode() {
        let root = scratch();
        let machines = root.0.join("Machines");
        let src = machines.join("win");
        let secret = root.0.join("secret");
        fs::create_dir_all(&src).unwrap();
        fs::write(&secret, b"unrelated").unwrap();
        fs::write(src.join(DISK_FILE), b"disk").unwrap();
        fs::write(src.join(CODE_FILE), b"code").unwrap();
        fs::write(src.join(VARS_FILE), b"vars").unwrap();
        std::os::unix::fs::symlink(&secret, src.join(store::SCREEN_MODE_FILE)).unwrap();
        fs::write(
            src.join(MACHINE_FILE),
            serde_json::json!({
                "name": "Windows 11",
                "kind": "windows",
                "cores": 4,
                "memory_mb": 6144,
                "disk": DISK_FILE,
                "firmware_code": CODE_FILE,
                "firmware_vars": VARS_FILE
            })
            .to_string(),
        )
        .unwrap();

        let err = duplicate(&machines, "win", "Symlink Copy", false).unwrap_err();
        assert!(err.contains("Cannot open"), "unexpected error: {err}");
        assert!(!machines.join("symlink-copy").exists());
    }

    #[test]
    fn duplicate_clones_gpu_keyed_pipeline_archive_and_skips_metal_cache_and_symlinks() {
        let root = scratch();
        let machines = root.0.join("Machines");
        let src = machines.join("win");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join(DISK_FILE), b"disk").unwrap();
        fs::write(src.join(CODE_FILE), b"code").unwrap();
        fs::write(src.join(VARS_FILE), b"vars").unwrap();
        fs::write(
            src.join(MACHINE_FILE),
            serde_json::json!({
                "name": "Windows 11",
                "kind": "windows",
                "cores": 4,
                "memory_mb": 6144,
                "disk": DISK_FILE,
                "firmware_code": CODE_FILE,
                "firmware_vars": VARS_FILE
            })
            .to_string(),
        )
        .unwrap();

        let key = "apple10-m4-27d12-a1b2c3d4";
        let src_kosm = root.0.join("kosm/machines/win");
        fs::create_dir_all(src_kosm.join(key)).unwrap();
        fs::create_dir_all(src_kosm.join("metal-cache")).unwrap();
        fs::write(src_kosm.join(key).join("kosm-pipelines.mtl4archive"), b"warm-mtl4-cache").unwrap();
        fs::write(src_kosm.join("metal-cache/shader.bin"), b"transient").unwrap();

        let bad_key = "apple10-m4-27d12-deadbeef";
        fs::create_dir_all(src_kosm.join(bad_key)).unwrap();
        let secret = root.0.join("secret.bin");
        fs::write(&secret, b"secret").unwrap();
        std::os::unix::fs::symlink(&secret, src_kosm.join(bad_key).join("kosm-pipelines.mtl4archive"))
            .unwrap();

        let copy_id = duplicate(&machines, "win", "Warm Clone", false).unwrap();
        let dst_kosm = root.0.join("kosm/machines").join(&copy_id);
        let cloned = dst_kosm.join(key).join("kosm-pipelines.mtl4archive");
        assert_eq!(fs::read(&cloned).unwrap(), b"warm-mtl4-cache");
        assert_eq!(fs::metadata(&cloned).unwrap().permissions().mode() & 0o777, 0o600);
        assert!(!dst_kosm.join("metal-cache").exists(), "metal-cache must not be copied");
        assert!(!dst_kosm.join(bad_key).exists(), "symlink archive must not be copied");
    }

    #[test]
    fn duplicate_handles_explicit_null_network_and_drops_frames_and_qmp() {
        let root = scratch();
        let machines = root.0.join("Machines");
        let src = machines.join("win");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join(DISK_FILE), b"disk").unwrap();
        fs::write(src.join(CODE_FILE), b"code").unwrap();
        fs::write(src.join(VARS_FILE), b"vars").unwrap();
        fs::write(
            src.join(MACHINE_FILE),
            serde_json::json!({
                "name": "Windows 11",
                "kind": "windows",
                "cores": 4,
                "memory_mb": 6144,
                "disk": DISK_FILE,
                "firmware_code": CODE_FILE,
                "firmware_vars": VARS_FILE,
                "network": serde_json::Value::Null,
                "frames": "guesthouse.custom-source",
                "qmp": "/tmp/custom-source.sock"
            })
            .to_string(),
        )
        .unwrap();

        let source = store::find(&machines, "win").unwrap();
        assert_eq!(source.network.mode, NetworkMode::Nat);
        assert_eq!(source.frames.as_deref(), Some("guesthouse.custom-source"));

        let copy_id = duplicate(&machines, "win", "Windows Copy", false).unwrap();
        let copy = store::find(&machines, &copy_id).unwrap();
        assert_eq!(copy.network.mode, NetworkMode::Nat);
        assert!(copy.network.mac.is_some(), "duplicate of null-network machine must get a unique MAC");
        assert_eq!(copy.frames.as_deref(), Some(format!("guesthouse.{copy_id}").as_str()));
        let raw: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(machines.join(&copy_id).join(MACHINE_FILE)).unwrap())
                .unwrap();
        assert!(raw.get("frames").is_none());
        assert!(raw.get("qmp").is_none());
    }
}
