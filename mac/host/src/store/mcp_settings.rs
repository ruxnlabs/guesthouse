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

/// Named host folder allowlisted for single-file MCP copies. Only `name` and `mode` are exposed in
/// `list --json`; `path` stays local to the Mac host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpFolder {
    pub name: String,
    pub path: String,
    pub mode: McpFolderMode,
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

/// Replaces the `mcp_folders` allowlist on machine `id` atomically, omitting the key when empty.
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
