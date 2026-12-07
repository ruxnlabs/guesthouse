// SPDX-License-Identifier: GPL-2.0-or-later
//! The way a Linux machine's programs reach the Mac's GPU: through the paravirtualized device
//! (`pvg`) or Kosmodrom (`kosm`). It is the `guest_graphics` key of the machine's `machine.json`,
//! and the guest is told it at every start as the firmware file `FILE`, which the Linux driver
//! package's `graphics-from-mac` writes into the `default` line of `/etc/guesthouse/graphics.conf`
//! before the desktop starts. So a change counts from the machine's next start.
//!
//! A machine the app installs has `kosm` from the start. One without the key is told nothing and
//! keeps what its guest's file says. A guest with driver package 0.1.16 or newer has Kosmodrom as
//! its programs' one way and reads `pvg` as `kosm`; an older one goes to the device when told `pvg`
//! or when its Mac has no Kosmodrom. A machine told `pvg` also keeps Apple's graphics device
//! (`graphics_device`). A Windows machine is never told.

use crate::store::{self, MACHINE_FILE};
use guesthouse_basics::json_file::write_json;
use serde_json::Value;
use std::fs;
use std::path::Path;

/// The firmware file (QEMU's `-fw_cfg`) a Linux guest reads its way to the GPU from.
pub const FILE: &str = "opt/com.ruxn.guesthouse/graphics";

/// Through the paravirtualized graphics device.
pub const PVG: &str = "pvg";
/// Through Kosmodrom.
pub const KOSM: &str = "kosm";
/// Every value a guest takes.
pub const VALUES: [&str; 2] = [PVG, KOSM];

/// What a Linux machine the app installs is given.
pub const NEW_LINUX: &str = KOSM;

/// Why `value` is not a way a guest takes, if it is not.
pub fn problem(value: &str) -> Option<String> {
    (!VALUES.contains(&value))
        .then(|| format!("{value:?} is not a way to the GPU a guest takes (pvg or kosm)."))
}

/// Sets the machine's way to the GPU. Every other setting in the file stays as it is. Only a Linux
/// machine has one.
pub fn set(machines: &Path, id: &str, value: &str) -> Result<(), String> {
    if let Some(problem) = problem(value) {
        return Err(problem);
    }
    let machine = store::find(machines, id)?;
    if machine.kind != crate::launch::LINUX {
        return Err("Only a Linux machine has a way to the GPU to choose.".into());
    }
    let path = Path::new(&machine.folder).join(MACHINE_FILE);
    let text = fs::read_to_string(&path).map_err(|e| format!("Cannot read {MACHINE_FILE}: {e}"))?;
    let mut settings: Value =
        serde_json::from_str(&text).map_err(|e| format!("{MACHINE_FILE} is not valid: {e}"))?;
    settings["guest_graphics"] = value.into();
    write_json(&path, &settings).map_err(|e| format!("Cannot write {MACHINE_FILE}: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::install::machine::create_machine;
    use crate::install::plan::Guest;

    #[test]
    fn an_installed_linux_machine_starts_on_kosm_and_reads_back_what_was_set() {
        let root = std::env::temp_dir().join(format!("gh-guest-graphics-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let machines = root.join("Machines");
        fs::create_dir_all(&machines).unwrap();
        let fedora = create_machine(&machines, "Fedora", Guest::Fedora, 4, 4096).unwrap();
        let windows = create_machine(&machines, "Windows", Guest::Windows, 4, 8192).unwrap();
        let way = |id: &str| store::find(&machines, id).unwrap().guest_graphics;
        let launched = |id: &str| store::find(&machines, id).unwrap().launch.unwrap().guest_graphics;
        assert_eq!(way(&fedora).as_deref(), Some("kosm"));
        assert_eq!(launched(&fedora).as_deref(), Some("kosm"));
        assert_eq!(way(&windows), None, "a Windows machine has none");
        set(&machines, &fedora, PVG).unwrap();
        assert_eq!(launched(&fedora).as_deref(), Some("pvg"));
        let file = store::default_folder_of(&machines, &fedora).join(MACHINE_FILE);
        let kept: Value = serde_json::from_str(&fs::read_to_string(&file).unwrap()).unwrap();
        assert_eq!(kept["cores"], 4, "every other setting stays");
        assert!(set(&machines, &fedora, "zink").unwrap_err().contains("pvg or kosm"));
        assert!(set(&machines, &fedora, "").is_err());
        assert_eq!(way(&fedora).as_deref(), Some("pvg"), "a refused value leaves the file");
        assert!(set(&machines, &windows, KOSM).unwrap_err().contains("Linux"));
        assert!(set(&machines, "nobody", KOSM).is_err());
        let _ = fs::remove_dir_all(&root);
    }
}
