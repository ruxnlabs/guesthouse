// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Processor and memory switches applied at the next boot (`tso` for Linux or Windows, the rest Linux-only).

use super::{find, update_settings_json};
use std::path::Path;

/// Turns a Linux or Windows machine's x86 memory ordering (`tso`) on or off, or with `None` leaves
/// it to the default, which is off. Read when the machine starts, so it counts from the next start;
/// a machine of another kind has no such switch.
pub fn set_tso(machines: &Path, id: &str, on: Option<bool>) -> Result<(), String> {
    if !matches!(find(machines, id)?.kind.as_str(), crate::launch::LINUX | crate::launch::WINDOWS) {
        return Err("Only a Linux or Windows machine has this setting.".into());
    }
    update_settings_json(machines, id, |settings| {
        if let Some(on) = on {
            settings["tso"] = on.into();
        } else if let Some(fields) = settings.as_object_mut() {
            fields.remove("tso");
        }
        Ok(())
    })
}

/// Turns a Linux machine's giving of its free memory back to the Mac (`memory_give_back`) on or
/// off. Read when the machine starts, so it counts from the next start; a machine of another kind
/// has no such switch.
pub fn set_memory_give_back(machines: &Path, id: &str, on: bool) -> Result<(), String> {
    set_linux_switch(machines, id, "memory_give_back", Some(on))
}

/// Turns a Linux machine's opt-in nested virtualization (`nested`) on or off, or with `None`
/// clears the setting back to the default (`false`). Read when the machine starts, so it counts
/// from the next start; a machine of another kind has no such switch.
pub fn set_nested(machines: &Path, id: &str, on: Option<bool>) -> Result<(), String> {
    set_linux_switch(machines, id, "nested", on)
}

/// Sets or clears a Linux machine's paravirtual host-swap size in MiB (`host_swap_mb`). `None` or
/// `Some(0)` removes the setting. Read when the machine starts, so it counts from the next start;
/// a machine of another kind has no such setting.
pub fn set_host_swap_mb(machines: &Path, id: &str, mb: Option<u64>) -> Result<(), String> {
    if find(machines, id)?.kind != crate::launch::LINUX {
        return Err("Only a Linux machine has this setting.".into());
    }
    update_settings_json(machines, id, |settings| {
        match mb.filter(|&size| size > 0) {
            Some(size) => settings["host_swap_mb"] = size.into(),
            None => {
                if let Some(fields) = settings.as_object_mut() {
                    fields.remove("host_swap_mb");
                }
            }
        }
        Ok(())
    })
}

/// Switches a Linux machine's main boot disk (`bootindex=1`) between NVMe (default, `false`) and
/// `virtio-blk-pci` with a dedicated non-polling IOThread (`true`). Requires the machine to be
/// stopped and only applies to Linux machines.
pub fn set_system_disk_virtio(machines: &Path, id: &str, on: bool) -> Result<(), String> {
    let machine = find(machines, id)?;
    if machine.kind != crate::launch::LINUX {
        return Err("Only a Linux machine has this setting.".into());
    }
    crate::snapshots::refuse_unless_stopped(machines, &machine)?;
    update_settings_json(machines, id, |settings| {
        if on {
            settings["system_disk_virtio"] = true.into();
        } else if let Some(fields) = settings.as_object_mut() {
            fields.remove("system_disk_virtio");
        }
        Ok(())
    })
}

/// Returns true iff `rel` is a non-empty relative path inside the machine folder with only normal
/// path components (no leading `/`, no `.`, and no `..` traversal).
pub(super) fn is_machine_relative_path(rel: &str) -> bool {
    use std::path::Component;
    if rel.is_empty() || rel.contains('\0') {
        return false;
    }
    let mut comps = Path::new(rel).components().peekable();
    comps.peek().is_some() && comps.all(|c| matches!(c, Component::Normal(_)))
}

/// Configures or clears persistent direct-kernel fast boot (`boot_kernel`, `boot_initrd`,
/// `boot_command_line`) for a Linux machine. Only accepts relative paths inside the machine folder
/// and only takes effect on starts where both files exist.
pub fn set_direct_boot(
    machines: &Path,
    id: &str,
    kernel: Option<&str>,
    initrd: Option<&str>,
    command_line: Option<&str>,
) -> Result<(), String> {
    if find(machines, id)?.kind != crate::launch::LINUX {
        return Err("Only a Linux machine has this setting.".into());
    }
    if let (Some(k), Some(i)) = (kernel, initrd)
        && (!is_machine_relative_path(k) || !is_machine_relative_path(i))
    {
        return Err("Direct-boot kernel and initrd must be relative paths inside the machine folder.".into());
    }
    update_settings_json(machines, id, |settings| {
        if let (Some(k), Some(i)) = (kernel, initrd) {
            settings["boot_kernel"] = k.into();
            settings["boot_initrd"] = i.into();
            if let Some(cmd) = command_line {
                settings["boot_command_line"] = cmd.into();
            }
        } else if let Some(fields) = settings.as_object_mut() {
            fields.remove("boot_kernel");
            fields.remove("boot_initrd");
            fields.remove("boot_command_line");
        }
        Ok(())
    })
}

fn set_linux_switch(machines: &Path, id: &str, key: &str, on: Option<bool>) -> Result<(), String> {
    if find(machines, id)?.kind != crate::launch::LINUX {
        return Err("Only a Linux machine has this setting.".into());
    }
    update_settings_json(machines, id, |settings| {
        if let Some(on) = on {
            settings[key] = on.into();
        } else if let Some(fields) = settings.as_object_mut() {
            fields.remove(key);
        }
        Ok(())
    })
}
