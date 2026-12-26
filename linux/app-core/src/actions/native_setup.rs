//! A failed direct install returns to the new, empty machine. Settings (including a password
//! chosen at creation) and the original ISO must still be there for a retry.

use super::{ANSWER_FILES, KEY_POLL, Task, answer_disc_path, forget_previous_windows, make_disk, steps};
use crate::context::Context;
use crate::disk_image::hold::hold;
use crate::disk_image::whole::{is_plain_file, put_in_new_place};
use crate::failure::{Failure, Result};
use crate::machine::{Kind, Machine, load};
use crate::machine_save::Held;
use crate::native_limits::QEMU_SETUP;
use crate::own_files::{self, FileId};
use crate::vmm_backend::VmmBackend;
use std::fs;
use std::io::{self, ErrorKind};
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::Path;
use std::time::{Duration, SystemTime};

const NO_GROWTH_MINUTES: u64 = 30;
const UPDATE_LIMIT: Duration = Duration::from_secs(30 * 60);

/// A sparse raw disk already has its full length. Writes to its allocated sectors can be
/// useful work, but logging alone can keep changing the timestamp at a stalled prompt.
pub(super) struct DiskWatch {
    previous: Option<(u64, i64, i64)>,
    wrote_at: Duration,
    /// Only a disk that started out sparse can be expected to grow.
    grew_at: Option<Duration>,
}

impl DiskWatch {
    pub(super) fn new(now: Duration) -> Self {
        Self { previous: None, wrote_at: now, grew_at: None }
    }

    fn observe(&mut self, now: Duration, machine: &Machine) {
        let Ok(file) = fs::metadata(&machine.disk) else { return };
        let blocks = file.blocks();
        // TRIM frees blocks. Allocating them again is progress too.
        let growth = match self.previous {
            None => blocks.saturating_mul(512) < file.len(),
            Some((last, ..)) => self.grew_at.is_some() && blocks > last,
        };
        if growth {
            self.grew_at = Some(now);
        }
        let activity = (blocks, file.mtime(), file.mtime_nsec());
        if self.previous != Some(activity) {
            self.previous = Some(activity);
            self.wrote_at = now;
        }
    }

    pub(super) fn stuck(&mut self, now: Duration, machine: &Machine) -> Option<String> {
        self.observe(now, machine);
        if now.saturating_sub(self.wrote_at) > Duration::from_secs(steps::INSTALL_QUIET_MINUTES * 60) {
            return Some(format!(
                "Windows Setup has not written to the disk for {} minutes.",
                steps::INSTALL_QUIET_MINUTES
            ));
        }
        (now.saturating_sub(self.grew_at?) > Duration::from_secs(NO_GROWTH_MINUTES * 60)).then(|| {
            format!("Windows Setup has used no more space on the disk for {NO_GROWTH_MINUTES} minutes.")
        })
    }
}

/// Windows Update can keep writing for several minutes after a successful Setup. Give it
/// the usual shutdown wait from its last write, with a bound even if it writes forever.
pub(super) fn wait_for_shutdown(task: &Task) -> Result<()> {
    let start = task.now();
    let usual = Duration::from_secs(steps::INSTALL_STOP_SECONDS);
    let mut disk = DiskWatch::new(start);
    let mut extended = false;
    while task.pid().is_some() {
        let now = task.now();
        disk.observe(now, &task.machine);
        if now >= start + UPDATE_LIMIT || now >= disk.wrote_at + usual {
            return Err(Failure::new(crate::stopped::SETUP_STILL_RUNNING));
        }
        if !extended && now >= start + usual {
            extended = true;
            task.step("Waiting for Windows to finish shutting down");
        }
        task.sleep(if extended { steps::SETUP_POLL } else { KEY_POLL });
    }
    crate::stopped::check_install_end(task.context, task.context.slot.number(), Some(&task.machine))
}

// A task killed by Force Off never gets to run failed(). The note names no paths and
// contains no credentials, only the identities of the files this install made.
const NOTE: &str = "windows-setup.json";
type Created = Vec<(FileId, SystemTime)>;

fn if_present(result: io::Result<()>) -> io::Result<()> {
    match result {
        Err(why) if why.kind() == ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

fn clear(context: &Context, machine: &Machine) -> Result<()> {
    let folder = machine.folder(context);
    let note = folder.join(NOTE);
    // A damaged note proves nothing about the credentials. Keep them, but the
    // answer disc and its private staging folder still belong to Setup.
    let created: Created =
        fs::read(&note).ok().and_then(|bytes| serde_json::from_slice(&bytes).ok()).unwrap_or_default();
    if_present(fs::remove_file(answer_disc_path(context, machine)))?;
    if_present(fs::remove_dir_all(folder.join(ANSWER_FILES)))?;
    for path in [machine.token_file(context), machine.password_file(context)] {
        if is_plain_file(&path)
            && let Ok(modified) = fs::metadata(&path)?.modified()
            && created.iter().any(|(id, at)| *at == modified && id.is_unchanged_at(&path))
        {
            fs::remove_file(path)?;
        }
    }
    if_present(fs::remove_file(note))?;
    Ok(())
}

/// A status request can race both the task making the disc and one which just
/// finished. Recheck the saved machine under the same lock as the installer.
pub(crate) fn clear_interrupted_setup(context: &Context, machine: &Machine) -> Result<()> {
    if !machine.installing
        || !machine.netvsp
        || machine.vmm_backend != VmmBackend::Native
        || machine.kind != Kind::Windows
        || machine.starts_from_drive()
        || !is_plain_file(&machine.folder(context).join(NOTE))
    {
        return Ok(());
    }
    let folder = fs::File::open(machine.folder(context))?;
    if folder.try_lock().is_err()
        || !machine.owns_files(context)
        || load(context, &machine.id)? != *machine
        || !is_plain_file(&machine.folder(context).join(NOTE))
        || crate::processes::running_machine(context, machine).is_some()
    {
        return Ok(());
    }
    let Ok(_disk) = hold(Path::new(&machine.disk)) else { return Ok(()) };
    clear(context, machine)
}

#[derive(Default)]
pub(super) struct Attempt {
    folder: Option<fs::File>,
    /// Only a disk this attempt actually replaced may be reset on failure.
    pub(super) disk_gib: Option<u32>,
    pub(super) started: bool,
}

impl Attempt {
    pub(super) fn before_disc(&mut self, task: &Task) -> Result<()> {
        let context = task.context;
        let machine = &task.machine;
        let folder = machine.folder(context);
        let guard = fs::File::open(&folder)?;
        let note = folder.join(NOTE);
        if guard.try_lock().is_err() || note.try_exists()? {
            return Err(Failure::new("A previous Windows Setup has not finished."));
        }
        let record = |created: &Created| {
            own_files::replace(context, machine, &note, |new| {
                serde_json::to_writer(fs::File::create(new)?, created).map_err(io::Error::other)?;
                Ok(())
            })
        };
        let mut created = Created::new();
        record(&created)?;
        self.folder = Some(guard);
        // Stage each new secret in the private disc folder. Even if killed between
        // writing it and moving it into place, the note covers both locations.
        let files = folder.join(ANSWER_FILES);
        fs::DirBuilder::new().mode(0o700).create(&files)?;
        let staged = files.join("secret");
        // Server requires a password chosen in advance.
        let password = machine.windows_server.is_none().then(|| machine.password_file(context));
        for secret in std::iter::once(machine.token_file(context)).chain(password) {
            if !secret.try_exists()? {
                crate::agent::make_secret(&staged)?;
                fs::File::open(&staged)?.sync_all()?;
                created.push((FileId::of(&staged)?, fs::metadata(&staged)?.modified()?));
                record(&created)?;
                put_in_new_place(&staged, &secret)?;
            }
        }
        Ok(())
    }

    /// Keep the folder locked until the new settings are on disk and the install
    /// files are gone. A concurrent status check must never collect these credentials.
    pub(super) fn finished(
        self,
        context: &Context,
        machine: &Machine,
        installed: impl FnOnce(&mut Machine) -> Result<()>,
    ) -> Result<Machine> {
        let mut held = Held::of(context, &machine.which())?;
        installed(&mut held.machine)?;
        held.save_disks()?;
        let installed = held.release();
        fs::remove_file(answer_disc_path(context, &installed))?;
        fs::remove_file(installed.folder(context).join(NOTE))?;
        Ok(installed)
    }

    pub(super) fn failed(self, task: &mut Task, why: Failure) -> Failure {
        let mut errors = vec![why.0];
        if self.started && task.pid().is_some() {
            super::super::turn_off_after_failed_start(task);
        }
        if self.folder.is_some()
            && let Err(why) = clear(task.context, &task.machine)
        {
            errors.push(format!("Could not remove Windows Setup files: {why}"));
        }
        if let Some(size) = self.disk_gib {
            if task.pid().is_some() {
                errors.push("The VM is still running. Force it off before trying again.".into());
            } else {
                crate::vm_host::end_helpers(task.context);
                forget_previous_windows(task);
                if let Err(error) = make_disk(task.context, &task.machine, size) {
                    errors.push(format!("The installer disk could not be reset. {}", error.0));
                }
            }
        }
        errors.push(QEMU_SETUP.into());
        Failure(errors.join(" "))
    }
}
