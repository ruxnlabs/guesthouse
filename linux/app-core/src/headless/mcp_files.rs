//! The host's side of a copy for `mcp-agent`: a file or a place for one, below a folder the user
//! allowed. The path comes from the program that asks, so it is only ever followed from the open folder
//! down, through no link and never out of it.

use super::mcp_agent::Refusal;
use super::mcp_folder::{FolderProblem, open_folder};
use crate::context::Context;
use crate::guest_exec::{AnchoredDir, OpenedLocalDir, OpenedLocalSource, RESOLVE_CONFINED, walk};
use crate::machine::McpFolder;
use rustix::fs::{
    AtFlags, FileType, Mode, OFlags, fcntl_getfl, fcntl_setfl, fstat, openat2, readlinkat, statat,
};
use rustix::io::Errno;
use std::fs::File;
use std::io;
use std::os::fd::OwnedFd;

pub(super) const LONGEST_PATH: usize = 4096;
const LEADS_OUT: &str =
    "host_path has to stay in the folder: it can't begin with / or a drive, or have .. in it.";
const HIDDEN_NAME: &str = "host_path names a hidden file or folder, which isn't allowed for this folder.";
const THROUGH_A_LINK: &str = "host_path goes through a symbolic link, which is never followed.";
const NOT_THERE: &str = "There is nothing at that host_path.";
const NOT_A_FILE: &str = "host_path names something other than a regular file.";
const NOT_A_DIR: &str = "host_path names something other than a directory.";
const TARGET_EXISTS: &str =
    "host_path already exists; recursive cp_out refuses to overwrite or merge into an existing path.";

/// A place for a file: the open folder it goes in, and its name there.
pub(super) struct Target {
    pub(super) dir: AnchoredDir,
    pub(super) name: String,
}

/// Refuses a path that isn't a plain one from the folder down, and any hidden part unless the folder
/// allows it.
fn check_host_path(path: &str, allow_hidden: bool) -> Result<(), Refusal> {
    let bytes = path.as_bytes();
    let has_drive = bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':';
    if path.starts_with('/') || has_drive || path.split(['/', '\\']).any(|part| part == "..") {
        return Err(Refusal::denied(LEADS_OUT));
    }
    let why = if path.is_empty() {
        "host_path can't be empty."
    } else if path.len() > LONGEST_PATH {
        "host_path is too long."
    } else if path.contains(['\0', '\\']) {
        "host_path can't hold a backslash or a NUL byte."
    } else if path.split('/').any(|part| part.is_empty() || part == ".") {
        "host_path can't have an empty part or a . in it, or end with /."
    } else if !allow_hidden && path.split('/').any(|part| part.starts_with('.')) {
        return Err(Refusal::denied(HIDDEN_NAME));
    } else {
        return Ok(());
    };
    Err(Refusal::invalid(why))
}

/// Opens the folder, checked anew. What is wrong with it is said without its path or any other of this
/// PC's, which whoever asks isn't told.
fn open_root(context: &Context, folder: &McpFolder) -> Result<AnchoredDir, Refusal> {
    let name = &folder.name;
    open_folder(context, &folder.path).map(|(root, _)| root).map_err(|problem| match problem {
        FolderProblem::Missing => Refusal::not_found(format!("The folder {name} isn't there any more.")),
        FolderProblem::Link => Refusal::denied(format!(
            "The folder {name} is a symbolic link now, which is never followed."
        )),
        FolderProblem::Refused(_) => Refusal::denied(format!(
            "The folder {name} can't be used for copies. guesthouse-vm mcp-folder says why when it is added again."
        )),
    })
}

/// Opens the file at `path` to copy it into the guest.
pub(super) fn open_source(
    context: &Context,
    folder: &McpFolder,
    path: &str,
) -> Result<OpenedLocalSource, Refusal> {
    check_host_path(path, folder.hidden)?;
    let root = open_root(context, folder)?;
    // Without NONBLOCK a pipe in the folder would hold this up until somebody wrote to it.
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK | OFlags::NOCTTY;
    let fd = walk(|| openat2(&**root.fd(), path, flags, Mode::empty(), RESOLVE_CONFINED))
        .map_err(|errno| refused(&root, path, errno))?;
    let found = fstat(&fd).map_err(|errno| refused(&root, path, errno))?;
    if FileType::from_raw_mode(found.st_mode) != FileType::RegularFile {
        return Err(Refusal::invalid(NOT_A_FILE));
    }
    if let Ok(now) = fcntl_getfl(&fd) {
        let _ = fcntl_setfl(&fd, now - OFlags::NONBLOCK);
    }
    let basename = path.rsplit('/').next().unwrap_or(path).to_owned();
    Ok(OpenedLocalSource { file: File::from(fd), size: u64::try_from(found.st_size).unwrap_or(0), basename })
}

/// Opens the folder that the file at `path` goes in. No folder is made for it.
pub(super) fn open_target(context: &Context, folder: &McpFolder, path: &str) -> Result<Target, Refusal> {
    check_host_path(path, folder.hidden)?;
    let root = open_root(context, folder)?;
    let (dir, name) = match path.rsplit_once('/') {
        Some((parent, name)) => (AnchoredDir::from_fd(open_dir(&root, parent)?), name),
        None => (root, path),
    };
    match statat(&**dir.fd(), name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(found) => match FileType::from_raw_mode(found.st_mode) {
            FileType::RegularFile => {}
            FileType::Symlink => return Err(Refusal::denied(THROUGH_A_LINK)),
            _ => return Err(Refusal::invalid(NOT_A_FILE)),
        },
        Err(Errno::NOENT) => {}
        Err(errno) => return Err(refused(&dir, name, errno)),
    }
    Ok(Target { dir, name: name.to_owned() })
}

/// Opens the directory at `path` to recursively copy it into the guest. `path == "."` names the
/// allowlisted folder root itself.
pub(super) fn open_source_dir(
    context: &Context,
    folder: &McpFolder,
    path: &str,
) -> Result<OpenedLocalDir, Refusal> {
    if path == "." {
        let root = open_root(context, folder)?;
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
        let fd = walk(|| openat2(&**root.fd(), ".", flags, Mode::empty(), RESOLVE_CONFINED))
            .map_err(|errno| refused(&root, ".", errno))?;
        let found = fstat(&fd).map_err(|errno| refused(&root, ".", errno))?;
        if FileType::from_raw_mode(found.st_mode) != FileType::Directory {
            return Err(Refusal::invalid(NOT_A_DIR));
        }
        return Ok(OpenedLocalDir { dir_fd: fd, basename: None });
    }
    check_host_path(path, folder.hidden)?;
    let root = open_root(context, folder)?;
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let fd = match walk(|| openat2(&**root.fd(), path, flags, Mode::empty(), RESOLVE_CONFINED)) {
        Ok(fd) => fd,
        Err(Errno::NOTDIR) => return Err(classify_not_dir(&root, path)),
        Err(errno) => return Err(refused(&root, path, errno)),
    };
    let found = fstat(&fd).map_err(|errno| refused(&root, path, errno))?;
    if FileType::from_raw_mode(found.st_mode) != FileType::Directory {
        return Err(Refusal::invalid(NOT_A_DIR));
    }
    let basename = path.rsplit('/').next().unwrap_or(path).to_owned();
    Ok(OpenedLocalDir { dir_fd: fd, basename: Some(basename) })
}

/// Opens the parent folder for a new directory target at `path` (recursive `cp_out`). Refuses `"."`
/// and any existing target without creating missing parent directories.
pub(super) fn open_target_dir(context: &Context, folder: &McpFolder, path: &str) -> Result<Target, Refusal> {
    check_host_path(path, folder.hidden)?;
    let root = open_root(context, folder)?;
    let (dir, name) = match path.rsplit_once('/') {
        Some((parent, name)) => (AnchoredDir::from_fd(open_dir(&root, parent)?), name),
        None => (root, path),
    };
    match statat(&**dir.fd(), name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(found) => match FileType::from_raw_mode(found.st_mode) {
            FileType::Symlink => return Err(Refusal::denied(THROUGH_A_LINK)),
            _ => return Err(Refusal::invalid(TARGET_EXISTS)),
        },
        Err(Errno::NOENT) => {}
        Err(errno) => return Err(refused(&dir, name, errno)),
    }
    Ok(Target { dir, name: name.to_owned() })
}

fn classify_not_dir(root: &AnchoredDir, path: &str) -> Refusal {
    let flags = OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    match walk(|| openat2(&**root.fd(), path, flags, Mode::empty(), RESOLVE_CONFINED)) {
        Ok(found) => match fstat(&found).map(|st| FileType::from_raw_mode(st.st_mode)) {
            Ok(FileType::Symlink) => Refusal::denied(THROUGH_A_LINK),
            Ok(_) => Refusal::invalid(NOT_A_DIR),
            Err(errno) => refused(root, path, errno),
        },
        Err(Errno::LOOP | Errno::XDEV) => Refusal::denied(THROUGH_A_LINK),
        Err(_) => Refusal::not_found(NOT_THERE),
    }
}

fn open_dir(root: &AnchoredDir, path: &str) -> Result<OwnedFd, Refusal> {
    let flags = OFlags::PATH | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    walk(|| openat2(&**root.fd(), path, flags, Mode::empty(), RESOLVE_CONFINED))
        .map_err(|errno| refused(root, path, errno))
}

fn refused(dir: &AnchoredDir, path: &str, errno: Errno) -> Refusal {
    match errno {
        Errno::LOOP | Errno::XDEV => Refusal::denied(THROUGH_A_LINK),
        // A link where a folder has to be is no folder to the kernel.
        Errno::NOTDIR if is_link(dir, path) => Refusal::denied(THROUGH_A_LINK),
        Errno::NOENT | Errno::NOTDIR => Refusal::not_found(NOT_THERE),
        Errno::ACCESS | Errno::PERM => Refusal::denied("This PC's user may not open that host_path."),
        // What opening a socket says.
        Errno::NXIO => Refusal::invalid(NOT_A_FILE),
        Errno::NAMETOOLONG => Refusal::invalid("host_path is too long."),
        other => Refusal::internal(format!("Could not open host_path: {}.", io::Error::from(other))),
    }
}

/// Whether the last part of `path` is a link, only to say what was wrong with it.
fn is_link(dir: &AnchoredDir, path: &str) -> bool {
    let flags = OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    walk(|| openat2(&**dir.fd(), path, flags, Mode::empty(), RESOLVE_CONFINED))
        .is_ok_and(|found| readlinkat(&found, "", Vec::new()).is_ok())
}
