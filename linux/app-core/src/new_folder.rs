//! The folder of a new machine. Every machine, a copy and an import too, is built out of sight, in a folder of
//! its name that only its maker has (`duplicate::Staging`), and gets its place among the others once it is
//! whole. So two that get the same name at the same moment, in two programs too, never write to one folder,
//! nobody finds half a machine, and a failure takes away nothing of another's.
//!
//! Only the entry for the VM from before the library is made in place, as it is no more than its settings. Each
//! of the two ways makes its own folder first and looks for the other's after, so one of them always sees it.

use crate::context::Context;
use crate::disk_image::whole::rename_to_new;
use crate::duplicate::{Staging, staging_root, sweep_abandoned};
use crate::failure::{Failure, Result};
use crate::machine::{MACHINE_FILE, Machine};
use crate::settings::write_json;
use crate::which_machine::{FolderId, ReadFrom};
use std::fs;
use std::io::{self, ErrorKind};
use std::path::Path;

/// Each time another program was quicker with the name.
const MOST_TRIES: usize = 100;

/// Has `plan` plan a machine again until `take` gets the name it has, which gives nothing if that is another's
/// by now.
pub(crate) fn with_a_free_name<P, T>(
    mut plan: impl FnMut() -> Result<P>,
    mut take: impl FnMut(&P) -> Result<Option<T>>,
) -> Result<(P, T)> {
    for _ in 0..MOST_TRIES {
        let planned = plan()?;
        if let Some(taken) = take(&planned)? {
            return Ok((planned, taken));
        }
    }
    Err(Failure::new("Other machines of this name are being made right now. Try again in a moment."))
}

/// Plans a machine and makes it. `fill` makes all its files out of sight, for the machine and in the context it
/// is given, where the machine's folder is another one than it will be. Its settings are written last, and
/// then all of it gets its place in one step. So nobody finds a machine that isn't whole, and whatever fails or
/// is cut short takes nothing away but what was made here.
pub(crate) fn make_new(
    context: &Context,
    plan: impl FnMut() -> Result<Machine>,
    fill: impl FnOnce(&Context, &Machine) -> Result<()>,
) -> Result<Machine> {
    sweep_abandoned(context);
    let (machine, staging) = with_a_free_name(plan, |machine| Staging::new(context, machine))?;
    let (there, built) = staging.as_a_machine(context, &machine);
    let made = machine
        .check_to_save(context)
        .and_then(|()| fill(&there, &built))
        .and_then(|()| write_json(&staging.folder().join(MACHINE_FILE), &machine))
        .and_then(|()| staging.put_in_place(context, &machine));
    staging.take_away(context);
    made?;
    Ok(Machine { read_from: ReadFrom(FolderId::of(&machine.folder(context))), ..machine })
}

/// Makes the folder of machine `id`, unless somebody has one of that name.
pub(crate) fn make(context: &Context, id: &str) -> io::Result<Option<FolderId>> {
    fs::create_dir_all(&context.paths.machines)?;
    let folder = context.paths.machines.join(id);
    match fs::create_dir(&folder) {
        Err(error) if error.kind() == ErrorKind::AlreadyExists => return Ok(None),
        made => made?,
    }
    if staging_root(context).join(id).exists() {
        fs::remove_dir(&folder)?;
        return Ok(None);
    }
    let made = FolderId::of(&folder);
    made.map(Some).ok_or_else(|| io::Error::other(format!("{} is gone again", folder.display())))
}

/// Gives a folder that was built elsewhere its name, which nothing has.
pub(crate) fn put_in_its_place(from: &Path, to: &Path) -> Result<()> {
    rename_to_new(from, to).map_err(|error| Failure(format!("{} could not be made: {error}", to.display())))
}

#[cfg(test)]
#[path = "new_folder_tests.rs"]
mod tests;
