//! How long a copy stays: the one note by which Guesthouse deletes a machine that nobody has just asked it to
//! delete. It is in the copy's folder, and says that the copy goes once it has run and stopped, or that it has
//! a lease, or both. A lease is a random word that a program which made the copy for itself has. The program
//! sets the copy's size, turns it off and removes it by that word.
//!
//! **A copy is deleted by itself only if everything of it lies in its own folder** ([`crate::one_folder`]). None
//! is made to go again that would have a disk or another file of its own elsewhere, and one that has gets
//! switched off if that is asked, stays, and whoever asked is told so ([`check_goes`]). A copy's folder leaves
//! the library in one step, and is looked at again there before anything in it goes.
//!
//! An id and a name can be another machine's by the time a program acts on them, and whoever uses this PC can
//! have made the copy one to keep. So a copy goes only while its note holds, and whatever is not known to be
//! harmless ends it:
//!
//! - **It holds for the settings it was written for**, which it knows by their file and when that was last
//!   changed ([`Stamp`]). Every save makes them another file, whoever saves them: an app from before this note,
//!   somebody by hand, or a backup that is put back. The note says nothing from then on.
//! - **Only a change that says nothing of the copy's being kept has it written anew**: what a start moves, and
//!   what whoever the copy is for sets of how it runs. Any other change takes it away before it is saved, and
//!   so does any task that isn't known to be harmless as it begins. Nothing brings it back.
//! - **It is one file**, so both ways of deleting the copy end with it in one step.
//! - **It is known by what it says.** A file of its name that says anything else is somebody's own.
//!
//! The look at the note and what is done by it are one: whoever does that has the settings held
//! from the one to the end of the other, and nobody can make the copy one to keep in between. Nor is a lease
//! said to have ended by less: the note says nothing for a moment while harmless settings are saved, so that
//! takes a second look with the settings held ([`of`]).
//!
//! It is a file and no setting, as an app from before a setting refuses a machine that has it.

use crate::actions::{CONTINUE_TASK, LEAN_TASK, PAUSE_TASK, RECIPE_TASK, SCAN_ALL_TASK};
use crate::context::Context;
use crate::disk_image::whole::sync_folder;
use crate::duplicate::DUPLICATE_TASK;
use crate::failure::{Failure, Result};
use crate::library::{delete_by_itself, put_back_undecided};
use crate::log::write_log;
use crate::machine::{MACHINE_FILE, Machine, load, valid_id};
use crate::machine_save::{Held, field_changes};
use crate::one_folder::elsewhere;
use crate::own_files::Stamp;
use crate::random::random_hex;
use crate::tasks::status;
use crate::throwaway::{has_old_mark, remove_old_mark};
use crate::which_machine::WhichMachine;
use rustix::fs::OFlags;
use serde::{Deserialize, Serialize};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

/// In the copy's folder. It goes with nothing: no copy and no export has it.
pub(crate) const LEASE_FILE: &str = "lease";
/// What it says it is, by which it is told from a file of somebody's.
const KIND: &str = "copy that goes again";
const MOST_BYTES: u64 = 4096;
/// What a task is told a lease with, as one of its words.
const TASK_WORD: &str = "lease=";
const RANDOM_BYTES: usize = 16;
/// How many digits one has that a program chose itself.
const DIGITS: std::ops::RangeInclusive<usize> = RANDOM_BYTES * 2..=64;
const PRIVATE: u32 = 0o600;

/// The tasks that say nothing of the machine's being kept: they start, use and stop it, and what they change in
/// a throwaway is gone with its run. Any other ends the note as it begins.
const HARMLESS_TASKS: [&str; 18] = [
    "start",
    "stop",
    "restart",
    "force",
    "force_restart",
    "resume",
    "clean_up",
    "after_reboot",
    "apply_display",
    "install_display",
    "dxdiag",
    "api-check",
    PAUSE_TASK,
    CONTINUE_TASK,
    RECIPE_TASK,
    LEAN_TASK,
    SCAN_ALL_TASK,
    crate::remote_access::APPLY_TASK,
];

/// The settings that a start moves by itself, as [`Machine::save_disk_place`] saves them.
const MOVED_BY_A_START: [&str; 3] = ["nvme", "virtio_disk", "virtio_net"];

/// The settings of how a machine runs and is shown, which whoever a copy is for sets without keeping it.
const HOW_IT_RUNS: [&str; 23] = [
    "cores",
    "ram_gib",
    "automatic_ram",
    "vram_gib",
    "cpu_scheduling",
    "cpu_placement",
    "vcache_pin",
    "screen",
    "refresh_hz",
    "macos_refresh_hz",
    "hdr",
    "overlay",
    "direct_frames_off",
    "bar_stays",
    "opens_fullscreen",
    "window_size_off",
    "clipboard",
    "sound",
    "microphone",
    "window_speed_off",
    "file_drop_off",
    "nvapi_wrapper_off",
    "stream_clocks_off",
];

/// Who changes a machine's settings.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum By {
    /// Whoever uses this PC, as far as is known.
    #[default]
    Somebody,
    /// The program that has the copy's lease, which was looked at with the settings held.
    Lease,
    /// A start, which moves the disk and the network card.
    Start,
}

/// How far a copy is that goes once it has run and stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Run {
    /// No start has had its VM up yet.
    Waiting,
    Started,
}

/// What a copy is deleted by.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Goes<'a> {
    /// The program that has this lease says so.
    ByLease(&'a str),
    /// It was to go once it has run and stopped.
    HasRun,
}

/// What the file says. One that says more is from a later version, and lets nothing be deleted here.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Note {
    guesthouse: String,
    /// The machine's id, as somebody can give its folder another name.
    id: String,
    /// The settings' file as it was when this was written.
    settings: Stamp,
    lease: Option<String>,
    delete_when_stopped: Option<Run>,
}

/// What a file of the note's name is.
enum Found {
    /// There is none, or it is somebody's own.
    NotOurs,
    /// Nothing if what it says is not understood here.
    Ours(Option<Note>),
}

pub(crate) fn new_lease() -> String {
    random_hex::<RANDOM_BYTES>()
}

/// Whether this can be a lease. One that a program chose is as long as one of ours at least.
pub(crate) fn is_lease(text: &str) -> bool {
    DIGITS.contains(&text.len()) && text.bytes().all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

pub(crate) fn task_word(lease: &str) -> String {
    format!("{TASK_WORD}{lease}")
}

/// The lease among a task's words, whatever is wrong with it: one that no machine has is not the same as none.
pub(crate) fn said(words: &[String]) -> Option<&str> {
    words.iter().find_map(|word| word.strip_prefix(TASK_WORD))
}

/// Whether a duplicate with these words is a program's for itself, which says nothing of what becomes of the
/// machine it copies. The first word is the copy's name, which can be anything.
fn is_a_programs_copy(words: &[String]) -> bool {
    words.get(1..).and_then(said).is_some_and(is_lease)
}

/// The file at `path`, whatever it is. A failure leaves open whether it is ours.
fn look(path: &Path) -> io::Result<Found> {
    let there = match fs::symlink_metadata(path) {
        Err(why) if why.kind() == io::ErrorKind::NotFound => return Ok(Found::NotOurs),
        there => there?,
    };
    if !there.is_file() {
        return Ok(Found::NotOurs);
    }
    let flags = OFlags::NOFOLLOW | OFlags::NONBLOCK;
    let file = match OpenOptions::new().read(true).custom_flags(flags.bits() as i32).open(path) {
        Err(why) if why.kind() == io::ErrorKind::NotFound => return Ok(Found::NotOurs),
        file => file?,
    };
    let mut text = Vec::new();
    file.take(MOST_BYTES + 1).read_to_end(&mut text)?;
    let said: Option<serde_json::Value> = serde_json::from_slice(&text).ok();
    Ok(match said.filter(|said| said.get("guesthouse").is_some_and(|kind| kind == KIND)) {
        Some(said) => Found::Ours(serde_json::from_value(said).ok()),
        None => Found::NotOurs,
    })
}

/// Notes of the copy `id` that is being made in `folder`, whose settings are written, what is to become of it.
pub(crate) fn write(folder: &Path, id: &str, lease: Option<&str>, delete_when_stopped: bool) -> Result<()> {
    let note = Note {
        guesthouse: KIND.to_owned(),
        id: id.to_owned(),
        settings: Stamp::of(&folder.join(MACHINE_FILE))?,
        lease: lease.map(str::to_owned),
        delete_when_stopped: delete_when_stopped.then_some(Run::Waiting),
    };
    let mut file =
        OpenOptions::new().write(true).create_new(true).mode(PRIVATE).open(folder.join(LEASE_FILE))?;
    Ok(file.write_all(&note.text()?)?)
}

impl Note {
    fn lets_it_go(&self, goes: Goes<'_>) -> bool {
        match goes {
            Goes::ByLease(lease) => self.lease.as_deref() == Some(lease),
            Goes::HasRun => self.delete_when_stopped == Some(Run::Started),
        }
    }

    fn text(&self) -> Result<Vec<u8>> {
        let text = serde_json::to_string(self).map_err(io::Error::from)?;
        Ok((text + "\n").into_bytes())
    }

    /// Puts it in place of the one before in one step. For whoever holds the machine's settings.
    fn replace_in(&self, folder: &Path) -> Result<()> {
        let new = folder.join(format!("{LEASE_FILE}.{}.new", random_hex::<4>()));
        let write = || -> Result<()> {
            let text = self.text()?;
            let mut file = OpenOptions::new().write(true).create_new(true).mode(PRIVATE).open(&new)?;
            file.write_all(&text)?;
            file.sync_all()?;
            Ok(fs::rename(&new, folder.join(LEASE_FILE))?)
        };
        write().inspect_err(|_| {
            let _ = fs::remove_file(&new);
        })
    }

    /// Has it hold for the settings that were just saved in `folder`, by the file they were written to. If
    /// somebody else has saved others since, it holds for none. If this fails or is cut short, nor does it.
    pub(crate) fn follow(mut self, context: &Context, folder: &Path, saved: &File) {
        let done = Stamp::of_file(saved).map_err(Failure::from).and_then(|settings| {
            self.settings = settings;
            self.replace_in(folder)
        });
        if let Err(why) = done {
            let _ = write_log(context, &format!("{} is kept from now on: {why}", self.id));
        }
    }
}

/// Whether a change says nothing of the copy's being kept. `is_for_them` if the copy is for whoever changes it.
fn is_harmless(before: &Machine, after: &Machine, by: By, is_for_them: bool) -> bool {
    field_changes(before, after).iter().all(|(field, _)| {
        by == By::Start && MOVED_BY_A_START.contains(&field.as_str())
            || is_for_them && HOW_IT_RUNS.contains(&field.as_str())
    })
}

/// The machine's note, if it holds: nothing has happened to the machine that could mean that somebody keeps it.
fn holding(context: &Context, machine: &Machine) -> Result<Option<Note>> {
    holding_at(machine, &machine.folder(context))
}

/// The same, where the machine's folder is at `at` now.
fn holding_at(machine: &Machine, at: &Path) -> Result<Option<Note>> {
    // An app from before this note makes a machine an ordinary one and leaves the file.
    if !machine.throwaway {
        return Ok(None);
    }
    let Found::Ours(Some(note)) = look(&at.join(LEASE_FILE))? else { return Ok(None) };
    let holds = note.id == machine.id && note.settings.is_same(&Stamp::of(&at.join(MACHINE_FILE))?);
    Ok(holds.then_some(note))
}

/// The lease the machine has, if it has one. For whoever does not hold its settings: a note that does not hold
/// may do so again in a moment, once whoever saves harmless settings is done.
pub(crate) fn of(context: &Context, machine: &Machine) -> Result<Option<String>> {
    let mut note = holding(context, machine)?;
    if note.is_none() && file_in(&machine.folder(context))?.is_some() {
        note = holding(context, &Held::of(context, &machine.which())?.machine)?;
    }
    Ok(note.and_then(|note| note.lease))
}

/// Whether it is a copy that goes once it has run, and has run.
pub(crate) fn has_run_and_goes(context: &Context, machine: &Machine) -> Result<bool> {
    Ok(holding(context, machine)?.is_some_and(|note| note.lets_it_go(Goes::HasRun)))
}

/// Deletes a copy by itself, if it is one that goes so.
pub(crate) fn delete(context: &Context, which: &WhichMachine, goes: Goes<'_>) -> Result<()> {
    delete_by_itself(context, which, |machine, at| check_goes(context, machine, at, goes))
}

/// Refuses a machine that doesn't go by itself, whose folder is at `at` now. For whoever holds its settings. If
/// it would, but not all of it lies in there, its lease ends with that, as asking again would change nothing.
fn check_goes(context: &Context, machine: &Machine, at: &Path, goes: Goes<'_>) -> Result<()> {
    if !holding_at(machine, at)?.is_some_and(|note| note.lets_it_go(goes)) {
        return Err(match goes {
            Goes::ByLease(_) => ended(&machine.id),
            Goes::HasRun => Failure::new("It is one to keep now."),
        });
    }
    let Some(path) = elsewhere(context, machine, at)? else { return Ok(()) };
    let stays = stays(machine, &path);
    if let Goes::ByLease(_) = goes {
        fs::remove_file(at.join(LEASE_FILE))?;
        let _ = write_log(context, &stays);
    }
    Err(Failure(stays))
}

/// What whoever asked for a copy to go is told of one that has this somewhere else than in its folder.
pub(crate) fn stays(machine: &Machine, elsewhere: &Path) -> String {
    format!(
        "{} stays, as {} is outside of its own folder or leads out of it. Guesthouse deletes a copy by itself \
         only if everything of it is in there. Delete it yourself once you don't need it.",
        machine.name,
        elsewhere.display()
    )
}

/// Notes that a copy which goes once it has run has had its VM up.
pub(crate) fn note_started(context: &Context, machine: &Machine) -> Result<()> {
    let is_waiting = |note: &Note| note.delete_when_stopped == Some(Run::Waiting);
    if !holding(context, machine)?.is_some_and(|note| is_waiting(&note)) {
        return Ok(());
    }
    // Its user can have made it one to keep since.
    let held = Held::of(context, &machine.which())?;
    let Some(note) = holding(context, &held.machine)?.filter(is_waiting) else { return Ok(()) };
    Note { delete_when_stopped: Some(Run::Started), ..note }.replace_in(&machine.folder(context))
}

/// Refuses a machine that doesn't have this lease. For whoever holds its settings.
pub(crate) fn check(context: &Context, machine: &Machine, lease: &str) -> Result<()> {
    let note = holding(context, machine)?;
    if note.is_some_and(|note| note.lets_it_go(Goes::ByLease(lease))) {
        Ok(())
    } else {
        Err(ended(&machine.id))
    }
}

/// The machine of this id if it has the lease, and none once the lease has ended or the machine has gone. If
/// that can't be told, it is a failure: whoever has the lease forgets it once it has ended.
pub(crate) fn find(context: &Context, id: &str, lease: &str) -> Result<Option<Machine>> {
    let machines = &context.paths.machines;
    if !valid_id(id) {
        return Err(Failure(format!("A lease goes with the id of the copy that has it, and {id} is no id.")));
    }
    // One that can't be read, as when its drive is not there, says nothing of the machines in it.
    fs::read_dir(machines).map_err(|why| Failure(format!("Could not read {}: {why}", machines.display())))?;
    let file = machines.join(id).join(MACHINE_FILE);
    if !file.try_exists()? {
        // It has not gone before that is decided.
        put_back_undecided(context)?;
        if !file.try_exists()? {
            return Ok(None);
        }
    }
    let machine = load(context, id)?;
    Ok((of(context, &machine)?.as_deref() == Some(lease)).then_some(machine))
}

pub(crate) fn ended(id: &str) -> Failure {
    Failure(format!(
        "{id} does not have that lease any more, so it is left alone. Its user has it to keep, or it is gone."
    ))
}

/// Has a machine with this lease for whoever is to turn it off, until this is dropped. Nobody can make it one
/// to keep, or start it, meanwhile.
pub(crate) fn hold<'a>(context: &'a Context, which: &WhichMachine, lease: &str) -> Result<Held<'a>> {
    let held = Held::of(context, which)?;
    check(context, &held.machine, lease)?;
    Ok(held)
}

/// The machine that a task which begins is for. By now the task's record says that it is at work, and whoever
/// deletes the machine looks for that with the settings held. So once this had them too, either that is done,
/// or it waits for this task. Force Off waits for nobody. One that is to turn a copy off by its lease has the
/// settings until all is done.
pub(crate) fn for_task<'a>(
    context: &'a Context,
    id: &str,
    action: &str,
    words: &[String],
) -> Result<(Machine, Option<Held<'a>>)> {
    let which = WhichMachine { id: id.to_owned(), folder: None };
    if action != "force" {
        return Ok((Held::of(context, &which)?.release(), None));
    }
    let held = said(words).map(|lease| hold(context, &which, lease)).transpose()?;
    Ok((load(context, id)?, held))
}

/// Whether a task is at work on the machine that no program may cut short: it is about to end its lease or has,
/// or it is another program's copy of it.
pub(crate) fn is_ending(context: &Context, machine: &Machine) -> bool {
    let found = status(context, machine);
    found.busy && !HARMLESS_TASKS.contains(&found.action.as_str())
}

/// The note in this folder, for whoever copies what is in there or takes it away, if it is ours.
pub(crate) fn file_in(folder: &Path) -> io::Result<Option<PathBuf>> {
    let path = folder.join(LEASE_FILE);
    Ok(matches!(look(&path)?, Found::Ours(_)).then_some(path))
}

/// Has this machine be one to keep, as its user does something with it that is no change of its settings. Says
/// whether it was to go until now.
pub(crate) fn end(context: &Context, machine: &Machine) -> Result<bool> {
    let folder = machine.folder(context);
    let has_any = || -> Result<bool> { Ok(file_in(&folder)?.is_some() || has_old_mark(&folder)?) };
    // No machine gets one later.
    if !machine.throwaway || !has_any()? {
        return Ok(false);
    }
    let _held = Held::of(context, &machine.which())?;
    if !has_any()? {
        return Ok(false);
    }
    let end = || -> io::Result<()> {
        if let Some(note) = file_in(&folder)? {
            fs::remove_file(note)?;
            // On the drive before anybody is told, where the drive can do that.
            let _ = sync_folder(&folder);
        }
        crate::cut::point();
        remove_old_mark(&folder)
    };
    end().map(|()| true).map_err(|why| {
        Failure(format!(
            "Nothing was done, as this copy could still be deleted by itself: the note that says so could not \
             be taken away: {why}"
        ))
    })
}

/// The same for a choice about the machine that is kept beside its settings. It says nothing of a copy that its
/// user has made to go again, only of one that a program has made.
pub(crate) fn end_for_choice(context: &Context, machine: &Machine) -> Result<()> {
    if of(context, machine)?.is_some() { end(context, machine).map(drop) } else { Ok(()) }
}

/// The same as one of its tasks begins, unless that is a harmless one.
pub(crate) fn end_for_task(
    context: &Context,
    machine: &Machine,
    action: &str,
    words: &[String],
) -> Result<()> {
    let harmless = HARMLESS_TASKS.contains(&action) || action == DUPLICATE_TASK && is_a_programs_copy(words);
    if harmless { Ok(()) } else { end(context, machine).map(drop) }
}

/// The same before changed settings are saved, for whoever holds them. Gives the note if it is to hold for the
/// new ones too, once they are saved ([`Note::follow`]).
pub(crate) fn before_save(
    context: &Context,
    before: &Machine,
    after: &Machine,
    by: By,
) -> Result<Option<Note>> {
    if !before.throwaway && !after.throwaway {
        return Ok(None);
    }
    // One that can't be read now holds for no settings but those that are about to go.
    let note = holding(context, before).unwrap_or(None);
    // Whoever asked for a copy to go once it has stopped is its user, and still wants that.
    let is_for_them = by == By::Lease || note.as_ref().is_none_or(|note| note.lease.is_none());
    if is_harmless(before, after, by, is_for_them) {
        return Ok(note);
    }
    let folder = after.folder(context);
    if let Ok(Some(note)) = file_in(&folder) {
        let _ = fs::remove_file(note);
    }
    crate::cut::point();
    remove_old_mark(&folder).map_err(|why| {
        Failure(format!("Nothing was changed, as this copy could still be deleted by itself: {why}"))
    })?;
    Ok(None)
}

#[cfg(test)]
#[path = "lease_tests.rs"]
mod tests;
