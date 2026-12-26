// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Per-machine display settings stored in `machine.json` (`hdr`: `None` follows Mac display, `Some(true)` forces on, `Some(false)` forces off).

use super::update_settings_json;
use std::path::Path;

/// Sets or clears a machine's per-VM HDR override (`hdr` in `machine.json`).
/// `None` removes the key so `guesthouse-pvg-host` follows the Mac display's HDR capability.
/// Takes effect at the machine's next start.
pub fn set_hdr(machines: &Path, id: &str, hdr: Option<bool>) -> Result<(), String> {
    update_settings_json(machines, id, |settings| {
        if let Some(on) = hdr {
            settings["hdr"] = on.into();
        } else if let Some(fields) = settings.as_object_mut() {
            fields.remove("hdr");
        }
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::super::{MACHINE_FILE, find};
    use super::*;
    use serde_json::json;
    use std::fs;

    #[test]
    fn hdr_defaults_to_system_and_persists_overrides() {
        let dir = tempfile::tempdir().unwrap();
        let vm = dir.path().join("win");
        fs::create_dir_all(&vm).unwrap();
        fs::write(
            vm.join(MACHINE_FILE),
            json!({
                "name": "Windows",
                "kind": "windows",
                "cores": 4,
                "memory_mb": 4096,
                "disk": "disk.img",
                "firmware_code": "code.fd",
                "firmware_vars": "vars.fd"
            })
            .to_string(),
        )
        .unwrap();

        let m = find(dir.path(), "win").unwrap();
        assert_eq!(m.hdr, None);
        assert_eq!(m.launch.as_ref().unwrap().hdr, None);

        set_hdr(dir.path(), "win", Some(true)).unwrap();
        let m = find(dir.path(), "win").unwrap();
        assert_eq!(m.hdr, Some(true));
        assert_eq!(m.launch.as_ref().unwrap().hdr, Some(true));

        set_hdr(dir.path(), "win", Some(false)).unwrap();
        let m = find(dir.path(), "win").unwrap();
        assert_eq!(m.hdr, Some(false));
        assert_eq!(m.launch.as_ref().unwrap().hdr, Some(false));

        set_hdr(dir.path(), "win", None).unwrap();
        let m = find(dir.path(), "win").unwrap();
        assert_eq!(m.hdr, None);
        assert_eq!(m.launch.as_ref().unwrap().hdr, None);
        let raw: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(vm.join(MACHINE_FILE)).unwrap()).unwrap();
        assert!(raw.get("hdr").is_none());
    }
}
