//! Anchored Linux filesystem packing and staged unpacking for recursive directory `cp`.
//!
//! - Packing walks an open directory handle strictly via `openat2` (`RESOLVE_BENEATH |
//!   RESOLVE_NO_SYMLINKS | RESOLVE_NO_MAGICLINKS`) and `RawDir`, streaming an uncompressed PAX
//!   tar archive on demand (`Read`) in `O(1)` memory. Symlinks and special files are refused.
//! - Unpacking creates a unique `.gh-cp-<hex>.tmp` sibling staging directory inside the anchored
//!   target parent, extracts regular files (`O_CREAT | O_EXCL | O_NOFOLLOW`) and directories via
//!   `PaxUnpacker`, applies directory modes deepest-first, syncs, and atomically publishes via
//!   `renameat_with(..., RenameFlags::NOREPLACE)` only after verified EOF + `RESULT`.
//! - Any error, cancellation, or drop before commit removes the staging directory tree strictly
//!   confined beneath the parent handle without ever following symlinks.

use crate::guest_exec::connect::GuestPathStyle;
pub(crate) use crate::guest_exec::copy_dir_unpack::{AnchoredDirSink, remove_confined_dir_tree};
use crate::guest_exec::copy_fs::{
    AnchoredDir, AnchoredPath, RESOLVE_CONFINED, cp_failed, split_path_for_anchor, strip_trailing_slashes,
    validate_local_entry_name, validate_untrusted_name, walk,
};
use guesthouse_guest_exec::pax::{
    MAX_DIR_DEPTH, PaxError, PaxHeaderEncoder, PaxLimits, PaxStats, TAR_BLOCK_SIZE, validate_pack_component,
};
use guesthouse_guest_exec::{CpResult, ExecError};
use rustix::fs::{
    AtFlags, CWD, FileType, Mode, OFlags, RawDir, fcntl_getfl, fcntl_setfl, fstat, openat2, statat,
};
use rustix::io::Errno;
use std::collections::VecDeque;
use std::fs::File;
use std::io::{self, ErrorKind, Read};
use std::mem::MaybeUninit;
use std::os::fd::OwnedFd;
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};

const RAW_DIR_BUF_BYTES: usize = 16 * 1024;
pub(crate) const MODE_OWNER_RWX: Mode = Mode::from_raw_mode(0o700);
pub(crate) const MODE_OWNER_RW: Mode = Mode::from_raw_mode(0o600);
pub(crate) const PERMISSION_BITS: u32 = 0o777;

pub(crate) const TARGET_EXISTS_MESSAGE: &str =
    "Destination already exists; refusing to overwrite or merge into an existing path.";
const SOURCE_NOT_DIR_MESSAGE: &str =
    "Source is a regular file, not a directory; omit -r to copy a single file.";
const SOURCE_SPECIAL_MESSAGE: &str = "Source contains a non-regular file (FIFO, device, or socket); only regular files and directories are copied.";

/// Typed cause recorded alongside I/O failures so `cp` and `mcp-agent` map limits and policy
/// violations accurately.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DirTransferProblem {
    ByteLimit(String),
    EntryLimit(String),
    MetadataLimit(String),
    Hidden(String),
    Symlink { path: String, message: String },
    PolicyViolation(String),
}

pub(crate) fn problem_for_pax(error: &PaxError) -> Option<DirTransferProblem> {
    match error {
        PaxError::SizeLimitExceeded { .. } => Some(DirTransferProblem::ByteLimit(error.to_string())),
        PaxError::EntryLimitExceeded { .. } => Some(DirTransferProblem::EntryLimit(error.to_string())),
        PaxError::PaxHeaderLimitExceeded { .. } | PaxError::PathTableLimitExceeded { .. } => {
            Some(DirTransferProblem::MetadataLimit(error.to_string()))
        }
        PaxError::HiddenPath(_) => Some(DirTransferProblem::Hidden(error.to_string())),
        PaxError::UnsupportedEntryType(_) => Some(DirTransferProblem::PolicyViolation(
            "The directory archive contains an unsupported entry type (only regular files and directories are allowed)."
                .into(),
        )),
        PaxError::UnsafePath(_) => Some(DirTransferProblem::PolicyViolation(
            "The directory archive contains an unsafe or disallowed path.".into(),
        )),
        _ => None,
    }
}

/// Shared progress and problem state between the protocol loop and the background disk I/O worker.
#[derive(Debug, Default)]
pub(crate) struct DirTransferState {
    pub(crate) stats: PaxStats,
    pub(crate) problem: Option<DirTransferProblem>,
}

pub(crate) type SharedDirState = Arc<Mutex<DirTransferState>>;

pub(crate) fn new_shared_dir_state() -> SharedDirState {
    Arc::new(Mutex::new(DirTransferState::default()))
}

pub(crate) fn dir_state_snapshot(state: &SharedDirState) -> (PaxStats, Option<DirTransferProblem>) {
    let guard = lock_state(state);
    (guard.stats, guard.problem.clone())
}

pub(crate) fn reset_dir_state(state: &SharedDirState) {
    *lock_state(state) = DirTransferState::default();
}

pub(crate) fn record_dir_problem(state: &SharedDirState, problem: DirTransferProblem) {
    lock_state(state).problem.get_or_insert(problem);
}

/// Re-opens an already-anchored directory handle at entry offset 0 without resolving any path.
pub(crate) fn reopen_dir_handle(dir_fd: &OwnedFd) -> io::Result<OwnedFd> {
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
    walk(|| openat2(dir_fd, ".", flags, Mode::empty(), RESOLVE_CONFINED)).map_err(io::Error::from)
}

pub(crate) fn lock_state(state: &SharedDirState) -> std::sync::MutexGuard<'_, DirTransferState> {
    state.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(crate) struct OpenedLocalDir {
    pub(crate) dir_fd: OwnedFd,
    /// Leaf directory name, or `None` when the path named `.`, `..`, or `/`.
    pub(crate) basename: Option<String>,
}

/// Opens a local source directory for recursive copy using the same parent-anchoring and final
/// `O_NOFOLLOW` policy as single-file `cp`.
pub(crate) fn open_local_source_dir(local_src: &str) -> Result<OpenedLocalDir, CpResult> {
    if local_src.is_empty() {
        return Err(cp_failed(ExecError::StartFailed, "The source path cannot be empty."));
    }
    if local_src.contains('\0') {
        return Err(cp_failed(ExecError::StartFailed, "The source path contains a NUL byte."));
    }
    let trimmed = strip_trailing_slashes(local_src);
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;

    match split_path_for_anchor(trimmed) {
        AnchoredPath::DirSelf(dir_path) => {
            let st = statat(CWD, dir_path, AtFlags::SYMLINK_NOFOLLOW)
                .map_err(|errno| cp_failed(ExecError::StartFailed, io::Error::from(errno).to_string()))?;
            check_source_root_type(FileType::from_raw_mode(st.st_mode), local_src)?;
            let fd = walk(|| openat2(CWD, dir_path, flags, Mode::empty(), rustix::fs::ResolveFlags::empty()))
                .map_err(|errno| cp_failed(ExecError::StartFailed, io::Error::from(errno).to_string()))?;
            let st = fstat(&fd)
                .map_err(|errno| cp_failed(ExecError::StartFailed, io::Error::from(errno).to_string()))?;
            check_source_root_type(FileType::from_raw_mode(st.st_mode), local_src)?;
            Ok(OpenedLocalDir { dir_fd: fd, basename: None })
        }
        AnchoredPath::Child { parent, name } => {
            let parent_dir = AnchoredDir::open_parent(Path::new(parent))
                .map_err(|err| cp_failed(ExecError::StartFailed, err.to_string()))?;
            let st = statat(&**parent_dir.fd(), name, AtFlags::SYMLINK_NOFOLLOW)
                .map_err(|errno| cp_failed(ExecError::StartFailed, io::Error::from(errno).to_string()))?;
            check_source_root_type(FileType::from_raw_mode(st.st_mode), local_src)?;
            let fd = match walk(|| openat2(&**parent_dir.fd(), name, flags, Mode::empty(), RESOLVE_CONFINED))
            {
                Ok(fd) => fd,
                Err(Errno::LOOP) => return Err(symlink_refused(local_src)),
                Err(errno) => {
                    return Err(cp_failed(ExecError::StartFailed, io::Error::from(errno).to_string()));
                }
            };
            let st = fstat(&fd)
                .map_err(|errno| cp_failed(ExecError::StartFailed, io::Error::from(errno).to_string()))?;
            check_source_root_type(FileType::from_raw_mode(st.st_mode), local_src)?;
            Ok(OpenedLocalDir { dir_fd: fd, basename: Some(name.to_owned()) })
        }
    }
}

fn check_source_root_type(file_type: FileType, local_src: &str) -> Result<(), CpResult> {
    match file_type {
        FileType::Directory => Ok(()),
        FileType::Symlink => Err(symlink_refused(local_src)),
        FileType::RegularFile => Err(cp_failed(ExecError::StartFailed, SOURCE_NOT_DIR_MESSAGE)),
        _ => Err(cp_failed(ExecError::StartFailed, SOURCE_SPECIAL_MESSAGE)),
    }
}

fn symlink_refused(path: &str) -> CpResult {
    CpResult {
        error: Some(ExecError::StartFailed),
        message: Some("Refusing to copy symbolic link.".into()),
        files: 0,
        bytes: 0,
        skipped: vec![path.to_owned()],
    }
}

/// Resolves the remote destination path for a recursive `CpPut`. When `remote_dst` ends with a
/// directory separator, appends the validated local directory basename.
pub(crate) fn resolve_remote_dst_dir(
    remote_dst: &str,
    local_basename: Option<&str>,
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
        let Some(basename) = local_basename else {
            return Err("Give an explicit remote destination directory name for this source path.".into());
        };
        validate_untrusted_name(basename)?;
        Ok(format!("{remote_dst}{basename}"))
    } else {
        Ok(remote_dst.to_owned())
    }
}

/// Extracts and validates the leaf directory name from a remote directory path.
fn remote_dir_basename(remote_src: &str, path_style: GuestPathStyle) -> Result<&str, String> {
    if remote_src.is_empty() {
        return Err("The remote source path cannot be empty.".into());
    }
    let trimmed = match path_style {
        GuestPathStyle::Posix => remote_src.trim_end_matches('/'),
        GuestPathStyle::Windows => remote_src.trim_end_matches(['/', '\\']),
    };
    if trimmed.is_empty() {
        return Err("Give an explicit local destination directory name for a remote root path.".into());
    }
    let name = match path_style {
        GuestPathStyle::Posix => trimmed.rsplit('/').next().unwrap_or(""),
        GuestPathStyle::Windows => trimmed.rsplit(['/', '\\']).next().unwrap_or(""),
    };
    if path_style == GuestPathStyle::Posix && name.contains('\\') {
        return Err(
            "Invalid destination directory name: remote name contains '\\'; specify an explicit local destination path."
                .into(),
        );
    }
    validate_untrusted_name(name)?;
    Ok(name)
}

/// Resolves `local_dst` for a recursive `CpGet` into an anchored parent directory and a new target
/// directory name that does not exist yet.
///
/// - If `local_dst` does not exist (and does not end with `/`), its parent is anchored and its leaf
///   name is the new target directory.
/// - If `local_dst` is an existing directory, the copy targets `local_dst/<remote_basename>` and
///   refuses if that child already exists.
/// - Existing files, symlinks, special files, and pre-existing target directories are always refused.
pub(crate) fn resolve_local_dst_dir(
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
            let final_name = remote_dir_basename(remote_src, path_style)?;
            check_target_absent(dir.fd(), final_name)?;
            Ok((dir, final_name.to_owned()))
        }
        AnchoredPath::Child { parent, name } => {
            validate_local_entry_name(name)?;
            let parent_dir = AnchoredDir::open_parent(Path::new(parent)).map_err(|err| err.to_string())?;
            match statat(&**parent_dir.fd(), name, AtFlags::SYMLINK_NOFOLLOW) {
                Ok(st) => match FileType::from_raw_mode(st.st_mode) {
                    FileType::Symlink => {
                        Err("Destination is a symbolic link; refusing to follow or overwrite it.".into())
                    }
                    FileType::Directory => {
                        let final_name = remote_dir_basename(remote_src, path_style)?;
                        let dir = parent_dir.open_child_dir_nofollow(name).map_err(|err| err.to_string())?;
                        check_target_absent(dir.fd(), final_name)?;
                        Ok((dir, final_name.to_owned()))
                    }
                    FileType::RegularFile if ends_with_slash => {
                        Err("Destination ends with '/' but is a regular file, not a directory.".into())
                    }
                    FileType::RegularFile => Err(TARGET_EXISTS_MESSAGE.into()),
                    _ => Err("Destination is not a directory and already exists.".into()),
                },
                Err(Errno::NOENT) => {
                    if ends_with_slash {
                        return Err("Destination directory does not exist.".into());
                    }
                    Ok((parent_dir, name.to_owned()))
                }
                Err(errno) => Err(io::Error::from(errno).to_string()),
            }
        }
    }
}

pub(crate) fn check_target_absent(dir: &OwnedFd, name: &str) -> Result<(), String> {
    match statat(dir, name, AtFlags::SYMLINK_NOFOLLOW) {
        Err(Errno::NOENT) => Ok(()),
        Ok(st) if FileType::from_raw_mode(st.st_mode) == FileType::Symlink => {
            Err("Destination is a symbolic link; refusing to follow or overwrite it.".into())
        }
        Ok(_) => Err(TARGET_EXISTS_MESSAGE.into()),
        Err(errno) => Err(io::Error::from(errno).to_string()),
    }
}

/// Reads child entry names (excluding `.` and `..`) of an open `O_RDONLY | O_DIRECTORY` handle in
/// deterministic lexicographical order, stopping once `max_entries` names have been read if set.
pub(crate) fn list_dir_names_sorted(
    dir_fd: &OwnedFd,
    max_entries: Option<usize>,
) -> io::Result<VecDeque<String>> {
    if max_entries == Some(0) {
        return Ok(VecDeque::new());
    }
    let mut raw_buf = vec![MaybeUninit::<u8>::uninit(); RAW_DIR_BUF_BYTES];
    let mut raw = RawDir::new(dir_fd, &mut raw_buf);
    let mut names = Vec::new();
    while let Some(entry) = raw.next() {
        let entry = entry.map_err(io::Error::from)?;
        let bytes = entry.file_name().to_bytes();
        if bytes == b"." || bytes == b".." {
            continue;
        }
        let name = std::str::from_utf8(bytes).map_err(|_| {
            io::Error::new(ErrorKind::InvalidData, "directory contains a non-UTF-8 file name")
        })?;
        names.push(name.to_owned());
        if max_entries.is_some_and(|cap| names.len() >= cap) {
            break;
        }
    }
    names.sort();
    Ok(names.into())
}

struct DirWalkFrame {
    dir_fd: OwnedFd,
    rel_prefix: String,
    entries: Option<VecDeque<String>>,
}

struct OpenPackFile {
    file: File,
    remaining: u64,
    pad_remaining: usize,
}

/// Pull-based streaming uncompressed PAX tar packer over a confined Linux directory tree.
///
/// Implements [`Read`] so it plugs directly into `AsyncCpSource` with bounded memory and lazy,
/// budget-capped directory enumeration inside the cancellable worker thread.
pub(crate) struct DirPackReader {
    stack: Vec<DirWalkFrame>,
    waiting: u64,
    current_file: Option<OpenPackFile>,
    pending: Vec<u8>,
    pending_pos: usize,
    limits: PaxLimits,
    encoder: PaxHeaderEncoder,
    stats: PaxStats,
    state: SharedDirState,
    eof_emitted: bool,
    failed: bool,
}

impl DirPackReader {
    pub(crate) fn new(root_fd: OwnedFd, limits: PaxLimits, state: SharedDirState) -> io::Result<Self> {
        Ok(Self {
            stack: vec![DirWalkFrame { dir_fd: root_fd, rel_prefix: String::new(), entries: None }],
            waiting: 0,
            current_file: None,
            pending: Vec::new(),
            pending_pos: 0,
            limits,
            encoder: PaxHeaderEncoder::new(limits),
            stats: PaxStats::default(),
            state,
            eof_emitted: false,
            failed: false,
        })
    }

    fn record_problem(&self, problem: DirTransferProblem) {
        let mut guard = lock_state(&self.state);
        guard.stats = self.stats;
        guard.problem.get_or_insert(problem);
    }

    fn publish_stats(&self) {
        lock_state(&self.state).stats = self.stats;
    }

    fn fail_pax(&mut self, error: PaxError) -> io::Error {
        self.failed = true;
        if let Some(problem) = problem_for_pax(&error) {
            self.record_problem(problem);
        }
        io::Error::other(error.to_string())
    }

    fn fail_special(&mut self) -> io::Error {
        self.failed = true;
        self.record_problem(DirTransferProblem::PolicyViolation(SOURCE_SPECIAL_MESSAGE.into()));
        io::Error::other(SOURCE_SPECIAL_MESSAGE)
    }

    fn ensure_top_listed(&mut self) -> io::Result<()> {
        let needs_list = self.stack.last().is_some_and(|frame| frame.entries.is_none());
        if !needs_list {
            return Ok(());
        }
        let room = self.limits.max_entries.saturating_sub(self.stats.entries().saturating_add(self.waiting));
        let most = usize::try_from(room).unwrap_or(usize::MAX).saturating_add(1);
        let listed = list_dir_names_sorted(&self.stack.last().expect("stack non-empty").dir_fd, Some(most))?;
        if listed.len() as u64 > room {
            return Err(self.fail_pax(PaxError::EntryLimitExceeded { max_entries: self.limits.max_entries }));
        }
        self.waiting = self.waiting.saturating_add(listed.len() as u64);
        self.stack.last_mut().expect("stack non-empty").entries = Some(listed);
        Ok(())
    }

    fn advance(&mut self) -> io::Result<()> {
        loop {
            if self.stack.is_empty() {
                if !self.eof_emitted {
                    self.pending.clear();
                    self.pending.resize(TAR_BLOCK_SIZE * 2, 0);
                    self.pending_pos = 0;
                    self.eof_emitted = true;
                    self.publish_stats();
                }
                return Ok(());
            }
            self.ensure_top_listed()?;
            let Some((name, rel_path)) = ({
                let frame = self.stack.last_mut().expect("stack non-empty");
                frame.entries.as_mut().expect("just listed").pop_front().map(|name| {
                    let rel_path = if frame.rel_prefix.is_empty() {
                        name.clone()
                    } else {
                        format!("{}/{name}", frame.rel_prefix)
                    };
                    (name, rel_path)
                })
            }) else {
                self.stack.pop();
                continue;
            };
            self.waiting = self.waiting.saturating_sub(1);

            if let Err(error) = validate_pack_component(&name, self.limits.allow_hidden) {
                return Err(self.fail_pax(error));
            }
            let st =
                statat(&self.stack.last().expect("stack non-empty").dir_fd, &name, AtFlags::SYMLINK_NOFOLLOW)
                    .map_err(io::Error::from)?;
            match FileType::from_raw_mode(st.st_mode) {
                FileType::Symlink => {
                    self.failed = true;
                    self.record_problem(DirTransferProblem::Symlink {
                        path: rel_path,
                        message: "Refusing to copy symbolic link.".into(),
                    });
                    return Err(io::Error::new(
                        ErrorKind::PermissionDenied,
                        "Refusing to copy symbolic link.",
                    ));
                }
                FileType::Directory => {
                    // Stack includes root at index 0, so `self.stack.len()` equals this directory's
                    // relative component depth (1..=MAX_DIR_DEPTH allowed, > MAX_DIR_DEPTH refused).
                    if self.stack.len() > MAX_DIR_DEPTH {
                        return Err(self.fail_pax(PaxError::UnsafePath(format!(
                            "the path is deeper than {MAX_DIR_DEPTH} directories"
                        ))));
                    }
                    if self.stats.entries() >= self.limits.max_entries {
                        return Err(self.fail_pax(PaxError::EntryLimitExceeded {
                            max_entries: self.limits.max_entries,
                        }));
                    }
                    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
                    let child_fd = match walk(|| {
                        openat2(
                            &self.stack.last().expect("stack non-empty").dir_fd,
                            &name,
                            flags,
                            Mode::empty(),
                            RESOLVE_CONFINED,
                        )
                    }) {
                        Ok(fd) => fd,
                        Err(Errno::LOOP) => {
                            self.failed = true;
                            self.record_problem(DirTransferProblem::Symlink {
                                path: rel_path,
                                message: "Refusing to copy symbolic link.".into(),
                            });
                            return Err(io::Error::new(
                                ErrorKind::PermissionDenied,
                                "Refusing to copy symbolic link.",
                            ));
                        }
                        Err(errno) => return Err(io::Error::from(errno)),
                    };
                    let child_st = fstat(&child_fd).map_err(io::Error::from)?;
                    if FileType::from_raw_mode(child_st.st_mode) != FileType::Directory {
                        return Err(self.fail_special());
                    }
                    let mode = child_st.st_mode & PERMISSION_BITS;
                    let headers =
                        self.encoder.encode_entry(&rel_path, true, 0, mode).map_err(|e| self.fail_pax(e))?;
                    self.stats.dirs += 1;
                    self.publish_stats();
                    self.stack.push(DirWalkFrame { dir_fd: child_fd, rel_prefix: rel_path, entries: None });
                    self.pending = headers;
                    self.pending_pos = 0;
                    return Ok(());
                }
                FileType::RegularFile => {
                    if self.stats.entries() >= self.limits.max_entries {
                        return Err(self.fail_pax(PaxError::EntryLimitExceeded {
                            max_entries: self.limits.max_entries,
                        }));
                    }
                    let flags = OFlags::RDONLY
                        | OFlags::NOFOLLOW
                        | OFlags::CLOEXEC
                        | OFlags::NONBLOCK
                        | OFlags::NOCTTY;
                    let file_fd = match walk(|| {
                        openat2(
                            &self.stack.last().expect("stack non-empty").dir_fd,
                            &name,
                            flags,
                            Mode::empty(),
                            RESOLVE_CONFINED,
                        )
                    }) {
                        Ok(fd) => fd,
                        Err(Errno::LOOP) => {
                            self.failed = true;
                            self.record_problem(DirTransferProblem::Symlink {
                                path: rel_path,
                                message: "Refusing to copy symbolic link.".into(),
                            });
                            return Err(io::Error::new(
                                ErrorKind::PermissionDenied,
                                "Refusing to copy symbolic link.",
                            ));
                        }
                        Err(errno) => return Err(io::Error::from(errno)),
                    };
                    let file_st = fstat(&file_fd).map_err(io::Error::from)?;
                    if FileType::from_raw_mode(file_st.st_mode) != FileType::RegularFile {
                        return Err(self.fail_special());
                    }
                    if let Ok(current) = fcntl_getfl(&file_fd)
                        && current.contains(OFlags::NONBLOCK)
                    {
                        let _ = fcntl_setfl(&file_fd, current - OFlags::NONBLOCK);
                    }
                    let size = u64::try_from(file_st.st_size).unwrap_or(0);
                    if self.stats.bytes.checked_add(size).is_none_or(|t| t > self.limits.max_bytes) {
                        return Err(
                            self.fail_pax(PaxError::SizeLimitExceeded { max_bytes: self.limits.max_bytes })
                        );
                    }
                    let mode = file_st.st_mode & PERMISSION_BITS;
                    let headers = self
                        .encoder
                        .encode_entry(&rel_path, false, size, mode)
                        .map_err(|e| self.fail_pax(e))?;
                    self.pending = headers;
                    self.pending_pos = 0;
                    if size == 0 {
                        // Verify empty file did not grow between fstat and finish.
                        let mut file = File::from(file_fd);
                        let mut extra = [0u8; 1];
                        if file.read(&mut extra)? != 0 {
                            self.failed = true;
                            return Err(io::Error::other("source file grew while copying"));
                        }
                        self.stats.files += 1;
                        self.publish_stats();
                    } else {
                        let rem = (size % TAR_BLOCK_SIZE as u64) as usize;
                        let pad_remaining = if rem == 0 { 0 } else { TAR_BLOCK_SIZE - rem };
                        self.current_file =
                            Some(OpenPackFile { file: File::from(file_fd), remaining: size, pad_remaining });
                    }
                    return Ok(());
                }
                _ => return Err(self.fail_special()),
            }
        }
    }
}

impl Read for DirPackReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if self.failed {
            return Err(io::Error::other("directory packer already failed"));
        }
        loop {
            if self.pending_pos < self.pending.len() {
                let take = (self.pending.len() - self.pending_pos).min(buf.len());
                buf[..take].copy_from_slice(&self.pending[self.pending_pos..self.pending_pos + take]);
                self.pending_pos += take;
                if self.pending_pos == self.pending.len() {
                    self.pending.clear();
                    self.pending_pos = 0;
                }
                return Ok(take);
            }
            if let Some(active) = self.current_file.as_mut()
                && active.remaining > 0
            {
                let most = usize::try_from(active.remaining.min(buf.len() as u64)).unwrap_or(buf.len());
                let read = match active.file.read(&mut buf[..most]) {
                    Ok(0) => {
                        self.failed = true;
                        return Err(io::Error::new(
                            ErrorKind::UnexpectedEof,
                            "source file shrank while copying",
                        ));
                    }
                    Ok(read) => read,
                    Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                    Err(err) => {
                        self.failed = true;
                        return Err(err);
                    }
                };
                active.remaining -= read as u64;
                self.stats.bytes += read as u64;
                if active.remaining == 0 {
                    let mut extra = [0u8; 1];
                    loop {
                        match active.file.read(&mut extra) {
                            Ok(0) => break,
                            Ok(_) => {
                                self.failed = true;
                                return Err(io::Error::other("source file grew while copying"));
                            }
                            Err(err) if err.kind() == ErrorKind::Interrupted => {}
                            Err(err) => {
                                self.failed = true;
                                return Err(err);
                            }
                        }
                    }
                    let pad = active.pad_remaining;
                    self.current_file = None;
                    self.stats.files += 1;
                    self.publish_stats();
                    if pad > 0 {
                        self.pending.clear();
                        self.pending.resize(pad, 0);
                        self.pending_pos = 0;
                    }
                }
                return Ok(read);
            }
            if self.eof_emitted {
                return Ok(0);
            }
            self.advance()?;
        }
    }
}
