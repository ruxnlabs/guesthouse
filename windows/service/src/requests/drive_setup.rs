//! Whether the system on a drive machine's partitions can be set up to draw with the host's card,
//! what the setup changes, and readying the one start that makes those changes (or takes them back
//! out): `DriveCheck`, `DriveSetupPlan` and `DriveSetup`. Each reads or writes the partitions
//! themselves, so only an administrator may ask, and never while a machine runs from them.

use super::*;
use guesthouse_control::{DriveSetupPlan, DriveSource, Support};
use guesthouse_host_windows::drive_setup::{check::Found, plan};

impl<W: Work> Service<W> {
    pub(super) fn drive_check(&self, source: &DriveSource, asker: &Asker) -> Answer {
        if !asker.administrator {
            return Answer::Refused { reason: ADMINISTRATORS_ONLY.into() };
        }
        if let Some(reason) = self.check_refusal(source) {
            return Answer::Refused { reason };
        }
        match self.work.drive_check(source) {
            Ok(found) => Answer::DriveCheck { check: found.check },
            Err(reason) => Answer::Refused { reason },
        }
    }

    /// Why `source` can't be read now: a partition Windows has mounted, or a machine running from it.
    fn check_refusal(&self, source: &DriveSource) -> Option<String> {
        let drives = self.work.drives();
        let drive = drives.iter().find(|drive| drive.number == source.drive)?;
        for number in &source.partitions {
            let mounted =
                drive.partitions.iter().find(|part| part.number == *number).map(|part| &part.mounted);
            if let Some(points) = mounted.filter(|points| !points.is_empty()) {
                return Some(format!(
                    "Partition {number} of {} is mounted at {}, so it isn't looked at.",
                    drive.name,
                    points.join(", ")
                ));
            }
        }
        let entries = self.machines.lock();
        entries
            .iter()
            .find(|(_, entry)| {
                !entry.idle()
                    && entry.settings.drive.as_ref().is_some_and(|other| {
                        other.drive == source.drive
                            && other.partitions.iter().any(|part| source.partitions.contains(part))
                    })
            })
            .map(|(name, _)| format!("{name} is running from those partitions. Look again once it's off."))
    }

    /// The drive machine `asked`, off and idle, and what its partitions hold.
    fn drive_machine(&self, asked: &str, asker: &Asker) -> Result<(String, DriveSource, Found), Box<Answer>> {
        if !asker.administrator {
            return Err(Box::new(Answer::Refused { reason: ADMINISTRATORS_ONLY.into() }));
        }
        let Some(name) = self.machines.find(asked) else { return Err(Box::new(no_machine(asked))) };
        let (source, idle) = {
            let entries = self.machines.lock();
            let entry = &entries[&name];
            (entry.settings.drive.clone(), entry.idle())
        };
        let Some(source) = source else {
            return Err(Box::new(Answer::Refused {
                reason: format!("{name} has a disk of its own: there's nothing on a drive to set up."),
            }));
        };
        if !idle {
            return Err(Box::new(Answer::Refused {
                reason: format!("{name} has to be off, as its partitions are read and written."),
            }));
        }
        let found = self.work.drive_check(&source).map_err(|reason| Box::new(Answer::Refused { reason }))?;
        Ok((name, source, found))
    }

    pub(super) fn drive_setup_plan(&self, asked: &str, remove: bool, asker: &Asker) -> Answer {
        let (name, _, found) = match self.drive_machine(asked, asker) {
            Ok(found) => found,
            Err(answer) => return *answer,
        };
        let Some(boot) = found.boot.as_ref() else {
            return Answer::Refused { reason: found.check.line() };
        };
        let system_changes = if remove {
            let kept = self.work.kept_drive_manifest(&self.machines.store.disk(&name));
            match kept.as_deref().map(plan::parse_manifest) {
                Some(Ok(changes)) => plan::removal_changes(&changes),
                Some(Err(reason)) => return Answer::Refused { reason },
                None => vec![
                    "Undoes exactly the list the setup left in /var/lib/guesthouse/manifest, last change first, and removes the setup's own scripts. Guesthouse has no copy of that list, so its lines can't be shown here.".into(),
                ],
            }
        } else {
            if found.check.support != Support::Supported {
                return Answer::Refused { reason: found.check.line() };
            }
            plan::system_changes(&found.check.family)
        };
        let plan = DriveSetupPlan {
            check: found.check.clone(),
            remove,
            boot_changes: plan::boot_changes(boot),
            system_changes,
        };
        Answer::DriveSetupPlan { plan }
    }

    pub(super) fn drive_setup(&self, asked: &str, remove: bool, asker: &Asker) -> Answer {
        let (name, source, found) = match self.drive_machine(asked, asker) {
            Ok(found) => found,
            Err(answer) => return *answer,
        };
        if found.boot.is_none() || (!remove && found.check.support != Support::Supported) {
            return Answer::Refused { reason: found.check.line() };
        }
        let doing =
            if remove { "Readying the removal of Guesthouse's setup" } else { "Readying Guesthouse's setup" };
        {
            let mut entries = self.machines.lock();
            let entry = entries.get_mut(&name).expect("found just now");
            if !entry.idle() {
                return Answer::Refused { reason: format!("{name} is {}.", busy_words(entry)) };
            }
            entry.busy = Some(doing.to_owned());
        }
        self.machines.tell(&name, Event::Note(format!("{doing}.")));
        let card = self.machines.lock()[&name].settings.card.clone();
        let disk = self.machines.store.disk(&name);
        let sink = self.machines.sink(&name);
        let armed = self.work.drive_setup(&source, &disk, remove, &gpu_choice(&card), sink.as_ref());
        if let Some(entry) = self.machines.lock().get_mut(&name) {
            entry.busy = None;
        }
        match armed {
            Ok(()) => Answer::Done { reason: None },
            Err(reason) => {
                self.machines.tell(&name, Event::Problem(reason.clone()));
                Answer::Done { reason: Some(reason) }
            }
        }
    }
}

const ADMINISTRATORS_ONLY: &str = "Only an administrator may look at or set up the system on this PC's own partitions, \
    as it reads and writes them as the system.";
