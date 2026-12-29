// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Per-VM MCP opt-ins and named host-folder allowlist persisted in `machine.json`.
//! Everything here is off or empty by default and omitted from `machine.json` when default.

use super::{Machine, update_settings_json};
use serde::{Deserialize, Serialize};
use std::path::Path;

/// Default maximum size of a single MCP copy transfer, in MiB.
pub const DEFAULT_MCP_CP_MAX_MIB: u32 = 64;
/// Upper bound for `mcp_cp_max_mib`, in MiB.
pub const MAX_MCP_CP_MAX_MIB: u32 = 512;
const BYTES_PER_MIB: u64 = 1024 * 1024;

/// Allowed copy direction relative to a host folder.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpFolderMode {
    /// Files in the host folder may be copied into the guest.
    Read,
    /// Files from the guest may be copied into the host folder.
    Write,
    /// Both directions are allowed.
    ReadWrite,
}

impl McpFolderMode {
    /// Parses a CLI mode string (`read`, `write`, `read-write`, or `read_write`).
    pub fn named(word: &str) -> Option<Self> {
        match word {
            "read" => Some(Self::Read),
            "write" => Some(Self::Write),
            "read-write" | "read_write" => Some(Self::ReadWrite),
            _ => None,
        }
    }

    pub fn word(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Write => "write",
            Self::ReadWrite => "read-write",
        }
    }

    pub fn may_read(self) -> bool {
        matches!(self, Self::Read | Self::ReadWrite)
    }

    pub fn may_write(self) -> bool {
        matches!(self, Self::Write | Self::ReadWrite)
    }
}

fn is_false(value: &bool) -> bool {
    !*value
}

/// Named host folder allowlisted for MCP file and folder copies. Only `name`, `mode`, and `hidden`
/// are exposed in `list --json`; `path` stays local to the Mac host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpFolder {
    pub name: String,
    pub path: String,
    pub mode: McpFolderMode,
    #[serde(default, skip_serializing_if = "is_false")]
    pub hidden: bool,
}

impl Machine {
    /// Effective MCP copy size limit in MiB (clamping hand-edited out-of-range values).
    pub fn effective_mcp_cp_max_mib(&self) -> u32 {
        self.mcp_cp_max_mib.unwrap_or(DEFAULT_MCP_CP_MAX_MIB).clamp(1, MAX_MCP_CP_MAX_MIB)
    }

    /// Effective MCP copy size limit in bytes.
    pub fn effective_mcp_cp_max_bytes(&self) -> u64 {
        u64::from(self.effective_mcp_cp_max_mib()) * BYTES_PER_MIB
    }
}

/// Enables or disables MCP guest command execution (`allow_mcp_exec`) on machine `id`.
pub fn set_allow_mcp_exec(machines: &Path, id: &str, on: bool) -> Result<(), String> {
    update_settings_json(machines, id, |settings| {
        if on {
            settings["allow_mcp_exec"] = true.into();
        } else if let Some(map) = settings.as_object_mut() {
            map.remove("allow_mcp_exec");
        }
        Ok(())
    })
}

/// Enables or disables elevated MCP guest commands (`allow_mcp_admin`) on machine `id`.
pub fn set_allow_mcp_admin(machines: &Path, id: &str, on: bool) -> Result<(), String> {
    update_settings_json(machines, id, |settings| {
        if on {
            settings["allow_mcp_admin"] = true.into();
        } else if let Some(map) = settings.as_object_mut() {
            map.remove("allow_mcp_admin");
        }
        Ok(())
    })
}

/// Sets or clears (`None` = default 64 MiB) `mcp_cp_max_mib` on machine `id`.
pub fn set_mcp_cp_max_mib(machines: &Path, id: &str, mib: Option<u32>) -> Result<(), String> {
    if let Some(value) = mib
        && !(1..=MAX_MCP_CP_MAX_MIB).contains(&value)
    {
        return Err(format!("mcp-cp-max-mib must be between 1 and {MAX_MCP_CP_MAX_MIB}."));
    }
    update_settings_json(machines, id, |settings| {
        match mib {
            Some(value) => settings["mcp_cp_max_mib"] = value.into(),
            None => {
                if let Some(map) = settings.as_object_mut() {
                    map.remove("mcp_cp_max_mib");
                }
            }
        }
        Ok(())
    })
}

/// Atomically appends `folder` to `mcp_folders` under the machine lock, preserving unknown keys
/// on existing entries and rejecting duplicate names inside the lock.
pub fn add_mcp_folder(machines: &Path, id: &str, folder: &McpFolder) -> Result<(), String> {
    let encoded = serde_json::to_value(folder).map_err(|e| e.to_string())?;
    update_settings_json(machines, id, |settings| {
        let map = settings.as_object_mut().ok_or_else(|| "Settings must be a JSON object.".to_owned())?;
        let entry = map.entry("mcp_folders").or_insert_with(|| serde_json::Value::Array(Vec::new()));
        let list = entry.as_array_mut().ok_or_else(|| "mcp_folders must be a JSON array.".to_owned())?;
        if list.iter().any(|item| item["name"].as_str() == Some(folder.name.as_str())) {
            return Err(format!("Already has an MCP folder called {}.", folder.name));
        }
        list.push(encoded.clone());
        Ok(())
    })
}

/// Atomically removes the `mcp_folders` entry matching `name` under the machine lock, preserving
/// unknown keys on sibling entries and omitting `mcp_folders` when empty.
pub fn remove_mcp_folder(machines: &Path, id: &str, name: &str) -> Result<McpFolder, String> {
    let mut removed: Option<McpFolder> = None;
    update_settings_json(machines, id, |settings| {
        let map = settings.as_object_mut().ok_or_else(|| "Settings must be a JSON object.".to_owned())?;
        let list = map
            .get_mut("mcp_folders")
            .and_then(serde_json::Value::as_array_mut)
            .ok_or_else(|| format!("No MCP folder called {name}."))?;
        let Some(place) = list.iter().position(|item| item["name"].as_str() == Some(name)) else {
            return Err(format!("No MCP folder called {name}."));
        };
        let raw = list.remove(place);
        removed = Some(serde_json::from_value(raw).map_err(|e| e.to_string())?);
        if list.is_empty() {
            map.remove("mcp_folders");
        }
        Ok(())
    })?;
    removed.ok_or_else(|| format!("No MCP folder called {name}."))
}

/// Replaces the `mcp_folders` allowlist on machine `id` atomically, omitting the key when empty.
#[cfg(test)]
pub fn set_mcp_folders(machines: &Path, id: &str, folders: &[McpFolder]) -> Result<(), String> {
    update_settings_json(machines, id, |settings| {
        if folders.is_empty() {
            if let Some(map) = settings.as_object_mut() {
                map.remove("mcp_folders");
            }
        } else {
            settings["mcp_folders"] = serde_json::to_value(folders).map_err(|e| e.to_string())?;
        }
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn atomic_add_and_remove_mcp_folder_preserve_unknown_keys() {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let machines = dir.path().join("Machines");
        let vm = machines.join("dev");
        fs::create_dir_all(&vm).unwrap();
        let file = vm.join(super::super::MACHINE_FILE);
        fs::write(
            &file,
            r#"{"name":"Dev","kind":"linux","cores":2,"memory_mb":2048,"disk":"disk.img","mcp_folders":[{"name":"a","path":"/tmp/a","mode":"read","future":"keep"}]}"#,
        )
        .unwrap();

        let b =
            McpFolder { name: "b".into(), path: "/tmp/b".into(), mode: McpFolderMode::Write, hidden: false };
        add_mcp_folder(&machines, "dev", &b).unwrap();
        assert!(add_mcp_folder(&machines, "dev", &b).unwrap_err().contains("Already has"));

        let saved: serde_json::Value = serde_json::from_str(&fs::read_to_string(&file).unwrap()).unwrap();
        assert_eq!(saved["mcp_folders"][0]["future"], "keep");
        assert_eq!(saved["mcp_folders"][1]["name"], "b");
        assert!(saved["mcp_folders"][1].get("hidden").is_none());

        let h =
            McpFolder { name: "h".into(), path: "/tmp/h".into(), mode: McpFolderMode::Read, hidden: true };
        add_mcp_folder(&machines, "dev", &h).unwrap();
        let saved_h: serde_json::Value = serde_json::from_str(&fs::read_to_string(&file).unwrap()).unwrap();
        assert_eq!(saved_h["mcp_folders"][2]["hidden"], true);
        assert_eq!(remove_mcp_folder(&machines, "dev", "h").unwrap(), h);

        let removed = remove_mcp_folder(&machines, "dev", "b").unwrap();
        assert_eq!(removed, b);
        let after: serde_json::Value = serde_json::from_str(&fs::read_to_string(&file).unwrap()).unwrap();
        assert_eq!(after["mcp_folders"].as_array().unwrap().len(), 1);
        assert_eq!(after["mcp_folders"][0]["future"], "keep");

        remove_mcp_folder(&machines, "dev", "a").unwrap();
        let empty: serde_json::Value = serde_json::from_str(&fs::read_to_string(&file).unwrap()).unwrap();
        assert!(empty.get("mcp_folders").is_none());
    }
}
