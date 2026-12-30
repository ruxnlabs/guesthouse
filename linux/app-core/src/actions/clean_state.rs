//! Refreshing a throwaway's clean state: one start with its changes kept, so the guest's copy of
//! NVIDIA's driver, and the system folders' copies of its files, are brought up to this PC's driver
//! once, and later runs start from that. Without it, each run starts from a disk with the older driver
//! and copies the new one in again, with a restart of Windows.
//!
//! The machine stays a throwaway throughout. The disk, the firmware settings, the TPM and the notes
//! about the guest are its clean state, as [`crate::throwaway`] keeps them, and a snapshot of all of
//! them is taken first. The start then runs on the disk itself, as an install does, and Windows is
//! shut down. If anything fails, or the app goes before the end, the snapshot is gone back to, so the
//! old clean state stays.

use super::{STOP_WAIT_SECONDS, Task, force, start};
use crate::auto_snapshot::record;
use crate::context::Context;
use crate::cut;
use crate::disk_image::whole::{sync_folder, sync_tree};
use crate::failure::{Failure, Result};
use crate::guest_driver_store::due;
use crate::log::write_log;
use crate::machine::{Machine, load};
use crate::native_limits::check_snapshots;
use crate::old_disk::sync_machine_files;
use crate::snapshots::{delete_tag, go_back, make_snapshot, read_snapshots};
use crate::throwaway::{clean_folder, keep_notes, restore_notes};
use crate::vm_host::Stopped;
use guesthouse_basics::json_file::write_text;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

/// What the app and `guesthouse-vm` ask the task program for.
pub const REFRESH_CLEAN_TASK: &str = "refresh_clean";
/// In the machine's folder while a refresh is under way: the tag of the snapshot taken before it.
const MARK_FILE: &str = "clean-refresh";
const SNAPSHOT_NAME: &str = "Before its clean state was refreshed";
const NOT_A_THROWAWAY: &str = "Only a throwaway has a clean state to refresh.";
const KEPT: &str = "The clean state stays as it was.";

fn mark_file(task: &Task) -> PathBuf {
    task.machine.folder(task.context).join(MARK_FILE)
}

/// Starts the machine once on its own disk, lets the start bring the driver up to date, and shuts
/// Windows down. That disk, with the notes the start left, is then the clean state.
pub(super) fn refresh_clean_state(task: &mut Task) -> Result<()> {
    if !task.machine.throwaway {
        return Err(Failure::new(NOT_A_THROWAWAY));
    }
    if task.pid().is_some() {
        return Err(Failure::new("Shut the VM down first."));
    }
    // Without the snapshot there would be no way back from a refresh that fails.
    check_snapshots(&task.machine).map_err(|refused| Failure(format!("{} {KEPT}", refused.0)))?;
    put_back_cut_short(task)?;
    let tag = make_snapshot(task, SNAPSHOT_NAME, true)?;
    record::lend(task.context, &task.machine)?;
    // On the drive before the VM writes to the disk.
    write_text(&mark_file(task), &tag)?;
    sync_folder(&task.machine.folder(task.context))?;
    let kept = task.machine.clone();
    let result = run_on_its_own_disk(task);
    task.machine = kept;
    match result {
        Ok(()) => {
            keep_notes(&task.machine.folder(task.context))?;
            write_log(task.context, &format!("{}: its clean state was refreshed", task.machine.id))?;
            finish(task, &tag)
        }
        Err(failure) => {
            let _ = write_log(
                task.context,
                &format!("{}: refreshing its clean state: {}", task.machine.id, failure.0),
            );
            turn_off(task)?;
            // The start may have moved the disk to another controller, or the network to another card.
            // Going back only undoes what this copy says.
            let now = load(task.context, &task.machine.id)?;
            (task.machine.nvme, task.machine.virtio_disk) = (now.nvme, now.virtio_disk);
            task.machine.virtio_net = now.virtio_net;
            put_back(task, &tag)?;
            Err(Failure(format!("{} {KEPT}", failure.0)))
        }
    }
}

/// The start, as one of an ordinary machine: on the disk itself, and without a snapshot of its own,
/// as the one taken before stands for it.
fn run_on_its_own_disk(task: &mut Task) -> Result<()> {
    // The notes beside the settings are the last run's, and the start goes by what the disk has.
    restore_notes(task.context, &task.machine)?;
    task.machine.throwaway = false;
    task.auto.left_out = true;
    let started = start(task);
    task.auto.left_out = false;
    started?;
    if task.pid().is_none() {
        return Err(Failure::new("The VM went before its start was done."));
    }
    if due(task.context, &task.machine).is_some() {
        let said =
            if task.error.is_empty() { "the driver did not reach Windows" } else { task.error.as_str() };
        return Err(Failure(format!("NVIDIA's driver in Windows was not brought up to date: {said}")));
    }
    task.step("Shutting down Windows");
    if task.host.stop(&task.machine, STOP_WAIT_SECONDS)? == Stopped::TurnedOff {
        return Err(Failure::new("Windows did not shut down in time, so the VM was turned off."));
    }
    Ok(())
}

/// The new clean state counts from the moment the mark is gone. What is left then is only a snapshot too many.
fn finish(task: &mut Task, tag: &str) -> Result<()> {
    remove_mark(task)?;
    delete_tag(task.context, &task.machine, tag)
}

/// The record that goes with the mark goes after it, on the drive too.
fn remove_mark(task: &Task) -> Result<()> {
    fs::remove_file(mark_file(task))?;
    sync_folder(&task.machine.folder(task.context))?;
    record::end_lending(task.context, &task.machine);
    Ok(())
}

fn turn_off(task: &mut Task) -> Result<()> {
    if task.pid().is_some() { force(task, None) } else { Ok(()) }
}

/// Back to the snapshot taken before, with the VM off first. All of it can be done again from the start, so one
/// that is cut short is gone on with: the mark goes last, and what the disk was is on the drive until then. That
/// the disk is back already is only known from the note of it. Without that, a snapshot that can't be gone back
/// to leaves everything as it is, the mark too.
fn put_back(task: &mut Task, tag: &str) -> Result<()> {
    turn_off(task)?;
    task.step("Putting the clean state back");
    let context = task.context;
    // The disk is as it was before, and so is what is known of its own snapshots.
    record::lend_if_not(context, &task.machine, tag)?;
    if !Path::new(&task.machine.disk).try_exists()? {
        return Err(Failure(format!("Its disk, {}, is missing.", task.machine.disk)));
    }
    let is_there = |task: &Task| -> Result<bool> {
        Ok(read_snapshots(context, &task.machine)?.iter().any(|snapshot| snapshot.tag == tag))
    };
    if !record::is_put_back(context, &task.machine, tag)? {
        if !is_there(task)? {
            return Err(Failure(format!(
                "Refreshing the clean state was cut short, and the snapshot to go back to is gone or can't be \
                 read. Whether the disk is the clean state can't be told, so it was left as it is. If the \
                 machine is to go on with it, move {} away.",
                mark_file(task).display()
            )));
        }
        go_back(task, tag)?;
        cut::point();
        record::given_back(context, &task.machine)?;
        sync_machine_files(context, &task.machine)?;
        let clean = clean_folder(context, &task.machine);
        if clean.try_exists()? {
            sync_tree(&clean)?;
        }
        cut::point();
        record::note_put_back(context, &task.machine, tag)?;
        cut::point();
    }
    if is_there(task)? {
        delete_tag(context, &task.machine, tag)?;
        cut::point();
    }
    // Deleting it wrote to the disk file.
    record::given_back(context, &task.machine)?;
    cut::point();
    remove_mark(task)
}

/// Why a machine's disk is not to be left as it is now, if something that changes it was cut short. The next
/// task puts it right.
pub(crate) fn cut_short(context: &Context, machine: &Machine) -> Result<Option<Failure>> {
    let refreshing = machine.folder(context).join(MARK_FILE).try_exists()?;
    let going_back = crate::snapshots::is_going_back(context, machine)?;
    let switching = crate::old_disk::going_to(context, machine).is_some();
    Ok((refreshing || going_back || switching).then(|| {
        Failure(format!(
            "Something that changes the disk of {} was cut short, and its next start puts that right. Start it \
             once first.",
            machine.name
        ))
    }))
}

/// A refresh that the app or the PC cut short left the disk half changed and its mark behind: the
/// snapshot it took goes back first. A throwaway's start does this too, so no run starts from it.
pub(super) fn put_back_cut_short(task: &mut Task) -> Result<()> {
    let tag = match fs::read_to_string(mark_file(task)) {
        Err(why) if why.kind() == ErrorKind::NotFound => return Ok(()),
        tag => tag?,
    };
    let tag = tag.trim().to_owned();
    write_log(
        task.context,
        &format!("{}: a refresh of its clean state was cut short, so it goes back", task.machine.id),
    )?;
    put_back(task, &tag)
}

#[cfg(test)]
#[path = "clean_state_tests.rs"]
mod tests;
