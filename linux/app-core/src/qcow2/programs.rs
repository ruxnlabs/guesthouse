//! The probe and the supervisor need the same system programs, even when
//! the package wrapper is the only place that knows the Nix store paths.

use crate::failure::{Failure, Result};
use crate::trusted_program::{self, SYSTEM_FOLDERS};
use std::path::PathBuf;

pub(super) struct Programs {
    pub daemon: PathBuf,
    pub bwrap: PathBuf,
    pub env: PathBuf,
}

impl Programs {
    pub(super) fn find() -> Result<Self> {
        Self::find_with(trusted_program::find)
    }

    fn find_with(find: impl Fn(&str) -> Option<PathBuf>) -> Result<Self> {
        let find = |name: &str| {
            find(name).ok_or_else(|| {
                Failure(format!(
                    "Native qcow2 needs {name}. Guesthouse checked {} and system folders on PATH. \
                     Install it there, use QEMU, or use a raw disk.",
                    SYSTEM_FOLDERS.join(", ")
                ))
            })
        };
        Ok(Self { daemon: find("qemu-storage-daemon")?, bwrap: find("bwrap")?, env: find("env")? })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tool_that_is_missing_is_named_with_where_it_was_looked_for_and_the_ways_out() {
        for missing in ["qemu-storage-daemon", "bwrap", "env"] {
            let find = |name: &str| (name != missing).then(|| PathBuf::from("/usr/bin").join(name));
            let why = Programs::find_with(find).err().unwrap().0;
            for word in [missing, "/usr/bin", "/run/current-system/sw/bin", "PATH", "raw", "QEMU"] {
                assert!(why.contains(word), "{why}");
            }
        }
    }
}
