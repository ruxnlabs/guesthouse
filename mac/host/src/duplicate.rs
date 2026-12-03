// SPDX-License-Identifier: GPL-2.0-or-later
//! Duplicating a stopped machine using APFS copy-on-write clones.
//!
//! Disk images and firmware files are cloned (`clonefile` on APFS, falling back to byte copy off
//! APFS), while host-specific settings (shared folders, remote view port, install discs, port
//! forwards) are stripped and any custom MAC address is regenerated so the copy can safely run
//! alongside the original.

use crate::create::{self, CODE_FILE, DISK_FILE, ROM_FILE, VARS_FILE};
use crate::snapshots::refuse_unless_stopped;
use crate::store::{self, MACHINE_FILE};
use crate::throwaway::DELETE_WHEN_STOPPED;
use std::fs;
use std::io::Read;
use std::path::Path;

const DROP_KEYS: &[&str] = &[
    "disk_folder",
    "shared_folder",
    "shared_folder_read_only",
    "allow_remote_view",
    "remote_port",
    "start_with_pc",
    "installer",
    "installer_kernel",
    "installer_initrd",
    "installer_command_line",
    "answer_disc",
    "stick",
];

/// Clones stopped machine `id` into a new machine named `name` and returns its id.
/// When `throwaway_copy` is true, the copy is marked as a throwaway that deletes itself after its
/// run stops.
pub fn duplicate(machines: &Path, id: &str, name: &str, throwaway_copy: bool) -> Result<String, String> {
    let source = store::find(machines, id)?;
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

    let result = populate_copy(&source, launch, &dest, name.trim(), throwaway_copy);
    if result.is_err() {
        let _ = fs::remove_dir_all(&dest);
    }
    result.map(|()| new_id)
}

fn populate_copy(
    source: &store::Machine,
    launch: &crate::launch::Launch,
    dest: &Path,
    new_name: &str,
    throwaway_copy: bool,
) -> Result<(), String> {
    let mut files: Vec<(&Path, &str)> = vec![
        (&launch.disk, DISK_FILE),
        (&launch.firmware_code, CODE_FILE),
        (&launch.firmware_vars, VARS_FILE),
    ];
    if let Some(rom) = &launch.option_rom {
        files.push((rom, ROM_FILE));
    }
    for (from, target) in files {
        create::clone_or_copy(from, &dest.join(target))
            .map_err(|e| format!("Cannot copy {} for the duplicate: {e}", from.display()))?;
    }
    let mut cloned_extras = Vec::with_capacity(source.extra_disks.len());
    for (idx, extra) in source.extra_disks.iter().enumerate() {
        let filename = format!("extra-{}.img", idx + 1);
        create::clone_or_copy(Path::new(&extra.path), &dest.join(&filename))
            .map_err(|e| format!("Cannot copy extra disk {} for the duplicate: {e}", idx + 1))?;
        cloned_extras.push(serde_json::json!({
            "path": filename,
            "label": extra.label,
            "read_only": extra.read_only,
        }));
    }

    let raw = fs::read_to_string(Path::new(&source.folder).join(MACHINE_FILE))
        .map_err(|e| format!("Cannot read {MACHINE_FILE}: {e}"))?;
    let mut settings: serde_json::Value =
        serde_json::from_str(&raw).map_err(|e| format!("{MACHINE_FILE} is not valid: {e}"))?;
    let Some(map) = settings.as_object_mut() else {
        return Err(format!("{MACHINE_FILE} must be a JSON object."));
    };

    map.insert("name".into(), new_name.into());
    map.insert("disk".into(), DISK_FILE.into());
    map.insert("firmware_code".into(), CODE_FILE.into());
    map.insert("firmware_vars".into(), VARS_FILE.into());
    if launch.option_rom.is_some() {
        map.insert("option_rom".into(), ROM_FILE.into());
    } else {
        map.remove("option_rom");
    }
    if cloned_extras.is_empty() {
        map.remove("extra_disks");
    } else {
        map.insert("extra_disks".into(), serde_json::Value::Array(cloned_extras));
    }
    for key in DROP_KEYS {
        map.remove(*key);
    }
    if let Some(serde_json::Value::Object(net)) = map.get_mut("network") {
        net.remove("forwards");
        net.remove("port_forwards");
        if net.get("mac").and_then(|v| v.as_str()).is_some_and(|s| !s.is_empty()) {
            net.insert("mac".into(), random_mac()?.into());
        }
    }
    if throwaway_copy {
        map.insert("throwaway".into(), true.into());
        fs::write(dest.join(DELETE_WHEN_STOPPED), b"waiting\n")
            .map_err(|e| format!("Cannot write {DELETE_WHEN_STOPPED}: {e}"))?;
    }

    create::write_settings(dest, &settings).map_err(|e| format!("Cannot write {MACHINE_FILE}: {e}"))
}

fn random_mac() -> Result<String, String> {
    let mut bytes = [0u8; 3];
    fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut bytes))
        .map_err(|e| format!("Cannot generate a MAC address: {e}"))?;
    Ok(format!("52:54:00:{:02x}:{:02x}:{:02x}", bytes[0], bytes[1], bytes[2]))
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
                "shared_folder": "/Users/test/Public",
                "shared_folder_read_only": true,
                "allow_remote_view": true,
                "remote_port": 5990,
                "start_with_pc": true,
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
        assert!(!copy.throwaway);
        assert!(!copy.delete_when_stopped);
        assert!(!machines.join(&copy_id).join("Snapshots").exists());
        assert!(!machines.join(&copy_id).join("share.key").exists());
        let raw_copy: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(machines.join(&copy_id).join(MACHINE_FILE)).unwrap())
                .unwrap();
        assert!(raw_copy["network"]["forwards"].is_null());
        assert_ne!(raw_copy["network"]["mac"].as_str(), Some("52:54:00:11:22:33"));

        let temp_id = duplicate(&machines, "win", "Temp Copy", true).unwrap();
        let temp = store::find(&machines, &temp_id).unwrap();
        assert!(temp.throwaway);
        assert!(temp.delete_when_stopped);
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
}
