//! Whether all of a machine lies in its own folder. Only a copy of which that is so is ever deleted by itself
//! ([`crate::lease`]): its folder leaves the library in one step and can be looked at once nobody finds it any
//! more. A file elsewhere can't. By the time it is deleted, its name can be another file's, or its drive can be
//! away and another one in its place.

use crate::context::Context;
use crate::disk_users::{kept_settings, paths_in};
use crate::failure::{Failure, Result};
use crate::machine::{Machine, names_in};
use rustix::fs::{AtFlags, CWD, FileType, Statx, StatxAttributes, StatxFlags, statx};
use serde_json::Value;
use std::io;
use std::path::{Component, Path, PathBuf};

/// The settings that can name a path which is not the machine's own: its name, which can be any text, and what
/// it only reads or shares with this PC. No deletion of a machine touches those.
const NOT_ITS_OWN: [&str; 4] = ["name", "iso", "share", "backing_files"];

/// The first path these settings name for a file of the machine's own that is not plainly in its folder `own`.
/// It goes by the names, so it says the same of a machine that is not made yet.
fn named_elsewhere(settings: &Value, own: &Path) -> Option<PathBuf> {
    let is_plainly_in = |path: &Path| {
        path.strip_prefix(own)
            .is_ok_and(|inside| inside.components().all(|part| matches!(part, Component::Normal(_))))
    };
    let mut named = Vec::new();
    for (field, value) in settings.as_object().into_iter().flatten() {
        if !NOT_ITS_OWN.contains(&field.as_str()) {
            paths_in(value, &mut named);
        }
    }
    named.into_iter().find(|path| !is_plainly_in(path))
}

/// The same of a machine that is about to be made.
pub(crate) fn planned_elsewhere(context: &Context, machine: &Machine) -> Result<Option<PathBuf>> {
    let settings = serde_json::to_value(machine).map_err(io::Error::from)?;
    Ok(named_elsewhere(&settings, &machine.folder(context)))
}

/// What of the machine is somewhere else than in its folder, which is at `at` now, if anything is. A failure
/// leaves that open.
pub(crate) fn elsewhere(context: &Context, machine: &Machine, at: &Path) -> Result<Option<PathBuf>> {
    if let Some(path) = planned_elsewhere(context, machine)? {
        return Ok(Some(path));
    }
    // So may what it keeps from before a switch of its backend be.
    let own = machine.folder(context);
    if let Some(path) = kept_settings(at)?.iter().find_map(|kept| named_elsewhere(kept, &own)) {
        return Ok(Some(path));
    }
    let folder = look(at)?;
    leads_elsewhere(at, &folder, &folder)
}

/// The first link in there, or the first thing that another drive or another folder is mounted on. What is
/// behind one is not in the folder, whatever its path says.
fn leads_elsewhere(path: &Path, found: &Statx, folder: &Statx) -> Result<Option<PathBuf>> {
    let kind = FileType::from_raw_mode(found.stx_mode.into());
    let drive = |found: &Statx| (found.stx_dev_major, found.stx_dev_minor);
    if kind == FileType::Symlink
        || drive(found) != drive(folder)
        || found.stx_attributes.contains(StatxAttributes::MOUNT_ROOT)
    {
        return Ok(Some(path.to_owned()));
    }
    if kind == FileType::Directory {
        for name in names_in(path)? {
            let inner = path.join(name);
            if let Some(path) = leads_elsewhere(&inner, &look(&inner)?, folder)? {
                return Ok(Some(path));
            }
        }
    }
    Ok(None)
}

fn look(path: &Path) -> Result<Statx> {
    let flags = AtFlags::SYMLINK_NOFOLLOW | AtFlags::NO_AUTOMOUNT;
    statx(CWD, path, flags, StatxFlags::TYPE)
        .map_err(|why| Failure(format!("{} can't be looked at: {}", path.display(), io::Error::from(why))))
}

#[cfg(test)]
#[path = "one_folder_tests.rs"]
mod tests;
