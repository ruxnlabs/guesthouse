// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! The folder of one run: its sockets, logs and shared memory.

#[cfg(unix)]
use std::fs::{self, DirBuilder, Metadata};
#[cfg(unix)]
use std::io;
use std::path::Path;

#[cfg(windows)]
mod windows;

/// A failed start must leave the next machine's files alone. After strict confinement,
/// only the launcher can clean up, since the VMM can no longer look up or remove any path.
#[cfg(target_os = "linux")]
#[derive(Debug)]
pub(super) struct RuntimePath {
    pub(super) path: std::path::PathBuf,
    inode: u64,
    // Keep the lock until after Drop has removed the PID file.
    _pid: Option<fs::File>,
}

#[cfg(target_os = "linux")]
impl RuntimePath {
    pub(super) fn socket(path: &Path, inode: u64) -> Self {
        Self { path: path.to_owned(), inode, _pid: None }
    }

    pub(super) fn write_pid_file(path: &Path) -> Result<Self, String> {
        use std::fs::OpenOptions;
        use std::io::Write;
        use std::os::unix::fs::{MetadataExt, OpenOptionsExt};

        let mut file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
            .open(path)
            .map_err(|e| format!("open --pid-file {}: {e}", path.display()))?;
        let metadata = file.metadata().map_err(|e| format!("stat --pid-file {}: {e}", path.display()))?;
        if !metadata.is_file() || metadata.nlink() != 1 {
            return Err(format!("--pid-file {} must be a regular file with one name", path.display()));
        }
        // A second VMM must not truncate and reuse the very inode this one will remove.
        file.try_lock().map_err(|e| format!("lock --pid-file {}: {e}", path.display()))?;
        let mut guard = Self { path: path.to_owned(), inode: metadata.ino(), _pid: None };
        file.set_len(0).map_err(|e| format!("truncate --pid-file {}: {e}", path.display()))?;
        writeln!(file, "{}", std::process::id())
            .map_err(|e| format!("write --pid-file {}: {e}", path.display()))?;
        guard._pid = Some(file);
        Ok(guard)
    }

    pub(super) fn bind_frames(
        path: &Path,
    ) -> io::Result<(crate::devices::ramfb::FrameSocketRamFbSink, Self)> {
        use std::os::unix::fs::{FileTypeExt, MetadataExt};

        let sink = crate::devices::ramfb::FrameSocketRamFbSink::bind(path)?;
        let meta = fs::symlink_metadata(path)?;
        if !meta.file_type().is_socket() {
            return Err(io::Error::other("the frame socket has been replaced"));
        }
        Ok((sink, Self::socket(path, meta.ino())))
    }
}

#[cfg(target_os = "linux")]
impl Drop for RuntimePath {
    fn drop(&mut self) {
        use std::os::unix::fs::MetadataExt;

        if fs::symlink_metadata(&self.path).is_ok_and(|meta| meta.ino() == self.inode) {
            let _ = fs::remove_file(&self.path);
        }
    }
}

/// Validate an existing `run_dir` (refusing symlinks, foreign owners, or group/other access)
/// or create it with owner-only `0700` permissions.
#[cfg(unix)]
pub fn validate_or_create_run_dir(run_dir: &Path) -> Result<(), String> {
    if run_dir.as_os_str().is_empty() {
        return Ok(());
    }
    let meta = match fs::symlink_metadata(run_dir) {
        Ok(m) => m,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            create(run_dir)?;
            fs::symlink_metadata(run_dir).map_err(|e| format!("stat run_dir {}: {e}", run_dir.display()))?
        }
        Err(err) => return Err(format!("stat run_dir {}: {err}", run_dir.display())),
    };

    if meta.file_type().is_symlink() {
        return Err(format!("run_dir {} must not be a symlink", run_dir.display()));
    }
    if !meta.is_dir() {
        return Err(format!("run_dir {} is not a directory", run_dir.display()));
    }
    check_access(run_dir, &meta)
}

/// Check an existing `run_dir` (no link or junction, and only the user, Windows and its administrators may
/// change what is in it), or create it for just those three. Others may be able to read in one that was
/// there, which is up to whoever made it.
#[cfg(windows)]
pub fn validate_or_create_run_dir(run_dir: &Path) -> Result<(), String> {
    if run_dir.as_os_str().is_empty() { Ok(()) } else { windows::validate_or_create(run_dir) }
}

#[cfg(unix)]
fn create(run_dir: &Path) -> Result<(), String> {
    let mut builder = DirBuilder::new();
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder
        .recursive(true)
        .create(run_dir)
        .map_err(|e| format!("create run_dir {}: {e}", run_dir.display()))?;
    fs::set_permissions(run_dir, std::os::unix::fs::PermissionsExt::from_mode(0o700))
        .map_err(|e| format!("chmod 0700 run_dir {}: {e}", run_dir.display()))?;
    Ok(())
}

#[cfg(unix)]
fn check_access(run_dir: &Path, meta: &Metadata) -> Result<(), String> {
    use std::os::unix::fs::MetadataExt;

    // SAFETY: `geteuid` has no preconditions and never fails.
    let expected_uid = unsafe { libc::geteuid() };
    if meta.uid() != expected_uid {
        return Err(format!(
            "run_dir {} is owned by uid {}, expected {expected_uid}",
            run_dir.display(),
            meta.uid()
        ));
    }

    let perms = meta.mode() & 0o777;
    if (perms & 0o077) != 0 {
        return Err(format!(
            "run_dir {} has insecure permissions {:04o} (group/other access forbidden; expected 0700)",
            run_dir.display(),
            perms
        ));
    }
    if (perms & 0o700) != 0o700 {
        return Err(format!(
            "run_dir {} has insufficient owner permissions {:04o} (expected 0700)",
            run_dir.display(),
            perms
        ));
    }
    Ok(())
}
