//! Staged Linux directory extraction and confined cleanup for recursive directory `cp`.
//!
//! Creates a private `.gh-cp-<hex>.tmp` sibling directory beneath the anchored parent handle,
//! extracts regular files (`O_CREAT | O_EXCL | O_NOFOLLOW`) and directories via `PaxUnpacker`,
//! applies directory modes deepest-first before syncing, and atomically publishes via
//! `renameat_with(..., RenameFlags::NOREPLACE)` only after verified EOF + `RESULT`.
//!
//! Cleanup handles arbitrary owner permissions (including mode `0o000` directories) by pinning
//! unreadable directories via `O_PATH | O_DIRECTORY | O_NOFOLLOW` and restoring `0o700` on the
//! pinned inode through `/proc/self/fd/<fd>` without ever following symlinks.

use crate::guest_exec::copy_dir_fs::{
    MODE_OWNER_RW, MODE_OWNER_RWX, PERMISSION_BITS, SharedDirState, TARGET_EXISTS_MESSAGE,
    check_target_absent, list_dir_names_sorted, lock_state, problem_for_pax,
};
use crate::guest_exec::copy_fs::{
    AnchoredDir, CommitError, CommitGate, CpSink, RESOLVE_CONFINED, StagedFileCleanup, walk,
};
use guesthouse_guest_exec::pax::{MAX_DIR_DEPTH, PaxEntryHandler, PaxError, PaxLimits, PaxUnpacker};
use rustix::fs::{
    AtFlags, FileType, Mode, OFlags, RenameFlags, chmod, fchmod, fsync, mkdirat, openat2, renameat_with,
    statat, unlinkat,
};
use rustix::io::Errno;
use std::fs::File;
use std::io::{self, ErrorKind, Write};
use std::os::fd::{AsFd, AsRawFd, OwnedFd};

const SYNC_EVERY: u64 = 32 * 1024 * 1024;

struct ActiveExtractFile {
    file: File,
    mode: u32,
    unsynced: u64,
}

/// Strictly confined PAX extraction handler writing beneath a single staging directory fd.
struct LinuxStagingHandler {
    root: OwnedFd,
    active_file: Option<ActiveExtractFile>,
    /// Recorded `(components, mode)` for explicit directories, applied deepest-first before commit.
    dir_modes: Vec<(Vec<String>, u32)>,
}

impl LinuxStagingHandler {
    fn new(root: OwnedFd) -> Self {
        Self { root, active_file: None, dir_modes: Vec::new() }
    }

    fn open_or_create_dir_chain(&self, components: &[&str]) -> Result<OwnedFd, PaxError> {
        let mut cur_fd: Option<OwnedFd> = None;
        for &part in components {
            let parent = cur_fd.as_ref().unwrap_or(&self.root);
            match mkdirat(parent, part, MODE_OWNER_RWX) {
                Ok(()) | Err(Errno::EXIST) => {}
                Err(errno) => return Err(PaxError::Io(io::Error::from(errno).to_string())),
            }
            let flags = OFlags::PATH | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
            let next = walk(|| openat2(parent, part, flags, Mode::empty(), RESOLVE_CONFINED))
                .map_err(|errno| PaxError::Io(io::Error::from(errno).to_string()))?;
            cur_fd = Some(next);
        }
        cur_fd.ok_or_else(|| PaxError::Malformed("empty directory component chain".into()))
    }

    fn apply_dir_modes_and_sync(&self) -> io::Result<()> {
        let mut modes = self.dir_modes.clone();
        modes.sort_by_key(|a| std::cmp::Reverse(a.0.len()));
        for (components, mode) in modes {
            let mut cur_fd: Option<OwnedFd> = None;
            for (idx, part) in components.iter().enumerate() {
                let parent = cur_fd.as_ref().unwrap_or(&self.root);
                let is_last = idx + 1 == components.len();
                let flags = if is_last {
                    OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC
                } else {
                    OFlags::PATH | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC
                };
                let next = walk(|| openat2(parent, part.as_str(), flags, Mode::empty(), RESOLVE_CONFINED))
                    .map_err(io::Error::from)?;
                cur_fd = Some(next);
            }
            if let Some(dir_fd) = cur_fd {
                fchmod(&dir_fd, Mode::from_raw_mode(mode & PERMISSION_BITS)).map_err(io::Error::from)?;
                fsync(&dir_fd).map_err(io::Error::from)?;
            }
        }
        fsync(&self.root).map_err(io::Error::from)?;
        Ok(())
    }
}

impl PaxEntryHandler for LinuxStagingHandler {
    fn on_dir(&mut self, components: &[&str], mode: u32) -> Result<(), PaxError> {
        let _ = self.open_or_create_dir_chain(components)?;
        self.dir_modes.push((components.iter().map(|&s| s.to_owned()).collect(), mode & PERMISSION_BITS));
        Ok(())
    }

    fn begin_file(&mut self, components: &[&str], _size: u64, mode: u32) -> Result<(), PaxError> {
        let Some((&leaf, parents)) = components.split_last() else {
            return Err(PaxError::UnsafePath("empty file path".into()));
        };
        let parent_owned =
            if parents.is_empty() { None } else { Some(self.open_or_create_dir_chain(parents)?) };
        let parent = parent_owned.as_ref().unwrap_or(&self.root);
        let flags = OFlags::WRONLY
            | OFlags::CREATE
            | OFlags::EXCL
            | OFlags::NOFOLLOW
            | OFlags::CLOEXEC
            | OFlags::NOCTTY;
        let fd = walk(|| openat2(parent, leaf, flags, MODE_OWNER_RW, RESOLVE_CONFINED))
            .map_err(|errno| PaxError::Io(io::Error::from(errno).to_string()))?;
        self.active_file =
            Some(ActiveExtractFile { file: File::from(fd), mode: mode & PERMISSION_BITS, unsynced: 0 });
        Ok(())
    }

    fn write_file_chunk(&mut self, bytes: &[u8]) -> Result<(), PaxError> {
        let Some(active) = self.active_file.as_mut() else {
            return Err(PaxError::Malformed("write_file_chunk with no active file".into()));
        };
        active.file.write_all(bytes).map_err(|err| PaxError::Io(err.to_string()))?;
        active.unsynced += bytes.len() as u64;
        if active.unsynced >= SYNC_EVERY {
            active.file.sync_data().map_err(|err| PaxError::Io(err.to_string()))?;
            active.unsynced = 0;
        }
        Ok(())
    }

    fn end_file(&mut self) -> Result<(), PaxError> {
        let Some(active) = self.active_file.take() else {
            return Err(PaxError::Malformed("end_file with no active file".into()));
        };
        fchmod(active.file.as_fd(), Mode::from_raw_mode(active.mode)).map_err(|errno| {
            PaxError::Io(format!("could not set file permissions: {}", io::Error::from(errno)))
        })?;
        active.file.sync_all().map_err(|err| PaxError::Io(err.to_string()))?;
        Ok(())
    }
}

/// Opens a directory beneath `parent` for confined recursive removal, restoring `0o700` via a
/// pinned `O_PATH` inode descriptor when the directory is unreadable (e.g. mode `0o000`).
fn open_dir_for_removal(parent: &OwnedFd, name: &str) -> io::Result<Option<OwnedFd>> {
    let read_flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    match walk(|| openat2(parent, name, read_flags, Mode::empty(), RESOLVE_CONFINED)) {
        Ok(fd) => {
            let _ = fchmod(&fd, MODE_OWNER_RWX);
            Ok(Some(fd))
        }
        Err(Errno::NOENT) => Ok(None),
        Err(Errno::ACCESS | Errno::PERM) => {
            let path_flags = OFlags::PATH | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
            let pinned = match walk(|| openat2(parent, name, path_flags, Mode::empty(), RESOLVE_CONFINED)) {
                Ok(fd) => fd,
                Err(Errno::NOENT) => return Ok(None),
                Err(errno) => return Err(io::Error::from(errno)),
            };
            let proc_path = format!("/proc/self/fd/{}", pinned.as_raw_fd());
            chmod(proc_path.as_str(), MODE_OWNER_RWX).map_err(io::Error::from)?;
            drop(pinned);
            match walk(|| openat2(parent, name, read_flags, Mode::empty(), RESOLVE_CONFINED)) {
                Ok(fd) => Ok(Some(fd)),
                Err(Errno::NOENT) => Ok(None),
                Err(errno) => Err(io::Error::from(errno)),
            }
        }
        Err(errno) => Err(io::Error::from(errno)),
    }
}

/// Recursively removes a staging directory tree strictly confined beneath `parent`, never following
/// symbolic links and restoring owner `0o700` permissions (including on mode-`0o000` directories)
/// so cleanup always succeeds.
pub(crate) fn remove_confined_dir_tree(parent: &OwnedFd, name: &str) -> io::Result<()> {
    match statat(parent, name, AtFlags::SYMLINK_NOFOLLOW) {
        Err(Errno::NOENT) => return Ok(()),
        Ok(st) if FileType::from_raw_mode(st.st_mode) != FileType::Directory => {
            return Err(io::Error::new(ErrorKind::InvalidInput, "staging entry is not a directory"));
        }
        Ok(_) => {}
        Err(errno) => return Err(io::Error::from(errno)),
    }
    let Some(dir_fd) = open_dir_for_removal(parent, name)? else {
        return Ok(());
    };
    remove_dir_contents(&dir_fd, 0)?;
    drop(dir_fd);
    match unlinkat(parent, name, AtFlags::REMOVEDIR) {
        Ok(()) | Err(Errno::NOENT) => Ok(()),
        Err(errno) => Err(io::Error::from(errno)),
    }
}

fn remove_dir_contents(dir_fd: &OwnedFd, depth: usize) -> io::Result<()> {
    if depth > MAX_DIR_DEPTH + 4 {
        return Err(io::Error::other("staging directory depth exceeded during cleanup"));
    }
    let entries = list_dir_names_sorted(dir_fd, None)?;
    for name in entries {
        let st = match statat(dir_fd, &name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(st) => st,
            Err(Errno::NOENT) => continue,
            Err(errno) => return Err(io::Error::from(errno)),
        };
        if FileType::from_raw_mode(st.st_mode) == FileType::Directory {
            if let Some(child) = open_dir_for_removal(dir_fd, &name)? {
                remove_dir_contents(&child, depth + 1)?;
            }
            match unlinkat(dir_fd, &name, AtFlags::REMOVEDIR) {
                Ok(()) | Err(Errno::NOENT) => {}
                Err(errno) => return Err(io::Error::from(errno)),
            }
        } else {
            match unlinkat(dir_fd, &name, AtFlags::empty()) {
                Ok(()) | Err(Errno::NOENT) => {}
                Err(errno) => return Err(io::Error::from(errno)),
            }
        }
    }
    Ok(())
}

/// Staged directory sink for recursive `CpGet`, implementing [`CpSink`].
///
/// Streams PAX tar bytes via [`PaxUnpacker`] into a `.gh-cp-<hex>.tmp` directory beneath `parent`,
/// verifies clean PAX EOF in [`prepare`](CpSink::prepare) (invoked on 0-byte `DATA` EOF), and
/// atomically publishes via `renameat_with(..., RenameFlags::NOREPLACE)` in [`commit`](CpSink::commit).
pub(crate) struct AnchoredDirSink {
    parent: AnchoredDir,
    final_name: String,
    limits: PaxLimits,
    state: SharedDirState,
    cleanup: StagedFileCleanup,
    gate: Option<CommitGate>,
    temp_name: Option<String>,
    unpacker: Option<PaxUnpacker<LinuxStagingHandler>>,
    finished_handler: Option<LinuxStagingHandler>,
    committed: bool,
}

impl AnchoredDirSink {
    pub(crate) fn new(
        parent: AnchoredDir,
        final_name: String,
        limits: PaxLimits,
        state: SharedDirState,
    ) -> Self {
        Self {
            parent,
            final_name,
            limits,
            state,
            cleanup: StagedFileCleanup::new(),
            gate: None,
            temp_name: None,
            unpacker: None,
            finished_handler: None,
            committed: false,
        }
    }

    fn ensure_staging(&mut self) -> io::Result<&mut PaxUnpacker<LinuxStagingHandler>> {
        if self.unpacker.is_none() {
            let parent_fd = self.parent.fd();
            let temp_name = self.cleanup.create_owned_dir(parent_fd, self.gate.as_ref(), |candidate| {
                mkdirat(&**parent_fd, candidate, MODE_OWNER_RWX)
            })?;
            let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
            let root = walk(|| openat2(&**parent_fd, &temp_name, flags, Mode::empty(), RESOLVE_CONFINED))
                .map_err(io::Error::from)?;
            self.temp_name = Some(temp_name);
            self.unpacker = Some(PaxUnpacker::new(LinuxStagingHandler::new(root), self.limits));
        }
        Ok(self.unpacker.as_mut().expect("staging unpacker just created"))
    }

    fn record_pax_error(&self, error: &PaxError) {
        if let Some(problem) = problem_for_pax(error) {
            lock_state(&self.state).problem.get_or_insert(problem);
        }
    }
}

impl CpSink for AnchoredDirSink {
    /// Called by `v2_copy` when the 0-byte `DATA` EOF frame arrives: finishes PAX parsing and
    /// verifies the clean two-zero-block end-of-archive marker before `RESULT` is accepted.
    fn prepare(&mut self) -> io::Result<()> {
        if self.finished_handler.is_some() {
            return Ok(());
        }
        let _ = self.ensure_staging()?;
        let unpacker = self.unpacker.take().expect("unpacker present");
        match unpacker.finish() {
            Ok((handler, stats)) => {
                lock_state(&self.state).stats = stats;
                self.finished_handler = Some(handler);
                Ok(())
            }
            Err(error) => {
                self.record_pax_error(&error);
                Err(io::Error::new(ErrorKind::InvalidData, error.to_string()))
            }
        }
    }

    fn write_chunk(&mut self, bytes: &[u8]) -> io::Result<()> {
        if self.finished_handler.is_some() {
            return Err(io::Error::new(ErrorKind::InvalidData, "archive data arrived after EOF"));
        }
        let unpacker = self.ensure_staging()?;
        match unpacker.feed(bytes) {
            Ok(()) => {
                let stats = unpacker.stats();
                lock_state(&self.state).stats = stats;
                Ok(())
            }
            Err(error) => {
                self.record_pax_error(&error);
                Err(io::Error::new(ErrorKind::InvalidData, error.to_string()))
            }
        }
    }

    fn commit(&mut self, is_cancelled: &dyn Fn() -> bool, gate: &CommitGate) -> Result<(), CommitError> {
        if is_cancelled() || gate.is_cancelled() {
            return Err(CommitError::Cancelled);
        }
        check_target_absent(self.parent.fd(), &self.final_name)
            .map_err(|msg| CommitError::Io(io::Error::new(ErrorKind::AlreadyExists, msg)))?;
        if self.finished_handler.is_none() {
            self.prepare().map_err(CommitError::Io)?;
        }
        let handler = self
            .finished_handler
            .take()
            .ok_or_else(|| CommitError::Io(io::Error::other("staging directory was not finalized")))?;
        handler.apply_dir_modes_and_sync().map_err(CommitError::Io)?;
        drop(handler);
        if is_cancelled() || gate.is_cancelled() {
            return Err(CommitError::Cancelled);
        }
        check_target_absent(self.parent.fd(), &self.final_name)
            .map_err(|msg| CommitError::Io(io::Error::new(ErrorKind::AlreadyExists, msg)))?;
        if is_cancelled() {
            let _ = gate.try_cancel();
            return Err(CommitError::Cancelled);
        }
        if !gate.claim_commit() {
            return Err(CommitError::Cancelled);
        }
        self.cleanup.disarm();
        let temp_name = self
            .temp_name
            .as_deref()
            .ok_or_else(|| CommitError::Io(io::Error::other("missing staging directory name")))?;
        match renameat_with(
            &**self.parent.fd(),
            temp_name,
            &**self.parent.fd(),
            &self.final_name,
            RenameFlags::NOREPLACE,
        ) {
            Ok(()) => {
                self.committed = true;
                Ok(())
            }
            Err(errno) => {
                let rename_err = if errno == Errno::EXIST {
                    io::Error::new(ErrorKind::AlreadyExists, TARGET_EXISTS_MESSAGE)
                } else {
                    io::Error::from(errno)
                };
                if let Err(clean_err) = remove_confined_dir_tree(self.parent.fd(), temp_name) {
                    self.cleanup.record_dir_cleanup_error(temp_name, &clean_err);
                }
                self.committed = true;
                Err(CommitError::Io(rename_err))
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

impl Drop for AnchoredDirSink {
    fn drop(&mut self) {
        self.unpacker = None;
        self.finished_handler = None;
        if self.committed {
            return;
        }
        let Some(temp_name) = self.temp_name.as_deref() else {
            return;
        };
        if self.cleanup.unlink_if_registered().is_err() {
            let _ = remove_confined_dir_tree(self.parent.fd(), temp_name);
        }
    }
}
