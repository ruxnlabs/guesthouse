// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! macOS handle-relative directory confinement and atomic file staging for single-file guest `cp`.
//!
//! Darwin does not expose Linux `openat2`/`O_TMPFILE`/`/proc/self/fd`. Confinement is enforced via:
//! - Directory handles opened with `O_RDONLY | O_DIRECTORY | O_CLOEXEC` (and `O_NOFOLLOW` on
//!   allowlist roots and every traversed child component).
//! - Path verification via `fcntl(fd, F_GETPATH)` cross-checked by `(st_dev, st_ino)` against
//!   `fs::symlink_metadata` to prove the open directory has not been unlinked or replaced.
//! - Exclusive named temp staging via `openat(dir_fd, ".gh-cp-<hex>.tmp", O_WRONLY | O_CREAT |
//!   O_EXCL | O_NOFOLLOW | O_CLOEXEC, 0o600)` guarded by [`StagedFileCleanup`] and [`CommitGate`].

use crate::guest_exec::connect::GuestPathStyle;
use guesthouse_guest_exec::paths::{validate_file_name, validate_untrusted_rel_path};
use guesthouse_guest_exec::{CpResult, CpResultPayload, ExecError};
use std::ffi::{CStr, CString};
use std::fs::{self, File};
use std::io::{self, ErrorKind, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, TryLockError};
use std::thread;
use std::time::{Duration, Instant};

const GATE_OPEN: u8 = 0;
const GATE_COMMITTING: u8 = 1;
const GATE_CANCELLED: u8 = 2;

const TEMP_CREATE_ATTEMPTS: usize = 32;
const CLEANUP_LOCK_WAIT: Duration = Duration::from_millis(100);
const CLEANUP_LOCK_POLL: Duration = Duration::from_millis(1);

pub(crate) const FOLDER_UNSUPPORTED_MESSAGE: &str =
    "The source is a folder. Use -r or --recursive to copy it.";
pub(crate) const PUT_UNCONFIRMED_CLEANUP_WARNING: &str =
    "Guest cleanup was not confirmed; an unfinished temporary file (.gh-cp-*) may still remain on the guest.";
pub(crate) const STAGING_CREATION_IN_PROGRESS_WARNING: &str = "Staging file creation was still in progress when cancelled; an unfinished staging file (whose name starts with .gh-cp-) may still be there.";

/// Receives streamed bytes for a `CpGet` transfer and commits them only on verified EOF + `RESULT`.
pub(crate) trait CpSink: Send {
    fn prepare(&mut self) -> io::Result<()>;
    fn write_chunk(&mut self, bytes: &[u8]) -> io::Result<()>;
    fn commit(&mut self, is_cancelled: &dyn Fn() -> bool, gate: &CommitGate) -> Result<(), CommitError>;
    fn staged_cleanup(&self) -> Option<StagedFileCleanup> {
        None
    }
    fn set_gate(&mut self, _gate: CommitGate) {}
}

#[derive(Debug)]
pub(crate) enum CommitError {
    Cancelled,
    Io(io::Error),
}

/// Atomic point-of-no-return gate synchronizing final `renameat` with host cancellation.
#[derive(Clone, Debug)]
pub(crate) struct CommitGate {
    state: Arc<AtomicU8>,
}

impl Default for CommitGate {
    fn default() -> Self {
        Self::new()
    }
}

impl CommitGate {
    pub(crate) fn new() -> Self {
        Self { state: Arc::new(AtomicU8::new(GATE_OPEN)) }
    }

    pub(crate) fn claim_commit(&self) -> bool {
        self.state.compare_exchange(GATE_OPEN, GATE_COMMITTING, Ordering::AcqRel, Ordering::Acquire).is_ok()
    }

    pub(crate) fn try_cancel(&self) -> bool {
        match self.state.compare_exchange(GATE_OPEN, GATE_CANCELLED, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) | Err(GATE_CANCELLED) => true,
            Err(_) => false,
        }
    }

    pub(crate) fn is_cancelled(&self) -> bool {
        self.state.load(Ordering::Acquire) == GATE_CANCELLED
    }
}

#[derive(Default)]
struct StagedCleanupState {
    cancelled: bool,
    staged: Option<(AnchoredDir, String)>,
    cleanup_error: Option<String>,
}

struct StagedCleanupInner {
    cancel_requested: AtomicBool,
    state: Mutex<StagedCleanupState>,
}

/// Shared handle coordinating synchronous `unlinkat` cleanup of an exclusive staged temp file.
#[derive(Clone)]
pub(crate) struct StagedFileCleanup {
    inner: Arc<StagedCleanupInner>,
}

impl Default for StagedFileCleanup {
    fn default() -> Self {
        Self::new()
    }
}

impl StagedFileCleanup {
    pub(crate) fn new() -> Self {
        Self {
            inner: Arc::new(StagedCleanupInner {
                cancel_requested: AtomicBool::new(false),
                state: Mutex::new(StagedCleanupState::default()),
            }),
        }
    }

    pub(crate) fn is_cancelled(&self) -> bool {
        self.inner.cancel_requested.load(Ordering::Acquire)
    }

    fn lock_state(&self) -> MutexGuard<'_, StagedCleanupState> {
        self.inner.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn lock_state_bounded(&self, timeout: Duration) -> Option<MutexGuard<'_, StagedCleanupState>> {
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

    fn record_unlink_failure(&self, temp_name: &str, err: &io::Error) {
        let msg = format!(
            "Unfinished staging file {temp_name} could not be removed ({err}) and may still be there."
        );
        self.lock_state().cleanup_error.get_or_insert(msg);
    }

    pub(crate) fn last_error(&self) -> Option<String> {
        match self.inner.state.try_lock() {
            Ok(guard) => guard.cleanup_error.clone(),
            Err(TryLockError::Poisoned(err)) => err.into_inner().cleanup_error.clone(),
            Err(TryLockError::WouldBlock) => Some(STAGING_CREATION_IN_PROGRESS_WARNING.to_owned()),
        }
    }

    fn unlink_locked(guard: &mut StagedCleanupState) -> Result<(), String> {
        let Some((dir, temp_name)) = guard.staged.clone() else {
            return guard.cleanup_error.clone().map_or(Ok(()), Err);
        };
        match unlinkat_in(&dir, &temp_name) {
            Ok(()) => {
                guard.staged = None;
                guard.cleanup_error = None;
                Ok(())
            }
            Err(err) if err.kind() == ErrorKind::NotFound => {
                guard.staged = None;
                guard.cleanup_error = None;
                Ok(())
            }
            Err(err) => {
                let msg = format!(
                    "Unfinished staging file {temp_name} could not be removed ({err}) and may still be there."
                );
                guard.cleanup_error = Some(msg.clone());
                Err(msg)
            }
        }
    }

    pub(crate) fn cleanup(&self) -> Result<(), String> {
        self.inner.cancel_requested.store(true, Ordering::Release);
        let Some(mut guard) = self.lock_state_bounded(CLEANUP_LOCK_WAIT) else {
            return Err(STAGING_CREATION_IN_PROGRESS_WARNING.to_owned());
        };
        guard.cancelled = true;
        Self::unlink_locked(&mut guard)
    }
}

/// Darwin open flag for opening a directory for traversal only (`O_EXEC | O_DIRECTORY`), allowing
/// search-only drop-box folders (`0o300`) to be opened without read permission.
const DARWIN_O_SEARCH: libc::c_int = 0x4000_0000 | libc::O_DIRECTORY;

/// An open macOS directory handle (`O_SEARCH | O_CLOEXEC`).
#[derive(Clone)]
pub(crate) struct AnchoredDir {
    fd: Arc<OwnedFd>,
}

impl AnchoredDir {
    pub(crate) fn from_fd(fd: OwnedFd) -> Self {
        Self { fd: Arc::new(fd) }
    }

    pub(crate) fn dev_ino(&self) -> io::Result<(u64, u64)> {
        let st = fstat_fd(&self.fd)?;
        Ok((st.st_dev as u64, st.st_ino as u64))
    }

    /// Returns `true` when this directory sits on a case-insensitive filesystem (e.g. default APFS).
    pub(crate) fn is_case_insensitive(&self) -> bool {
        // SAFETY: `self.fd` is a valid open directory fd and `_PC_CASE_SENSITIVE` is a valid Darwin pathconf key.
        let val = unsafe { libc::fpathconf(self.fd.as_raw_fd(), libc::_PC_CASE_SENSITIVE) };
        val == 0
    }

    /// Reopens this directory handle with `O_RDONLY | O_DIRECTORY | O_CLOEXEC` for `fdopendir`,
    /// cross-checking `(st_dev, st_ino)` against the original handle.
    pub(crate) fn open_dir_read_self(&self) -> io::Result<OwnedFd> {
        let expected = self.dev_ino()?;
        let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC;
        // SAFETY: `self.fd` is a valid directory fd and `c"."` is NUL-terminated.
        let raw = unsafe { libc::openat(self.fd.as_raw_fd(), c".".as_ptr(), flags) };
        if raw < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `raw` is a newly acquired, unique file descriptor.
        let owned = unsafe { OwnedFd::from_raw_fd(raw) };
        let st = fstat_fd(&owned)?;
        if (st.st_dev as u64, st.st_ino as u64) != expected {
            return Err(io::Error::new(ErrorKind::NotFound, "The folder was moved or replaced."));
        }
        Ok(owned)
    }

    pub(crate) fn fstat_self(&self) -> io::Result<libc::stat> {
        fstat_fd(&self.fd)
    }

    /// Opens a child directory component with `O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC`.
    pub(crate) fn open_sub_dir_read_nofollow(&self, component: &str) -> io::Result<OwnedFd> {
        validate_single_component(component)?;
        let c_name = cstring_component(component)?;
        let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
        // SAFETY: `self.fd` is a valid open directory fd and `c_name` is NUL-terminated.
        let raw = unsafe { libc::openat(self.fd.as_raw_fd(), c_name.as_ptr(), flags) };
        if raw < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `raw` is a newly acquired, unique file descriptor.
        Ok(unsafe { OwnedFd::from_raw_fd(raw) })
    }

    /// Creates a new regular file exclusively beneath this handle without following symlinks.
    pub(crate) fn open_file_create_excl_nofollow(&self, component: &str, mode: u32) -> io::Result<OwnedFd> {
        validate_single_component(component)?;
        let c_name = cstring_component(component)?;
        let flags = libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC;
        // SAFETY: `self.fd` is a valid open directory fd and `c_name` is NUL-terminated.
        let raw = unsafe {
            libc::openat(self.fd.as_raw_fd(), c_name.as_ptr(), flags, (mode & 0o777) as libc::c_uint)
        };
        if raw < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `raw` is a newly acquired, unique file descriptor.
        Ok(unsafe { OwnedFd::from_raw_fd(raw) })
    }

    pub(crate) fn mkdirat_in(&self, component: &str, mode: u32) -> io::Result<()> {
        validate_single_component(component)?;
        let c_name = cstring_component(component)?;
        // SAFETY: `self.fd` is a valid directory fd and `c_name` is NUL-terminated.
        let rc =
            unsafe { libc::mkdirat(self.fd.as_raw_fd(), c_name.as_ptr(), (mode & 0o777) as libc::mode_t) };
        if rc != 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
    }

    pub(crate) fn unlinkat_flags(&self, component: &str, flags: libc::c_int) -> io::Result<()> {
        validate_single_component(component)?;
        let c_name = cstring_component(component)?;
        // SAFETY: `self.fd` is a valid directory fd and `c_name` is NUL-terminated.
        let rc = unsafe { libc::unlinkat(self.fd.as_raw_fd(), c_name.as_ptr(), flags) };
        if rc != 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
    }

    /// Atomically moves `from` inside `src_dir` to `to` inside `self`, refusing to replace an
    /// existing entry via Darwin `renameatx_np(..., RENAME_EXCL)`. Never falls back to an
    /// overwrite-capable `renameat`.
    pub(crate) fn rename_from_dir_excl(&self, src_dir: &AnchoredDir, from: &str, to: &str) -> io::Result<()> {
        validate_single_component(from)?;
        validate_single_component(to)?;
        let c_from = cstring_component(from)?;
        let c_to = cstring_component(to)?;
        // SAFETY: both directory fds are valid and both names are NUL-terminated.
        let rc = unsafe {
            libc::renameatx_np(
                src_dir.fd.as_raw_fd(),
                c_from.as_ptr(),
                self.fd.as_raw_fd(),
                c_to.as_ptr(),
                libc::RENAME_EXCL,
            )
        };
        if rc == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
    }

    /// Sets a child's permissions by name (`AT_SYMLINK_NOFOLLOW`), for a folder that can't be opened:
    /// `O_SEARCH` needs its `x`, even for its owner.
    pub(crate) fn chmod_child_nofollow(&self, component: &str, mode: u32) -> io::Result<()> {
        validate_single_component(component)?;
        let c_name = cstring_component(component)?;
        let mode = (mode & 0o777) as libc::mode_t;
        // SAFETY: `self.fd` is a valid directory fd and `c_name` is NUL-terminated.
        let rc =
            unsafe { libc::fchmodat(self.fd.as_raw_fd(), c_name.as_ptr(), mode, libc::AT_SYMLINK_NOFOLLOW) };
        if rc != 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
    }

    pub(crate) fn fchmod_self(&self, mode: u32) -> io::Result<()> {
        fchmod_fd(&self.fd, mode)
    }

    /// Opens a directory allowing symlinks along ancestor components (used for CLI `cp` parents,
    /// where macOS paths commonly traverse `/tmp -> /private/tmp`).
    pub(crate) fn open(folder: &Path) -> io::Result<Self> {
        let c_path = path_to_cstring(folder)?;
        let flags = DARWIN_O_SEARCH | libc::O_CLOEXEC;
        // SAFETY: `c_path` is a valid NUL-terminated string.
        let raw = unsafe { libc::open(c_path.as_ptr(), flags) };
        if raw < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `raw` is a newly acquired, unique open file descriptor.
        Ok(Self::from_fd(unsafe { OwnedFd::from_raw_fd(raw) }))
    }

    /// Opens a directory refusing a symbolic link at the final component (`O_NOFOLLOW`), stripping
    /// trailing slashes first so Darwin XNU cannot resolve a symlink before applying `O_NOFOLLOW`.
    pub(crate) fn open_nofollow(folder: &Path) -> io::Result<Self> {
        let text = folder
            .to_str()
            .ok_or_else(|| io::Error::new(ErrorKind::InvalidInput, "folder path is not UTF-8"))?;
        let normalized = Path::new(strip_trailing_slashes(text));
        let c_path = path_to_cstring(normalized)?;
        let flags = DARWIN_O_SEARCH | libc::O_NOFOLLOW | libc::O_CLOEXEC;
        // SAFETY: `c_path` is a valid NUL-terminated string.
        let raw = unsafe { libc::open(c_path.as_ptr(), flags) };
        if raw < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `raw` is a newly acquired, unique open file descriptor.
        Ok(Self::from_fd(unsafe { OwnedFd::from_raw_fd(raw) }))
    }

    /// Opens a single child directory component strictly beneath this handle without following symlinks.
    pub(crate) fn open_sub_dir_nofollow(&self, component: &str) -> io::Result<Self> {
        validate_single_component(component)?;
        let c_name = cstring_component(component)?;
        let flags = DARWIN_O_SEARCH | libc::O_NOFOLLOW | libc::O_CLOEXEC;
        // SAFETY: `self.fd` is a valid open directory fd and `c_name` is NUL-terminated.
        let raw = unsafe { libc::openat(self.fd.as_raw_fd(), c_name.as_ptr(), flags) };
        if raw < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `raw` is a newly acquired, unique open file descriptor.
        Ok(Self::from_fd(unsafe { OwnedFd::from_raw_fd(raw) }))
    }

    /// Opens a single regular-file candidate strictly beneath this handle without following symlinks.
    pub(crate) fn open_file_nofollow(&self, component: &str, nonblock: bool) -> io::Result<OwnedFd> {
        validate_single_component(component)?;
        let c_name = cstring_component(component)?;
        let mut flags = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NOCTTY;
        if nonblock {
            flags |= libc::O_NONBLOCK;
        }
        // SAFETY: `self.fd` is a valid open directory fd and `c_name` is NUL-terminated.
        let raw = unsafe { libc::openat(self.fd.as_raw_fd(), c_name.as_ptr(), flags) };
        if raw < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `raw` is a newly acquired, unique open file descriptor.
        Ok(unsafe { OwnedFd::from_raw_fd(raw) })
    }

    /// Calls `fstatat(..., AT_SYMLINK_NOFOLLOW)` on a single component beneath this handle.
    pub(crate) fn fstatat_nofollow(&self, component: &str) -> io::Result<libc::stat> {
        validate_single_component(component)?;
        let c_name = cstring_component(component)?;
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: `self.fd` is a live directory fd, `c_name` is NUL-terminated, `st` is writable.
        let rc = unsafe {
            libc::fstatat(self.fd.as_raw_fd(), c_name.as_ptr(), &raw mut st, libc::AT_SYMLINK_NOFOLLOW)
        };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(st)
    }

    /// Resolves the canonical live path of this open directory handle via `F_GETPATH` and verifies
    /// `(st_dev, st_ino)` against `symlink_metadata` so moved/deleted directories are rejected.
    pub(crate) fn real_path(&self) -> io::Result<PathBuf> {
        let mut buf = [0u8; libc::PATH_MAX as usize];
        // SAFETY: `F_GETPATH` writes a NUL-terminated path into a buffer of `PATH_MAX` bytes.
        let rc = unsafe { libc::fcntl(self.fd.as_raw_fd(), libc::F_GETPATH, buf.as_mut_ptr()) };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        let path_bytes = CStr::from_bytes_until_nul(&buf)
            .map_err(|_| io::Error::new(ErrorKind::InvalidData, "F_GETPATH returned unterminated path"))?;
        let path = PathBuf::from(
            std::str::from_utf8(path_bytes.to_bytes())
                .map_err(|_| io::Error::new(ErrorKind::InvalidData, "folder path is not UTF-8"))?,
        );
        let held = fstat_fd(&self.fd)?;
        let found = fs::symlink_metadata(&path)?;
        if (held.st_dev as u64, held.st_ino as u64) != (found.dev(), found.ino()) {
            return Err(io::Error::new(ErrorKind::NotFound, "The folder was moved or deleted."));
        }
        Ok(path)
    }

    pub(crate) fn check_target_name(&self, name: &str, untrusted: bool) -> Result<(), String> {
        if untrusted {
            validate_untrusted_name(name)?;
        } else {
            validate_local_entry_name(name)?;
        }
        check_target_entry(self, name)
    }
}

pub(crate) fn fstat_fd(fd: &OwnedFd) -> io::Result<libc::stat> {
    // SAFETY: `libc::stat` is plain old data; zero initialization is valid.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: `fd` is a valid open descriptor and `st` is writable.
    let rc = unsafe { libc::fstat(fd.as_raw_fd(), &raw mut st) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(st)
}

pub(crate) fn fchmod_fd(fd: &OwnedFd, mode: u32) -> io::Result<()> {
    // SAFETY: `fd` is a live open descriptor.
    let rc = unsafe { libc::fchmod(fd.as_raw_fd(), (mode & 0o777) as libc::mode_t) };
    if rc != 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
}

pub(crate) fn clear_nonblock(fd: &OwnedFd) {
    // SAFETY: `F_GETFL` reads descriptor status flags without pointers.
    let current = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GETFL) };
    if current >= 0 && (current & libc::O_NONBLOCK) != 0 {
        // SAFETY: `F_SETFL` updates status flags on a live descriptor.
        let _ = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFL, current & !libc::O_NONBLOCK) };
    }
}

fn path_to_cstring(path: &Path) -> io::Result<CString> {
    let text =
        path.to_str().ok_or_else(|| io::Error::new(ErrorKind::InvalidInput, "path is not valid UTF-8"))?;
    CString::new(text).map_err(|_| io::Error::new(ErrorKind::InvalidInput, "path contains NUL byte"))
}

pub(crate) fn cstring_component(name: &str) -> io::Result<CString> {
    CString::new(name).map_err(|_| io::Error::new(ErrorKind::InvalidInput, "path component contains NUL"))
}

pub(crate) fn validate_single_component(component: &str) -> io::Result<()> {
    if component.is_empty() || component == "." || component == ".." || component.contains(['/', '\0']) {
        return Err(io::Error::new(ErrorKind::InvalidInput, "invalid path component"));
    }
    Ok(())
}

pub(crate) fn is_reg_mode(mode: libc::mode_t) -> bool {
    (mode & libc::S_IFMT) == libc::S_IFREG
}

pub(crate) fn is_dir_mode(mode: libc::mode_t) -> bool {
    (mode & libc::S_IFMT) == libc::S_IFDIR
}

pub(crate) fn is_lnk_mode(mode: libc::mode_t) -> bool {
    (mode & libc::S_IFMT) == libc::S_IFLNK
}

fn unlinkat_in(dir: &AnchoredDir, name: &str) -> io::Result<()> {
    validate_single_component(name)?;
    let c_name = cstring_component(name)?;
    // SAFETY: `dir.fd` is a valid directory fd and `c_name` is NUL-terminated.
    let rc = unsafe { libc::unlinkat(dir.fd.as_raw_fd(), c_name.as_ptr(), 0) };
    if rc != 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
}

fn renameat_in(dir: &AnchoredDir, from: &str, to: &str) -> io::Result<()> {
    validate_single_component(from)?;
    validate_single_component(to)?;
    let c_from = cstring_component(from)?;
    let c_to = cstring_component(to)?;
    // SAFETY: `dir.fd` is a valid directory fd and both names are NUL-terminated.
    let rc =
        unsafe { libc::renameat(dir.fd.as_raw_fd(), c_from.as_ptr(), dir.fd.as_raw_fd(), c_to.as_ptr()) };
    if rc != 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
}

pub(crate) fn random_hex(bytes_len: usize) -> io::Result<String> {
    let mut raw = vec![0u8; bytes_len];
    File::open("/dev/urandom")?.read_exact(&mut raw)?;
    let mut out = String::with_capacity(bytes_len * 2);
    for b in raw {
        out.push_str(&format!("{b:02x}"));
    }
    Ok(out)
}

pub(crate) fn check_target_entry(dir: &AnchoredDir, name: &str) -> Result<(), String> {
    match dir.fstatat_nofollow(name) {
        Ok(st) if is_reg_mode(st.st_mode) => Ok(()),
        Ok(st) if is_lnk_mode(st.st_mode) => {
            Err("Destination is a symbolic link; refusing to follow or overwrite it.".into())
        }
        Ok(st) if is_dir_mode(st.st_mode) => Err(FOLDER_UNSUPPORTED_MESSAGE.into()),
        Ok(_) => Err("Destination is not a regular file.".into()),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err.to_string()),
    }
}

pub(crate) fn validate_local_entry_name(name: &str) -> Result<(), String> {
    if name.is_empty() || name == "." || name == ".." || name.contains(['/', '\0']) {
        return Err("Destination must name a file inside the target directory.".into());
    }
    Ok(())
}

pub(crate) fn validate_untrusted_name(name: &str) -> Result<(), String> {
    validate_file_name(name).map_err(|err| format!("Invalid destination file name: {err}."))?;
    let parts = validate_untrusted_rel_path(name)
        .map_err(|err| format!("Invalid destination relative path: {err}."))?;
    if parts.len() != 1 || parts[0] != name {
        return Err("Invalid destination file name: expected a single file name.".into());
    }
    Ok(())
}

pub(crate) fn remote_basename(remote_src: &str, path_style: GuestPathStyle) -> Result<&str, String> {
    if remote_src.is_empty() {
        return Err("The remote source path cannot be empty.".into());
    }
    let name = match path_style {
        GuestPathStyle::Posix => remote_src.rsplit('/').next().unwrap_or(""),
        GuestPathStyle::Windows => remote_src.rsplit(['/', '\\']).next().unwrap_or(""),
    };
    if path_style == GuestPathStyle::Posix && name.contains('\\') {
        return Err(
            "Invalid destination file name: remote file name contains '\\'; specify an explicit local destination file path."
                .into(),
        );
    }
    validate_untrusted_name(name)?;
    Ok(name)
}

pub(crate) fn strip_trailing_slashes(path: &str) -> &str {
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() { "/" } else { trimmed }
}

pub(crate) enum AnchoredPath<'a> {
    DirSelf(&'a str),
    Child { parent: &'a str, name: &'a str },
}

pub(crate) fn split_path_for_anchor(trimmed: &str) -> AnchoredPath<'_> {
    if matches!(trimmed, "/" | "." | "..") {
        return AnchoredPath::DirSelf(trimmed);
    }
    let (parent, name) = match trimmed.rfind('/') {
        Some(0) => ("/", &trimmed[1..]),
        Some(pos) => (strip_trailing_slashes(&trimmed[..pos]), &trimmed[pos + 1..]),
        None => (".", trimmed),
    };
    if matches!(name, "." | "..") {
        AnchoredPath::DirSelf(trimmed)
    } else {
        AnchoredPath::Child { parent, name }
    }
}

/// Resolves a CLI `cp` local destination into an anchored directory and validated filename.
pub(crate) fn resolve_local_dst(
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

    match split_path_for_anchor(trimmed) {
        AnchoredPath::DirSelf(dir_path) => {
            let dir = AnchoredDir::open(Path::new(dir_path)).map_err(|err| err.to_string())?;
            let final_name = remote_basename(remote_src, path_style)?;
            dir.check_target_name(final_name, true)?;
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
                    let final_name = remote_basename(remote_src, path_style)?;
                    let dir = parent_dir.open_sub_dir_nofollow(name).map_err(|err| err.to_string())?;
                    dir.check_target_name(final_name, true)?;
                    Ok((dir, final_name.to_owned()))
                }
                Ok(st) if is_reg_mode(st.st_mode) && ends_with_slash => {
                    Err("Destination ends with '/' but is a regular file, not a directory.".into())
                }
                Ok(st) if is_reg_mode(st.st_mode) => {
                    parent_dir.check_target_name(name, false)?;
                    Ok((parent_dir, name.to_owned()))
                }
                Ok(_) => Err("Destination is not a regular file or directory.".into()),
                Err(err) if err.kind() == ErrorKind::NotFound => {
                    if ends_with_slash {
                        return Err("Destination directory does not exist.".into());
                    }
                    parent_dir.check_target_name(name, false)?;
                    Ok((parent_dir, name.to_owned()))
                }
                Err(err) => Err(err.to_string()),
            }
        }
    }
}

pub(crate) struct OpenedLocalSource {
    pub(crate) file: File,
    pub(crate) size: u64,
    pub(crate) basename: String,
}

/// Safely opens a CLI `cp` local regular file beneath its parent directory without following symlinks.
pub(crate) fn open_local_source(local_src: &str) -> Result<OpenedLocalSource, CpResult> {
    if local_src.is_empty() {
        return Err(cp_failed(ExecError::StartFailed, "The source path cannot be empty."));
    }
    if local_src.contains('\0') {
        return Err(cp_failed(ExecError::StartFailed, "The source path contains a NUL byte."));
    }
    let ends_with_slash = local_src.ends_with('/');
    let trimmed = strip_trailing_slashes(local_src);

    let (parent_dir, name) = match split_path_for_anchor(trimmed) {
        AnchoredPath::DirSelf(dir_path) => match fs::symlink_metadata(dir_path) {
            Ok(meta) if meta.is_dir() => {
                return Err(cp_failed(ExecError::StartFailed, FOLDER_UNSUPPORTED_MESSAGE));
            }
            Ok(_) => {
                return Err(cp_failed(
                    ExecError::StartFailed,
                    "Refusing to copy non-regular file (FIFO, device, or socket).",
                ));
            }
            Err(err) => return Err(cp_failed(ExecError::StartFailed, err.to_string())),
        },
        AnchoredPath::Child { parent, name } => {
            let parent_dir = AnchoredDir::open(Path::new(parent))
                .map_err(|err| cp_failed(ExecError::StartFailed, err.to_string()))?;
            (parent_dir, name)
        }
    };

    match parent_dir.fstatat_nofollow(name) {
        Ok(st) if is_lnk_mode(st.st_mode) => return Err(symlink_source_refused(local_src)),
        Ok(st) if is_dir_mode(st.st_mode) => {
            return Err(cp_failed(ExecError::StartFailed, FOLDER_UNSUPPORTED_MESSAGE));
        }
        Ok(st) if is_reg_mode(st.st_mode) && ends_with_slash => {
            return Err(cp_failed(
                ExecError::StartFailed,
                "Source ends with '/' but is a regular file, not a directory.",
            ));
        }
        Ok(st) if is_reg_mode(st.st_mode) => {}
        Ok(_) => {
            return Err(cp_failed(
                ExecError::StartFailed,
                "Refusing to copy non-regular file (FIFO, device, or socket).",
            ));
        }
        Err(err) => return Err(cp_failed(ExecError::StartFailed, err.to_string())),
    }

    let fd = match parent_dir.open_file_nofollow(name, true) {
        Ok(fd) => fd,
        Err(err) if err.raw_os_error() == Some(libc::ELOOP) => {
            return Err(symlink_source_refused(local_src));
        }
        Err(err) => return Err(cp_failed(ExecError::StartFailed, err.to_string())),
    };
    let st = fstat_fd(&fd).map_err(|err| cp_failed(ExecError::StartFailed, err.to_string()))?;
    if is_dir_mode(st.st_mode) {
        return Err(cp_failed(ExecError::StartFailed, FOLDER_UNSUPPORTED_MESSAGE));
    }
    if !is_reg_mode(st.st_mode) {
        return Err(cp_failed(
            ExecError::StartFailed,
            "Refusing to copy non-regular file (FIFO, device, or socket).",
        ));
    }
    clear_nonblock(&fd);
    let size = u64::try_from(st.st_size).unwrap_or(0);
    Ok(OpenedLocalSource { file: File::from(fd), size, basename: name.to_owned() })
}

fn symlink_source_refused(local_src: &str) -> CpResult {
    CpResult {
        error: Some(ExecError::StartFailed),
        message: Some("Refusing to copy symbolic link.".into()),
        files: 0,
        bytes: 0,
        skipped: vec![local_src.to_owned()],
    }
}

pub(crate) fn resolve_remote_dst(
    remote_dst: &str,
    local_basename: &str,
    path_style: GuestPathStyle,
) -> Result<String, String> {
    if remote_dst.is_empty() {
        return Err("The remote destination path cannot be empty.".into());
    }
    let is_dir_suffix = match path_style {
        GuestPathStyle::Posix => remote_dst.ends_with('/'),
        GuestPathStyle::Windows => remote_dst.ends_with(['/', '\\']),
    };
    if is_dir_suffix {
        validate_untrusted_name(local_basename)?;
        Ok(format!("{remote_dst}{local_basename}"))
    } else {
        Ok(remote_dst.to_owned())
    }
}

/// Exclusive named staging file strictly inside an [`AnchoredDir`], committed via `renameat`
/// after `sync_all()` and unlinked synchronously on drop/cancel if not yet committed.
pub(crate) struct AnchoredFileSink {
    dir: AnchoredDir,
    final_name: String,
    temp_name: Option<String>,
    file: Option<File>,
    cleanup: StagedFileCleanup,
    gate: Option<CommitGate>,
}

impl AnchoredFileSink {
    pub(crate) fn with_cleanup(
        dir: AnchoredDir,
        final_name: String,
        cleanup: StagedFileCleanup,
        gate: Option<CommitGate>,
    ) -> Self {
        Self { dir, final_name, temp_name: None, file: None, cleanup, gate }
    }

    fn ensure_staged(&mut self) -> io::Result<()> {
        if self.file.is_some() {
            return Ok(());
        }
        check_target_entry(&self.dir, &self.final_name).map_err(io::Error::other)?;
        let flags = libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC;
        for _ in 0..TEMP_CREATE_ATTEMPTS {
            let candidate = format!(".gh-cp-{}.tmp", random_hex(8)?);
            let c_name = cstring_component(&candidate)?;
            let mut guard = self.cleanup.lock_state();
            if guard.cancelled || self.gate.as_ref().is_some_and(CommitGate::is_cancelled) {
                return Err(io::Error::new(ErrorKind::Interrupted, "cancelled"));
            }
            // SAFETY: `self.dir.fd` is a valid directory fd and `c_name` is NUL-terminated.
            let raw = unsafe {
                libc::openat(self.dir.fd.as_raw_fd(), c_name.as_ptr(), flags, 0o600 as libc::c_uint)
            };
            if raw < 0 {
                let err = io::Error::last_os_error();
                drop(guard);
                if err.kind() == ErrorKind::AlreadyExists {
                    continue;
                }
                return Err(err);
            }
            // SAFETY: `raw` is a newly acquired, unique descriptor created with O_CREAT|O_EXCL.
            let owned = unsafe { OwnedFd::from_raw_fd(raw) };
            guard.staged = Some((self.dir.clone(), candidate.clone()));
            if guard.cancelled || self.gate.as_ref().is_some_and(CommitGate::is_cancelled) {
                let _ = StagedFileCleanup::unlink_locked(&mut guard);
                return Err(io::Error::new(ErrorKind::Interrupted, "cancelled"));
            }
            drop(guard);
            self.temp_name = Some(candidate);
            self.file = Some(File::from(owned));
            return Ok(());
        }
        Err(io::Error::new(ErrorKind::AlreadyExists, "could not allocate unique staging file"))
    }
}

impl CpSink for AnchoredFileSink {
    fn prepare(&mut self) -> io::Result<()> {
        self.ensure_staged()
    }

    fn write_chunk(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.ensure_staged()?;
        self.file.as_mut().expect("staged file initialized").write_all(bytes)
    }

    fn commit(&mut self, is_cancelled: &dyn Fn() -> bool, gate: &CommitGate) -> Result<(), CommitError> {
        self.ensure_staged().map_err(CommitError::Io)?;
        if is_cancelled() || self.cleanup.is_cancelled() {
            return Err(CommitError::Cancelled);
        }
        if let Some(file) = self.file.as_mut() {
            file.flush().map_err(CommitError::Io)?;
            file.sync_all().map_err(CommitError::Io)?;
        }
        if is_cancelled() || self.cleanup.is_cancelled() {
            return Err(CommitError::Cancelled);
        }
        check_target_entry(&self.dir, &self.final_name)
            .map_err(|msg| CommitError::Io(io::Error::other(msg)))?;
        if !gate.claim_commit() {
            return Err(CommitError::Cancelled);
        }
        self.cleanup.disarm();
        let temp_name =
            self.temp_name.take().ok_or_else(|| CommitError::Io(io::Error::other("missing temp file")))?;
        drop(self.file.take());
        match renameat_in(&self.dir, &temp_name, &self.final_name) {
            Ok(()) => Ok(()),
            Err(err) => {
                if let Err(unlink_err) = unlinkat_in(&self.dir, &temp_name)
                    && unlink_err.kind() != ErrorKind::NotFound
                {
                    self.cleanup.record_unlink_failure(&temp_name, &unlink_err);
                }
                Err(CommitError::Io(err))
            }
        }
    }

    fn staged_cleanup(&self) -> Option<StagedFileCleanup> {
        Some(self.cleanup.clone())
    }

    fn set_gate(&mut self, gate: CommitGate) {
        self.gate = Some(gate);
    }
}

impl Drop for AnchoredFileSink {
    fn drop(&mut self) {
        drop(self.file.take());
        if let Some(temp_name) = self.temp_name.take() {
            let mut guard = self.cleanup.lock_state();
            if guard.staged.is_some() {
                let _ = StagedFileCleanup::unlink_locked(&mut guard);
            } else if let Err(err) = unlinkat_in(&self.dir, &temp_name)
                && err.kind() != ErrorKind::NotFound
            {
                let msg = format!(
                    "Unfinished staging file {temp_name} could not be removed ({err}) and may still be there."
                );
                guard.cleanup_error.get_or_insert(msg);
            }
        }
    }
}

pub(crate) fn cp_failed(error: ExecError, message: impl Into<String>) -> CpResult {
    CpResult { error: Some(error), message: Some(message.into()), files: 0, bytes: 0, skipped: Vec::new() }
}

pub(crate) fn cp_cancelled_before_start() -> CpResult {
    cp_failed(ExecError::Cancelled, "Nothing was started.")
}

pub(crate) fn merge_cleanup_warning(mut result: CpResult, warning: Option<String>) -> CpResult {
    let Some(warning) = warning else {
        return result;
    };
    match result.message.as_mut() {
        Some(existing) if existing.contains(&warning) => {}
        Some(existing) if existing.trim().is_empty() => *existing = warning,
        Some(existing) => {
            existing.push(' ');
            existing.push_str(&warning);
        }
        None => result.message = Some(warning),
    }
    result
}

pub(crate) fn cp_unconfirmed_end_message(
    is_put: bool,
    error: ExecError,
    base: &str,
    connection_lost: bool,
) -> String {
    let tail = if connection_lost {
        "The connection was lost before the guest confirmed it."
    } else {
        "The guest didn't confirm that it ended."
    };
    if is_put && error == ExecError::Cancelled {
        format!("{base} {tail} {PUT_UNCONFIRMED_CLEANUP_WARNING}")
    } else {
        format!("{base} {tail}")
    }
}

pub(crate) fn cp_finish_ending(error: ExecError, fallback: String, said: CpResultPayload) -> CpResult {
    if said.error == Some(ExecError::ConnectionLost) {
        return CpResult::from(said);
    }
    let guest_message = said.message.filter(|message| !message.trim().is_empty());
    let message = match guest_message {
        Some(guest_message) if error == ExecError::Cancelled => guest_message,
        Some(guest_message) => format!("{fallback} ({guest_message})"),
        None => fallback,
    };
    cp_failed(error, message)
}
