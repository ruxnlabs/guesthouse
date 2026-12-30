//! Recursive directory copy over streaming uncompressed PAX `tar` archives.
//!
//! Both directions stay strictly confined to open directory descriptors with `O_NOFOLLOW`:
//!
//! - [`get_dir`] walks the source directory by open directory descriptors, rejects symlinks,
//!   special files, invalid names, and excessive depth, and streams a PAX tar archive directly
//!   over the worker socket with `O(1)` read/write buffers and `O(depth)` open descriptors.
//! - [`put_dir`] refuses to overwrite or merge into any existing destination path, hands the
//!   parent `O_PATH` descriptor to the agent before creating `.gh-cp-<hex>.tmp`, unpacks strictly
//!   beneath that staging directory without ever holding `O(N)` open files, applies final
//!   directory modes deepest-first, syncs, and publishes atomically via `renameat2(..., RENAME_NOREPLACE)`.

use crate::copy_worker::{Agent, Copied, Failure};
use crate::place::{
    MOST_PATH_BYTES, PERMISSION_BITS, Refusal, SYNC_EVERY, remove_dir_tree_at, temporary_name,
};
use crate::sys::{self, Kind};
use guesthouse_guest_exec::messages::is_eof_data;
use guesthouse_guest_exec::pax::{
    MAX_DIR_DEPTH, MAX_REL_PATH_BYTES, PaxEntryHandler, PaxError, PaxLimits, PaxUnpacker, PaxWriter,
    validate_pack_component,
};
use guesthouse_guest_exec::{CpFailureKind, CpPutOpen, CreditPayload, ExecError, FrameType, MAX_PAYLOAD_LEN};
use std::cell::Cell;
use std::collections::HashMap;
use std::ffi::{CStr, CString};
use std::fs::File;
use std::io::{self, ErrorKind, Read, Write};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

const DEST_EXISTS: &str = "destination already exists; refusing to overwrite or merge into an existing path";
const SPECIAL_SOURCE: &str =
    "source is a pipe, a socket or a device, and only directories and regular files are copied";
const SPECIAL_ENTRY: &str =
    "source contains a pipe, a socket or a device, and only directories and regular files are copied";

/// Streams a directory tree as an uncompressed PAX tar archive to the agent.
pub(crate) fn get_dir(agent: &mut Agent, path: &str, home: Option<&Path>) -> Result<Copied, Failure> {
    get_dir_with_limits(agent, path, home, PaxLimits::default())
}

pub(crate) fn get_dir_with_limits(
    agent: &mut Agent,
    path: &str,
    home: Option<&Path>,
    limits: PaxLimits,
) -> Result<Copied, Failure> {
    let root = open_source_dir(path, home)?;
    let cancelled = Cell::new(false);
    let sink = TarSocketWriter::new(agent, &cancelled);
    let mut writer = PaxWriter::new(sink, limits);
    let mut read_buf = vec![0u8; MAX_PAYLOAD_LEN];
    let mut waiting = 0u64;
    walk_dir(root.as_fd(), "", 0, limits.max_entries, &mut waiting, &mut writer, &cancelled, &mut read_buf)?;
    let (_, stats) = writer.finish().map_err(|err| map_pax_write_err(err, &cancelled))?;
    Ok(Copied { files: stats.files, bytes: stats.bytes })
}

/// Receives an uncompressed PAX tar stream, stages it privately, and publishes it atomically.
pub(crate) fn put_dir(
    agent: &mut Agent,
    open: &CpPutOpen,
    home: Option<&Path>,
    temporary: &str,
) -> Result<Copied, Failure> {
    put_dir_with_limits(agent, open, home, temporary, PaxLimits::default())
}

pub(crate) fn put_dir_with_limits(
    agent: &mut Agent,
    open: &CpPutOpen,
    home: Option<&Path>,
    temporary: &str,
    limits: PaxLimits,
) -> Result<Copied, Failure> {
    let (parent, leaf, display) = resolve_dest_dir(&open.path, home)?;
    check_absent(parent.as_fd(), &leaf, &display)?;
    let temp_name = temporary_name(temporary)?;
    agent.has_folder_fd(parent.as_fd()).ok_or_else(Failure::cancelled)?;
    let staging = StagingDir::create(parent.as_fd(), temp_name)?;
    let default_dir_mode = sys::usual_dir_permissions();
    let handler = UnpackHandler::new(staging, default_dir_mode);
    let mut unpacker = PaxUnpacker::new(handler, limits);

    loop {
        let piece = agent.next().filter(|frame| frame.kind == FrameType::Data);
        let piece = piece.ok_or_else(Failure::cancelled)?.payload;
        if is_eof_data(&piece) {
            break;
        }
        unpacker.feed(&piece).map_err(|err| refusal_for_pax(&err))?;
        let credit = CreditPayload(piece.len() as u32).encode();
        agent.say(FrameType::Credit, &credit).ok_or_else(Failure::cancelled)?;
    }

    let (mut handler, stats) = unpacker.finish().map_err(|err| refusal_for_pax(&err))?;
    handler.apply_dir_modes()?;

    let root_mode = open.mode.map(|mode| mode & PERMISSION_BITS).unwrap_or(default_dir_mode);
    let staging_fd = handler.staging.fd()?;
    let set = sys::chmod_fd(staging_fd, root_mode);
    if let (Some(_), Err(error)) = (open.mode, set) {
        return Err(Refusal::new(format!("destination can't get the permissions asked for: {error}")).into());
    }
    sys::sync_fd(staging_fd)
        .map_err(|error| Refusal::new(format!("destination can't be synced: {error}")))?;
    handler.staging.close_dir();

    check_absent(parent.as_fd(), &leaf, &display)?;
    if !agent.goes_on() {
        return Err(Failure::cancelled());
    }
    if let Err(error) = sys::rename_noreplace_at(parent.as_fd(), &handler.staging.temp_name, &leaf) {
        if error.kind() == ErrorKind::AlreadyExists {
            check_absent(parent.as_fd(), &leaf, &display)?;
            return Err(Refusal::new(DEST_EXISTS).into());
        }
        return Err(Refusal::new(format!("destination can't be written: {error}")).into());
    }
    handler.staging.mark_published();
    Ok(Copied { files: stats.files, bytes: stats.bytes })
}

/// Buffers tar writes into non-empty `FrameType::Data` frames of at most `MAX_PAYLOAD_LEN` bytes.
struct TarSocketWriter<'a> {
    agent: &'a mut Agent,
    buf: Vec<u8>,
    cancelled: &'a Cell<bool>,
}

impl<'a> TarSocketWriter<'a> {
    fn new(agent: &'a mut Agent, cancelled: &'a Cell<bool>) -> Self {
        Self { agent, buf: Vec::with_capacity(MAX_PAYLOAD_LEN), cancelled }
    }

    fn send_chunk(&mut self, chunk: &[u8]) -> io::Result<()> {
        if chunk.is_empty() {
            return Ok(());
        }
        if self.agent.say(FrameType::Data, chunk).is_none() {
            self.cancelled.set(true);
            return Err(io::Error::new(ErrorKind::BrokenPipe, "the copy was cancelled"));
        }
        Ok(())
    }
}

impl Write for TarSocketWriter<'_> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if self.cancelled.get() {
            return Err(io::Error::new(ErrorKind::BrokenPipe, "the copy was cancelled"));
        }
        if data.is_empty() {
            return Ok(0);
        }
        if self.buf.len() + data.len() > MAX_PAYLOAD_LEN {
            self.flush()?;
            let mut rest = data;
            while rest.len() >= MAX_PAYLOAD_LEN {
                self.send_chunk(&rest[..MAX_PAYLOAD_LEN])?;
                rest = &rest[MAX_PAYLOAD_LEN..];
            }
            self.buf.extend_from_slice(rest);
        } else {
            self.buf.extend_from_slice(data);
        }
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        if self.cancelled.get() {
            return Err(io::Error::new(ErrorKind::BrokenPipe, "the copy was cancelled"));
        }
        if !self.buf.is_empty() {
            let chunk = std::mem::take(&mut self.buf);
            let result = self.send_chunk(&chunk);
            self.buf = chunk;
            self.buf.clear();
            result?;
        }
        Ok(())
    }
}

fn refusal_for_pax(error: &PaxError) -> Refusal {
    let refusal = Refusal::new(error.to_string());
    match error {
        PaxError::SizeLimitExceeded { .. }
        | PaxError::PaxHeaderLimitExceeded { .. }
        | PaxError::PathTableLimitExceeded { .. } => refusal.with_kind(CpFailureKind::ByteLimit),
        PaxError::EntryLimitExceeded { .. } => refusal.with_kind(CpFailureKind::EntryLimit),
        PaxError::UnsafePath(_) | PaxError::HiddenPath(_) | PaxError::UnsupportedEntryType(_) => {
            refusal.with_kind(CpFailureKind::PolicyDenied)
        }
        _ => refusal,
    }
}

fn link_denied(what: &str, path: &str) -> Refusal {
    Refusal::link(what, path).with_kind(CpFailureKind::PolicyDenied)
}

fn map_pax_write_err(error: PaxError, cancelled: &Cell<bool>) -> Failure {
    if cancelled.get() { Failure::cancelled() } else { refusal_for_pax(&error).into() }
}

fn check_basic_path(path: &str) -> Result<(), Refusal> {
    if path.is_empty() {
        return Err(Refusal::new("the path is empty"));
    }
    if path.contains('\0') {
        return Err(Refusal::new("the path has a zero byte in it"));
    }
    if path.len() > MOST_PATH_BYTES {
        return Err(Refusal::new("the path is too long"));
    }
    Ok(())
}

fn start_folder(from_root: bool, home: Option<&Path>) -> Result<&Path, Refusal> {
    match home {
        _ if from_root => Ok(Path::new("/")),
        Some(home) if home.is_absolute() => Ok(home),
        _ => Err(Refusal::new("the path is relative, and the user has no home folder")),
    }
}

fn as_c_str(name: &str) -> Result<CString, Refusal> {
    CString::new(name).map_err(|_| Refusal::new("the path has a zero byte in it"))
}

fn split_with_ends(path: &str) -> Vec<(&str, usize)> {
    let mut end = 0;
    path.split('/')
        .map(|name| {
            let at = end + name.len();
            end = at + 1;
            (name, at)
        })
        .collect()
}

fn walk_folder(folder: BorrowedFd<'_>, name: &CStr, prefix: &str) -> Result<OwnedFd, Refusal> {
    sys::open_folder_at(folder, name).map_err(|error| match sys::look_at(folder, name) {
        Ok(Kind::Link) => link_denied("a folder of the path", prefix),
        Ok(Kind::File { .. } | Kind::Special) => Refusal::new("a folder of the path is not a folder"),
        Ok(Kind::Folder) | Err(_) => Refusal::new(format!("a folder of the path can't be opened: {error}")),
    })
}

/// Resolves a recursive `CpGet` source directory without following symlinks on or at the path.
fn open_source_dir(path: &str, home: Option<&Path>) -> Result<OwnedFd, Refusal> {
    check_basic_path(path)?;
    let raw_parts = split_with_ends(path);
    if raw_parts.iter().any(|(name, _)| *name == "..") {
        return Err(Refusal::new("the path has a .. in it, which is not followed")
            .with_kind(CpFailureKind::PolicyDenied));
    }
    let mut parts: Vec<_> = raw_parts.into_iter().filter(|(name, _)| !matches!(*name, "" | ".")).collect();
    let start = start_folder(path.starts_with('/'), home)?;
    if parts.is_empty() {
        return sys::open_start_dir(start)
            .map_err(|error| Refusal::new(format!("source can't be opened: {error}")));
    }
    let mut folder = sys::open_start(start)
        .map_err(|error| Refusal::new(format!("the folder it starts in can't be opened: {error}")))?;
    let (last_name, last_end) = parts.pop().expect("checked non-empty");
    for (name, end) in parts {
        let c_name = as_c_str(name)?;
        folder = walk_folder(folder.as_fd(), &c_name, &path[..end])?;
    }
    let c_last = as_c_str(last_name)?;
    let display = &path[..last_end];
    match sys::look_at(folder.as_fd(), &c_last) {
        Ok(Kind::Folder) => {}
        Ok(Kind::Link) => return Err(link_denied("source", display)),
        Ok(Kind::File { .. }) => return Err(Refusal::new("source is not a directory")),
        Ok(Kind::Special) => return Err(Refusal::new(SPECIAL_SOURCE).with_kind(CpFailureKind::PolicyDenied)),
        Err(error) if error.kind() == ErrorKind::NotFound => return Err(Refusal::new("source is not there")),
        Err(error) => return Err(Refusal::new(format!("source can't be looked at: {error}"))),
    }
    sys::open_dir_at(folder.as_fd(), &c_last).map_err(|error| match error.raw_os_error() {
        Some(libc::ELOOP) => link_denied("source", display),
        Some(libc::ENOTDIR) => match sys::look_at(folder.as_fd(), &c_last) {
            Ok(Kind::Link) => link_denied("source", display),
            Ok(Kind::Special) => Refusal::new(SPECIAL_SOURCE).with_kind(CpFailureKind::PolicyDenied),
            _ => Refusal::new("source is not a directory"),
        },
        _ => Refusal::new(format!("source can't be opened: {error}")),
    })
}

#[allow(clippy::too_many_arguments)]
fn walk_dir(
    dir_fd: BorrowedFd<'_>,
    rel_prefix: &str,
    depth: usize,
    max_entries: u64,
    waiting: &mut u64,
    writer: &mut PaxWriter<TarSocketWriter<'_>>,
    cancelled: &Cell<bool>,
    read_buf: &mut [u8],
) -> Result<(), Failure> {
    let room = max_entries.saturating_sub(writer.stats().entries().saturating_add(*waiting));
    let most = usize::try_from(room).unwrap_or(usize::MAX).saturating_add(1);
    let mut names = sys::read_dir_names_capped(dir_fd, most)
        .map_err(|error| Refusal::new(format!("source directory can't be read: {error}")))?;
    if names.len() as u64 > room {
        return Err(refusal_for_pax(&PaxError::EntryLimitExceeded { max_entries }).into());
    }
    names.sort();
    if !names.is_empty() && depth >= MAX_DIR_DEPTH {
        return Err(Refusal::new(format!("source directory is deeper than {MAX_DIR_DEPTH} directories"))
            .with_kind(CpFailureKind::PolicyDenied)
            .into());
    }
    *waiting = waiting.saturating_add(names.len() as u64);
    for c_name in names {
        *waiting = waiting.saturating_sub(1);
        let name = c_name.to_str().map_err(|_| {
            Refusal::new("a name in the source directory is not valid UTF-8")
                .with_kind(CpFailureKind::PolicyDenied)
        })?;
        validate_pack_component(name, true).map_err(|err| refusal_for_pax(&err))?;
        let rel_path = if rel_prefix.is_empty() { name.to_owned() } else { format!("{rel_prefix}/{name}") };
        if rel_path.len() > MAX_REL_PATH_BYTES {
            return Err(Refusal::new("a path in the source directory is too long")
                .with_kind(CpFailureKind::PolicyDenied)
                .into());
        }
        match sys::look_at(dir_fd, &c_name) {
            Ok(Kind::Link) => return Err(link_denied("source entry", &rel_path).into()),
            Ok(Kind::Special) => {
                return Err(Refusal::new(SPECIAL_ENTRY).with_kind(CpFailureKind::PolicyDenied).into());
            }
            Ok(Kind::Folder) => {
                let sub = open_child_dir(dir_fd, &c_name, &rel_path)?;
                let mode = sys::fd_permissions(sub.as_fd())
                    .map_err(|error| Refusal::new(format!("source directory can't be looked at: {error}")))?;
                writer.write_dir(&rel_path, mode).map_err(|err| map_pax_write_err(err, cancelled))?;
                walk_dir(
                    sub.as_fd(),
                    &rel_path,
                    depth + 1,
                    max_entries,
                    waiting,
                    writer,
                    cancelled,
                    read_buf,
                )?;
            }
            Ok(Kind::File { .. }) => {
                pack_regular_file(dir_fd, &c_name, &rel_path, writer, cancelled, read_buf)?;
            }
            Err(error) => {
                return Err(Refusal::new(format!("source entry can't be looked at: {error}")).into());
            }
        }
    }
    Ok(())
}

fn open_child_dir(parent: BorrowedFd<'_>, name: &CStr, rel_path: &str) -> Result<OwnedFd, Refusal> {
    sys::open_dir_at(parent, name).map_err(|error| match error.raw_os_error() {
        Some(libc::ELOOP) => link_denied("source entry", rel_path),
        Some(libc::ENOTDIR) => match sys::look_at(parent, name) {
            Ok(Kind::Link) => link_denied("source entry", rel_path),
            _ => Refusal::new("source entry changed type while reading"),
        },
        _ => Refusal::new(format!("source directory can't be opened: {error}")),
    })
}

fn pack_regular_file(
    parent: BorrowedFd<'_>,
    name: &CStr,
    rel_path: &str,
    writer: &mut PaxWriter<TarSocketWriter<'_>>,
    cancelled: &Cell<bool>,
    read_buf: &mut [u8],
) -> Result<(), Failure> {
    let mut file = sys::open_file_at(parent, name).map_err(|error| {
        if error.raw_os_error() == Some(libc::ELOOP) {
            link_denied("source entry", rel_path)
        } else {
            Refusal::new(format!("source file can't be opened: {error}"))
        }
    })?;
    let meta =
        file.metadata().map_err(|error| Refusal::new(format!("source file can't be looked at: {error}")))?;
    if !meta.is_file() {
        return Err(Refusal::new("source entry is not a regular file")
            .with_kind(CpFailureKind::PolicyDenied)
            .into());
    }
    let size = meta.len();
    let mode = meta.permissions().mode() & PERMISSION_BITS;
    writer.begin_file(rel_path, size, mode).map_err(|err| map_pax_write_err(err, cancelled))?;

    let mut remaining = size;
    while remaining > 0 {
        let want = usize::try_from(remaining.min(read_buf.len() as u64)).unwrap_or(read_buf.len());
        match file.read(&mut read_buf[..want]) {
            Ok(0) => return Err(Refusal::new("source file shrank while reading").into()),
            Ok(read) => {
                writer
                    .write_file_chunk(&read_buf[..read])
                    .map_err(|err| map_pax_write_err(err, cancelled))?;
                remaining -= read as u64;
            }
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            Err(error) => {
                let why = Refusal::new(format!("source can't be read on: {error}"));
                return Err(Failure { error: ExecError::ConnectionLost, why });
            }
        }
    }
    let mut extra = [0u8; 1];
    loop {
        match file.read(&mut extra) {
            Ok(0) => break,
            Ok(_) => return Err(Refusal::new("source file grew while reading").into()),
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            Err(error) => {
                let why = Refusal::new(format!("source can't be read on: {error}"));
                return Err(Failure { error: ExecError::ConnectionLost, why });
            }
        }
    }
    writer.end_file().map_err(|err| map_pax_write_err(err, cancelled))
}

/// Resolves a recursive `CpPut` destination into `(parent_o_path_fd, leaf_name, display_path)`.
fn resolve_dest_dir(path: &str, home: Option<&Path>) -> Result<(OwnedFd, CString, String), Refusal> {
    check_basic_path(path)?;
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() {
        return Err(Refusal::new("destination cannot be the root directory"));
    }
    let raw_parts = split_with_ends(trimmed);
    if raw_parts.iter().any(|(name, _)| *name == "..") {
        return Err(Refusal::new("the path has a .. in it, which is not followed")
            .with_kind(CpFailureKind::PolicyDenied));
    }
    if raw_parts.last().is_none_or(|(name, _)| matches!(*name, "" | "." | "..")) {
        return Err(Refusal::new("destination path cannot end with . or .."));
    }
    let mut parts: Vec<_> = raw_parts.into_iter().filter(|(name, _)| !matches!(*name, "" | ".")).collect();
    let start = start_folder(path.starts_with('/'), home)?;
    let mut parent = sys::open_start(start)
        .map_err(|error| Refusal::new(format!("the folder it starts in can't be opened: {error}")))?;
    let (leaf_name, leaf_end) =
        parts.pop().ok_or_else(|| Refusal::new("destination cannot be the root directory"))?;
    for (name, end) in parts {
        let c_name = as_c_str(name)?;
        parent = walk_folder(parent.as_fd(), &c_name, &trimmed[..end])?;
    }
    Ok((parent, as_c_str(leaf_name)?, trimmed[..leaf_end].to_owned()))
}

fn check_absent(parent: BorrowedFd<'_>, leaf: &CStr, display: &str) -> Result<(), Refusal> {
    match sys::look_at(parent, leaf) {
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Ok(Kind::Link) => Err(link_denied("destination", display)),
        Ok(Kind::File { .. } | Kind::Folder | Kind::Special) => Err(Refusal::new(DEST_EXISTS)),
        Err(error) => Err(Refusal::new(format!("destination can't be looked at: {error}"))),
    }
}

/// A private staging directory inside `parent`; recursively removed on drop unless published.
struct StagingDir<'a> {
    parent: BorrowedFd<'a>,
    temp_name: CString,
    dir: Option<OwnedFd>,
    published: bool,
}

impl<'a> StagingDir<'a> {
    fn create(parent: BorrowedFd<'a>, temp_name: CString) -> Result<Self, Refusal> {
        sys::mkdir_at(parent, &temp_name, 0o700).map_err(|error| {
            Refusal::new(format!("no directory can be made in the destination's folder: {error}"))
        })?;
        // Arm the drop guard immediately so any failure below cleans up the created directory.
        let mut guard = Self { parent, temp_name, dir: None, published: false };
        let fd = sys::open_dir_at(parent, &guard.temp_name).map_err(|error| {
            Refusal::new(format!("no directory can be made in the destination's folder: {error}"))
        })?;
        let _ = sys::chmod_fd(fd.as_fd(), 0o700);
        guard.dir = Some(fd);
        Ok(guard)
    }

    fn fd(&self) -> Result<BorrowedFd<'_>, Refusal> {
        self.dir.as_ref().map(OwnedFd::as_fd).ok_or_else(|| Refusal::new("staging directory is closed"))
    }

    fn close_dir(&mut self) {
        self.dir.take();
    }

    fn mark_published(&mut self) {
        self.published = true;
    }
}

impl Drop for StagingDir<'_> {
    fn drop(&mut self) {
        self.dir.take();
        if !self.published {
            let _ = remove_dir_tree_at(self.parent, &self.temp_name);
        }
    }
}

struct ActiveFile {
    file: File,
    mode: u32,
    expected: u64,
    written: u64,
    unsynced: u64,
}

/// Strictly confined PAX entry sink writing into [`StagingDir`].
///
/// `active_file` is declared before `staging` so any open file descriptor is closed before the
/// staging tree is removed on drop.
struct UnpackHandler<'a> {
    active_file: Option<ActiveFile>,
    dir_modes: HashMap<Vec<CString>, (u32, bool)>,
    default_dir_mode: u32,
    staging: StagingDir<'a>,
}

impl<'a> UnpackHandler<'a> {
    fn new(staging: StagingDir<'a>, default_dir_mode: u32) -> Self {
        Self { active_file: None, dir_modes: HashMap::new(), default_dir_mode, staging }
    }

    fn apply_dir_modes(&mut self) -> Result<(), Refusal> {
        let staging_fd = self.staging.fd()?;
        let mut dirs: Vec<(Vec<CString>, u32, bool)> =
            self.dir_modes.drain().map(|(parts, (mode, explicit))| (parts, mode, explicit)).collect();
        // Deepest first so every ancestor stays 0o700 while its descendants receive final modes.
        dirs.sort_by(|a, b| b.0.len().cmp(&a.0.len()).then_with(|| a.0.cmp(&b.0)));
        for (parts, mode, explicit) in dirs {
            let target = open_existing_dir_chain(staging_fd, &parts)?;
            let set = sys::chmod_fd(target.as_fd(), mode);
            if explicit && let Err(error) = set {
                return Err(Refusal::new(format!("destination directory can't get permissions: {error}")));
            }
        }
        Ok(())
    }
}

impl PaxEntryHandler for UnpackHandler<'_> {
    fn on_dir(&mut self, components: &[&str], mode: u32) -> Result<(), PaxError> {
        if self.active_file.is_some() {
            return Err(PaxError::Malformed("directory entry while a file is open".into()));
        }
        let staging_fd = self.staging.fd().map_err(|err| PaxError::Io(err.message))?;
        let dir =
            open_or_create_dir_chain(staging_fd, components, &mut self.dir_modes, self.default_dir_mode)?;
        drop(dir);
        let key: Vec<CString> =
            components.iter().map(|part| component_to_cstr(part)).collect::<Result<_, _>>()?;
        self.dir_modes.insert(key, (mode & PERMISSION_BITS, true));
        Ok(())
    }

    fn begin_file(&mut self, components: &[&str], size: u64, mode: u32) -> Result<(), PaxError> {
        if self.active_file.is_some() {
            return Err(PaxError::Malformed("nested file entry before previous file ended".into()));
        }
        let (&leaf, parents) = components
            .split_last()
            .ok_or_else(|| PaxError::UnsafePath("file entry has no path components".into()))?;
        let c_leaf = component_to_cstr(leaf)?;
        let staging_fd = self.staging.fd().map_err(|err| PaxError::Io(err.message))?;
        let parent_dir =
            open_or_create_dir_chain(staging_fd, parents, &mut self.dir_modes, self.default_dir_mode)?;
        let file = sys::create_file_at(parent_dir.as_fd(), &c_leaf)
            .map_err(|error| PaxError::Io(format!("can't create destination file: {error}")))?;
        drop(parent_dir);
        self.active_file =
            Some(ActiveFile { file, mode: mode & PERMISSION_BITS, expected: size, written: 0, unsynced: 0 });
        Ok(())
    }

    fn write_file_chunk(&mut self, bytes: &[u8]) -> Result<(), PaxError> {
        let Some(active) = self.active_file.as_mut() else {
            return Err(PaxError::Malformed("write_file_chunk without open file".into()));
        };
        active
            .file
            .write_all(bytes)
            .map_err(|error| PaxError::Io(format!("destination can't be written: {error}")))?;
        active.written += bytes.len() as u64;
        active.unsynced += bytes.len() as u64;
        if active.unsynced >= SYNC_EVERY {
            active
                .file
                .sync_data()
                .map_err(|error| PaxError::Io(format!("destination can't be synced: {error}")))?;
            active.unsynced = 0;
        }
        Ok(())
    }

    fn end_file(&mut self) -> Result<(), PaxError> {
        let Some(active) = self.active_file.take() else {
            return Err(PaxError::Malformed("end_file without open file".into()));
        };
        if active.written != active.expected {
            return Err(PaxError::Malformed("unpacked file length does not match header".into()));
        }
        sys::chmod_fd(active.file.as_fd(), active.mode)
            .map_err(|error| PaxError::Io(format!("destination file can't get permissions: {error}")))?;
        active
            .file
            .sync_all()
            .map_err(|error| PaxError::Io(format!("destination can't be synced: {error}")))?;
        Ok(())
    }
}

enum DirRef<'a> {
    Borrowed(BorrowedFd<'a>),
    Owned(OwnedFd),
}

impl DirRef<'_> {
    fn as_fd(&self) -> BorrowedFd<'_> {
        match self {
            Self::Borrowed(fd) => *fd,
            Self::Owned(fd) => fd.as_fd(),
        }
    }
}

fn component_to_cstr(part: &str) -> Result<CString, PaxError> {
    if part.is_empty() || matches!(part, "." | "..") || part.contains(['/', '\\', '\0']) {
        return Err(PaxError::UnsafePath("invalid path component".into()));
    }
    CString::new(part).map_err(|_| PaxError::UnsafePath("path component has a zero byte".into()))
}

fn open_or_create_dir_chain<'a>(
    root: BorrowedFd<'a>,
    components: &[&str],
    dir_modes: &mut HashMap<Vec<CString>, (u32, bool)>,
    default_dir_mode: u32,
) -> Result<DirRef<'a>, PaxError> {
    let mut cur = DirRef::Borrowed(root);
    let mut prefix = Vec::with_capacity(components.len());
    for &part in components {
        let c_part = component_to_cstr(part)?;
        prefix.push(c_part.clone());
        let next = match sys::open_dir_at(cur.as_fd(), &c_part) {
            Ok(dir) => dir,
            Err(error) if error.kind() == ErrorKind::NotFound => {
                sys::mkdir_at(cur.as_fd(), &c_part, 0o700)
                    .map_err(|error| PaxError::Io(format!("can't create destination directory: {error}")))?;
                let dir = sys::open_dir_at(cur.as_fd(), &c_part)
                    .map_err(|error| PaxError::Io(format!("can't open destination directory: {error}")))?;
                let _ = sys::chmod_fd(dir.as_fd(), 0o700);
                dir_modes.entry(prefix.clone()).or_insert((default_dir_mode, false));
                dir
            }
            Err(error) => {
                return Err(PaxError::Io(format!("can't open destination directory: {error}")));
            }
        };
        cur = DirRef::Owned(next);
    }
    Ok(cur)
}

fn open_existing_dir_chain(root: BorrowedFd<'_>, parts: &[CString]) -> Result<OwnedFd, Refusal> {
    let (last, parents) =
        parts.split_last().ok_or_else(|| Refusal::new("destination directory path is empty"))?;
    let mut cur = DirRef::Borrowed(root);
    for part in parents {
        let next = sys::open_folder_at(cur.as_fd(), part)
            .map_err(|error| Refusal::new(format!("destination directory can't be opened: {error}")))?;
        cur = DirRef::Owned(next);
    }
    sys::open_dir_at(cur.as_fd(), last)
        .map_err(|error| Refusal::new(format!("destination directory can't be opened: {error}")))
}

#[cfg(test)]
#[path = "dir_copy_tests.rs"]
mod tests;
