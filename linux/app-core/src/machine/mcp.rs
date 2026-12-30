//! What `ruxn-mcp` may do in a machine beyond its screen: run commands, and copy files between the
//! guest and the folders of this PC the user named for it. All of it is off until the user turns it on.

use super::Machine;
use serde::{Deserialize, Serialize};

/// The largest file one copy may move, in MiB, while the user hasn't said otherwise.
pub const DEFAULT_MCP_CP_MAX_MIB: u32 = 64;
/// The most the user can raise that to.
pub const MAX_MCP_CP_MAX_MIB: u32 = 512;
const BYTES_PER_MIB: u64 = 1024 * 1024;

/// Which way files may go, as seen from this PC's folder.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpFolderMode {
    /// Files in the folder can be copied into the guest.
    Read,
    /// Files of the guest can be copied into the folder.
    Write,
    ReadWrite,
}

impl McpFolderMode {
    /// The mode by the word typed for it.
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

/// A folder of this PC that copies may use. The other end only ever hears its name, never its path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpFolder {
    pub name: String,
    pub path: String,
    pub mode: McpFolderMode,
    /// Whether copies may reach hidden files and folders (names starting with `.`) inside this folder.
    /// Off by default, and left out of the file when off so older builds still read it.
    #[serde(default, skip_serializing_if = "super::is_off")]
    pub hidden: bool,
}

impl Machine {
    /// The largest file one copy may move, in MiB. A number out of range, which only a file changed by
    /// hand can have, counts as the nearest one in it.
    pub fn effective_mcp_cp_max_mib(&self) -> u32 {
        self.mcp_cp_max_mib.unwrap_or(DEFAULT_MCP_CP_MAX_MIB).clamp(1, MAX_MCP_CP_MAX_MIB)
    }

    /// The same in bytes.
    pub fn effective_mcp_cp_max_bytes(&self) -> u64 {
        u64::from(self.effective_mcp_cp_max_mib()) * BYTES_PER_MIB
    }
}
