//! What a snapshot keeps beside the disk: the machine's own notes about its guest. Which vendor ID the
//! VM shows, what the display driver is doing and where the disk sits all describe what is inside
//! Windows (and whether an Intel guest's render device was switched off in it), so after going back to a disk from before a change they must say what that disk holds. A
//! machine left showing a vendor ID whose driver package the old disk never had starts with no GPU.
//! A throwaway's disk is its clean state, so its clean notes are the ones kept and put back. The token its
//! agent answers to is what the disk's Windows has too ([`crate::token_change::kept`]).

use crate::actions::{
    nvme_state_files, try_virtio_disk_after_going_back, virtio_disk_state_files, virtio_net_state_files,
};
use crate::agent_link::{MARK_FILE, write_mark_in};
use crate::context::Context;
use crate::display;
use crate::failure::{Failure, Result};
use crate::gpu_identity;
use crate::intel_desktop;
use crate::machine::Machine;
use crate::recipe;
use crate::throwaway;
use crate::token_change::kept as kept_token;
use serde_json::Value;
use std::ffi::OsStr;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

/// The notes as they describe the disk. A throwaway's are the clean ones, as its disk is the clean
/// state and the notes beside its settings are what its last run left.
fn files(context: &Context, machine: &Machine) -> Vec<PathBuf> {
    let [trial, refused] = nvme_state_files(context, machine);
    let [card_trial, card_refused] = virtio_net_state_files(context, machine);
    let [virtio_trial, virtio_refused] = virtio_disk_state_files(context, machine);
    let notes = [
        crate::agent_link::mark_file(context, machine),
        gpu_identity::state_file(context, machine),
        display::state_file(context, machine),
        trial,
        refused,
        card_trial,
        card_refused,
        virtio_trial,
        virtio_refused,
        intel_desktop::device_off_file(context, machine),
        machine.folder(context).join(recipe::OUTCOME_FILE),
        machine.folder(context).join(crate::lean::RESULT_FILE),
        machine.folder(context).join(crate::scan_exclusions::EXCLUSIONS_FILE),
        crate::guest_driver_store::record_file(context, machine),
    ];
    let clean = throwaway::clean_folder(context, machine);
    if !(machine.throwaway && clean.is_dir()) {
        return notes.into();
    }
    notes.iter().map(|note| clean.join(name_of(note))).collect()
}

fn name_of(path: &Path) -> &OsStr {
    path.file_name().unwrap_or_default()
}

/// Whether there is a note. What has its name and is no file, or can't be looked at, is not one that is missing.
fn is_there(note: &Path) -> Result<bool> {
    match fs::symlink_metadata(note) {
        Ok(found) if found.is_file() => Ok(true),
        Ok(_) => Err(Failure(format!("{} is not a file.", note.display()))),
        Err(why) if why.kind() == ErrorKind::NotFound => Ok(false),
        Err(why) => Err(Failure(format!("{} can't be read: {why}.", note.display()))),
    }
}

/// Copies a note into `folder`, if there is one, and says whether there is.
pub(crate) fn copy_note(note: &Path, folder: &Path) -> Result<bool> {
    if !is_there(note)? {
        return Ok(false);
    }
    if name_of(note) == MARK_FILE {
        write_mark_in(folder)?;
    } else {
        let failed = |why| Failure(format!("{} could not be copied: {why}.", note.display()));
        fs::copy(note, folder.join(name_of(note))).map_err(failed)?;
    }
    Ok(true)
}

/// The names of what [`keep`] keeps.
pub(crate) fn names(context: &Context, machine: &Machine) -> Vec<String> {
    let there = files(context, machine).into_iter().filter(|file| file.is_file());
    let notes = there.map(|file| name_of(&file).to_string_lossy().into_owned());
    notes.chain(kept_token::names(context, machine)).collect()
}

/// Copies the notes that exist into `folder`. A note that is not there is left out, and going back
/// then removes it.
pub fn keep(context: &Context, machine: &Machine, folder: &Path) -> Result<()> {
    fs::create_dir_all(folder)?;
    for file in files(context, machine) {
        copy_note(&file, folder)?;
    }
    kept_token::keep(context, machine, folder)
}

/// Refuses to go back to what `folder` has while nothing has changed yet, if [`restore`] could not be done.
pub(crate) fn check_kept(context: &Context, machine: &Machine, folder: &Path) -> Result<()> {
    if !folder.try_exists()? {
        return Ok(());
    }
    for file in files(context, machine) {
        let kept = folder.join(name_of(&file));
        if is_there(&kept)? {
            let unread = |why| Failure(format!("{} can't be read: {why}.", kept.display()));
            fs::File::open(&kept).map_err(unread)?;
        }
    }
    kept_token::check(context, machine, folder)
}

fn remove_mark_and_sync(path: &Path) -> Result<bool> {
    match fs::remove_file(path) {
        Ok(()) => {
            if let Some(parent) = path.parent() {
                fs::File::open(parent)?.sync_all()?;
            }
            Ok(true)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

/// Folders whose `agent-v2` note was removed ahead of a qcow2 disk switch, so the note can be put
/// back if the disk switch itself fails before changing the disk.
pub(crate) struct ClearedMarks(Vec<PathBuf>);

impl ClearedMarks {
    pub(crate) fn put_back(self) {
        for folder in self.0 {
            let _ = crate::agent_link::write_mark_in(&folder);
        }
    }
}

/// Removes `agent-v2` and syncs its folder before a qcow2 disk switch when the snapshot has none, so
/// a failure or power cut after the disk changes cannot leave the note standing for an older disk.
/// Returns the folders whose notes were removed so the caller can put them back if the switch fails.
pub(crate) fn clear_mark_before_switch(
    context: &Context,
    machine: &Machine,
    folder: &Path,
) -> Result<ClearedMarks> {
    let mut cleared = Vec::new();
    if is_there(&folder.join(MARK_FILE))? {
        return Ok(ClearedMarks(cleared));
    }
    let main_mark = crate::agent_link::mark_file(context, machine);
    if remove_mark_and_sync(&main_mark)?
        && let Some(parent) = main_mark.parent()
    {
        cleared.push(parent.to_path_buf());
    }
    let clean = throwaway::clean_folder(context, machine);
    if machine.throwaway && clean.is_dir() {
        match remove_mark_and_sync(&clean.join(MARK_FILE)) {
            Ok(true) => cleared.push(clean),
            Ok(false) => {}
            Err(error) => {
                ClearedMarks(cleared).put_back();
                return Err(error);
            }
        }
    }
    Ok(ClearedMarks(cleared))
}

/// Puts the notes back as `folder` has them. A snapshot from before they were kept has no folder, and
/// the notes stay as they are, but for the version of NVIDIA's driver in the guest and the sealed
/// agent note: both go, so the next start checks the guest instead of believing them of an older disk.
pub fn restore(context: &Context, machine: &Machine, folder: &Path) -> Result<()> {
    if !folder.try_exists()? {
        let _ = fs::remove_file(crate::guest_driver_store::record_file(context, machine));
        let _ = remove_mark_and_sync(&crate::agent_link::mark_file(context, machine));
        let clean = throwaway::clean_folder(context, machine);
        if machine.throwaway && clean.is_dir() {
            let _ = remove_mark_and_sync(&clean.join(MARK_FILE));
        }
        return Ok(());
    }
    for file in files(context, machine) {
        let kept = folder.join(name_of(&file));
        if copy_note(&kept, file.parent().unwrap_or(Path::new("/")))? {
            continue;
        }
        if name_of(&file) == MARK_FILE {
            remove_mark_and_sync(&file)?;
        } else if file.is_file() {
            fs::remove_file(&file)?;
        }
    }
    kept_token::put_back(context, machine, folder)
}

/// Puts the disk and a Windows machine's network card back where they were when the snapshot was
/// taken, as the note beside it says: Windows boots only from the controller its disk was readied for
/// and has drivers only for the cards it has met. A disk from before the move to NVMe has Windows' key
/// that keeps its driver from loading, one from before the move to virtio has no driver for it, and one
/// from after that move boots only from virtio.
///
/// A note from before the app wrote where the disk and card were says only whether the disk was on
/// NVMe. The card goes back to Intel's, which every Windows has a driver for, and the next start moves
/// it to virtio again if it was there. A disk on virtio now stays there if the note has it on NVMe and
/// the snapshot's notes don't have it kept off virtio, but on trial: a Windows that doesn't come up
/// there is from before the move, and the start goes on with the disk on NVMe and moves it again.
pub fn restore_disk_place(context: &Context, machine: &mut Machine, saved: PathBuf) -> Result<()> {
    let text = fs::read_to_string(saved).unwrap_or_default();
    let Ok(saved) = serde_json::from_str::<Value>(&text) else { return Ok(()) };
    let was = (machine.nvme, machine.virtio_disk, machine.virtio_net);
    if let Some(nvme) = saved["nvme"].as_bool() {
        machine.nvme = nvme;
    }
    match saved["virtio_disk"].as_bool() {
        Some(virtio_disk) => machine.virtio_disk = virtio_disk,
        None => {
            // The snapshot's own notes are back in place by now.
            let [trial, refused] = virtio_disk_state_files(context, machine);
            machine.virtio_disk &= saved["nvme"] == true && !refused.exists();
            if machine.virtio_disk && !trial.exists() {
                try_virtio_disk_after_going_back(context, machine)?;
            }
        }
    }
    machine.virtio_net = card_after(machine, &text);
    let now = (machine.nvme, machine.virtio_disk, machine.virtio_net);
    if now == was { Ok(()) } else { machine.save_disk_place(context) }
}

/// Whether the machine has virtio's network card once [`restore_disk_place`] went by the note `saved`.
pub(crate) fn card_after(machine: &Machine, saved: &str) -> bool {
    match serde_json::from_str::<Value>(saved) {
        Ok(saved) if machine.kind == crate::machine::Kind::Windows => {
            saved["virtio_net"].as_bool().unwrap_or(false)
        }
        _ => machine.virtio_net,
    }
}

#[cfg(test)]
#[path = "snapshot_state_tests.rs"]
mod tests;
