// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Handle-relative, symlink-free file opening inside an allowlisted MCP folder on macOS.

use crate::cli::mcp_agent::Refusal;
use crate::cli::mcp_folder::{FolderProblem, open_folder};
use crate::guest_exec::copy_fs::{clear_nonblock, fstat_fd, is_lnk_mode, is_reg_mode};
use crate::guest_exec::{AnchoredDir, OpenedLocalSource};
use crate::store::McpFolder;
use std::fs::File;
use std::io::{self, ErrorKind};
use std::path::Path;

pub(super) const LONGEST_PATH: usize = 4096;
const LEADS_OUT: &str =
    "host_path has to stay in the folder: it can't begin with / or a drive, or have .. in it.";
const THROUGH_A_LINK: &str = "host_path goes through a symbolic link, which is never followed.";
const NOT_THERE: &str = "There is nothing at that host_path.";
const NOT_A_FILE: &str = "host_path names something other than a regular file.";

pub(super) struct Target {
    pub(super) dir: AnchoredDir,
    pub(super) name: String,
}

fn check_host_path(path: &str) -> Result<(), Refusal> {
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
    } else {
        return Ok(());
    };
    Err(Refusal::invalid(why))
}

fn open_root(machines: &Path, folder: &McpFolder) -> Result<AnchoredDir, Refusal> {
    let name = &folder.name;
    let (root, real) =
        open_folder(machines, &folder.path).map_err(|problem| match problem {
            FolderProblem::Missing => Refusal::not_found(format!("The folder {name} isn't there any more.")),
            FolderProblem::Link => Refusal::denied(format!(
                "The folder {name} is a symbolic link now, which is never followed."
            )),
            FolderProblem::Refused(_) => Refusal::denied(format!(
                "The folder {name} can't be used for copies. guesthouse-vm mcp-folder says why when it is added again."
            )),
        })?;
    if real != Path::new(&folder.path) {
        return Err(Refusal::denied(format!(
            "The folder {name} is a symbolic link now, which is never followed."
        )));
    }
    Ok(root)
}

fn walk_parent_dirs(root: AnchoredDir, parent_rel: &str) -> Result<AnchoredDir, Refusal> {
    let mut current = root;
    for part in parent_rel.split('/') {
        match current.open_sub_dir_nofollow(part) {
            Ok(next) => current = next,
            Err(err) => return Err(map_open_error(&current, part, &err)),
        }
    }
    Ok(current)
}

/// Opens a regular file inside `folder` using component-by-component `openat(..., O_NOFOLLOW)`.
pub(super) fn open_source(
    machines: &Path,
    folder: &McpFolder,
    path: &str,
) -> Result<OpenedLocalSource, Refusal> {
    check_host_path(path)?;
    let root = open_root(machines, folder)?;
    let (dir, leaf) = match path.rsplit_once('/') {
        Some((parent, name)) => (walk_parent_dirs(root, parent)?, name),
        None => (root, path),
    };
    let fd = dir.open_file_nofollow(leaf, true).map_err(|err| map_open_error(&dir, leaf, &err))?;
    let st = fstat_fd(&fd).map_err(|err| map_open_error(&dir, leaf, &err))?;
    if !is_reg_mode(st.st_mode) {
        return Err(Refusal::invalid(NOT_A_FILE));
    }
    clear_nonblock(&fd);
    Ok(OpenedLocalSource {
        file: File::from(fd),
        size: u64::try_from(st.st_size).unwrap_or(0),
        basename: leaf.to_owned(),
    })
}

/// Opens the existing parent directory inside `folder` for writing `path` (never creates dirs).
pub(super) fn open_target(machines: &Path, folder: &McpFolder, path: &str) -> Result<Target, Refusal> {
    check_host_path(path)?;
    let root = open_root(machines, folder)?;
    let (dir, leaf) = match path.rsplit_once('/') {
        Some((parent, name)) => (walk_parent_dirs(root, parent)?, name),
        None => (root, path),
    };
    match dir.fstatat_nofollow(leaf) {
        Ok(st) if is_reg_mode(st.st_mode) => {}
        Ok(st) if is_lnk_mode(st.st_mode) => return Err(Refusal::denied(THROUGH_A_LINK)),
        Ok(_) => return Err(Refusal::invalid(NOT_A_FILE)),
        Err(err) if err.kind() == ErrorKind::NotFound => {}
        Err(err) => return Err(map_open_error(&dir, leaf, &err)),
    }
    Ok(Target { dir, name: leaf.to_owned() })
}

fn map_open_error(dir: &AnchoredDir, component: &str, err: &io::Error) -> Refusal {
    match err.raw_os_error() {
        Some(libc::ELOOP | libc::EXDEV) => Refusal::denied(THROUGH_A_LINK),
        Some(libc::ENOTDIR) => {
            if dir.fstatat_nofollow(component).is_ok_and(|st| is_lnk_mode(st.st_mode)) {
                Refusal::denied(THROUGH_A_LINK)
            } else {
                Refusal::not_found(NOT_THERE)
            }
        }
        Some(libc::ENOENT) => Refusal::not_found(NOT_THERE),
        Some(libc::EACCES | libc::EPERM) => Refusal::denied("This Mac's user may not open that host_path."),
        Some(libc::ENXIO | libc::EOPNOTSUPP) => Refusal::invalid(NOT_A_FILE),
        Some(libc::ENAMETOOLONG) => Refusal::invalid("host_path is too long."),
        _ => Refusal::internal(format!("Could not open host_path: {err}.")),
    }
}
