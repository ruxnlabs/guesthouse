//! What the service found on the partitions a machine starts from, and whether Guesthouse can set
//! up the system on them to draw with the host's card: `DriveCheck`, before a machine is made and on
//! its page after. And the changes `DriveSetup` makes to that system, or takes back, listed before
//! they are made.

use serde::{Deserialize, Serialize};

/// Whether Guesthouse can set up the system it found.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Support {
    /// A distribution, boot loader and file system the setup knows.
    Supported,
    /// Something it doesn't know, which may or may not work.
    Unknown,
    /// Something it can't set up, `reason` says why.
    NotSupported,
}

/// What the EFI partition and the system's partitions say, read from Windows without mounting the
/// system's own file system.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DriveCheck {
    /// The distribution in words, as "Arch Linux", or empty when nothing says.
    pub system: String,
    /// Its family as the setup script knows them: `arch`, `fedora`, `ubuntu`, `debian` or `other`.
    pub family: String,
    /// The boot loader in words, as "systemd-boot" or "GRUB", or empty when none was found.
    pub loader: String,
    /// The system's file system, as "ext4", "btrfs", "xfs" or "LUKS", or empty when not known.
    pub file_system: String,
    pub support: Support,
    /// Why it isn't supported, or what isn't known, in plain words. Empty when it is supported.
    pub reason: String,
}

impl DriveCheck {
    /// The short word for a badge.
    pub fn badge(&self) -> &'static str {
        match self.support {
            Support::Supported => "Can be set up",
            Support::Unknown => "Not known",
            Support::NotSupported => "Not supported",
        }
    }

    /// One line for the person: what was found, then whether Guesthouse can set it up, as "Arch
    /// Linux, systemd-boot, ext4: Guesthouse can set it up".
    pub fn line(&self) -> String {
        let found: Vec<&str> = [self.system.as_str(), self.loader.as_str(), self.file_system.as_str()]
            .into_iter()
            .filter(|part| !part.is_empty())
            .collect();
        let found = if found.is_empty() { "Nothing known".to_owned() } else { found.join(", ") };
        match self.support {
            Support::Supported => format!("{found}: Guesthouse can set it up"),
            Support::Unknown if self.reason.is_empty() => {
                format!("{found}: Guesthouse doesn't know whether it can set it up")
            }
            Support::Unknown => {
                format!("{found}: Guesthouse doesn't know whether it can set it up. {}", self.reason)
            }
            Support::NotSupported => format!("{found}: Guesthouse can't set it up. {}", self.reason),
        }
    }
}

/// What `DriveSetup` would do to the system on a machine's partitions, for the person to read before
/// it's done: each change on a line of its own.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DriveSetupPlan {
    pub check: DriveCheck,
    /// Whether this takes Guesthouse's changes back out, rather than putting them in.
    pub remove: bool,
    /// How the boot that sets it up is made: from a small disk of Guesthouse's own, with the EFI
    /// partition only read.
    pub boot_changes: Vec<String>,
    /// The changes the setup makes inside the system, as the setup script lists them.
    pub system_changes: Vec<String>,
}
