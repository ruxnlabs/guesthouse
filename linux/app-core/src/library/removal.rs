//! Takes a machine's folder out of the library before anything in it goes, so that a removal cut short leaves
//! no machine with half of its files.

use crate::context::Context;
use crate::disk_image::whole::put_in_new_place;
use crate::duplicate::staging_root;
use crate::failure::{Failure, Result};
use crate::log::write_log;
use crate::machine::{MACHINE_FILE, names_in};
use crate::machine_save::is_held;
use crate::own_files::Stamp;
use crate::random::random_hex;
use crate::settings::with_suffix;
use std::fs;
use std::path::Path;

/// Before a random word in the staging folder, of which [`crate::duplicate::sweep_abandoned`] takes away what
/// nobody is at work on: a machine that is being removed. No machine's id starts like that.
const REMOVED_PREFIX: &str = ".removed-";
/// Before one too, right in the machines folder: a folder with a machine in it that is to go by itself, of which
/// that is not decided yet. An earlier version takes away all that is in the staging folder, and leaves this.
const UNDECIDED_PREFIX: &str = ".going-";
const RANDOM_BYTES: usize = 4;

/// Removes the folder of a machine whose settings and disks are held, as its user has agreed. An app from
/// before the settings were locked can have changed them until the folder left the library, in which case its
/// user goes on with the machine: they are compared with what they were `as_agreed` once nobody finds them any
/// more, and if they are not that, the machine gets its place back.
pub(super) fn remove_whole(context: &Context, folder: &Path, as_agreed: &Stamp) -> Result<()> {
    let is_agreed = |moved: &Path| {
        if as_agreed.is_at(&moved.join(MACHINE_FILE)) {
            return Ok(());
        }
        Err(Failure::new("Its settings were changed just now, so nothing was deleted."))
    };
    if remove_once_decided(context, folder, is_agreed)? {
        return Ok(());
    }
    // A folder that is a drive of its own can't be moved.
    Ok(fs::remove_dir_all(folder)?)
}

/// Takes the folder of a machine out of the library whole, and removes it unless `still` refuses that by the
/// path it is told, in which case it gets its place back. Before that nothing of it is gone, and if this is cut
/// short, it is a machine again with [`put_back_undecided`]. Says no if the folder can't be taken out in one
/// step, which leaves it as it is.
pub(super) fn remove_once_decided(
    context: &Context,
    folder: &Path,
    still: impl Fn(&Path) -> Result<()>,
) -> Result<bool> {
    let random = random_hex::<RANDOM_BYTES>();
    let out = context.paths.machines.join(format!("{UNDECIDED_PREFIX}{random}"));
    fs::create_dir(&out)?;
    let moved = out.join(folder.file_name().unwrap_or_default());
    crate::cut::point();
    if let Err(why) = fs::rename(folder, &moved) {
        let _ = fs::remove_dir(&out);
        let _ = write_log(context, &format!("{} can't be moved in one step: {why}", folder.display()));
        return Ok(false);
    }
    crate::cut::point();
    let root = staging_root(context);
    let gone = root.join(format!("{REMOVED_PREFIX}{random}"));
    let decided = still(&moved).and_then(|()| {
        fs::create_dir_all(&root)?;
        // From here on it goes, with the next look at what was cut short if not now.
        Ok(fs::rename(&moved, &gone)?)
    });
    let back = if decided.is_err() { put_back(&moved, folder) } else { Ok(()) };
    let _ = fs::remove_dir(&out);
    back.and(decided)?;
    crate::cut::point();
    if let Err(why) = fs::remove_dir_all(&gone) {
        let _ = write_log(context, &format!("Files of a removed machine stay for now: {why}"));
    }
    let _ = fs::remove_dir(&root);
    Ok(true)
}

/// Gives each machine its place back whose removal was cut short before it was decided. Fails if one is being
/// removed right now, as that can still end either way.
pub(crate) fn put_back_undecided(context: &Context) -> Result<()> {
    let machines = &context.paths.machines;
    for out in names_in(machines)?.iter().filter(|name| name.starts_with(UNDECIDED_PREFIX)) {
        let out = machines.join(out);
        for id in names_in(&out)? {
            let moved = out.join(&id);
            if is_held(&moved) {
                return Err(Failure(format!(
                    "{id} is being removed right now, so nothing was done with it."
                )));
            }
            put_back(&moved, &machines.join(&id))?;
            let _ = write_log(context, &format!("The removal of {id} was cut short, so it is back"));
        }
        let _ = fs::remove_dir(&out);
    }
    Ok(())
}

/// Gives the machine that is in `moved` its place back, or one beside it if another folder was made there
/// meanwhile.
fn put_back(moved: &Path, folder: &Path) -> Result<()> {
    if put_in_new_place(moved, folder).is_ok() {
        return Ok(());
    }
    let beside = with_suffix(folder, &format!("-kept-{}", random_hex::<RANDOM_BYTES>()));
    put_in_new_place(moved, &beside)?;
    Err(Failure(format!(
        "The machine was changed just as it was to be deleted, so it was kept. Its files are in {} now.",
        beside.display()
    )))
}

#[cfg(test)]
#[path = "removal_tests.rs"]
mod tests;
