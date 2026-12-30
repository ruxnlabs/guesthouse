//! A machine that somebody is at something long with which is no task: removing it. Its settings are only held
//! for a moment at the beginning and at the end, and in between nobody else may start, change or remove it.
//! A task says the same by its record, which whoever reserves a machine looks for first.
//!
//! It is a lock on a file in the machine's folder, which ends with the process however that ends, and is taken
//! and looked for with the settings held ([`crate::machine_save::Held`]). What a crash leaves of it is an empty
//! file that nobody has locked, and says nothing.

use crate::context::Context;
use crate::disk_image::hold::has_no_locks;
use crate::failure::{Failure, Result};
use crate::machine_save::Held;
use crate::which_machine::WhichMachine;
use std::fs::{self, File, TryLockError};
use std::io::ErrorKind;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

/// It goes with nothing: no copy and no export has it.
pub(crate) const LOCK_FILE: &str = "removing.lock";

#[derive(Debug)]
pub(crate) struct Reserved {
    pub(crate) which: WhichMachine,
    path: PathBuf,
    file: File,
}

impl Reserved {
    /// Reserves the machine whose settings are held, which nobody else has reserved then. On a drive that has no
    /// locks nobody hears of it.
    pub(crate) fn new(context: &Context, held: &Held<'_>) -> Result<Self> {
        let which = held.machine.which();
        let path = held.machine.folder(context).join(LOCK_FILE);
        let file = File::options().write(true).create(true).truncate(false).open(&path)?;
        match file.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => return Err(at_work(&which.id)),
            Err(TryLockError::Error(why)) if has_no_locks(&why) => {}
            Err(TryLockError::Error(why)) => return Err(why.into()),
        }
        Ok(Self { which, path, file })
    }

    /// Takes its file out of the machine's folder, which is to go. Whoever wants the machine waits for the
    /// settings by then.
    pub(crate) fn take_away(&self) {
        // Once the machine is gone, the next one of its name can have one of its own there.
        let is_it = |there: fs::Metadata| {
            self.file.metadata().is_ok_and(|own| (own.dev(), own.ino()) == (there.dev(), there.ino()))
        };
        if fs::metadata(&self.path).is_ok_and(is_it) {
            let _ = fs::remove_file(&self.path);
        }
    }
}

impl Drop for Reserved {
    /// A program that is just being started has a copy of every descriptor until it runs.
    fn drop(&mut self) {
        self.take_away();
        let _ = self.file.unlock();
    }
}

fn at_work(id: &str) -> Failure {
    Failure(format!("{id} is being removed right now, so nothing was done with it."))
}

/// Refuses if somebody has reserved the machine in this folder. For whoever holds its settings.
pub(crate) fn check(id: &str, folder: &Path) -> Result<()> {
    let file = match File::open(folder.join(LOCK_FILE)) {
        Err(why) if why.kind() == ErrorKind::NotFound => return Ok(()),
        file => file?,
    };
    match file.try_lock_shared() {
        Ok(()) => Ok(file.unlock()?),
        Err(TryLockError::WouldBlock) => Err(at_work(id)),
        Err(TryLockError::Error(why)) if has_no_locks(&why) => Ok(()),
        Err(TryLockError::Error(why)) => Err(why.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::machine::{Kind, Machine, load};
    use crate::machine_save::change_saved;
    use crate::testing::{Scratch, scratch_context};

    #[test]
    fn a_reserved_machine_is_changed_and_started_by_nobody_but_who_has_it() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        Machine { kind: Kind::Plain, ..Machine::new("lab", "Lab", "/d", "/v") }.save(&context).unwrap();
        let lab = load(&context, "lab").unwrap();
        let held = Held::of(&context, &lab.which()).unwrap();
        let reserved = Reserved::new(&context, &held).unwrap();
        assert!(Reserved::new(&context, &held).is_err(), "nor reserved again");
        drop(held);
        let change = || change_saved(&context, &lab.which(), |_| Ok(()));
        assert!(change().unwrap_err().0.contains("being removed"));
        let host = crate::vm_host::stand_in::RecordingHost::default();
        let refused = crate::actions::run_task(&context, &host, "start", "lab", &[]).unwrap_err();
        assert!(refused.0.contains("being removed"), "{refused}");
        drop(Held::of_reserved(&context, &reserved).unwrap());
        drop(reserved);
        change().unwrap();
        assert_eq!(crate::machine::sorted_names(&lab.folder(&context)), ["machine.json"]);
        // What a crash leaves.
        fs::write(lab.folder(&context).join(LOCK_FILE), "").unwrap();
        change().unwrap();
    }
}
