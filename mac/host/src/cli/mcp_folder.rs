// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! `guesthouse-vm mcp-folder`: manages per-VM host-folder allowlists for `ruxn-mcp` single-file copies.

use crate::cli::Problem;
use crate::cli::args::McpFolderAction;
use crate::cli::json_out::Output;
use crate::guest_exec::AnchoredDir;
use crate::share::{holds_by_identity, share_problem};
use crate::store::{self, Machine, McpFolder, McpFolderMode};
use serde_json::{Value, json};
use std::fs;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};

const LONGEST_NAME: usize = 64;
const HOLDS_OURS: &str =
    "The folder holds Guesthouse's machines or what runs of them, or is inside of that. Pick another one.";

#[derive(Debug)]
pub(super) enum FolderProblem {
    Missing,
    Link,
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

/// Opens an allowlisted folder without following a final symlink (`O_NOFOLLOW`), verifies its
/// live path via `F_GETPATH` + `(st_dev, st_ino)`, and checks all Mac host safety restrictions.
pub(super) fn open_folder(machines: &Path, path: &str) -> Result<(AnchoredDir, PathBuf), FolderProblem> {
    let refused = |why: &str| FolderProblem::Refused(why.to_owned());
    if !path.starts_with('/')
        || path.contains('\0')
        || path.split('/').any(|part| part == "." || part == "..")
    {
        return Err(refused("Give the folder's full path, from / and with no . or .. in it."));
    }
    let folder = AnchoredDir::open_nofollow(Path::new(path)).map_err(|error| not_opened(path, &error))?;
    let real = folder.real_path().map_err(|error| FolderProblem::Refused(error.to_string()))?;
    let real_str = real.to_str().ok_or_else(|| refused("Its path isn't UTF-8."))?;
    let all = store::list(machines).map(|listing| listing.machines).unwrap_or_default();
    if let Some(why) = share_problem(machines.parent(), &all, real_str) {
        return Err(FolderProblem::Refused(why));
    }
    let run_root = machines.with_file_name("Run");
    for ours in [machines, run_root.as_path()] {
        let ours_real = real_or_to_be(ours);
        if ours_real.starts_with(&real)
            || real.starts_with(&ours_real)
            || holds_by_identity(&real, &ours_real)
        {
            return Err(refused(HOLDS_OURS));
        }
    }
    Ok((folder, real))
}

fn not_opened(path: &str, error: &io::Error) -> FolderProblem {
    let trimmed = path.trim_end_matches('/');
    let is_link = fs::symlink_metadata(trimmed).is_ok_and(|found| found.file_type().is_symlink());
    match error.kind() {
        _ if is_link => FolderProblem::Link,
        ErrorKind::NotFound => FolderProblem::Missing,
        ErrorKind::NotADirectory => FolderProblem::Refused("That is not a folder.".into()),
        _ => FolderProblem::Refused(error.to_string()),
    }
}

fn real_or_to_be(path: &Path) -> PathBuf {
    path.ancestors()
        .find_map(|parent| {
            let rest = path.strip_prefix(parent).ok()?;
            Some(parent.canonicalize().ok()?.components().chain(rest.components()).collect())
        })
        .unwrap_or_else(|| path.to_owned())
}

fn check_name(name: &str) -> Result<(), Problem> {
    let allowed = |byte: u8| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-');
    if (1..=LONGEST_NAME).contains(&name.len()) && name.bytes().all(allowed) && !name.starts_with('-') {
        return Ok(());
    }
    Err(Problem::Failed(format!(
        "A folder's name is 1 to {LONGEST_NAME} letters, digits, _ and -, and doesn't begin with -."
    )))
}

fn described(folder: &McpFolder) -> Value {
    json!({ "name": folder.name, "mode": folder.mode, "path": folder.path, "hidden": folder.hidden })
}

/// Folder metadata exposed in `list --json`: NEVER includes host paths.
pub(super) fn without_paths(machine: &Machine) -> Vec<Value> {
    machine
        .mcp_folders
        .iter()
        .map(|folder| json!({ "name": folder.name, "mode": folder.mode, "hidden": folder.hidden }))
        .collect()
}

fn as_text(folder: &McpFolder) -> String {
    if folder.hidden {
        format!("{} ({}, hidden): {}", folder.name, folder.mode.word(), folder.path)
    } else {
        format!("{} ({}): {}", folder.name, folder.mode.word(), folder.path)
    }
}

pub(super) fn summary(machine: &Machine) -> String {
    let folders: Vec<String> = machine.mcp_folders.iter().map(as_text).collect();
    if folders.is_empty() { "none".to_owned() } else { folders.join(", ") }
}

pub(super) fn run(
    machines: &Path,
    machine: Machine,
    action: &McpFolderAction,
    out: &mut Output<'_>,
) -> Result<(), Problem> {
    match action {
        McpFolderAction::List if out.is_json() => {
            let folders: Vec<Value> = machine.mcp_folders.iter().map(described).collect();
            out.write_json(&Value::Array(folders))
        }
        McpFolderAction::List => {
            if machine.mcp_folders.is_empty() {
                writeln!(out.stdout(), "{} has no MCP folders.", machine.name)?;
                return Ok(());
            }
            let any_hidden = machine.mcp_folders.iter().any(|folder| folder.hidden);
            for folder in &machine.mcp_folders {
                if any_hidden {
                    let hidden = if folder.hidden { "[hidden]" } else { "" };
                    writeln!(
                        out.stdout(),
                        "{:<16} {:<10} {:<8} {}",
                        folder.name,
                        folder.mode.word(),
                        hidden,
                        folder.path
                    )?;
                } else {
                    writeln!(out.stdout(), "{:<16} {:<10} {}", folder.name, folder.mode.word(), folder.path)?;
                }
            }
            Ok(())
        }
        McpFolderAction::Add { name, path, mode, hidden } => {
            check_name(name)?;
            let parsed_mode = McpFolderMode::named(mode)
                .ok_or_else(|| Problem::Failed("A folder's mode is read, write or read-write.".into()))?;
            let (_, real) = open_folder(machines, path).map_err(|why| Problem::Failed(why.text().into()))?;
            let folder = McpFolder {
                name: name.clone(),
                path: real.display().to_string(),
                mode: parsed_mode,
                hidden: *hidden,
            };
            store::add_mcp_folder(machines, &machine.id, &folder).map_err(|err| {
                if err.starts_with("Already has") {
                    Problem::Failed(format!("{} already has an MCP folder called {name}.", machine.name))
                } else {
                    Problem::Failed(err)
                }
            })?;
            if out.is_json() {
                return out.write_json(&described(&folder));
            }
            writeln!(out.stdout(), "Added {}.", as_text(&folder))?;
            Ok(())
        }
        McpFolderAction::Remove { name } => {
            let folder = store::remove_mcp_folder(machines, &machine.id, name).map_err(|err| {
                if err.starts_with("No MCP folder") {
                    Problem::Failed(format!("{} has no MCP folder called {name}.", machine.name))
                } else {
                    Problem::Failed(err)
                }
            })?;
            if out.is_json() {
                return out.write_json(&described(&folder));
            }
            writeln!(out.stdout(), "Removed {}. The folder itself stays as it is.", as_text(&folder))?;
            Ok(())
        }
    }
}
