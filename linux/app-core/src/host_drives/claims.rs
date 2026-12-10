//! Which of the host's drives a machine can have, as other machines and the host have them, and what a
//! start or a list says when it can't.

use super::{
    HostDrive, HostPartition, can_open, cannot_open, host_drives, is_a_partition, is_partition, missing,
    node, not_a_drive, partitions,
};
use crate::context::Context;
use crate::machine::{Drive, Machine, load_all};

/// How a machine has a drive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    /// Windows starts from it, in place of a disk image.
    System,
    /// Beside its disk.
    Beside,
}

/// The machines other than the one judged: all of them, on or off, and those running now.
#[derive(Debug, Clone, Default)]
pub struct OtherMachines {
    pub all: Vec<Machine>,
    pub running: Vec<Machine>,
}

impl OtherMachines {
    pub fn read(context: &Context, machine: &Machine) -> Self {
        Self::with_running(context, machine, &crate::network_settings::other_machines(context))
    }

    /// The same, with the running ones already known.
    pub fn with_running(context: &Context, machine: &Machine, running: &[Machine]) -> Self {
        let others = |list: Vec<Machine>| list.into_iter().filter(|other| other.id != machine.id).collect();
        Self { all: others(load_all(context).0), running: others(running.to_vec()) }
    }
}

/// How another machine keeps a drive from this one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Claim {
    /// It starts from the drive, on or off: two machines never share a Windows' drive, and a drive one
    /// starts from is no other's to write beside its disk.
    StartsFrom,
    /// It has the drive beside its disk, on or off, and this machine would start from it.
    Beside,
    /// It's running with the drive beside its disk. Two machines can share such a drive, one at a time.
    Running,
}

impl Claim {
    pub(crate) fn problem(self, other: &Machine, id: &str) -> String {
        let name = &other.name;
        match self {
            Self::StartsFrom => {
                format!("{name} starts from the drive {id}, so no other machine can have it.")
            }
            Self::Beside => format!("{name} has the drive {id} beside its disk. Remove it there first."),
            Self::Running => format!("The drive {id} is in use by {name}, which is running."),
        }
    }

    /// The same, as a line under the drive in a list.
    fn note(self, other: &Machine) -> String {
        let name = &other.name;
        match self {
            Self::StartsFrom => format!("{name} starts from it."),
            Self::Beside => format!("{name} has it beside its disk."),
            Self::Running => format!("In use by {name}, which is running."),
        }
    }
}

/// The other machine that keeps `drive` from this one as `role`, and how. Machines with different
/// partitions of one drive don't keep them from each other.
pub(crate) fn claimant<'a>(
    drive: &Drive,
    role: Role,
    others: &'a OtherMachines,
) -> Option<(&'a Machine, Claim)> {
    let starts_from =
        |other: &&Machine| other.system_drive.as_ref().is_some_and(|theirs| theirs.overlaps(drive));
    let beside = |other: &&Machine| other.drives.iter().any(|theirs| theirs.overlaps(drive));
    if let Some(other) = others.all.iter().find(starts_from) {
        return Some((other, Claim::StartsFrom));
    }
    match role {
        Role::System => others.all.iter().find(beside).map(|other| (other, Claim::Beside)),
        Role::Beside => others.running.iter().find(beside).map(|other| (other, Claim::Running)),
    }
}

/// The host's use of a drive, as a line under it in a list.
fn in_use_note(reason: Option<&str>) -> Option<String> {
    let reason = reason?;
    let mut letters = reason.chars();
    let first = letters.next()?.to_uppercase();
    Some(format!("{first}{}.", letters.as_str()))
}

/// Why a drive can't be added beside this machine's disk, if it can't: the host has it, this machine
/// has it, or another has it as [`claimant`] says.
pub fn why_not_offered(drive: &HostDrive, machine: &Machine, others: &OtherMachines) -> Option<String> {
    let some = |theirs: &Drive| theirs.id == drive.id && !theirs.partitions.is_empty();
    if machine.drives.iter().any(some) {
        return Some("This machine has some of its partitions. Remove them to give all of it.".to_owned());
    }
    let whole = Drive::new(&drive.id);
    why_not_given(&whole, machine, others).or_else(|| in_use_note(drive.in_use.as_deref()))
}

/// The same for one partition of the drive, given with any others of it this machine has beside its
/// disk.
pub fn why_partition_not_offered(
    drive: &HostDrive,
    part: &HostPartition,
    machine: &Machine,
    others: &OtherMachines,
) -> Option<String> {
    if !part.gpt {
        return Some("In an MBR table. Only a GPT drive's partitions can be given.".to_owned());
    }
    let one = Drive::partitions(&drive.id, vec![part.uuid.clone()]);
    why_not_given(&one, machine, others).or_else(|| in_use_note(part.in_use.as_deref()))
}

/// Why this machine can't have `drive` beside its disk as other machines have theirs.
fn why_not_given(drive: &Drive, machine: &Machine, others: &OtherMachines) -> Option<String> {
    if machine.drives.iter().any(|theirs| theirs.overlaps(drive)) {
        return Some("This machine has it already.".to_owned());
    }
    if machine.system_drive.as_ref().is_some_and(|theirs| theirs.overlaps(drive)) {
        return Some("This machine starts from it.".to_owned());
    }
    claimant(drive, Role::Beside, others).map(|(other, claim)| claim.note(other))
}

/// What the host uses the drive for, or the chosen partitions of it, as the end of a sentence.
fn host_use(host: &HostDrive, drive: &Drive) -> Option<String> {
    if drive.partitions.is_empty() {
        return host.in_use.clone();
    }
    let chosen = host.partitions.iter().filter(|part| drive.partitions.contains(&part.uuid));
    chosen
        .into_iter()
        .find_map(|part| Some(format!("in use, as {} is {}", part.kernel_name, part.in_use.as_ref()?)))
}

/// What to say beside a drive a machine has, if it can't be used now. The start check says the same
/// at greater length.
pub fn drive_note(
    context: &Context,
    drive: &Drive,
    listed: &[HostDrive],
    others: &OtherMachines,
) -> Option<String> {
    if !node(context, drive).exists() {
        return Some("Not plugged in.".to_owned());
    }
    if is_partition(context, drive) {
        return Some("A partition. Only whole disks can be given.".to_owned());
    }
    if !drive.partitions.is_empty()
        && let Err(problem) = partitions::kernel_names(context, drive)
    {
        return Some(problem.0);
    }
    let Some(host) = listed.iter().find(|host| host.id == drive.id) else {
        return Some(not_a_drive(&drive.id));
    };
    if let Some((other, claim)) = claimant(drive, Role::Beside, others) {
        return Some(claim.note(other));
    }
    in_use_note(host_use(host, drive).as_deref())
}

/// Why `drive` can't be given to this machine as `role` now: it's gone, it's a partition, another
/// machine keeps it, the host uses it, it isn't a drive the app offers, or this user can't open it.
fn drive_problem(
    context: &Context,
    machine: &Machine,
    drive: &Drive,
    role: Role,
    listed: &[HostDrive],
    others: &OtherMachines,
) -> Option<String> {
    let id = &drive.id;
    let host = listed.iter().find(|host| host.id == *id);
    let title = drive.title();
    if !node(context, drive).exists() {
        return Some(match role {
            Role::System => crate::system_drive::missing(machine, id),
            Role::Beside => missing(id),
        });
    }
    if is_partition(context, drive) {
        return Some(is_a_partition(id));
    }
    // The partitions are there, on this drive, in a GPT udev knows.
    if !drive.partitions.is_empty()
        && let Err(problem) = partitions::made(context, drive)
    {
        return Some(problem.0);
    }
    if let Some((other, claim)) = claimant(drive, role, others) {
        return Some(claim.problem(other, &title));
    }
    if let Some(reason) = host.and_then(|host| host_use(host, drive)) {
        return Some(match role {
            Role::System => {
                format!("The drive {title} is {reason}. Unmount it, or stop what else has it, first.")
            }
            Role::Beside => {
                format!("The drive {title} is {reason}. Unmount it first, or remove it in the settings.")
            }
        });
    }
    if host.is_none() {
        return Some(not_a_drive(id));
    }
    if !can_open(context, drive) {
        return Some(match role {
            Role::System => crate::system_drive::cannot_open(machine, id),
            Role::Beside => cannot_open(&title),
        });
    }
    match role {
        Role::System => crate::system_drive::sector_problem(context, drive),
        Role::Beside => None,
    }
}

/// Why this machine's drives can't be given to it now, the one it starts from first. A machine is only
/// judged by what is on the PC: whether the settings are possible is [`Machine::problems`].
pub fn drive_problems(context: &Context, machine: &Machine, others: &OtherMachines) -> Vec<String> {
    let system = machine.system_drive.iter().map(|drive| (drive, Role::System));
    let roles: Vec<(&Drive, Role)> =
        system.chain(machine.drives.iter().map(|drive| (drive, Role::Beside))).collect();
    if roles.is_empty() {
        return Vec::new();
    }
    let listed = host_drives(context);
    roles
        .into_iter()
        .filter_map(|(drive, role)| drive_problem(context, machine, drive, role, &listed, others))
        .collect()
}
