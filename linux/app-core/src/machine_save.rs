//! Saving a machine's settings: what an app's copy changed goes onto the file as it is now, so a change made
//! meanwhile by the command line or a task stays.
//!
//! Every save has the lock on the settings' file, and whoever has to know that nothing changes between a look
//! and what is done by it holds it from the one to the other ([`Held`]). So a copy that goes by itself
//! ([`crate::lease`]) is never deleted as somebody makes it one to keep. A task reads the settings with the
//! lock too, once its record says that it is at work, so no machine that is starting is deleted either.
//!
//! The lock is on the file itself, which every process that can change it has. A save puts a new file in its
//! place, so one that got the lock on a file that has gone since looks again. An app from before this takes
//! none, which is why a copy's folder is looked at once more when it has left the library.

use crate::context::Context;
use crate::disk_image::hold::has_no_locks;
use crate::failure::{Failure, Result};
use crate::lease::{self, By};
use crate::machine::{Kind, MACHINE_FILE, Machine, SettingsChanges, load};
use crate::own_files;
use crate::settings::write_json;
use crate::which_machine::WhichMachine;
use std::fs::{self, File, TryLockError};
use std::io::{ErrorKind, Write};
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::time::{Duration, Instant};

/// Whoever holds the settings looks at a few files, or waits for a VM that is turned off. This is for one that
/// hangs.
const LOCK_WAIT: Duration = Duration::from_secs(if cfg!(test) { 2 } else { 20 });
const LOCK_POLL: Duration = Duration::from_millis(5);
/// The settings that are to take the old ones' place, by the name every version gives them.
const NEW_FILE: &str = "machine.json.new";

/// Every field changed from `before` to `after`.
pub(crate) fn field_changes(before: &Machine, after: &Machine) -> SettingsChanges {
    let as_map = |machine: &Machine| match serde_json::to_value(machine) {
        Ok(serde_json::Value::Object(map)) => map,
        _ => serde_json::Map::new(),
    };
    let (before, after) = (as_map(before), as_map(after));
    let mut changes: SettingsChanges = after
        .iter()
        .filter(|(key, value)| before.get(*key) != Some(*value))
        .map(|(key, value)| (key.clone(), Some(value.clone())))
        .collect();
    changes.extend(before.keys().filter(|key| !after.contains_key(*key)).map(|key| (key.clone(), None)));
    changes
}

/// For as long as it lives nobody else changes the settings it is on.
pub(crate) struct Lock(File);

impl Drop for Lock {
    /// A program that is just being started has a copy of every descriptor until it runs.
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

/// The lock on the settings' file at `path`. `None` if there is no file yet, or on a drive that has no locks,
/// where they are changed without one.
fn lock(path: &Path) -> Result<Option<Lock>> {
    let end = Instant::now() + LOCK_WAIT;
    let failed = |why: &dyn std::fmt::Display| {
        Failure(format!("{} can't be locked, so nothing was changed: {why}.", path.display()))
    };
    loop {
        // To write too, as a drive of another PC may want for a lock that keeps others out.
        let opened = match File::options().read(true).write(true).open(path) {
            Err(why) if why.kind() == ErrorKind::PermissionDenied => File::open(path),
            opened => opened,
        };
        let file = match opened {
            Err(why) if why.kind() == ErrorKind::NotFound => return Ok(None),
            opened => opened.map_err(|why| failed(&why))?,
        };
        match file.try_lock() {
            Ok(()) => {
                let lock = Lock(file);
                let held = lock.0.metadata().map_err(|why| failed(&why))?;
                let is_it = |there: fs::Metadata| (there.dev(), there.ino()) == (held.dev(), held.ino());
                if fs::metadata(path).is_ok_and(is_it) {
                    return Ok(Some(lock));
                }
            }
            Err(TryLockError::WouldBlock) if Instant::now() < end => std::thread::sleep(LOCK_POLL),
            Err(TryLockError::WouldBlock) => return Err(failed(&"another program holds it")),
            Err(TryLockError::Error(why)) if has_no_locks(&why) => return Ok(None),
            Err(TryLockError::Error(why)) => return Err(failed(&why)),
        }
    }
}

/// The lock on the settings of the machine `which` is of, for whoever takes all of it away.
pub(crate) fn lock_known(context: &Context, which: &WhichMachine) -> Result<Option<Lock>> {
    let lock = lock(&context.paths.machines.join(&which.id).join(MACHINE_FILE))?;
    which.check(context)?;
    Ok(lock)
}

/// Whether somebody holds the settings in this folder right now.
pub(crate) fn is_held(folder: &Path) -> bool {
    let file = File::open(folder.join(MACHINE_FILE));
    file.is_ok_and(|file| matches!(file.try_lock_shared(), Err(TryLockError::WouldBlock)))
}

/// A machine's settings as their file has them, which nobody else can change for as long as this lives. Only
/// one may live in a thread at a time, and none may save the machine another way meanwhile.
pub(crate) struct Held<'a> {
    context: &'a Context,
    /// The lock on the file that was read, and on the one that took its place at a save, which was locked
    /// before it did: what is done after that has nobody between either.
    lock: (Option<Lock>, Option<Lock>),
    read: Machine,
    /// What [`Held::save`] writes.
    pub(crate) machine: Machine,
    /// Who changes it, which decides whether a copy still goes by itself after that ([`crate::lease`]).
    pub(crate) by: By,
}

impl<'a> Held<'a> {
    pub(crate) fn of(context: &'a Context, which: &WhichMachine) -> Result<Self> {
        Self::of_any(context, which, true)
    }

    /// The same for whoever has reserved the machine, which nobody else gets then.
    pub(crate) fn of_reserved(context: &'a Context, reserved: &crate::reserved::Reserved) -> Result<Self> {
        Self::of_any(context, &reserved.which, false)
    }

    fn of_any(context: &'a Context, which: &WhichMachine, unreserved: bool) -> Result<Self> {
        let lock = lock_known(context, which)?;
        if unreserved {
            crate::reserved::check(&which.id, &context.paths.machines.join(&which.id))?;
        }
        let read = load(context, &which.id)?;
        Ok(Self { context, lock: (lock, None), machine: read.clone(), read, by: By::default() })
    }

    pub(crate) fn save(&mut self) -> Result<()> {
        self.lock.1 = put(self.context, Some(&self.read), &self.machine, self.by, self.lock.0.is_some())?;
        Ok(())
    }

    /// The same for a change of the disks themselves: the new file and the folder are on the drive before
    /// it returns.
    pub(crate) fn save_disks(&mut self) -> Result<()> {
        let (context, machine) = (self.context, &self.machine);
        machine.check_to_save(context)?;
        let _ = lease::before_save(context, &self.read, machine, By::Somebody)?;
        let text = serde_json::to_string_pretty(machine).map_err(|error| Failure(error.to_string()))?;
        let mut next = None;
        own_files::replace(context, machine, &machine.folder(context).join(MACHINE_FILE), |new| {
            let mut file = File::create(new)?;
            crate::cut::io()?;
            file.write_all((text + "\n").as_bytes())?;
            crate::cut::io()?;
            file.sync_all()?;
            if self.lock.0.is_some() {
                let locked = File::options().read(true).write(true).open(new)?;
                locked.try_lock().map_err(std::io::Error::from)?;
                next = Some(Lock(locked));
            }
            Ok(())
        })?;
        self.lock.1 = next;
        Ok(())
    }

    /// Lets others change the settings again, and gives the machine as it was read or saved.
    pub(crate) fn release(self) -> Machine {
        drop(self.lock);
        if self.machine.cpu_placement != self.read.cpu_placement {
            crate::cpu_placement::start(self.context, &self.machine);
        }
        self.machine
    }
}

/// Puts `after` in the place of the settings `before`, for whoever has the lock on them. Gives the lock on the
/// new file, which nobody else knew before it had its place.
fn put(
    context: &Context,
    before: Option<&Machine>,
    after: &Machine,
    by: By,
    is_locked: bool,
) -> Result<Option<Lock>> {
    after.check_to_save(context)?;
    let folder = after.folder(context);
    let Some(before) = before else {
        write_json(&folder.join(MACHINE_FILE), after)?;
        return Ok(None);
    };
    let note = lease::before_save(context, before, after, by)?;
    let text = serde_json::to_string_pretty(after).map_err(|error| Failure(error.to_string()))?;
    let new = folder.join(NEW_FILE);
    let mut file = File::options().read(true).write(true).create(true).truncate(true).open(&new)?;
    file.write_all((text + "\n").as_bytes())?;
    let written = file.metadata()?.modified()?;
    if is_locked {
        file.try_lock().map_err(std::io::Error::from)?;
    }
    let lock = Lock(file);
    fs::rename(&new, folder.join(MACHINE_FILE))?;
    crate::cut::point();
    // An app that takes no lock can have written its own settings to the same file, which end the note.
    if let Some(note) = note
        && lock.0.metadata()?.modified()? == written
    {
        note.follow(context, &folder, &lock.0);
    }
    Ok(is_locked.then_some(lock))
}

/// Changes the settings of the machine `which` is of: `change` gets them as their file has them, looks at all
/// it depends on there, and changes them. If it refuses, nothing is saved. Gives the machine as it was saved.
pub fn change_saved(
    context: &Context,
    which: &WhichMachine,
    change: impl FnOnce(&mut Machine) -> Result<()>,
) -> Result<Machine> {
    let mut held = Held::of(context, which)?;
    change(&mut held.machine)?;
    held.save()?;
    Ok(held.release())
}

impl Machine {
    /// Replaces the file in one step, so a crash can't leave half of it. Which controller the disk is
    /// on is kept as the file has it: only a start moves the disk, with [`Machine::save_disk_place`],
    /// and the app holds its own copy of each machine from when it opened, which a setting changed
    /// there saves.
    pub fn save(&self, context: &Context) -> Result<()> {
        self.save_locked(context, By::Somebody, |saving| {
            if let Some(nvme) = self.saved_switch(context, "nvme") {
                saving.nvme = nvme;
            }
            if let Some(virtio_disk) = self.saved_switch(context, "virtio_disk") {
                saving.virtio_disk = virtio_disk;
            }
            // A Windows machine's network card is moved by a start too, as Windows has the driver.
            if self.kind == Kind::Windows
                && let Some(virtio_net) = self.saved_switch(context, "virtio_net")
            {
                saving.virtio_net = virtio_net;
            }
        })
    }

    /// [`change_saved`] for the machine this is a copy of. The copy is the machine as it was saved then, and
    /// stays as it was if nothing was.
    pub fn change(
        &mut self,
        context: &Context,
        change: impl FnOnce(&mut Machine) -> Result<()>,
    ) -> Result<()> {
        *self = change_saved(context, &self.which(), change)?;
        Ok(())
    }

    /// Saves which disk controller and network card this copy has, and nothing else of it. Only the task
    /// that has the machine's slot moves them.
    pub fn save_disk_place(&self, context: &Context) -> Result<()> {
        let mut held = Held::of(context, &self.which())?;
        (held.machine.nvme, held.machine.virtio_disk) = (self.nvme, self.virtio_disk);
        if held.machine.kind == Kind::Windows {
            held.machine.virtio_net = self.virtio_net;
        }
        held.by = By::Start;
        held.save()?;
        held.release();
        Ok(())
    }

    fn save_locked(&self, context: &Context, by: By, keep: impl FnOnce(&mut Machine)) -> Result<()> {
        let lock = lock(&self.folder(context).join(MACHINE_FILE))?;
        self.check_is_there(context)?;
        crate::reserved::check(&self.id, &self.folder(context))?;
        let mut saving = self.clone();
        keep(&mut saving);
        // Settings that can't be read are only replaced. A copy's note doesn't hold for the new ones.
        let before = load(context, &self.id).ok();
        put(context, before.as_ref(), &saving, by, lock.is_some()).map(drop)
    }

    /// Refuses a copy of a machine that was read and has gone since, or that another has the id of: a save would
    /// make a machine of its settings alone.
    fn check_is_there(&self, context: &Context) -> Result<()> {
        let which = self.which();
        which.check(context)?;
        if which.folder.is_some() && !which.is_there(context) {
            return Err(Failure(format!("{} has gone, so nothing was saved.", self.id)));
        }
        Ok(())
    }

    /// Whether the saved file has the switch `name` on, or nothing if there's no file to say.
    fn saved_switch(&self, context: &Context, name: &str) -> Option<bool> {
        let text = fs::read_to_string(self.folder(context).join(MACHINE_FILE)).ok()?;
        let saved: serde_json::Value = serde_json::from_str(&text).ok()?;
        Some(saved.get(name).and_then(serde_json::Value::as_bool).unwrap_or(false))
    }

    pub(crate) fn check_to_save(&self, context: &Context) -> Result<()> {
        let found = self.problems(crate::settings::max_vram_gib_for(context, self)).into_iter().next();
        found.map_or(Ok(()), |problem| Err(Failure(problem)))
    }

    /// As an app from before the lock saves it.
    #[cfg(test)]
    pub(crate) fn save_whole(&self, context: &Context) -> Result<()> {
        write_json(&self.folder(context).join(MACHINE_FILE), self)
    }

    /// `saved`, which is the machine as its file has it now, with what changed from `known` to this
    /// copy. `known` is the file as this copy was last read from it or saved to it, so a field this copy
    /// didn't change takes whatever the command line or a task has saved since.
    pub fn caught_up(&self, known: &Machine, saved: &Machine) -> Result<Machine> {
        saved.with_changes(&field_changes(known, self))
    }

    /// Saves only what changed from `known` to this copy, onto the machine as its file has it now, and
    /// returns the machine as it was saved. See [`Machine::caught_up`].
    pub fn save_changes(&self, context: &Context, known: &Machine) -> Result<Machine> {
        let saved = load(context, &self.id)?;
        let changed = self.caught_up(known, &saved)?;
        changed.save(context)?;
        if changed.cpu_placement != saved.cpu_placement {
            crate::cpu_placement::start(context, &changed);
        }
        load(context, &self.id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{Scratch, scratch_context};
    use std::thread;

    fn lab(context: &Context) -> Machine {
        let machine = Machine { kind: Kind::Plain, cores: 1, ..Machine::new("lab", "Lab", "/d", "/v") };
        machine.save(context).unwrap();
        load(context, "lab").unwrap()
    }

    #[test]
    fn settings_changed_at_the_same_time_are_all_saved() {
        const ROUNDS: u32 = 40;
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let lab = lab(&context).which();
        let change = |set: fn(&mut Machine)| {
            let (context, lab) = (&context, &lab);
            move || {
                for _ in 0..ROUNDS {
                    let set = |machine: &mut Machine| {
                        set(machine);
                        Ok(())
                    };
                    change_saved(context, lab, set).unwrap();
                }
            }
        };
        thread::scope(|scope| {
            // Two of them the same one, which counts on what the other has saved.
            scope.spawn(change(|machine| machine.cores += 1));
            scope.spawn(change(|machine| machine.cores += 1));
            scope.spawn(change(|machine| machine.name.push('b')));
        });
        let file = load(&context, "lab").unwrap();
        assert_eq!((file.cores, file.name.len()), (1 + 2 * ROUNDS, 3 + ROUNDS as usize));
        assert_eq!(crate::machine::sorted_names(&file.folder(&context)), [MACHINE_FILE]);
    }

    /// Between the save and what is done after it as well.
    #[test]
    fn a_save_waits_for_whoever_holds_the_settings() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let lab = lab(&context);
        let mut held = Held::of(&context, &lab.which()).unwrap();
        assert!(is_held(&lab.folder(&context)));
        held.machine.name = "Renamed".into();
        thread::scope(|scope| {
            let later = scope.spawn(|| lab.save(&context));
            thread::sleep(Duration::from_millis(100));
            held.save().unwrap();
            thread::sleep(Duration::from_millis(100));
            assert!(!later.is_finished(), "it wrote while another held the settings");
            held.release();
            later.join().unwrap().unwrap();
        });
        assert_eq!(load(&context, "lab").unwrap().name, "Lab");
        assert!(!is_held(&lab.folder(&context)));
    }

    #[test]
    fn a_copy_of_a_machine_that_has_gone_makes_no_machine_of_its_settings() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let known = lab(&context);
        fs::rename(known.folder(&context), scratch.path("gone")).unwrap();
        assert!(known.save(&context).unwrap_err().0.contains("has gone"));
        assert!(!known.folder(&context).exists());
        lab(&context);
        assert!(known.save(&context).unwrap_err().0.contains("another machine"));
        assert!(change_saved(&context, &known.which(), |_| Ok(())).is_err());
    }
}
