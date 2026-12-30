//! Anchored Linux filesystem staging and local path validation for single-file guest `cp`.
//!
//! ## Symlink policy (unified for both `local_src` and `local_dst`)
//! - **Parent / ancestor components** of a user-supplied local path are anchored with
//!   `O_PATH | O_DIRECTORY | O_CLOEXEC`, allowing user- or OS-managed directory symlinks along the
//!   prefix (for example `/var/run -> /run`, `/home -> /var/home`, or a symlinked workspace folder).
//! - **The final component** of `local_src` and `local_dst` (whether a file or a target directory)
//!   strictly refuses symbolic links via `statat(..., AT_SYMLINK_NOFOLLOW)` and `openat2` with
//!   `O_NOFOLLOW` + `RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS | RESOLVE_NO_MAGICLINKS`.
//! - **All entries beneath the anchored directory** (exclusive temp files, existing target checks,
//!   atomic `renameat`, and opening the local source file) are strictly confined beneath the open
//!   directory handle via `openat2(RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS | RESOLVE_NO_MAGICLINKS)`
//!   and `AT_SYMLINK_NOFOLLOW`.
//!
//! ## Atomic staging
//! - [`TempFile`] prefers unnamed `O_TMPFILE` staging inside the anchored target directory (zero
//!   directory entry until commit, materialized via `linkat` + `renameat` only after crossing
//!   [`CommitGate`]) and falls back to mutex-synchronized exclusive named staging (`O_CREAT |
//!   O_EXCL | O_NOFOLLOW`) on filesystems without `O_TMPFILE`.
//! - [`StagedFileCleanup`] coordinates synchronous cleanup of fallback named staging files on
//!   cancellation without ever pre-registering unowned names.

use crate::guest_exec::connect::GuestPathStyle;
pub(crate) use crate::guest_exec::copy_stage::{
    AnchoredFileSink, CommitError, CommitGate, StagedFileCleanup,
};
#[cfg(test)]
pub(crate) use crate::guest_exec::copy_stage::{CommitHooks, StageHooks, TempFile, create_temp_in_dir};
use guesthouse_guest_exec::paths::{validate_file_name, validate_untrusted_rel_path};
use guesthouse_guest_exec::{CpResult, CpResultPayload, ExecError};
use rustix::fs::{
    AtFlags, CWD, FileType, Mode, OFlags, ResolveFlags, fcntl_getfl, fcntl_setfl, fstat, openat, openat2,
    statat,
};
use rustix::io::Errno;
use std::fs::File;
use std::io::{self, ErrorKind};
use std::os::fd::OwnedFd;
use std::path::Path;
use std::sync::Arc;

/// `openat2` may return `EAGAIN` when a concurrent rename races with path resolution.
const MOST_WALKS: u32 = 64;
pub(crate) const RESOLVE_CONFINED: ResolveFlags =
    ResolveFlags::BENEATH.union(ResolveFlags::NO_SYMLINKS).union(ResolveFlags::NO_MAGICLINKS);

pub(crate) const FOLDER_UNSUPPORTED_MESSAGE: &str =
    "Source or destination is a directory; pass -r (or --recursive) to copy directories.";

/// Receives streamed bytes for a `CpGet` transfer and commits them only on verified EOF + `RESULT`.
pub(crate) trait CpSink: Send {
    /// Ensures the destination staging target exists (needed for 0-byte files).
    fn prepare(&mut self) -> io::Result<()>;
    fn write_chunk(&mut self, bytes: &[u8]) -> io::Result<()>;
    /// Flushes and atomically publishes the staged file. Never called unless BOTH empty `DATA` EOF
    /// and `RESULT { error: None, files: 1 }` arrived. Checks `is_cancelled` before `sync_all()`,
    /// after `sync_all()`, and claims `gate` immediately before `renameat`.
    fn commit(&mut self, is_cancelled: &dyn Fn() -> bool, gate: &CommitGate) -> Result<(), CommitError>;
    /// Optional shared cleanup handle so cancellation can unlink a staged temp file synchronously.
    fn staged_cleanup(&self) -> Option<StagedFileCleanup> {
        None
    }
    /// Associates the transfer's [`CommitGate`] with the sink before any staging file is created.
    fn set_gate(&mut self, _gate: CommitGate) {}
}

/// An open directory handle anchored with `O_PATH | O_DIRECTORY | O_CLOEXEC`.
#[derive(Clone)]
pub(crate) struct AnchoredDir {
    fd: Arc<OwnedFd>,
}

impl AnchoredDir {
    pub(crate) fn fd(&self) -> &Arc<OwnedFd> {
        &self.fd
    }

    /// Takes a directory handle that was opened beneath another anchored one.
    pub(crate) fn from_fd(fd: OwnedFd) -> Self {
        Self { fd: Arc::new(fd) }
    }

    /// Anchors a user-supplied parent/ancestor directory with `O_PATH | O_DIRECTORY | O_CLOEXEC`.
    /// Allows OS- or user-managed symlinks along ancestor components while keeping all subsequent
    /// operations strictly confined beneath the returned directory fd.
    pub(crate) fn open_parent(folder: &Path) -> io::Result<Self> {
        let flags = OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC;
        let fd = openat(CWD, folder, flags, Mode::empty()).map_err(io::Error::from)?;
        Ok(Self { fd: Arc::new(fd) })
    }

    /// Opens a direct child directory strictly beneath this anchored handle, refusing symlinks.
    pub(crate) fn open_child_dir_nofollow(&self, name: &str) -> io::Result<Self> {
        let flags = OFlags::PATH | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let fd =
            walk(|| openat2(&*self.fd, name, flags, Mode::empty(), RESOLVE_CONFINED)).map_err(|errno| {
                match errno {
                    Errno::LOOP => io::Error::new(
                        ErrorKind::PermissionDenied,
                        "destination directory is a symbolic link; refusing to follow it",
                    ),
                    other => io::Error::from(other),
                }
            })?;
        Ok(Self { fd: Arc::new(fd) })
    }

    /// Anchors `folder` by resolving its parent with [`open_parent`](Self::open_parent) and
    /// opening its final component with [`open_child_dir_nofollow`](Self::open_child_dir_nofollow).
    pub(crate) fn open(folder: &Path) -> io::Result<Self> {
        let raw = folder
            .to_str()
            .ok_or_else(|| io::Error::new(ErrorKind::InvalidInput, "path is not valid UTF-8"))?;
        let trimmed = strip_trailing_slashes(raw);
        match split_path_for_anchor(trimmed) {
            AnchoredPath::DirSelf(path) => Self::open_parent(Path::new(path)),
            AnchoredPath::Child { parent, name } => {
                let parent_dir = Self::open_parent(Path::new(parent))?;
                parent_dir.open_child_dir_nofollow(name)
            }
        }
    }

    /// Validates `name` (applying strict untrusted-name rules when `untrusted` is `true`) and
    /// verifies that any existing entry at `name` is a regular file (never a symlink, directory,
    /// or special file).
    pub(crate) fn check_target_name(&self, name: &str, untrusted: bool) -> Result<(), String> {
        if untrusted {
            validate_untrusted_name(name)?;
        } else {
            validate_local_entry_name(name)?;
        }
        check_target_entry(&self.fd, name)
    }

    /// Creates a staged temporary file confined strictly beneath this directory handle.
    #[cfg(test)]
    pub(crate) fn create_temp(&self) -> io::Result<TempFile> {
        create_temp_in_dir(&self.fd, None, None, StageHooks::default())
    }
}

pub(crate) fn walk<T>(mut attempt: impl FnMut() -> rustix::io::Result<T>) -> rustix::io::Result<T> {
    for _ in 1..MOST_WALKS {
        match attempt() {
            Err(Errno::AGAIN) => {}
            other => return other,
        }
    }
    attempt()
}

pub(crate) fn check_target_entry(dir: &OwnedFd, name: &str) -> Result<(), String> {
    match statat(dir, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(st) => match FileType::from_raw_mode(st.st_mode) {
            FileType::RegularFile => Ok(()),
            FileType::Symlink => {
                Err("Destination is a symbolic link; refusing to follow or overwrite it.".into())
            }
            FileType::Directory => Err(FOLDER_UNSUPPORTED_MESSAGE.into()),
            _ => Err("Destination is not a regular file.".into()),
        },
        Err(Errno::NOENT) => Ok(()),
        Err(errno) => Err(io::Error::from(errno).to_string()),
    }
}

pub(crate) fn validate_local_entry_name(name: &str) -> Result<(), String> {
    if name.is_empty() || name == "." || name == ".." || name.contains(['/', '\0']) {
        return Err("Destination must name a file inside the target directory.".into());
    }
    Ok(())
}

/// Strictly validates a single untrusted entry name (e.g. derived from a remote path or guest
/// name) using both [`validate_file_name`] and [`validate_untrusted_rel_path`].
pub(crate) fn validate_untrusted_name(name: &str) -> Result<(), String> {
    validate_file_name(name).map_err(|err| format!("Invalid destination file name: {err}."))?;
    let parts = validate_untrusted_rel_path(name)
        .map_err(|err| format!("Invalid destination relative path: {err}."))?;
    if parts.len() != 1 || parts[0] != name {
        return Err("Invalid destination file name: expected a single file name.".into());
    }
    Ok(())
}

/// Extracts and strictly validates the file name from a remote source path according to the guest
/// operating system's path separator convention.
fn remote_basename(remote_src: &str, path_style: GuestPathStyle) -> Result<&str, String> {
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
    /// Path names a directory directly without a separate leaf entry (`/`, `.`, `..`, `dir/.`).
    DirSelf(&'a str),
    /// Path splits into an ancestor parent directory and a single leaf entry name beneath it.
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

/// Resolves `local_dst` into an anchored target directory and a validated final file name inside
/// it. Ancestor/parent directories follow the unified parent policy; the final component strictly
/// rejects symlinks.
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
            let dir = AnchoredDir::open_parent(Path::new(dir_path)).map_err(|err| err.to_string())?;
            let final_name = remote_basename(remote_src, path_style)?;
            dir.check_target_name(final_name, true)?;
            Ok((dir, final_name.to_owned()))
        }
        AnchoredPath::Child { parent, name } => {
            validate_local_entry_name(name)?;
            let parent_dir = AnchoredDir::open_parent(Path::new(parent)).map_err(|err| err.to_string())?;
            match statat(&*parent_dir.fd, name, AtFlags::SYMLINK_NOFOLLOW) {
                Ok(st) => match FileType::from_raw_mode(st.st_mode) {
                    FileType::Symlink => {
                        Err("Destination is a symbolic link; refusing to follow or overwrite it.".into())
                    }
                    FileType::Directory => {
                        let final_name = remote_basename(remote_src, path_style)?;
                        let dir = parent_dir.open_child_dir_nofollow(name).map_err(|err| err.to_string())?;
                        dir.check_target_name(final_name, true)?;
                        Ok((dir, final_name.to_owned()))
                    }
                    FileType::RegularFile if ends_with_slash => {
                        Err("Destination ends with '/' but is a regular file, not a directory.".into())
                    }
                    FileType::RegularFile => {
                        parent_dir.check_target_name(name, false)?;
                        Ok((parent_dir, name.to_owned()))
                    }
                    _ => Err("Destination is not a regular file or directory.".into()),
                },
                Err(Errno::NOENT) => {
                    if ends_with_slash {
                        return Err("Destination directory does not exist.".into());
                    }
                    parent_dir.check_target_name(name, false)?;
                    Ok((parent_dir, name.to_owned()))
                }
                Err(errno) => Err(io::Error::from(errno).to_string()),
            }
        }
    }
}

pub(crate) struct OpenedLocalSource {
    pub(crate) file: File,
    pub(crate) size: u64,
    pub(crate) basename: String,
}

/// Safely opens a local regular file using the same parent-anchoring and confined `openat2` rules
/// as [`resolve_local_dst`]. Refuses symlinks on the final component (recording them in `skipped`),
/// directories (explaining folder copy is pending), and non-regular files (FIFOs, devices, sockets).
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
        AnchoredPath::DirSelf(dir_path) => match statat(CWD, dir_path, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(st) if FileType::from_raw_mode(st.st_mode) == FileType::Directory => {
                return Err(cp_failed(ExecError::StartFailed, FOLDER_UNSUPPORTED_MESSAGE));
            }
            Ok(_) => {
                return Err(cp_failed(
                    ExecError::StartFailed,
                    "Refusing to copy non-regular file (FIFO, device, or socket).",
                ));
            }
            Err(errno) => {
                return Err(cp_failed(ExecError::StartFailed, io::Error::from(errno).to_string()));
            }
        },
        AnchoredPath::Child { parent, name } => {
            let parent_dir = AnchoredDir::open_parent(Path::new(parent))
                .map_err(|err| cp_failed(ExecError::StartFailed, err.to_string()))?;
            (parent_dir, name)
        }
    };

    match statat(&*parent_dir.fd, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(st) => match FileType::from_raw_mode(st.st_mode) {
            FileType::Symlink => return Err(symlink_source_refused(local_src)),
            FileType::Directory => {
                return Err(cp_failed(ExecError::StartFailed, FOLDER_UNSUPPORTED_MESSAGE));
            }
            FileType::RegularFile if ends_with_slash => {
                return Err(cp_failed(
                    ExecError::StartFailed,
                    "Source ends with '/' but is a regular file, not a directory.",
                ));
            }
            FileType::RegularFile => {}
            _ => {
                return Err(cp_failed(
                    ExecError::StartFailed,
                    "Refusing to copy non-regular file (FIFO, device, or socket).",
                ));
            }
        },
        Err(errno) => {
            return Err(cp_failed(ExecError::StartFailed, io::Error::from(errno).to_string()));
        }
    }

    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK | OFlags::NOCTTY;
    let fd = match walk(|| openat2(&*parent_dir.fd, name, flags, Mode::empty(), RESOLVE_CONFINED)) {
        Ok(fd) => fd,
        Err(Errno::LOOP) => return Err(symlink_source_refused(local_src)),
        Err(errno) => return Err(cp_failed(ExecError::StartFailed, io::Error::from(errno).to_string())),
    };
    let st =
        fstat(&fd).map_err(|errno| cp_failed(ExecError::StartFailed, io::Error::from(errno).to_string()))?;
    match FileType::from_raw_mode(st.st_mode) {
        FileType::RegularFile => {}
        FileType::Directory => return Err(cp_failed(ExecError::StartFailed, FOLDER_UNSUPPORTED_MESSAGE)),
        _ => {
            return Err(cp_failed(
                ExecError::StartFailed,
                "Refusing to copy non-regular file (FIFO, device, or socket).",
            ));
        }
    }
    if let Ok(current) = fcntl_getfl(&fd)
        && current.contains(OFlags::NONBLOCK)
    {
        let _ = fcntl_setfl(&fd, current - OFlags::NONBLOCK);
    }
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

pub(crate) fn cp_failed(error: ExecError, message: impl Into<String>) -> CpResult {
    CpResult { error: Some(error), message: Some(message.into()), files: 0, bytes: 0, skipped: Vec::new() }
}

pub(crate) fn cp_cancelled_before_start() -> CpResult {
    cp_failed(ExecError::Cancelled, "Nothing was started.")
}

pub(crate) const PUT_UNCONFIRMED_CLEANUP_WARNING: &str =
    "Guest cleanup was not confirmed; an unfinished temporary file (.gh-cp-*) may still remain on the guest.";

/// Attaches a local staging-file cleanup warning to a copy result without duplicating an already
/// recorded warning.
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

/// Formats the message when an ending/cancelled copy did not receive guest `RESULT` confirmation.
/// On cancelled `CpPut`, explicitly warns that a `.gh-cp-*` temporary file may remain on the guest.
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

/// Resolves a guest `RESULT` that arrived while the host was already ending/cancelling the copy.
/// Preserves explicit guest `connection_lost` errors (matching `client.rs`) and non-empty guest
/// cleanup warnings instead of overwriting them with a generic host cancellation message.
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
