// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! macOS handle-relative directory packing, unpacking, confinement, and staged commit for `cp -r`.
//!
//! Uses `O_SEARCH`/`O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC`, `openat`/`mkdirat`/`unlinkat`,
//! `fchmod`, `fpathconf(_PC_CASE_SENSITIVE)`, `st_dev` mount-boundary verification (catching APFS
//! firmlinks and nested mounts), and atomic `renameatx_np(..., RENAME_EXCL)` to prevent symlink
//! traversal, case-insensitive collisions, and unintentional overwrites.

use crate::guest_exec::connect::GuestPathStyle;
#[cfg(test)]
pub(crate) use crate::guest_exec::copy_dir_put::{DirPackError, pack_dir_to_writer};
use crate::guest_exec::copy_fs::{
    AnchoredDir, AnchoredPath, CommitError, CommitGate, fchmod_fd, is_dir_mode, is_lnk_mode, random_hex,
    remote_basename, split_path_for_anchor, strip_trailing_slashes, validate_local_entry_name,
};
use guesthouse_guest_exec::pax::{MAX_DIR_DEPTH, PaxEntryHandler, PaxError};

const MODE_BITS: u32 = 0o777;
#[cfg(test)]
use guesthouse_guest_exec::pax::{PaxLimits, PaxWriter};
use guesthouse_guest_exec::{CpResult, ExecError};
use std::collections::HashSet;
use std::ffi::CStr;
use std::fs::File;
use std::io::{self, ErrorKind, Write};
use std::os::fd::{AsRawFd, OwnedFd};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, TryLockError};
#[cfg(test)]
use std::thread;
#[cfg(test)]
use std::time::{Duration, Instant};

const TEMP_DIR_CREATE_ATTEMPTS: usize = 32;
#[cfg(test)]
const CLEANUP_LOCK_WAIT: Duration = Duration::from_millis(100);
#[cfg(test)]
const CLEANUP_LOCK_POLL: Duration = Duration::from_millis(1);
pub(crate) const STAGING_DIR_CLEANUP_IN_PROGRESS: &str = "Staging folder creation was still in progress when cancelled; an unfinished staging folder (whose name starts with .gh-cp-) may still be there.";
const STAGING_ROOT_NAME: &str = "root";

/// An open local source directory handle ready for deterministic PAX tar packing.
pub(crate) struct OpenedLocalDir {
    pub(crate) dir: AnchoredDir,
    pub(crate) read_fd: OwnedFd,
    pub(crate) basename: Option<String>,
    pub(crate) root_dev: u64,
}

/// Safely opens a CLI `cp -r` local source directory without following a symlink at the target.
pub(crate) fn open_local_source_dir(local_src: &str) -> Result<OpenedLocalDir, CpResult> {
    if local_src.is_empty() {
        return Err(cp_dir_failed(ExecError::StartFailed, "The source path cannot be empty."));
    }
    if local_src.contains('\0') {
        return Err(cp_dir_failed(ExecError::StartFailed, "The source path contains a NUL byte."));
    }
    let trimmed = strip_trailing_slashes(local_src);
    let (dir, read_fd, basename) = match split_path_for_anchor(trimmed) {
        AnchoredPath::DirSelf(dir_path) => {
            let dir = AnchoredDir::open_nofollow(Path::new(dir_path)).map_err(|err| {
                if err.raw_os_error() == Some(libc::ELOOP) {
                    symlink_dir_refused(local_src)
                } else {
                    cp_dir_failed(ExecError::StartFailed, err.to_string())
                }
            })?;
            let read_fd = dir
                .open_dir_read_self()
                .map_err(|err| cp_dir_failed(ExecError::StartFailed, err.to_string()))?;
            (dir, read_fd, None)
        }
        AnchoredPath::Child { parent, name } => {
            let parent_dir = AnchoredDir::open(Path::new(parent))
                .map_err(|err| cp_dir_failed(ExecError::StartFailed, err.to_string()))?;
            match parent_dir.fstatat_nofollow(name) {
                Ok(st) if is_lnk_mode(st.st_mode) => return Err(symlink_dir_refused(local_src)),
                Ok(st) if is_dir_mode(st.st_mode) => {}
                Ok(_) => {
                    return Err(cp_dir_failed(
                        ExecError::StartFailed,
                        "Source is not a folder; omit -r to copy a single file.",
                    ));
                }
                Err(err) => return Err(cp_dir_failed(ExecError::StartFailed, err.to_string())),
            }
            let dir = match parent_dir.open_sub_dir_nofollow(name) {
                Ok(dir) => dir,
                Err(err) if err.raw_os_error() == Some(libc::ELOOP) => {
                    return Err(symlink_dir_refused(local_src));
                }
                Err(err) => return Err(cp_dir_failed(ExecError::StartFailed, err.to_string())),
            };
            let read_fd = dir
                .open_dir_read_self()
                .map_err(|err| cp_dir_failed(ExecError::StartFailed, err.to_string()))?;
            (dir, read_fd, Some(name.to_owned()))
        }
    };
    let (root_dev, _) =
        dir.dev_ino().map_err(|err| cp_dir_failed(ExecError::StartFailed, err.to_string()))?;
    Ok(OpenedLocalDir { dir, read_fd, basename, root_dev })
}

fn symlink_dir_refused(path: &str) -> CpResult {
    CpResult {
        error: Some(ExecError::StartFailed),
        message: Some("Refusing to copy symbolic link.".into()),
        files: 0,
        bytes: 0,
        skipped: vec![path.to_owned()],
    }
}

fn cp_dir_failed(error: ExecError, message: impl Into<String>) -> CpResult {
    CpResult { error: Some(error), message: Some(message.into()), files: 0, bytes: 0, skipped: Vec::new() }
}

/// Resolves a CLI `cp -r` local destination into `(parent_dir, final_name)`, refusing to
/// overwrite or merge into any existing file, folder, or symlink.
pub(crate) fn resolve_local_dir_dst(
    remote_src: &str,
    local_dst: &str,
    path_style: GuestPathStyle,
) -> Result<(AnchoredDir, String), String> {
    if local_dst.is_empty() {
        return Err("The destination path cannot be empty.".into());
    }
    if local_dst.contains('\0') {
        return Err("The destination path contains a NUL byte.".into());
    }
    let ends_with_slash = local_dst.ends_with('/');
    let trimmed = strip_trailing_slashes(local_dst);
    let remote_trimmed = match path_style {
        GuestPathStyle::Posix => remote_src.trim_end_matches('/'),
        GuestPathStyle::Windows => remote_src.trim_end_matches(['/', '\\']),
    };

    match split_path_for_anchor(trimmed) {
        AnchoredPath::DirSelf(dir_path) => {
            let dir = AnchoredDir::open(Path::new(dir_path)).map_err(|err| err.to_string())?;
            let final_name = remote_basename(remote_trimmed, path_style)?;
            ensure_target_absent(&dir, final_name)?;
            Ok((dir, final_name.to_owned()))
        }
        AnchoredPath::Child { parent, name } => {
            validate_local_entry_name(name)?;
            let parent_dir = AnchoredDir::open(Path::new(parent)).map_err(|err| err.to_string())?;
            match parent_dir.fstatat_nofollow(name) {
                Ok(st) if is_lnk_mode(st.st_mode) => {
                    Err("Destination is a symbolic link; refusing to follow or overwrite it.".into())
                }
                Ok(st) if is_dir_mode(st.st_mode) => {
                    let final_name = remote_basename(remote_trimmed, path_style)?;
                    let dir = parent_dir.open_sub_dir_nofollow(name).map_err(|err| err.to_string())?;
                    ensure_target_absent(&dir, final_name)?;
                    Ok((dir, final_name.to_owned()))
                }
                Ok(_) => Err(
                    "Destination already exists; recursive cp refuses to overwrite an existing file or folder."
                        .into(),
                ),
                Err(err) if err.kind() == ErrorKind::NotFound => {
                    if ends_with_slash {
                        return Err("Destination directory does not exist.".into());
                    }
                    Ok((parent_dir, name.to_owned()))
                }
                Err(err) => Err(err.to_string()),
            }
        }
    }
}

pub(crate) fn ensure_target_absent(parent: &AnchoredDir, name: &str) -> Result<(), String> {
    match parent.fstatat_nofollow(name) {
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
        Ok(st) if is_lnk_mode(st.st_mode) => {
            Err("Destination is a symbolic link; refusing to follow or overwrite it.".into())
        }
        Ok(_) => Err(
            "Destination already exists; recursive cp refuses to overwrite or merge into an existing path."
                .into(),
        ),
        Err(err) => Err(err.to_string()),
    }
}

struct DirStreamGuard(*mut libc::DIR);

impl Drop for DirStreamGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` is a valid `DIR*` returned by `fdopendir` and closed exactly once.
            unsafe {
                libc::closedir(self.0);
            }
        }
    }
}

/// Reads all direct child names from an open `O_RDONLY | O_DIRECTORY` descriptor in deterministic
/// byte-sorted order (excluding `.` and `..`), rejecting non-UTF-8 names cleanly.
pub(crate) fn readdir_sorted(dir_fd: &OwnedFd) -> io::Result<Vec<String>> {
    readdir_sorted_bounded(dir_fd, None, None, None)
}

pub(super) fn readdir_sorted_bounded(
    dir_fd: &OwnedFd,
    cancel: Option<&AtomicBool>,
    stop: Option<&AtomicBool>,
    max_entries: Option<u64>,
) -> io::Result<Vec<String>> {
    let is_stopped = || {
        cancel.is_some_and(|c| c.load(Ordering::Acquire)) || stop.is_some_and(|s| s.load(Ordering::Acquire))
    };
    if is_stopped() {
        return Err(io::Error::other("cancelled"));
    }
    // SAFETY: `F_DUPFD_CLOEXEC` duplicates an open directory descriptor with CLOEXEC.
    let dup = unsafe { libc::fcntl(dir_fd.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) };
    if dup < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: rewind the duplicated directory stream offset before `fdopendir`.
    let _ = unsafe { libc::lseek(dup, 0, libc::SEEK_SET) };
    // SAFETY: `fdopendir` takes ownership of `dup` on success.
    let dirp = unsafe { libc::fdopendir(dup) };
    if dirp.is_null() {
        let err = io::Error::last_os_error();
        // SAFETY: `fdopendir` failed, so `dup` is still owned here and must be closed.
        unsafe {
            libc::close(dup);
        }
        return Err(err);
    }
    let _guard = DirStreamGuard(dirp);
    let mut names = Vec::new();
    loop {
        if is_stopped() {
            return Err(io::Error::other("cancelled"));
        }
        // SAFETY: reset thread-local `errno` before calling `readdir` to distinguish EOF from error.
        unsafe {
            *libc::__error() = 0;
        }
        // SAFETY: `dirp` is a live `DIR*` exclusively owned by this function.
        let entry = unsafe { libc::readdir(dirp) };
        if entry.is_null() {
            // SAFETY: read thread-local `errno` immediately after `readdir` returned NULL.
            let errno = unsafe { *libc::__error() };
            if errno != 0 {
                return Err(io::Error::from_raw_os_error(errno));
            }
            break;
        }
        // SAFETY: `entry` is non-null and `d_name` is a NUL-terminated C string in `dirent`.
        let c_name = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) };
        let bytes = c_name.to_bytes();
        if bytes == b"." || bytes == b".." {
            continue;
        }
        if max_entries.is_some_and(|limit| (names.len() as u64) >= limit) {
            return Err(io::Error::new(ErrorKind::FileTooLarge, "directory entry limit exceeded"));
        }
        let name = std::str::from_utf8(bytes)
            .map_err(|_| io::Error::new(ErrorKind::InvalidData, "folder contains a non-UTF-8 file name"))?;
        names.push(name.to_owned());
    }
    names.sort();
    Ok(names)
}

/// Clears every child strictly inside an already-open directory handle without following symlinks
/// or crossing filesystem device boundaries (`st_dev == expected_dev`).
fn clear_dir_contents(dir: &AnchoredDir, expected_dev: u64, depth: usize) -> io::Result<()> {
    if depth > MAX_DIR_DEPTH + 4 {
        return Err(io::Error::new(ErrorKind::InvalidData, "staging cleanup exceeded maximum depth"));
    }
    let (dev, _) = dir.dev_ino()?;
    if dev != expected_dev {
        return Err(io::Error::other("staging cleanup refused to cross filesystem boundary"));
    }
    let _ = dir.fchmod_self(0o700);
    let read_fd = dir.open_dir_read_self()?;
    let children = readdir_sorted(&read_fd)?;
    drop(read_fd);
    for child in children {
        match dir.fstatat_nofollow(&child) {
            Ok(st) if is_dir_mode(st.st_mode) => {
                if (st.st_dev as u64) != expected_dev {
                    return Err(io::Error::other("staging cleanup refused to cross filesystem boundary"));
                }
                let child_dir = match dir.open_sub_dir_nofollow(&child) {
                    Ok(opened) => opened,
                    Err(err) if err.kind() == ErrorKind::NotFound => continue,
                    Err(err) if err.kind() == ErrorKind::PermissionDenied => {
                        dir.chmod_child_nofollow(&child, 0o700)?;
                        dir.open_sub_dir_nofollow(&child)?
                    }
                    Err(err) => return Err(err),
                };
                let (cdev, cino) = child_dir.dev_ino()?;
                if cdev != expected_dev || cino != st.st_ino {
                    return Err(io::Error::other("staging directory changed during cleanup"));
                }
                clear_dir_contents(&child_dir, expected_dev, depth + 1)?;
                drop(child_dir);
                match dir.unlinkat_flags(&child, libc::AT_REMOVEDIR) {
                    Ok(()) => {}
                    Err(err) if err.kind() == ErrorKind::NotFound => {}
                    Err(err) => return Err(err),
                }
            }
            Ok(_) => match dir.unlinkat_flags(&child, 0) {
                Ok(()) => {}
                Err(err) if err.kind() == ErrorKind::NotFound => {}
                Err(err) => return Err(err),
            },
            Err(err) if err.kind() == ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

/// Recursively deletes a directory strictly beneath `parent` without following symlinks or
/// crossing filesystem boundaries, relaxing owner permissions on locked folders (`0o555`/`0o000`).
#[cfg(test)]
pub(crate) fn remove_dir_tree_at(parent: &AnchoredDir, name: &str) -> io::Result<()> {
    let dir = match parent.open_sub_dir_nofollow(name) {
        Ok(dir) => dir,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(()),
        Err(err) if err.kind() == ErrorKind::PermissionDenied => {
            parent.chmod_child_nofollow(name, 0o700)?;
            parent.open_sub_dir_nofollow(name)?
        }
        Err(err) => return Err(err),
    };
    let (dev, _) = dir.dev_ino()?;
    clear_dir_contents(&dir, dev, 0)?;
    drop(dir);
    match parent.unlinkat_flags(name, libc::AT_REMOVEDIR) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

/// Removes an empty container entry from `parent` only when `(st_dev, st_ino)` still matches the
/// container we created, so a replacement directory placed at the same name is never deleted.
fn remove_container_if_same(
    parent: &AnchoredDir,
    name: &str,
    expected_dev: u64,
    expected_ino: u64,
) -> io::Result<()> {
    match parent.fstatat_nofollow(name) {
        Ok(st) if (st.st_dev as u64, st.st_ino) == (expected_dev, expected_ino) => {
            match parent.unlinkat_flags(name, libc::AT_REMOVEDIR) {
                Ok(()) => Ok(()),
                Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
                Err(err) => Err(err),
            }
        }
        Ok(_) => Ok(()),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

#[derive(Clone)]
struct StagedContainer {
    parent: AnchoredDir,
    container_dir: AnchoredDir,
    container_name: String,
    container_dev: u64,
    container_ino: u64,
    root_dir: AnchoredDir,
    root_ino: u64,
}

fn remove_staged_container(staged: &StagedContainer) -> io::Result<()> {
    clear_dir_contents(&staged.root_dir, staged.container_dev, 0)?;
    remove_container_if_same(
        &staged.container_dir,
        STAGING_ROOT_NAME,
        staged.container_dev,
        staged.root_ino,
    )?;
    remove_container_if_same(
        &staged.parent,
        &staged.container_name,
        staged.container_dev,
        staged.container_ino,
    )
}

/// Verifies that an opened staging directory is genuinely an empty `0o700` directory owned by this
/// effective user on `expected_dev` before trusting it for any nested creation or cleanup.
fn verify_fresh_empty_dir(dir: &AnchoredDir, expected_dev: u64) -> io::Result<u64> {
    let st = dir.fstat_self()?;
    // SAFETY: `geteuid` takes no arguments and cannot fail.
    let euid = unsafe { libc::geteuid() };
    if !is_dir_mode(st.st_mode)
        || st.st_uid != euid
        || (st.st_mode as u32 & 0o777) != 0o700
        || (st.st_dev as u64) != expected_dev
        || st.st_nlink > 2
    {
        return Err(io::Error::new(ErrorKind::AlreadyExists, "staging directory identity changed"));
    }
    let read_fd = dir.open_dir_read_self()?;
    if !readdir_sorted(&read_fd)?.is_empty() {
        return Err(io::Error::new(ErrorKind::AlreadyExists, "staging directory is not empty"));
    }
    Ok(st.st_ino)
}

#[derive(Default)]
struct StagedDirCleanupState {
    cancelled: bool,
    staged: Option<StagedContainer>,
    cleanup_error: Option<String>,
}

struct StagedDirCleanupInner {
    cancel_requested: AtomicBool,
    state: Mutex<StagedDirCleanupState>,
}

/// Shared handle coordinating synchronous recursive cleanup of an exclusive `.gh-cp-*.tmp` folder.
#[derive(Clone)]
pub(crate) struct StagedDirCleanup {
    inner: Arc<StagedDirCleanupInner>,
}

impl Default for StagedDirCleanup {
    fn default() -> Self {
        Self::new()
    }
}

impl StagedDirCleanup {
    pub(crate) fn new() -> Self {
        Self {
            inner: Arc::new(StagedDirCleanupInner {
                cancel_requested: AtomicBool::new(false),
                state: Mutex::new(StagedDirCleanupState::default()),
            }),
        }
    }

    pub(crate) fn request_cancel(&self) {
        self.inner.cancel_requested.store(true, Ordering::Release);
    }

    pub(crate) fn is_cancelled(&self) -> bool {
        self.inner.cancel_requested.load(Ordering::Acquire)
    }

    fn lock_state(&self) -> MutexGuard<'_, StagedDirCleanupState> {
        self.inner.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    #[cfg(test)]
    fn lock_state_bounded(&self, timeout: Duration) -> Option<MutexGuard<'_, StagedDirCleanupState>> {
        let deadline = Instant::now() + timeout;
        loop {
            match self.inner.state.try_lock() {
                Ok(guard) => return Some(guard),
                Err(TryLockError::Poisoned(err)) => return Some(err.into_inner()),
                Err(TryLockError::WouldBlock) => {
                    let remaining =
                        deadline.checked_duration_since(Instant::now()).filter(|d| !d.is_zero())?;
                    thread::sleep(remaining.min(CLEANUP_LOCK_POLL));
                }
            }
        }
    }

    pub(crate) fn disarm(&self) {
        self.lock_state().staged = None;
    }

    fn record_failure_locked(guard: &mut StagedDirCleanupState, temp_name: &str, err: &io::Error) {
        let msg = format!(
            "Unfinished staging folder {temp_name} could not be removed ({err}) and may still be there."
        );
        guard.cleanup_error.get_or_insert(msg);
    }

    fn record_failure(&self, temp_name: &str, err: &io::Error) {
        Self::record_failure_locked(&mut self.lock_state(), temp_name, err);
    }

    pub(crate) fn last_error(&self) -> Option<String> {
        match self.inner.state.try_lock() {
            Ok(guard) => guard.cleanup_error.clone(),
            Err(TryLockError::Poisoned(err)) => err.into_inner().cleanup_error.clone(),
            Err(TryLockError::WouldBlock) => Some(STAGING_DIR_CLEANUP_IN_PROGRESS.to_owned()),
        }
    }

    fn remove_locked(guard: &mut StagedDirCleanupState) -> Result<(), String> {
        let Some(staged) = guard.staged.clone() else {
            return guard.cleanup_error.clone().map_or(Ok(()), Err);
        };
        match remove_staged_container(&staged) {
            Ok(()) => {
                guard.staged = None;
                guard.cleanup_error = None;
                Ok(())
            }
            Err(err) => {
                let msg = format!(
                    "Unfinished staging folder {} could not be removed ({err}) and may still be there.",
                    staged.container_name
                );
                guard.cleanup_error = Some(msg.clone());
                Err(msg)
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn cleanup(&self) -> Result<(), String> {
        self.inner.cancel_requested.store(true, Ordering::Release);
        let Some(mut guard) = self.lock_state_bounded(CLEANUP_LOCK_WAIT) else {
            return Err(STAGING_DIR_CLEANUP_IN_PROGRESS.to_owned());
        };
        guard.cancelled = true;
        Self::remove_locked(&mut guard)
    }
}

/// Handle-confined staging directory sink driven by `PaxUnpacker`, committed atomically from a
/// held private staging container via `renameatx_np(RENAME_EXCL)` only after verified EOF + `RESULT`.
pub(crate) struct AnchoredDirSink {
    parent: AnchoredDir,
    final_name: String,
    staging: Option<(StagedContainer, AnchoredDir)>,
    /// The folders made so far, spelled as the archive did. APFS takes `Ä` for `ä` and either Unicode
    /// form for the other, so a folder that is there under a name not in here is another one's.
    made_dirs: HashSet<String>,
    dir_modes: Vec<(Vec<String>, u32)>,
    active_file: Option<(File, u32)>,
    cleanup: StagedDirCleanup,
    gate: CommitGate,
}

impl AnchoredDirSink {
    pub(crate) fn new(
        parent: AnchoredDir,
        final_name: String,
        cleanup: StagedDirCleanup,
        gate: CommitGate,
    ) -> Self {
        Self {
            parent,
            final_name,
            staging: None,
            made_dirs: HashSet::new(),
            dir_modes: Vec::new(),
            active_file: None,
            cleanup,
            gate,
        }
    }

    pub(crate) fn ensure_staging(&mut self) -> Result<(), PaxError> {
        if self.cleanup.is_cancelled() || self.gate.is_cancelled() {
            return Err(PaxError::Io("cancelled".into()));
        }
        if self.staging.is_some() {
            return Ok(());
        }
        ensure_target_absent(&self.parent, &self.final_name).map_err(PaxError::Io)?;
        let (parent_dev, _) = self.parent.dev_ino().map_err(|e| PaxError::Io(e.to_string()))?;
        for _ in 0..TEMP_DIR_CREATE_ATTEMPTS {
            let candidate = format!(".gh-cp-{}.tmp", random_hex(8).map_err(|e| PaxError::Io(e.to_string()))?);
            let mut guard = self.cleanup.lock_state();
            if guard.cancelled || self.cleanup.is_cancelled() || self.gate.is_cancelled() {
                return Err(PaxError::Io("cancelled".into()));
            }
            match self.parent.mkdirat_in(&candidate, 0o700) {
                Ok(()) => {}
                Err(err) if err.kind() == ErrorKind::AlreadyExists => continue,
                Err(err) => return Err(PaxError::Io(err.to_string())),
            }
            // Only genuine name collisions above retry; post-creation failures propagate immediately
            // without deleting unverified entries, and verified container cleanup errors are recorded.
            let container_dir =
                self.parent.open_sub_dir_nofollow(&candidate).map_err(|e| PaxError::Io(e.to_string()))?;
            let container_ino = verify_fresh_empty_dir(&container_dir, parent_dev)
                .map_err(|e| PaxError::Io(e.to_string()))?;
            if let Err(err) = container_dir.mkdirat_in(STAGING_ROOT_NAME, 0o700) {
                if let Err(rm_err) =
                    remove_container_if_same(&self.parent, &candidate, parent_dev, container_ino)
                {
                    StagedDirCleanup::record_failure_locked(&mut guard, &candidate, &rm_err);
                }
                return Err(PaxError::Io(err.to_string()));
            }
            let root_dir = match container_dir.open_sub_dir_nofollow(STAGING_ROOT_NAME) {
                Ok(dir) => dir,
                Err(err) => {
                    if let Err(rm_err) =
                        remove_container_if_same(&self.parent, &candidate, parent_dev, container_ino)
                    {
                        StagedDirCleanup::record_failure_locked(&mut guard, &candidate, &rm_err);
                    }
                    return Err(PaxError::Io(err.to_string()));
                }
            };
            let root_ino = match verify_fresh_empty_dir(&root_dir, parent_dev) {
                Ok(ino) => ino,
                Err(err) => {
                    if let Err(rm_err) =
                        remove_container_if_same(&self.parent, &candidate, parent_dev, container_ino)
                    {
                        StagedDirCleanup::record_failure_locked(&mut guard, &candidate, &rm_err);
                    }
                    return Err(PaxError::Io(err.to_string()));
                }
            };
            let staged = StagedContainer {
                parent: self.parent.clone(),
                container_dir,
                container_name: candidate,
                container_dev: parent_dev,
                container_ino,
                root_dir: root_dir.clone(),
                root_ino,
            };
            guard.staged = Some(staged.clone());
            if guard.cancelled || self.cleanup.is_cancelled() || self.gate.is_cancelled() {
                let _ = StagedDirCleanup::remove_locked(&mut guard);
                return Err(PaxError::Io("cancelled".into()));
            }
            drop(guard);
            self.staging = Some((staged, root_dir));
            return Ok(());
        }
        Err(PaxError::Io("could not allocate unique staging folder".into()))
    }

    /// Opens the staging folder's subfolder `components`, making those of them that aren't there yet.
    fn walk_or_create(&mut self, components: &[&str]) -> Result<AnchoredDir, PaxError> {
        self.ensure_staging()?;
        let (staged, root_dir) = self.staging.as_ref().expect("staging initialized");
        let staging_dev = staged.container_dev;
        let mut current = root_dir.clone();
        let mut rel = String::new();
        for &part in components {
            if !rel.is_empty() {
                rel.push('/');
            }
            rel.push_str(part);
            if !self.made_dirs.contains(&rel) {
                current.mkdirat_in(part, 0o700).map_err(|err| create_error(&err, &rel))?;
                self.made_dirs.insert(rel.clone());
            }
            let next = current.open_sub_dir_nofollow(part).map_err(|e| PaxError::Io(e.to_string()))?;
            let (dev, _) = next.dev_ino().map_err(|e| PaxError::Io(e.to_string()))?;
            if dev != staging_dev {
                return Err(PaxError::UnsafePath("directory crossed mount boundary".into()));
            }
            current = next;
        }
        Ok(current)
    }

    pub(crate) fn commit(&mut self, is_cancelled: &dyn Fn() -> bool) -> Result<(), CommitError> {
        if self.active_file.is_some() {
            return Err(CommitError::Io(io::Error::other("unfinished file entry at commit")));
        }
        self.ensure_staging().map_err(|e| CommitError::Io(io::Error::other(e.to_string())))?;
        if is_cancelled() || self.cleanup.is_cancelled() {
            return Err(CommitError::Cancelled);
        }
        let (staged, root_dir) = self.staging.as_ref().expect("staging initialized").clone();
        let staging_dev = staged.container_dev;

        // Apply explicit directory modes deepest-first so read-only dirs (e.g. 0o555) do not
        // prevent creating or chmodding their own children.
        let mut modes = std::mem::take(&mut self.dir_modes);
        modes.sort_by_key(|a| std::cmp::Reverse(a.0.len()));
        for (parts, mode) in modes {
            if is_cancelled() || self.cleanup.is_cancelled() {
                return Err(CommitError::Cancelled);
            }
            let mut cur = root_dir.clone();
            for part in &parts {
                cur = cur.open_sub_dir_nofollow(part).map_err(CommitError::Io)?;
                let (dev, _) = cur.dev_ino().map_err(CommitError::Io)?;
                if dev != staging_dev {
                    return Err(CommitError::Io(io::Error::other("staging dir crossed mount boundary")));
                }
            }
            cur.fchmod_self(mode & MODE_BITS).map_err(CommitError::Io)?;
        }

        if is_cancelled() || self.cleanup.is_cancelled() {
            return Err(CommitError::Cancelled);
        }
        ensure_target_absent(&self.parent, &self.final_name)
            .map_err(|msg| CommitError::Io(io::Error::other(msg)))?;
        // Verify the inner staged `root` still matches our pinned (dev, ino) before publishing.
        let src_ok = staged.container_dir.fstatat_nofollow(STAGING_ROOT_NAME).is_ok_and(|st| {
            is_dir_mode(st.st_mode) && (st.st_dev as u64, st.st_ino) == (staging_dev, staged.root_ino)
        });
        if !src_ok {
            return Err(CommitError::Io(io::Error::new(
                ErrorKind::AlreadyExists,
                "staging root directory changed before commit",
            )));
        }
        if !self.gate.claim_commit() {
            return Err(CommitError::Cancelled);
        }
        match self.parent.rename_from_dir_excl(&staged.container_dir, STAGING_ROOT_NAME, &self.final_name) {
            Ok(()) => {
                let verify = self.parent.fstatat_nofollow(&self.final_name);
                drop(root_dir);
                match verify {
                    Ok(st)
                        if is_dir_mode(st.st_mode)
                            && (st.st_dev as u64, st.st_ino) == (staging_dev, staged.root_ino) =>
                    {
                        self.cleanup.disarm();
                        let _ = self.staging.take();
                        if let Err(rm_err) = remove_container_if_same(
                            &staged.parent,
                            &staged.container_name,
                            staged.container_dev,
                            staged.container_ino,
                        ) {
                            self.cleanup.record_failure(&staged.container_name, &rm_err);
                        }
                        Ok(())
                    }
                    Ok(_) => {
                        // Confirmed foreign target at `final_name`: safe to clean only our held `root_dir`.
                        if let Err(rm_err) = remove_staged_container(&staged) {
                            self.cleanup.record_failure(&staged.container_name, &rm_err);
                        } else {
                            self.cleanup.disarm();
                        }
                        let _ = self.staging.take();
                        Err(CommitError::Io(io::Error::new(
                            ErrorKind::AlreadyExists,
                            "published directory identity mismatch",
                        )))
                    }
                    Err(stat_err) => {
                        // Lookup failed after a successful rename: `root_dir` may now be the published
                        // destination, so never clear `root_dir`; only disarm and remove the empty container.
                        self.cleanup.disarm();
                        let _ = self.staging.take();
                        if let Err(rm_err) = remove_container_if_same(
                            &staged.parent,
                            &staged.container_name,
                            staged.container_dev,
                            staged.container_ino,
                        ) {
                            self.cleanup.record_failure(&staged.container_name, &rm_err);
                        }
                        Err(CommitError::Io(stat_err))
                    }
                }
            }
            Err(err) => {
                drop(root_dir);
                if let Err(rm_err) = remove_staged_container(&staged) {
                    self.cleanup.record_failure(&staged.container_name, &rm_err);
                } else {
                    self.cleanup.disarm();
                }
                let _ = self.staging.take();
                Err(CommitError::Io(err))
            }
        }
    }
}

/// The staging folder is ours alone, so what is there already came from the archive under another name.
fn create_error(err: &io::Error, rel_path: &str) -> PaxError {
    if err.kind() == ErrorKind::AlreadyExists {
        PaxError::DuplicatePath(rel_path.to_owned())
    } else {
        PaxError::Io(err.to_string())
    }
}

impl PaxEntryHandler for AnchoredDirSink {
    fn on_dir(&mut self, components: &[&str], mode: u32) -> Result<(), PaxError> {
        self.walk_or_create(components)?;
        self.dir_modes.push((components.iter().copied().map(str::to_owned).collect(), mode & MODE_BITS));
        Ok(())
    }

    fn begin_file(&mut self, components: &[&str], _size: u64, mode: u32) -> Result<(), PaxError> {
        if self.active_file.is_some() {
            return Err(PaxError::Malformed("nested file start".into()));
        }
        let (&leaf, parents) =
            components.split_last().ok_or_else(|| PaxError::UnsafePath("empty file path".into()))?;
        let parent_dir = self.walk_or_create(parents)?;
        let rel_path = components.join("/");
        let fd = parent_dir
            .open_file_create_excl_nofollow(leaf, 0o600)
            .map_err(|err| create_error(&err, &rel_path))?;
        self.active_file = Some((File::from(fd), mode & MODE_BITS));
        Ok(())
    }

    fn write_file_chunk(&mut self, chunk: &[u8]) -> Result<(), PaxError> {
        if self.cleanup.is_cancelled() || self.gate.is_cancelled() {
            return Err(PaxError::Io("cancelled".into()));
        }
        let Some((file, _)) = self.active_file.as_mut() else {
            return Err(PaxError::Malformed("file data without active file".into()));
        };
        file.write_all(chunk).map_err(|e| PaxError::Io(e.to_string()))
    }

    fn end_file(&mut self) -> Result<(), PaxError> {
        let Some((mut file, mode)) = self.active_file.take() else {
            return Err(PaxError::Malformed("file end without active file".into()));
        };
        file.flush().map_err(|e| PaxError::Io(e.to_string()))?;
        let fd = OwnedFd::from(file);
        fchmod_fd(&fd, mode).map_err(|e| PaxError::Io(e.to_string()))?;
        let file = File::from(fd);
        file.sync_all().map_err(|e| PaxError::Io(e.to_string()))?;
        Ok(())
    }
}

impl Drop for AnchoredDirSink {
    fn drop(&mut self) {
        drop(self.active_file.take());
        if let Some((_staged, root_dir)) = self.staging.take() {
            drop(root_dir);
            let mut guard = self.cleanup.lock_state();
            if guard.staged.is_some() {
                let _ = StagedDirCleanup::remove_locked(&mut guard);
            }
        }
    }
}

#[cfg(test)]
#[path = "copy_dir_confinement_tests.rs"]
mod confinement_tests;
