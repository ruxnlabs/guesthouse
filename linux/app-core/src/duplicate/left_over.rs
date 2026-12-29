//! What is left of a machine that was being built when its app or its PC went, and the folder on another drive
//! that its disk is built in. Only what was made for that machine is ever taken away: the note of that folder
//! says which one it was, as its name can be somebody else's folder by now.

use super::{LOCK_FILE, STAGED_FOLDER, staging_root};
use crate::context::Context;
use crate::disk_image::hold::{HeldDisk, hold_within};
use crate::disk_users::{self, But};
use crate::failure::{Failure, Result};
use crate::log::write_log;
use crate::machine::{names_in, sorted_names};
use crate::random::random_hex;
use crate::settings::write_json;
use crate::which_machine::FolderId;
use rustix::fs::{FlockOperation, flock};
use serde::{Deserialize, Serialize};
use std::fs::{self, File};
use std::io::ErrorKind;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// In the machine's place in the staging folder.
const NOTE: &str = "other-drive";
/// Before a random word, beside where the disk goes. It is no longer than any name that the disk's folder can
/// have itself.
const PREFIX: &str = ".duplicate-";
/// Before a random word too: what has to stay for now, so that a machine can have its name. No machine's id
/// starts like that.
const WAITING_PREFIX: &str = ".waiting-";
const RANDOM_BYTES: usize = 4;

/// The folder a disk on another drive is built in.
#[derive(Debug, Serialize, Deserialize)]
pub(super) struct OtherDrive {
    pub(super) path: PathBuf,
    folder: FolderId,
    /// The folder it is in, which another one can stand for while the drive is away.
    place: FolderId,
}

impl OtherDrive {
    /// Makes it beside `goes_to`.
    pub(super) fn make(goes_to: &Path) -> Result<Self> {
        let path = goes_to.with_file_name(format!("{PREFIX}{}", random_hex::<RANDOM_BYTES>()));
        let place = path.parent().unwrap_or(Path::new("/"));
        let failed = |why: &str| Failure(format!("The disk can't be made in {}: {why}", place.display()));
        fs::create_dir(&path).map_err(|why| failed(&why.to_string()))?;
        match (FolderId::of(&path), FolderId::of(place)) {
            (Some(folder), Some(place)) => Ok(Self { path, folder, place }),
            _ => {
                let _ = fs::remove_dir(&path);
                Err(failed("the folder can't be looked at"))
            }
        }
    }

    pub(super) fn note(&self, root: &Path) -> Result<()> {
        write_json(&root.join(NOTE), self)
    }

    fn is_here(&self) -> bool {
        FolderId::of(&self.path) == Some(self.folder)
    }

    /// The drive is there, and the folder is not.
    fn is_gone(&self) -> bool {
        let place = self.path.parent().and_then(FolderId::of);
        place == Some(self.place) && matches!(self.path.try_exists(), Ok(false))
    }

    pub(super) fn remove(&self) {
        if self.is_here() {
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}

enum Noted {
    OtherDrive(OtherDrive),
    /// From before the note said which folder it was.
    Path(PathBuf),
}

fn read(root: &Path) -> Result<Option<Noted>> {
    let file = root.join(NOTE);
    let text = match fs::read_to_string(&file) {
        Err(why) if why.kind() == ErrorKind::NotFound => return Ok(None),
        text => text.map_err(|why| Failure(format!("{} can't be read: {why}", file.display())))?,
    };
    // 0.24.0 did not sync the note, and made the folder only once it was written.
    if text.is_empty() {
        return Ok(None);
    }
    if text.starts_with('/') {
        return Ok(Some(Noted::Path(text.into())));
    }
    let noted = serde_json::from_str(&text);
    noted
        .map(|noted| Some(Noted::OtherDrive(noted)))
        .map_err(|why| Failure(format!("{} can't be read: {why}", file.display())))
}

/// Whether this is in a folder that a machine is being built in, or was when that was cut short. It goes with
/// that, so nobody else may have it.
pub(crate) fn is_being_built(context: &Context, path: &Path) -> Result<bool> {
    let root = staging_root(context);
    let is_in = |folder: &Path| match (fs::canonicalize(path), fs::canonicalize(folder)) {
        (Ok(path), Ok(folder)) => path.starts_with(folder),
        _ => false,
    };
    if is_in(&root) {
        return Ok(true);
    }
    for id in names_in(&root)? {
        match read(&root.join(id)) {
            Ok(Some(Noted::OtherDrive(other))) if other.is_here() && is_in(&other.path) => return Ok(true),
            Ok(_) => {}
            // Its folder is never taken away while that is so.
            Err(why) => _ = write_log(context, &why.0),
        }
    }
    Ok(false)
}

/// The lock of whoever is at work on a machine in the staging folder.
pub(super) struct Lock(File);

impl Drop for Lock {
    /// A program that is just being started has a copy of every descriptor until it runs.
    fn drop(&mut self) {
        let _ = flock(&self.0, FlockOperation::Unlock);
    }
}

/// Takes the lock, if nobody has it and it is still the one there is at `file`.
pub(super) fn take(lock: File, file: &Path) -> Option<Lock> {
    let is_it = |there: fs::Metadata| {
        lock.metadata().is_ok_and(|held| (there.dev(), there.ino()) == (held.dev(), held.ino()))
    };
    let is_ours =
        flock(&lock, FlockOperation::NonBlockingLockExclusive).is_ok() && fs::metadata(file).is_ok_and(is_it);
    is_ours.then_some(Lock(lock))
}

/// Takes away what a machine that was being made left: one whose lock nobody holds. A disk built on another
/// drive goes with it, once that drive is there. One already moved into place there, whose machine never came,
/// stays: by now it can hold disks of the user's or of another machine, and nothing in there says whose they
/// are. So does anything that a machine needs, a program has open, or that can't be told apart from that.
pub fn sweep_abandoned(context: &Context) {
    if let Err(why) = crate::library::put_back_undecided(context) {
        let _ = write_log(context, &why.0);
    }
    let root = staging_root(context);
    for id in sorted_names(&root) {
        let place = root.join(&id);
        // Made if there is none, as one that is just being begun has none yet either.
        let file = place.join(LOCK_FILE);
        let lock = File::options().write(true).create(true).truncate(false).open(&file);
        let Some(_lock) = lock.ok().and_then(|lock| take(lock, &file)) else { continue };
        let said = match take_away(context, &place, &id) {
            Ok(()) => format!("Took away what was left of a machine that was being made: {id}"),
            Err(_) if id.starts_with(WAITING_PREFIX) => continue,
            Err(why) => {
                let _ = fs::rename(
                    &place,
                    root.join(format!("{WAITING_PREFIX}{}", random_hex::<RANDOM_BYTES>())),
                );
                format!("What is left of a machine that was being made, {id}, stays for now: {}", why.0)
            }
        };
        let _ = write_log(context, &said);
    }
    let _ = fs::remove_dir(&root);
}

fn take_away(context: &Context, place: &Path, id: &str) -> Result<()> {
    let noted = read(place)?;
    remove_unused(context, &place.join(STAGED_FOLDER))?;
    let kept = |path: &Path| {
        let why = "may be of a machine whose making was cut short, and was kept";
        let _ = write_log(context, &format!("{} {why}", path.display()));
    };
    match noted {
        None => {}
        Some(Noted::Path(path)) => {
            if path.exists() {
                kept(&path);
            }
        }
        Some(Noted::OtherDrive(other)) => match FolderId::of(&other.path) {
            Some(found) if found == other.folder => remove_unused(context, &other.path)?,
            // Somebody else's has the name.
            Some(_) => {}
            None if other.is_gone() => {
                let placed = other.path.with_file_name(id);
                if placed.exists() && !context.paths.machines.join(id).exists() {
                    kept(&placed);
                }
            }
            None => return Err(Failure(format!("{} can't be looked at now.", other.path.display()))),
        },
    }
    Ok(fs::remove_dir_all(place)?)
}

/// Takes a folder away that no machine needs and no program has a file of open.
fn remove_unused(context: &Context, folder: &Path) -> Result<()> {
    if !folder.try_exists()? {
        return Ok(());
    }
    disk_users::check_folder(context, folder, But::Nobody)?;
    let mut held = Vec::new();
    hold_files_in(folder, &mut held)?;
    Ok(fs::remove_dir_all(folder)?)
}

fn hold_files_in(folder: &Path, held: &mut Vec<HeldDisk>) -> Result<()> {
    for path in names_in(folder)?.iter().map(|name| folder.join(name)) {
        let kind = fs::symlink_metadata(&path)?.file_type();
        if kind.is_dir() {
            hold_files_in(&path, held)?;
        } else if kind.is_file() {
            let in_use = format!("{} is in use.", path.display());
            held.push(hold_within(&path, Duration::ZERO).map_err(|why| why.failure(&path, &in_use))?);
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "left_over_tests.rs"]
mod tests;
