//! A drive of this PC that a Windows machine starts from in place of its disk image, such as the drive
//! a Windows on the PC itself boots from. Choosing it, what the guest must be shown of it, and what a
//! start says when it can't have it. The app opens it for QEMU as it does the drives beside the disk:
//! see [`crate::host_drives::OpenDrives`], and judges it with them: see
//! [`crate::host_drives::drive_problems`].

use crate::context::Context;
use crate::failure::{Failure, Result};
use crate::gpu_maker::GpuMaker;
use crate::host_drives::{
    HostDrive, OtherMachines, Role, can_open, claimant, host_drives, is_a_partition, node, not_a_drive,
};
use crate::machine::{Drive, Machine, sorted_names};
use crate::usb::sysfs_text;
use rustix::fs::{FileType, major, minor, stat};
use std::fs;
use std::path::Path;

/// Its name in `guesthouse-vm set` and `show`.
pub const SETTING: &str = "system-drive";
/// What clears it, so the machine goes back to its disk image.
pub const NONE: &str = "none";
/// The sector size every disk image has, and the only one QEMU's SATA disk can show.
const PLAIN_SECTOR: u32 = 512;

/// What the guest must be shown of the drive for the Windows on it to find itself: the controller it
/// is on, and its sectors, as its partition table is laid out in them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Shape {
    /// On NVMe, as a Windows on an NVMe drive has never had a SATA controller's driver start at boot.
    /// Any other drive goes on SATA.
    pub nvme: bool,
    pub logical_sector: u32,
    pub physical_sector: u32,
}

impl Shape {
    /// The drive's shape on this PC. A drive that isn't here goes on NVMe with plain sectors, though
    /// the start refuses it before then.
    pub fn of(context: &Context, drive: &Drive) -> Self {
        let kernel_name = fs::canonicalize(node(context, drive))
            .ok()
            .and_then(|real| real.file_name().map(|name| name.to_string_lossy().into_owned()));
        let Some(kernel_name) = kernel_name else {
            return Self { nvme: true, logical_sector: PLAIN_SECTOR, physical_sector: PLAIN_SECTOR };
        };
        let queue = context.block_devices.join(&kernel_name).join("queue");
        let size = |name: &str| sysfs_text(&queue.join(name)).parse().unwrap_or(PLAIN_SECTOR);
        Self {
            nvme: kernel_name.starts_with("nvme"),
            logical_sector: size("logical_block_size"),
            physical_sector: size("physical_block_size"),
        }
    }

    /// What QEMU's disk device adds for the sectors. Nothing for plain ones, so a drive with those has
    /// the same words as a disk image.
    pub fn sector_words(&self) -> String {
        let mut words = String::new();
        if self.logical_sector != PLAIN_SECTOR {
            words += &format!(",logical_block_size={}", self.logical_sector);
        }
        if self.physical_sector != PLAIN_SECTOR {
            words += &format!(",physical_block_size={}", self.physical_sector);
        }
        words
    }
}

/// The kernel name of the block device at `path`, found by its device number: the path must be the
/// device itself, or a link to it.
fn kernel_name_of_device(context: &Context, path: &Path) -> Option<String> {
    let found = stat(path).ok()?;
    if FileType::from_raw_mode(found.st_mode) != FileType::BlockDevice {
        return None;
    }
    let number = format!("{}:{}", major(found.st_rdev), minor(found.st_rdev));
    let names = sorted_names(&context.block_devices).into_iter();
    names.into_iter().find(|name| sysfs_text(&context.block_devices.join(name).join("dev")) == number)
}

/// The drive `given` names, whole or some of its partitions: a disk as [`listed_drive`] takes it, or
/// partitions of one disk, separated by commas, each by its name under `/dev/disk/by-partuuid` or a path
/// to it, such as `/dev/nvme0n1p3`.
fn chosen_drive(context: &Context, given: &str) -> Result<(HostDrive, Drive)> {
    let first = given.split(',').next().unwrap_or_default();
    if !given.contains(',') && !names_partition(context, first) {
        let found = listed_drive(context, given)?;
        let drive = Drive::new(found.id.clone());
        return Ok((found, drive));
    }
    let mut disk: Option<HostDrive> = None;
    let mut uuids = Vec::new();
    for one in given.split(',').map(str::trim) {
        let unknown =
            || Failure(format!("{one} is not a partition of this PC. /dev/disk/by-partuuid names them."));
        let path = Path::new(one);
        let name = if one.contains('/') {
            kernel_name_of_device(context, path).ok_or_else(unknown)?
        } else {
            let real = fs::canonicalize(context.partition_ids.join(one)).map_err(|_| unknown())?;
            real.file_name().map(|name| name.to_string_lossy().into_owned()).ok_or_else(unknown)?
        };
        let listed = host_drives(context);
        let owner =
            listed.into_iter().find(|drive| drive.partitions.iter().any(|part| part.kernel_name == name));
        let owner = owner.ok_or_else(unknown)?;
        let part = owner.partitions.iter().find(|part| part.kernel_name == name).ok_or_else(unknown)?;
        if !part.gpt || part.uuid.is_empty() {
            return Err(Failure(format!(
                "{one} is in an MBR table. Only a GPT drive's partitions can be given."
            )));
        }
        if !uuids.contains(&part.uuid) {
            uuids.push(part.uuid.clone());
        }
        match &disk {
            Some(disk) if disk.id != owner.id => {
                return Err(Failure(format!(
                    "{one} is on another drive. The partitions must all be on one."
                )));
            }
            Some(_) => {}
            None => disk = Some(owner),
        }
    }
    let disk = disk.ok_or_else(|| Failure(format!("{given} names no partitions.")))?;
    let drive = Drive::partitions(disk.id.clone(), uuids);
    Ok((disk, drive))
}

/// Whether `given` leads to a partition rather than a disk.
fn names_partition(context: &Context, given: &str) -> bool {
    let path = Path::new(given);
    let name = if given.contains('/') {
        kernel_name_of_device(context, path)
    } else {
        fs::canonicalize(context.partition_ids.join(given))
            .ok()
            .and_then(|real| real.file_name().map(|name| name.to_string_lossy().into_owned()))
    };
    name.is_some_and(|name| context.block_devices.join(name).join("partition").exists())
}

/// The listed disk that `given` names: its name under `/dev/disk/by-id`, or a path to the device, such
/// as `/dev/disk/by-id/...` or `/dev/nvme0n1`. A partition is refused, as Windows can't use one
/// without its disk.
fn listed_drive(context: &Context, given: &str) -> Result<HostDrive> {
    let unknown = || Failure(format!("{given} is not one of this PC's drives. /dev/disk/by-id names them."));
    let path = Path::new(given);
    let by_name = !given.contains('/') || path.parent() == Some(context.drive_ids.as_path());
    let kernel_name = if by_name {
        let name = path.file_name().ok_or_else(unknown)?;
        let real = fs::canonicalize(context.drive_ids.join(name)).map_err(|_| unknown())?;
        real.file_name().map(|name| name.to_string_lossy().into_owned()).ok_or_else(unknown)?
    } else {
        kernel_name_of_device(context, path).ok_or_else(unknown)?
    };
    if context.block_devices.join(&kernel_name).join("partition").exists() {
        return Err(Failure(is_a_partition(given)));
    }
    let found = host_drives(context).into_iter().find(|drive| drive.kernel_name == kernel_name);
    found.ok_or_else(|| Failure(not_a_drive(given)))
}

/// Makes `given` the drive the machine starts from, or with [`NONE`], goes back to its disk image.
/// Every other machine is judged, on or off: two machines never share the drive of one Windows. An
/// NVIDIA machine has the NVAPI wrapper off, as the Windows on the drive also runs on this PC, where
/// NVIDIA's own NVAPI must be in place. Returns what the user should know: how to get access to the
/// drive if this user can't open it yet, which needs root once, and how to have the wrapper back.
pub fn choose(context: &Context, machine: &mut Machine, given: &str) -> Result<Vec<String>> {
    if given.eq_ignore_ascii_case(NONE) {
        machine.system_drive = None;
        machine.save(context)?;
        return Ok(Vec::new());
    }
    let (found, drive) = chosen_drive(context, given)?;
    let others = OtherMachines::read(context, machine);
    if let Some((other, claim)) = claimant(&drive, Role::System, &others) {
        return Err(Failure(claim.problem(other, &drive.title())));
    }
    let chosen = found.partitions.iter().filter(|part| drive.partitions.contains(&part.uuid));
    let in_use = match drive.partitions.is_empty() {
        true => found.in_use.clone(),
        false => chosen
            .into_iter()
            .find_map(|part| Some(format!("in use, as {} is {}", part.kernel_name, part.in_use.as_ref()?))),
    };
    if let Some(reason) = &in_use {
        let title = drive.title();
        return Err(Failure(format!(
            "The drive {title} is {reason}. Unmount it, or stop what else has it, first."
        )));
    }
    if !drive.partitions.is_empty() {
        crate::host_drives::partitions::made(context, &drive)?;
    }
    if let Some(problem) = sector_problem(context, &drive) {
        return Err(Failure(problem));
    }
    let mut changed = machine.clone();
    changed.system_drive = Some(drive.clone());
    let nvidia = changed.windows_maker() == Some(GpuMaker::Nvidia);
    let turns_off_wrapper = nvidia && changed.system_drive != machine.system_drive && changed.nvapi_wrapper();
    if turns_off_wrapper {
        changed.nvapi_wrapper_off = true;
    }
    changed.save(context)?;
    *machine = changed;
    let mut notes = Vec::new();
    if turns_off_wrapper {
        notes.push(format!(
            "The NVAPI wrapper is off, as it would replace NVIDIA's nvapi64.dll in the Windows on the drive, \
             which this PC also starts. guesthouse-vm set {} dlss on puts it back.",
            machine.id
        ));
    }
    if !can_open(context, &drive) {
        let command = match drive.partitions.is_empty() {
            true => found.access_command(),
            false => crate::host_drives::partitions_access_command(&drive),
        };
        let how = command.map_or_else(|failure| failure.0, |commands| format!("As root:\n{commands}"));
        notes.push(format!(
            "This user can't read and write {} yet, and the app doesn't use sudo. {how}",
            drive.title()
        ));
    }
    Ok(notes)
}

/// What `show` says of it, which `set` takes back: the drive's name, or its partitions'.
pub fn shown(machine: &Machine) -> String {
    match &machine.system_drive {
        None => NONE.to_owned(),
        Some(drive) if drive.partitions.is_empty() => drive.id.clone(),
        Some(drive) => drive.partitions.join(","),
    }
}

/// Why the Windows on `drive` couldn't find itself on the controller it would go on: QEMU's SATA disk
/// only has 512-byte sectors, and the partitions of a drive with larger ones are laid out in those.
pub(crate) fn sector_problem(context: &Context, drive: &Drive) -> Option<String> {
    let shape = Shape::of(context, drive);
    (!shape.nvme && shape.logical_sector != PLAIN_SECTOR).then(|| {
        format!(
            "The drive {} has {}-byte sectors, and a SATA disk in a VM can only have {PLAIN_SECTOR}-byte ones.",
            drive.id, shape.logical_sector
        )
    })
}

/// What a start says when the system drive isn't plugged in.
pub(crate) fn missing(machine: &Machine, id: &str) -> String {
    format!(
        "The system drive {id} is missing. Plug it in again, or go back to the disk image with guesthouse-vm \
         set {} {SETTING} {NONE}.",
        machine.id
    )
}

/// What a start says when this user can't open the system drive.
pub(crate) fn cannot_open(machine: &Machine, id: &str) -> String {
    format!(
        "This user cannot read and write the drive {id}. guesthouse-vm set {} {SETTING} {id} says how to give \
         it to you.",
        machine.id
    )
}

#[cfg(test)]
mod partition_tests;
#[cfg(test)]
mod tests;
