// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! File helpers for the macOS machine runtime: `fw_cfg` file reads, PID files, and path canonicalization.

use std::fs::{self, DirBuilder, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};

use crate::os::{keep_private, make_private, open_nofollow};
use crate::psci::ExitReason;

/// The most a `--fw-cfg-file` may have, as on Linux.
pub(super) const MAX_FW_CFG_FILE_BYTES: u64 = 1024 * 1024;

pub(super) fn read_fw_cfg_file(name: &str, path: &Path) -> Result<Vec<u8>, String> {
    let what = format!("--fw-cfg-file {name}={}", path.display());
    let file = open_nofollow(OpenOptions::new().read(true), path).map_err(|e| format!("open {what}: {e}"))?;
    if !file.metadata().map_err(|e| format!("stat {what}: {e}"))?.is_file() {
        return Err(format!("{what} must be a regular file"));
    }
    let mut data = Vec::new();
    // By what is read, as the file may still grow.
    file.take(MAX_FW_CFG_FILE_BYTES + 1).read_to_end(&mut data).map_err(|e| format!("read {what}: {e}"))?;
    if data.len() as u64 > MAX_FW_CFG_FILE_BYTES {
        return Err(format!("{what} is larger than {MAX_FW_CFG_FILE_BYTES} bytes"));
    }
    Ok(data)
}

/// The file with this process's ID, which goes when the VM ends or fails to start.
pub(super) struct PidFile {
    pub(super) path: PathBuf,
    dev: u64,
    ino: u64,
}

impl PidFile {
    pub(super) fn create(path: PathBuf) -> Result<Self, String> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(parent)
                .map_err(|e| format!("mkdir pid_file parent: {e}"))?;
        }
        let failed = |what: &str, e: io::Error| format!("{what} pid_file {}: {e}", path.display());
        // Emptied only once it is known what it is.
        let mut options = OpenOptions::new();
        options.create(true).write(true).truncate(false);
        let mut f = open_nofollow(make_private(&mut options), &path).map_err(|e| failed("open", e))?;
        let made = f.metadata().map_err(|e| failed("stat", e))?;
        // One with a second name is somebody's file, which this would overwrite.
        if !made.is_file() || made.nlink() != 1 {
            return Err(format!("pid_file {} must be a regular file with one name", path.display()));
        }
        keep_private(&f).map_err(|e| failed("chmod", e))?;
        let file = Self { path: path.clone(), dev: made.dev(), ino: made.ino() };
        f.set_len(0).and_then(|()| writeln!(f, "{}", std::process::id())).map_err(|e| failed("write", e))?;
        Ok(file)
    }

    /// Leaves the file behind after a fatal end. An agent that found this process running gets no exit status,
    /// and knows by the file that it did not end in its own way.
    pub(super) fn end(self, reason: &ExitReason) {
        if matches!(reason, ExitReason::Fatal(_)) {
            std::mem::forget(self);
        }
    }
}

impl Drop for PidFile {
    /// Leaves what another VM has put in its place meanwhile, and what can't be looked at.
    fn drop(&mut self) {
        if fs::symlink_metadata(&self.path)
            .is_ok_and(|found| (found.dev(), found.ino()) == (self.dev, self.ino))
        {
            let _ = fs::remove_file(&self.path);
        }
    }
}

pub(super) fn canonicalize_parent_for_unlink(path: PathBuf) -> PathBuf {
    let Some(name) = path.file_name() else {
        return path;
    };
    let Some(parent) = path.parent() else {
        return path;
    };
    if parent.as_os_str().is_empty() {
        return path;
    }
    match fs::canonicalize(parent) {
        Ok(real_parent) => real_parent.join(name),
        Err(_) => path,
    }
}
