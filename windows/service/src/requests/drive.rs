//! Machines started from some of this PC's own partitions, with no disk of its own: the drives a
//! machine may be made from, making one, and what is refused to one. Its boot reads and writes the
//! partitions raw, as the system, so only an administrator may make one, start one, or list the
//! drives; a partition Windows has mounted is never given to one.

use super::*;
use guesthouse_control::{DriveSource, HostDrive};

impl<W: Work> Service<W> {
    pub(super) fn drives(&self, asker: &Asker) -> Answer {
        if !asker.administrator {
            return Answer::Refused { reason: ADMINISTRATORS_ONLY.into() };
        }
        Answer::Drives { drives: self.work.drives() }
    }

    /// What `request` may not do to a machine started from a drive, or by whom, if anything.
    pub(super) fn drive_refusal(&self, request: &Request, asker: &Asker) -> Option<Answer> {
        if let Request::Create { machine } = request {
            return (machine.drive.is_some() && !asker.administrator)
                .then(|| Answer::Refused { reason: ADMINISTRATORS_ONLY.into() });
        }
        let name = owners::named(request)?;
        let name = self.machines.find(name)?;
        self.machines.lock().get(&name)?.settings.drive.as_ref()?;
        match request {
            Request::Start { .. } if !asker.administrator => {
                Some(Answer::Refused { reason: ADMINISTRATORS_ONLY.into() })
            }
            Request::Grow { .. }
            | Request::Snapshot { .. }
            | Request::Revert { .. }
            | Request::DeleteSnapshot { .. }
            | Request::Move { .. } => Some(Answer::Refused {
                reason: format!(
                    "{name} starts from this PC's own partitions and has no disk of its own, so it has no \
                     snapshots, nothing to grow and nothing to move."
                ),
            }),
            _ => None,
        }
    }

    /// Why a machine can't start from `source`, if it can't: the drive and its partitions must be
    /// there, none mounted by Windows, and none another machine starts from.
    pub(super) fn source_refusal(&self, source: &DriveSource, drives: &[HostDrive]) -> Option<String> {
        if source.partitions.is_empty() {
            return Some("Choose the partitions the machine starts from.".into());
        }
        let mut seen = source.partitions.clone();
        seen.sort_unstable();
        seen.dedup();
        if seen.len() != source.partitions.len() {
            return Some("A partition is chosen twice.".into());
        }
        let Some(drive) = drives.iter().find(|drive| drive.number == source.drive) else {
            return Some(format!("This PC has no GPT drive {}.", source.drive));
        };
        if drive.windows {
            return Some(format!(
                "Windows runs from {}, so none of its partitions can be given to a machine.",
                drive.name
            ));
        }
        for number in &source.partitions {
            let Some(partition) = drive.partitions.iter().find(|partition| partition.number == *number)
            else {
                return Some(format!("{} has no partition {number}.", drive.name));
            };
            if !partition.mounted.is_empty() {
                return Some(format!(
                    "Partition {number} of {} is mounted at {}, so Windows uses it. Only partitions Windows \
                     doesn't mount can be given to a machine.",
                    drive.name,
                    partition.mounted.join(", ")
                ));
            }
        }
        let entries = self.machines.lock();
        let taken = entries.iter().find(|(_, entry)| {
            entry.settings.drive.as_ref().is_some_and(|other| {
                other.drive == source.drive
                    && other.partitions.iter().any(|part| source.partitions.contains(part))
            })
        });
        taken.map(|(name, _)| format!("{name} starts from some of those partitions already."))
    }

    /// Makes a machine that starts from the partitions `machine.drive` names: a folder for its record
    /// and firmware settings, and nothing else, as the system it boots is on the partitions.
    pub(super) fn create_from_drive(&self, machine: NewMachine, connection: &mut dyn Connection) {
        let refuse = |connection: &mut dyn Connection, reason: String| {
            let _ = connection.send(&Answer::Refused { reason });
        };
        let Some(source) = machine.drive.clone() else { return };
        if !usable_name(&machine.name) {
            return refuse(
                connection,
                "A machine's name is up to 40 letters, digits, - and _, and not one Windows keeps for a device."
                    .into(),
            );
        }
        let name = machine.name.clone();
        if self.machines.find(&name).is_some() || self.machines.store.folder(&name).exists() {
            return refuse(connection, format!("There is a machine called {name} already."));
        }
        if let Some(reason) = Self::size_refusal(machine.memory_mb, machine.processors) {
            return refuse(connection, reason);
        }
        if let Some(reason) = self.source_refusal(&source, &self.work.drives()) {
            return refuse(connection, reason);
        }
        if let Err(reason) = self.machines.store.make(&name) {
            return refuse(connection, reason);
        }
        let disk = self.machines.store.disk(&name);
        let record = Record { guest: Guest::Linux, installed: true, ..Record::default() };
        let settings = Settings {
            network: machine.network,
            // The system on the partitions has its own; it boots with no TPM. It's given the card
            // asked for, which it uses only if it has the guest's half of GPU-PV.
            tpm: false,
            card: machine.card.clone(),
            owner: Some(connection.asker().user),
            drive: Some(source),
            ..Settings::basic(machine.memory_mb, machine.processors, machine.card.clone())
        };
        let saved = record.save(&disk).and_then(|()| self.machines.store.save(&name, &settings));
        if let Err(reason) = saved {
            let _ = self.machines.store.remove(&name);
            return refuse(connection, reason);
        }
        self.machines.lock().insert(name.clone(), Entry::new(settings, State::Off));
        self.machines.tell(&name, Event::State(State::Off));
        let _ = connection.send(&Answer::Done { reason: None });
    }
}

const ADMINISTRATORS_ONLY: &str = "Only an administrator may start a machine from this PC's own partitions, \
    as it reads and writes them as the system.";
