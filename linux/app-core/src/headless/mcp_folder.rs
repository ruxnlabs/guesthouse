//! `mcp-folder`: the folders of this PC that `ruxn-mcp` may copy files from or to for a machine, and
//! the check each has to pass when it is added and again at every copy.

use super::args::McpFolderChange;
use super::show::line;
use crate::context::Context;
use crate::failure::{Failure, Result};
use crate::guest_exec::AnchoredDir;
use crate::machine::{Machine, McpFolder, McpFolderMode};
use crate::machine_save::change_saved;
use crate::start_checks::share_problem;
use guesthouse_basics::json_text::compact;
use rustix::fs::fstat;
use serde_json::{Value, json};
use std::fs;
use std::io::{self, ErrorKind, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

const LONGEST_NAME: usize = 64;
const HOLDS_OURS: &str = "The folder holds Guesthouse's machines or what runs of them, or is inside of that. \
                          Pick another one.";

/// Why a folder can't be used.
#[derive(Debug)]
pub(super) enum FolderProblem {
    Missing,
    /// The last part of its path is a link, so it could lead somewhere else tomorrow.
    Link,
    /// Says why, and may name files of this PC, so it is for its user alone.
    Refused(String),
}

impl FolderProblem {
    fn text(&self) -> &str {
        match self {
            Self::Missing => "There is no folder at that path.",
            Self::Link => "The path is a symbolic link. Give the folder that it leads to.",
            Self::Refused(why) => why,
        }
    }
}

/// Opens an allowed folder and checks what was opened. Every check is about the open folder and not
/// about its path, so nothing can be put in its place in between.
pub(super) fn open_folder(
    context: &Context,
    path: &str,
) -> std::result::Result<(AnchoredDir, PathBuf), FolderProblem> {
    let refused = |why: &str| FolderProblem::Refused(why.to_owned());
    if !path.starts_with('/')
        || path.contains('\0')
        || path.split('/').any(|part| part == "." || part == "..")
    {
        return Err(refused("Give the folder's full path, from / and with no . or .. in it."));
    }
    let folder = AnchoredDir::open(Path::new(path)).map_err(|error| not_opened(path, &error))?;
    let real = real_path(&folder).map_err(|error| FolderProblem::Refused(error.to_string()))?;
    if let Some(why) = share_problem(context, real.to_str().ok_or_else(|| refused("Its path isn't UTF-8."))?)
    {
        return Err(FolderProblem::Refused(why));
    }
    let paths = &context.paths;
    let ours = [&paths.machines, &paths.runtime].into_iter().chain(&paths.own_run);
    if ours.map(|ours| real_or_to_be(ours)).any(|ours| ours.starts_with(&real) || real.starts_with(&ours)) {
        return Err(refused(HOLDS_OURS));
    }
    Ok((folder, real))
}

fn not_opened(path: &str, error: &io::Error) -> FolderProblem {
    // The kernel says the same of a link here as of a file, so this looks again to say which it is.
    let is_link =
        fs::symlink_metadata(path.trim_end_matches('/')).is_ok_and(|found| found.file_type().is_symlink());
    match error.kind() {
        _ if is_link => FolderProblem::Link,
        ErrorKind::NotFound => FolderProblem::Missing,
        ErrorKind::NotADirectory => FolderProblem::Refused("That is not a folder.".into()),
        _ => FolderProblem::Refused(error.to_string()),
    }
}

/// Where an open folder is now, with no link on the way.
fn real_path(folder: &AnchoredDir) -> io::Result<PathBuf> {
    let fd = folder.fd();
    let path = fs::read_link(format!("/proc/self/fd/{}", fd.as_raw_fd()))?;
    // A folder that was deleted, or isn't to be seen from here, has a path that leads to another or none.
    let (held, found) = (fstat(&**fd)?, fs::symlink_metadata(&path)?);
    if (held.st_dev, held.st_ino) != (found.dev(), found.ino()) {
        return Err(io::Error::new(ErrorKind::NotFound, "The folder was moved or deleted."));
    }
    Ok(path)
}

/// Where a path of the app's own really is. What isn't there yet is taken to go where its nearest
/// parent is.
fn real_or_to_be(path: &Path) -> PathBuf {
    path.ancestors()
        .find_map(|parent| {
            let rest = path.strip_prefix(parent).ok()?;
            Some(parent.canonicalize().ok()?.components().chain(rest.components()).collect())
        })
        .unwrap_or_else(|| path.to_owned())
}

fn check_name(name: &str) -> Result<()> {
    let allowed = |byte: u8| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-');
    if (1..=LONGEST_NAME).contains(&name.len()) && name.bytes().all(allowed) && !name.starts_with('-') {
        return Ok(());
    }
    Err(Failure(format!(
        "A folder's name is 1 to {LONGEST_NAME} letters, digits, _ and -, and doesn't begin with -."
    )))
}

fn described(folder: &McpFolder) -> Value {
    json!({"name": folder.name, "mode": folder.mode, "path": folder.path, "hidden": folder.hidden})
}

/// The folders as `list --json` gives them, which is what `ruxn-mcp` reads: where they are on this PC is
/// none of its business.
pub(super) fn without_paths(machine: &Machine) -> Vec<Value> {
    machine
        .mcp_folders
        .iter()
        .map(|folder| json!({"name": folder.name, "mode": folder.mode, "hidden": folder.hidden}))
        .collect()
}

/// The folders with their paths, for this PC's own user.
pub(super) fn with_paths(machine: &Machine) -> Value {
    machine.mcp_folders.iter().map(described).collect()
}

fn mode_text(folder: &McpFolder) -> String {
    if folder.hidden { format!("{}, hidden", folder.mode.word()) } else { folder.mode.word().to_owned() }
}

fn as_text(folder: &McpFolder) -> String {
    format!("{} ({}): {}", folder.name, mode_text(folder), folder.path)
}

/// The folders in one line, for `show`.
pub(super) fn summary(machine: &Machine) -> String {
    let folders: Vec<String> = machine.mcp_folders.iter().map(as_text).collect();
    if folders.is_empty() { "none".to_owned() } else { folders.join(", ") }
}

pub(super) fn run(
    context: &Context,
    machine: Machine,
    change: &McpFolderChange,
    json: bool,
    out: &mut dyn Write,
) -> Result<()> {
    match *change {
        McpFolderChange::List if json => Ok(writeln!(out, "{}", compact(&with_paths(&machine)))?),
        McpFolderChange::List => {
            if machine.mcp_folders.is_empty() {
                return Ok(writeln!(out, "{} has no MCP folders.", machine.name)?);
            }
            for folder in &machine.mcp_folders {
                line(out, &folder.name, &format!("{:<10} {}", mode_text(folder), folder.path))?;
            }
            Ok(())
        }
        McpFolderChange::Add { folder: name, path, mode, hidden } => {
            check_name(name)?;
            let mode = McpFolderMode::named(mode)
                .ok_or_else(|| Failure::new("A folder's mode is read, write or read-write."))?;
            let is_new = |machine: &Machine| {
                if machine.mcp_folders.iter().any(|folder| folder.name == name) {
                    return Err(Failure(format!(
                        "{} already has an MCP folder called {name}.",
                        machine.name
                    )));
                }
                Ok(())
            };
            is_new(&machine)?;
            // Not with the settings held, as the folder's drive may take its time.
            let (_, real) = open_folder(context, path).map_err(|why| Failure::new(why.text()))?;
            // Kept without the links on the way to it, so it stays the folder it is now.
            let folder = McpFolder { name: name.to_owned(), path: real.display().to_string(), mode, hidden };
            change_saved(context, &machine.which(), |machine| {
                is_new(machine)?;
                machine.mcp_folders.push(folder.clone());
                Ok(())
            })?;
            if json {
                return Ok(writeln!(out, "{}", compact(&described(&folder)))?);
            }
            Ok(writeln!(out, "Added {}.", as_text(&folder))?)
        }
        McpFolderChange::Remove { folder: name } => {
            let mut removed = None;
            change_saved(context, &machine.which(), |machine| {
                let place = machine.mcp_folders.iter().position(|folder| folder.name == name);
                let place = place
                    .ok_or_else(|| Failure(format!("{} has no MCP folder called {name}.", machine.name)))?;
                removed = Some(machine.mcp_folders.remove(place));
                Ok(())
            })?;
            let Some(folder) = removed else { unreachable!("the change came to its end") };
            if json {
                return Ok(writeln!(out, "{}", compact(&described(&folder)))?);
            }
            Ok(writeln!(out, "Removed {}. The folder itself stays as it is.", as_text(&folder))?)
        }
    }
}
