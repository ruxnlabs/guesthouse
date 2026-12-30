//! A snapshot before a start that may change Windows in a way it cannot come back from. A snapshot
//! needs the machine off, so it is taken as a start begins, once the start is known to go ahead, and
//! only when [`risks::pending`] finds a change due that no successful start has met yet. If that start
//! then fails, the machine offers going back to it ([`restore_point`]), and going back stays the
//! user's choice.
//!
//! There is one of these per machine, and a new one replaces it. Snapshots the user takes are never
//! touched: this only ever deletes ones its own record marks as automatic.
//!
//! A machine can also be set to take one before every start ([`each_start`]) and keep the last few.
//! The rules are the same ones: the newest is what a failed start offers, none is taken over a start
//! that has not succeeded yet or right after going back, and the oldest go as new ones come.
//!
//! A start right after going back to a snapshot takes none: that snapshot already is the disk the
//! start begins from, so it is what a failed start offers, and the automatic one there is stays.
//!
//! None of this may stop a start that would have worked. A snapshot that cannot be taken is said and
//! the start goes on. If that start then fails, it says so again, as there is no way back from it. A
//! disk that can't hold one at all has each start with a change due say that.

pub mod record;
pub mod risks;

use crate::actions::Task;
use crate::context::Context;
use crate::disk_image::disk_info;
use crate::disk_image::format::DiskFormat;
use crate::disk_image::header::looks_like_qcow2;
use crate::failure::{Failure, Result};
use crate::log::write_log;
use crate::machine::{Kind, Machine};
use crate::native_limits::{NO_SNAPSHOTS, check_snapshots};
use crate::snapshots::{delete_tag, list_snapshots, make_snapshot, raw::is_there, read_snapshots};
use risks::{Pending, Risk};
use std::path::Path;

/// Whether a Windows machine takes these snapshots until its user says otherwise. The one place to
/// change it: a machine's own setting, once made, overrides it.
pub const AUTO_SNAPSHOT_DEFAULT_ON: bool = false;

/// The most a machine keeps of the snapshots it takes before every start. Each holds what the guest
/// has changed since, in the disk file, and all of a raw disk where the drive can't share its blocks.
pub const MOST_KEPT: u32 = 30;

const NAME_START: &str = "Automatic: before ";
const SEVERAL_CHANGES: &str = "changes";
const A_START: &str = "a start";
const NOT_TAKEN: &str = "No snapshot was taken before this start:";
const NOT_OFFERED: &str = "The snapshot before this start is in the list, but it won't be offered if the start \
                           fails, as that could not be noted:";
const NOT_NOTED: &str = "That this start succeeded could not be noted, so the next one may take no snapshot:";
const NO_WAY_BACK: &str = "What the start changes in Windows can't be undone.";
pub const STEP: &str = "Saving a snapshot first";

/// What a start remembers of this, to finish it once it has succeeded.
#[derive(Debug, Clone, Default)]
pub struct AutoStart {
    /// The start is a step of something with a snapshot of its own behind it, so it takes none, and how it
    /// ends says nothing of those there are.
    pub left_out: bool,
    /// What a successful start has seen through. Empty when no snapshot stands behind this start.
    pub covers: Vec<String>,
    /// What the user is told if a snapshot was wanted and could not be taken.
    pub note: String,
}

/// The name that says what the snapshot is before. When it was taken is the snapshot's own date, which
/// the lists show, so the name does not say it too.
fn name_for(risks: &[&Pending]) -> String {
    let mut kinds: Vec<Risk> = risks.iter().map(|pending| pending.risk).collect();
    kinds.dedup();
    let what = match kinds[..] {
        [] => A_START,
        [one] => one.words(),
        _ => SEVERAL_CHANGES,
    };
    format!("{NAME_START}{what}").chars().take(crate::snapshots::MAX_SNAPSHOT_NAME).collect()
}

/// Whether this machine's disk can hold the snapshot: a qcow2 has it inside, and a raw one gets a copy.
pub fn disk_can_hold(machine: &Machine) -> bool {
    match DiskFormat::of_main(machine) {
        DiskFormat::Qcow2 => disk_info(&machine.disk, DiskFormat::Qcow2).is_ok(),
        DiskFormat::Raw => Path::new(&machine.disk).is_file(),
    }
}

/// Whether the disk is of a kind that can't, whatever goes wrong with a look at it today.
fn never_holds(machine: &Machine) -> bool {
    let disk = Path::new(&machine.disk);
    match DiskFormat::of_main(machine) {
        DiskFormat::Qcow2 => !looks_like_qcow2(disk),
        DiskFormat::Raw => !disk.is_file(),
    }
}

/// Why a throwaway takes none: what a start changes is gone when it stops, so there is nothing to go
/// back from, and its disk is the clean state, which a snapshot of a run's notes would not match.
pub const NOT_FOR_THROWAWAY: &str = "A throwaway starts clean each time, so it takes none.";

/// Whether the machine takes automatic snapshots at all: the kinds with a start that changes Windows,
/// and only where that change stays, in a disk image.
pub fn applies_to(machine: &Machine) -> bool {
    machine.kind == Kind::Windows && can_take(machine)
}

/// A guided Ubuntu install on QEMU uses BIOS, so there is no firmware file for a snapshot to keep.
pub fn offers_start_snapshots(machine: &Machine) -> bool {
    machine.kind != Kind::Linux
        || (machine.vmm_backend == crate::vmm_backend::VmmBackend::Native && !machine.vars.is_empty())
}

/// Only a finished install whose disk is an image and stays as a run leaves it.
pub fn can_take(machine: &Machine) -> bool {
    offers_start_snapshots(machine)
        && !machine.installing
        && !machine.throwaway
        && !machine.starts_from_drive()
}

/// How many snapshots the machine keeps of those it takes before every start. 0 if it takes none.
pub fn each_start(machine: &Machine) -> u32 {
    if can_take(machine) { machine.start_snapshots.min(MOST_KEPT) } else { 0 }
}

/// Starts the VM with `start`, behind the snapshot that is due, if one is. Every kind of machine that can
/// have one starts through this, once its start is known to go ahead. A start of Windows is `start`'s all
/// the way to its desktop. Any other guest has nobody to ask, so its start has succeeded once the VM runs.
pub fn around_start(task: &mut Task, start: impl FnOnce(&mut Task) -> Result<()>) -> Result<()> {
    before_start(task);
    start(task).map_err(|failure| failed_with_no_way_back(task, failure))?;
    if let Err(failure) = start_succeeded(task) {
        add_note(&mut task.auto.note, &format!("{NOT_NOTED} {}", failure.0));
    }
    if !task.auto.note.is_empty() {
        task.error = [task.auto.note.as_str(), &task.error].join(" ").trim().to_owned();
    }
    Ok(())
}

fn add_note(note: &mut String, more: &str) {
    *note = format!("{note} {more}").trim().to_owned();
}

/// The snapshot, if one is due. Called as a start begins, with nothing running.
pub fn before_start(task: &mut Task) {
    if task.auto.left_out {
        return;
    }
    let machine = task.machine.clone();
    let kept = each_start(&machine);
    let for_changes = applies_to(&machine) && machine.auto_snapshot_on();
    if !for_changes && kept == 0 {
        return;
    }
    let context = task.context;
    let mut record = match record::read_known(context, &machine) {
        Ok(record) => record,
        // It may name the last disk that worked, which a new one would replace.
        Err(failure) => {
            let _ = write_log(context, &format!("auto snapshot: not taken: {}", failure.0));
            task.auto.note = format!("{NOT_TAKEN} {}", failure.0);
            return;
        }
    };
    let all = if for_changes { risks::pending(context, &machine) } else { Vec::new() };
    let due: Vec<&Pending> =
        all.iter().filter(|pending| !record.covered.contains(&pending.signature)).collect();
    if due.is_empty() && kept == 0 {
        return;
    }
    let signatures: Vec<String> = all.iter().map(|pending| pending.signature.clone()).collect();
    if check_snapshots(&machine).is_err() {
        let _ = write_log(context, &format!("auto snapshot: {NO_SNAPSHOTS}"));
        task.auto.covers = signatures;
        if !due.is_empty() {
            task.auto.note = format!("{NOT_TAKEN} {NO_SNAPSHOTS} {NO_WAY_BACK}");
        }
        return;
    }
    if record.pending {
        // The start before this one has not finished. The snapshot behind it is the last disk that
        // worked, and one taken now would be of what that start left.
        task.auto.covers = signatures;
        return;
    }
    if record.back_to.is_some() {
        if still_back(context, &machine, &record) {
            // The disk is the snapshot it went back to, which is the way back to it already. One
            // taken now would only be its double, and would replace the automatic one there is.
            record.pending = true;
            match record::write(context, &machine, &record) {
                Ok(()) => task.auto.covers = signatures,
                Err(failure) => {
                    let _ = write_log(
                        context,
                        &format!("auto snapshot: could not write its record: {}", failure.0),
                    );
                    add_note(&mut task.auto.note, &format!("{NOT_OFFERED} {}", failure.0));
                }
            }
            return;
        }
        record.back_to = None;
    }
    // Told once in the settings, and a start does not nag about it.
    if never_holds(&machine) {
        let _ = write_log(context, &format!("auto snapshot: {NO_SNAPSHOTS}"));
        task.auto.covers = signatures;
        return;
    }
    task.step(STEP);
    let name = name_for(&due);
    match make_snapshot(task, &name, true) {
        Ok(tag) => {
            let old = std::mem::take(&mut record.tag);
            record = record::Record { tag, name, pending: true, covered: record.covered, back_to: None };
            // The one before it goes only once this one is known, and offered if the start fails.
            if let Err(failure) = record::write(context, &machine, &record) {
                let _ = write_log(
                    context,
                    &format!(
                        "auto snapshot: could not write its record, which still has {old}: {}",
                        failure.0
                    ),
                );
                add_note(&mut task.auto.note, &format!("{NOT_OFFERED} {}", failure.0));
                return;
            }
            let _ = keep_newest(task.context, &task.machine, &record.tag, kept.max(1));
            task.auto.covers = signatures;
        }
        Err(failure) => {
            let _ = write_log(context, &format!("auto snapshot: not taken: {}", failure.0));
            task.auto.note = format!("{NOT_TAKEN} {}", failure.0);
        }
    }
}

/// Why a start failed, with the word that nothing stands behind it, for a machine whose user is counting on
/// a snapshot that could not be taken.
pub fn failed_with_no_way_back(task: &Task, failure: Failure) -> Failure {
    if task.auto.note.is_empty() {
        return failure;
    }
    Failure(format!("{} {}", failure.0, task.auto.note))
}

/// Whether the disk is still as going back left it, and the snapshot it went back to is still there.
fn still_back(context: &Context, machine: &Machine, record: &record::Record) -> bool {
    let Some(back) = &record.back_to else { return false };
    record::disk_written(machine) == Some(back.written)
        && list_snapshots(context, machine).iter().any(|snapshot| snapshot.tag == back.tag)
}

/// Deletes the automatic snapshots but the newest `count`, of which `new` is one whatever the disk
/// says of its date, and never any other. The first failure stops it.
fn keep_newest(context: &Context, machine: &Machine, new: &str, count: u32) -> Result<()> {
    // Oldest first, as the list is.
    let mut older: Vec<String> = read_snapshots(context, machine)?
        .into_iter()
        .filter(|snapshot| snapshot.automatic && snapshot.tag != new)
        .map(|snapshot| snapshot.tag)
        .collect();
    let stay = (count as usize).saturating_sub(1);
    older.truncate(older.len().saturating_sub(stay));
    for tag in older {
        delete_tag(context, machine, &tag).inspect_err(|failure| {
            // One more stays until the next replacement clears it.
            let _ = write_log(context, &format!("auto snapshot: the old one stays: {}", failure.0));
        })?;
    }
    Ok(())
}

/// Deletes these snapshots, each of which was looked at and is an automatic one.
pub(crate) fn delete_these(context: &Context, machine: &Machine, tags: &[String]) -> Result<()> {
    tags.iter().try_for_each(|tag| delete_tag(context, machine, tag))
}

/// The start finished, so the disk has been lived on: there is nothing to go back to for it, and the
/// changes it met are met. That holds whatever the start had due, as the change that failed a start
/// can be gone by the next one, and a user can have turned the switch off between.
pub(crate) fn start_succeeded(task: &Task) -> Result<()> {
    // A start from a drive or of a throwaway says nothing of the image's disk, whose record waits for its
    // own start.
    if task.auto.left_out || !can_take(&task.machine) {
        return Ok(());
    }
    let mut record = record::read_known(task.context, &task.machine)?;
    if !record.pending && task.auto.covers.is_empty() && record.back_to.is_none() {
        return Ok(());
    }
    record.pending = false;
    record.back_to = None;
    for signature in &task.auto.covers {
        if !record.covered.contains(signature) {
            record.covered.push(signature.clone());
        }
    }
    record::write(task.context, &task.machine, &record).inspect_err(|failure| {
        let _ = write_log(task.context, &format!("auto snapshot: could not write its record: {}", failure.0));
    })
}

/// What a failed start can offer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestorePoint {
    pub tag: String,
    pub name: String,
    /// Guesthouse took it before the start. Otherwise it's the snapshot the user went back to, which
    /// the start began from.
    pub automatic: bool,
}

/// The snapshot to offer a machine that is off after a start that did not succeed.
pub fn restore_point(context: &Context, machine: &Machine) -> Option<RestorePoint> {
    if !can_take(machine) || check_snapshots(machine).is_err() {
        return None;
    }
    let record = record::read(context, machine);
    if !record.pending {
        return None;
    }
    match record.back_to {
        Some(back) => Some(RestorePoint { tag: back.tag, name: back.name, automatic: false }),
        // A snapshot from another disk of the machine's is no way back for this one. Only a raw disk says
        // at once which it has, and this is asked every second.
        None if DiskFormat::of_main(machine) == DiskFormat::Raw
            && !is_there(context, machine, &record.tag) =>
        {
            None
        }
        None if !record.tag.is_empty() => {
            Some(RestorePoint { tag: record.tag, name: record.name, automatic: true })
        }
        None => None,
    }
}

#[cfg(test)]
mod tests;
