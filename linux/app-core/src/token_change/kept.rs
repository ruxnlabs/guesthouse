//! The token that the Windows on a disk has, kept with a snapshot of the disk. The machine's own moves on, so
//! after going back the agent there would answer to none that the app has.

use super::{AGAIN_SUFFIX, NEXT_SUFFIX, PRIVATE, TOKEN_BYTES, lock};
use crate::context::Context;
use crate::failure::{Failure, Result};
use crate::machine::{Machine, TOKEN_FILE};
use crate::random::random_hex;
use crate::settings::with_suffix;
use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

/// The token in use and the waiting one, which the guest may have already.
pub(crate) const KEPT_FILES: [&str; 2] = [TOKEN_FILE, "guest.token.next"];

/// Of the Windows on the machine's own disk, whatever drive it starts from now.
fn token_of_disk(context: &Context, machine: &Machine) -> PathBuf {
    machine.folder(context).join(TOKEN_FILE)
}

/// The token in this file, if there is one. A file that is there and says none is not one that is missing, and
/// nothing goes on as if it were.
fn read(path: &Path) -> Result<Option<String>> {
    let text = match fs::read_to_string(path) {
        Err(why) if why.kind() == ErrorKind::NotFound => return Ok(None),
        text => text.map_err(|why| Failure(format!("{} can't be read: {why}.", path.display())))?,
    };
    match text.trim() {
        "" => Err(Failure(format!("{} is empty.", path.display()))),
        token => Ok(Some(token.to_owned())),
    }
}

/// Refuses to go back to a snapshot while that changes nothing yet, if [`put_back`] could not be done.
pub(crate) fn check(context: &Context, machine: &Machine, folder: &Path) -> Result<()> {
    let token = token_of_disk(context, machine);
    let own = KEPT_FILES.iter().map(|name| token.with_file_name(name));
    let kept = KEPT_FILES.iter().map(|name| folder.join(name));
    own.chain(kept).try_for_each(|file| read(&file).map(drop))
}

/// The names of what [`keep`] would keep.
pub(crate) fn names(context: &Context, machine: &Machine) -> Vec<String> {
    let folder = machine.folder(context);
    KEPT_FILES.iter().filter(|name| folder.join(name).is_file()).map(|name| (*name).to_owned()).collect()
}

/// Keeps the tokens in `folder`, beside what else a snapshot knows of its disk's Windows.
pub(crate) fn keep(context: &Context, machine: &Machine, folder: &Path) -> Result<()> {
    let token = token_of_disk(context, machine);
    if !token.try_exists()? {
        return Ok(());
    }
    let _locked = lock(&token)?;
    for name in KEPT_FILES {
        if let Some(kept) = read(&token.with_file_name(name))? {
            write(&folder.join(name), &kept)?;
        }
    }
    Ok(())
}

/// Has the machine go by the tokens kept in `folder` again. One from before they were kept has none, and
/// changes nothing.
///
/// If the machine has moved on from that token since, another machine's guest may know it, as a copy's does.
/// So the next start moves this guest on from it again.
pub(crate) fn put_back(context: &Context, machine: &Machine, folder: &Path) -> Result<()> {
    let [kept, kept_next] = KEPT_FILES.map(|name| folder.join(name));
    let (Some(kept), kept_next) = (read(&kept)?, read(&kept_next)?) else { return Ok(()) };
    let token = token_of_disk(context, machine);
    let next = with_suffix(&token, NEXT_SUFFIX);
    let _locked = lock(&token)?;
    let is_the_same = read(&token)?.as_ref() == Some(&kept);
    if is_the_same && (kept_next.is_none() || kept_next == read(&next)?) {
        return Ok(());
    }
    // The token itself last: cut short before that, going back does all of this once more.
    let again = with_suffix(&next, AGAIN_SUFFIX);
    match kept_next {
        // The guest may have it, so it can't be left out, and it is as old as the other.
        Some(kept_next) => {
            fs::write(&again, "")?;
            write(&next, &kept_next)?;
        }
        None => {
            let _ = fs::remove_file(&again);
            write(&next, &random_hex::<TOKEN_BYTES>())?;
        }
    }
    write(&token, &kept)?;
    // What the guest that is gone now said to an earlier change.
    let _ = fs::remove_file(with_suffix(&token, super::REFUSED_SUFFIX));
    Ok(())
}

/// Writes it in one step, for this user alone.
fn write(path: &Path, token: &str) -> Result<()> {
    let new = with_suffix(path, ".new");
    let _ = fs::remove_file(&new);
    let mut file = OpenOptions::new().write(true).create_new(true).mode(PRIVATE).open(&new)?;
    writeln!(file, "{token}")?;
    file.sync_all()?;
    Ok(fs::rename(&new, path)?)
}

#[cfg(test)]
#[path = "kept_tests.rs"]
mod tests;
