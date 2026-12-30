//! A copy of a machine that is off: a folder, disk and identity of its own, built where the library
//! can't see it, and put in place in one step once it's whole.
//!
//! What the guest relies on stays the same: the disk with its snapshots, the firmware settings, and
//! the TPM, which Windows may have sealed its disk's key in. What would clash with the original
//! while both run is new: the id, the MAC, and the agent's token, which both are moved to at their
//! next start. Extra disks come along from the machine's own folders, and one that is anywhere else
//! stays with the original. Host drives and passed-through PCI devices do too, as two guests can't
//! share a whole drive or PCI device, and so does the remote view's switch with its port on the
//! network: the copy starts with it off, and gets a port of its own when it is turned on.

pub(crate) use left_over::is_being_built;
pub use left_over::sweep_abandoned;

use crate::actions::Task;
use crate::context::Context;
use crate::disk_image::backing::check_before_use;
use crate::disk_image::format::{DiskFormat, RAW_DISK_FILE};
use crate::disk_image::hold::{HeldDisk, hold};
use crate::disk_image::names_data_file;
use crate::disk_image::whole::match_nocow_flag;
use crate::disk_users::others_in_folder;
use crate::failure::{Failure, Result};
use crate::host::{GIB, free_gib};
use crate::library::{DISK_FILE, FIRMWARE_FILE, new_id, unused_mac};
use crate::log::write_log;
use crate::machine::{MACHINE_FILE, Machine};
use crate::new_folder::{put_in_its_place, with_a_free_name};
use crate::one_folder::planned_elsewhere;
use crate::random::random_hex;
use crate::settings::{max_vram_gib_for, write_json};
use crate::snapshots::{files_of_others, raw::DISK_SUFFIX, read_snapshots, snapshot_file};
use crate::tasks::{State, status};
use crate::token_change::{next_token_file_at, plan_token_change_at};
use crate::which_machine::ReadFrom;
use left_over::{Lock, OtherDrive};
use rustix::fs::ioctl_ficlone;
use std::fs::{self, File, OpenOptions};
use std::io::{self, ErrorKind, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Output};

mod left_over;

pub const DUPLICATE_TASK: &str = "duplicate";
/// The task's word after the name for a copy that is a throwaway.
pub const THROWAWAY_WORD: &str = "throwaway";
/// The word after that for a throwaway copy that's deleted once it has run and stopped.
pub const DELETE_WORD: &str = "delete-when-stopped";
/// Where copies are built, in the machines folder, hidden from the library.
const STAGING_ROOT: &str = ".duplicating";
/// In each copy's own place in there: the copy itself, a lock its task holds, and what [`left_over`] notes of
/// a disk on another drive.
const STAGED_FOLDER: &str = "machine";
const LOCK_FILE: &str = "lock";
/// What stays with the original: what an install or a report left, caches the guest makes again, a
/// token change that's the original's own, the remote view's switch, whose port two machines
/// can't both listen on, the plugins the original agreed to, which a copy asks for itself, what it keeps
/// from before its last change of backend, and what belongs to a drive of this PC it was set to start from.
pub(crate) const NOT_COPIED: [&str; 18] = [
    crate::reserved::LOCK_FILE,
    crate::token_change::LOCK_FILE,
    crate::token_change::REFUSED_FILE,
    crate::throwaway::DELETE_MARK,
    crate::throwaway::RUN_ONLY[0],
    crate::throwaway::RUN_ONLY[1],
    MACHINE_FILE,
    "answer.iso",
    "answer-disc.new",
    "test-report",
    "gpu-cache",
    "intel-hardware-desktop-daemon.out",
    "thumbnail.png.new",
    guesthouse_remote_view_core::switch::SWITCH_FILE,
    guesthouse_plugins_core::MACHINE_FILE,
    crate::old_disk::FOLDERS[0],
    crate::old_disk::FOLDERS[1],
    crate::machine::DRIVES_FOLDER,
];
/// Larger files go through `cp`, which can share their blocks with the original's.
const BIG_FILE_BYTES: u64 = 1 << 20;
const PROBE_PREFIX: &str = ".guesthouse-probe-";
const PROBE_BYTES: usize = 64 << 10;
const PROBE_RANDOM_BYTES: usize = 4;
/// Left free beside a full copy, so the drive isn't filled to its last byte.
const SPARE_GIB: f64 = 2.0;
const SECTOR_BYTES: u64 = 512;
pub(crate) const SHUT_DOWN_FIRST: &str = "Shut the VM down first.";
/// Less than whoever waits for a machine's settings does.
const LOOK_SECONDS: &str = "10";
/// What `timeout` ends with when it had to end what it ran.
const TIMED_OUT: i32 = 124;
/// How qemu-img ends when somebody else's locks are on a disk.
const HELD_BY_QEMU: &str = "Is another process using the image";
const NO_LEASE: &str =
    "Only a throwaway copy can have a lease, and a lease is 32 to 64 digits of 0-9 and a-f.";
pub(crate) const DISK_IN_USE: &str = "Its disk is in use by a VM. Stop that VM first.";

/// What a copy is to be, before anything is made.
#[derive(Debug, Clone, PartialEq)]
pub struct DuplicatePlan {
    pub copy: Machine,
    /// The drive can share the disks' blocks with the original's until either one writes, as btrfs
    /// and XFS can, so the copy takes moments and next to no room.
    pub shares_blocks: bool,
    /// What the disks take on their drives now, which a full copy takes again.
    pub disk_gib: f64,
    /// Extra disks the original has outside its own folders, which the copy doesn't.
    pub disks_left_out: Vec<String>,
    /// Host drives the original has, which the copy doesn't.
    pub drives_left_out: usize,
    /// Passed-through PCI devices the original has, which the copy doesn't.
    pub pci_devices_left_out: usize,
    /// A throwaway copy that's deleted once it has run and stopped.
    pub delete_when_stopped: bool,
    /// The lease of the program the copy is for ([`crate::lease`]).
    pub(crate) lease: Option<String>,
}

impl DuplicatePlan {
    /// Whether the copy can be deleted without its user's being asked: see [`crate::lease`].
    fn goes_again(&self) -> bool {
        self.delete_when_stopped || self.lease.is_some()
    }

    /// Refuses a copy that is to go by itself, and that would have a disk or another file of its own outside of
    /// its folder, as such a one is never deleted by itself.
    pub(crate) fn check_goes_again(&self, context: &Context) -> Result<()> {
        if !self.goes_again() {
            return Ok(());
        }
        planned_elsewhere(context, &self.copy)?.map_or(Ok(()), |path| {
            Err(Failure(format!(
                "Nothing was copied, as this copy could not be deleted by itself: it would have {} outside of its \
                 own folder. Have it made without that, and delete it yourself once you don't need it.",
                path.display()
            )))
        })
    }

    /// What the copy costs, for the question before it's made.
    pub fn cost_text(&self) -> String {
        let gib = self.disk_gib;
        let mut cost = if !self.shares_blocks {
            format!("This copies {gib:.1} GiB, which can take some minutes.")
        } else if self.copy.extra_disks.is_empty() {
            format!("Its disk of {gib:.1} GiB shares its blocks with the original's, so this is quick.")
        } else {
            format!("Its disks of {gib:.1} GiB share their blocks with the original's, so this is quick.")
        };
        if !self.disks_left_out.is_empty() {
            let disks = self.disks_left_out.join(", ");
            cost.push_str(&format!(" Not copied, as they are outside the machine's folders: {disks}."));
        }
        if self.drives_left_out > 0 {
            cost.push_str(" Host drives stay with the original.");
        }
        if self.pci_devices_left_out > 0 {
            cost.push_str(" PCI devices stay with the original.");
        }
        cost
    }
}

/// What a copy is called unless the user says otherwise.
pub fn copy_name(source: &Machine) -> String {
    format!("{} Copy", source.name)
}

pub fn staging_root(context: &Context) -> PathBuf {
    context.paths.machines.join(STAGING_ROOT)
}

/// Says why this machine can't be copied now.
fn refusal(context: &Context, source: &Machine) -> Option<Failure> {
    // Its settings name a drive that only one machine can have, and what it runs isn't in its image.
    if let Err(why) = crate::system_drive::needs_image(source, "It can't be duplicated") {
        return Some(why);
    }
    if status(context, source).state != State::Off {
        return Some(Failure::new(SHUT_DOWN_FIRST));
    }
    if source.installing {
        return Some(Failure::new("It has not finished installing. Copy it once it has."));
    }
    if !Path::new(&source.disk).is_file() {
        return Some(Failure(format!("Its disk, {}, is missing.", source.disk)));
    }
    if let Err(why) = crate::qcow2::close_leftovers(context, source) {
        return Some(why);
    }
    if !disk_is_free(&source.disk, DiskFormat::of_main(source)) {
        return Some(Failure::new(DISK_IN_USE));
    }
    let extra = source.extra_disks.iter().map(|disk| disk.path.as_str());
    extra
        .filter(|disk| is_in_own_folders(context, source, disk))
        .find_map(|disk| disk_in_use(disk, DiskFormat::of(source, disk), DISK_IN_USE))
}

/// Whether the machine's disk is a raw one: all of it is the guest's, so it has no header that names
/// other files, and none that anything here may go by.
fn is_raw(machine: &Machine) -> bool {
    DiskFormat::of_main(machine) == DiskFormat::Raw
}

/// Whether no QEMU has the disk open to write. qemu-img won't open a qcow2 that one has, unless
/// told to look anyway, which only the app's own reads of a running disk are.
pub(crate) fn disk_is_free(disk: &str, format: DiskFormat) -> bool {
    if format == DiskFormat::Raw || names_data_file(disk, format) {
        return hold(Path::new(disk)).is_ok();
    }
    look("qemu-img", LOOK_SECONDS, disk, format).is_ok_and(|done| done.status.success())
}

/// What `qemu-img` says of a disk it opens as a VM would, for as long as `seconds`: whoever asks can hold the
/// machine's settings, and a drive that hangs would keep them from everybody.
fn look(qemu_img: &str, seconds: &str, disk: &str, format: DiskFormat) -> io::Result<Output> {
    let words = [seconds, qemu_img, "info", "-f", format.word(), "--output=json", disk];
    Command::new("timeout").args(words).output()
}

/// `in_use` if a QEMU or another program has the disk open to write, which qemu-img says by refusing it.
/// A disk that isn't there, or that qemu-img can't read for another reason, is not in use. A raw one that
/// can't be looked at may be.
pub(crate) fn disk_in_use(disk: &str, format: DiskFormat, in_use: &str) -> Option<Failure> {
    if format == DiskFormat::Raw || names_data_file(disk, format) {
        let disk = Path::new(disk);
        return hold(disk).err().map(|why| why.failure(disk, in_use));
    }
    match look("qemu-img", LOOK_SECONDS, disk, format) {
        // A program that has it open has locks on it, whatever is wrong with what is in it.
        Ok(looked) if looked.status.success() => None,
        Ok(looked) => in_use_by(&looked, disk, in_use)
            .or_else(|| hold(Path::new(disk)).err().map(|why| why.failure(Path::new(disk), in_use))),
        Err(why) => Some(Failure(format!("Whether {disk} is in use could not be asked: {why}."))),
    }
}

/// What a [`look`] says of it. One that did not come to its end says nothing, so the disk may be in use.
fn in_use_by(looked: &Output, disk: &str, in_use: &str) -> Option<Failure> {
    if looked.status.code() == Some(TIMED_OUT) {
        return Some(Failure(format!(
            "Whether {disk} is in use could not be read, as its drive doesn't answer."
        )));
    }
    // The disk's own path is in there too, and can have any word in it.
    let locked = !looked.status.success() && String::from_utf8_lossy(&looked.stderr).contains(HELD_BY_QEMU);
    locked.then(|| Failure::new(in_use))
}

/// Says why this machine's files can't go now. A running VM or task still needs them, and so does
/// another program that has the disk open to write.
pub(crate) fn removal_problem(context: &Context, machine: &Machine) -> Option<Failure> {
    let current = status(context, machine);
    let busy = current.state != State::Off || current.busy;
    busy.then(|| Failure::new(SHUT_DOWN_FIRST))
        .or_else(|| {
            crate::processes::another_has_its_disk(context, machine, None).then(|| Failure::new(DISK_IN_USE))
        })
        .or_else(|| crate::qcow2::close_leftovers(context, machine).err())
        .or_else(|| {
            crate::processes::another_has_its_disk(context, machine, None).then(|| Failure::new(DISK_IN_USE))
        })
        .or_else(|| disk_in_use(&machine.disk, DiskFormat::of_main(machine), DISK_IN_USE))
}

/// Whether an extra disk is in one of the machine's own folders, the one its disk has on another drive
/// included. Any other is not the machine's alone.
fn is_in_own_folders(context: &Context, machine: &Machine, disk: &str) -> bool {
    Path::new(disk).starts_with(machine.folder(context)) || is_beside_far_disk(machine, disk)
}

/// Whether it is in the folder the machine's disk has on another drive.
fn is_beside_far_disk(machine: &Machine, disk: &str) -> bool {
    !machine.disk_folder.is_empty() && Path::new(disk).starts_with(&machine.disk_folder)
}

/// Holds the machine's raw disks that go with it when it is deleted: its own, those in its folder and
/// those of its snapshots.
pub(crate) fn hold_disks_to_delete(context: &Context, machine: &Machine) -> Result<Vec<HeldDisk>> {
    let folder = machine.folder(context);
    let mut held = hold_raw_disks(machine, |disk| Path::new(disk).starts_with(&folder))?;
    held.extend(hold_snapshot_disks(context, machine)?);
    Ok(held)
}

pub(crate) fn hold_snapshot_disks(context: &Context, machine: &Machine) -> Result<Vec<HeldDisk>> {
    let held =
        |disk: String| hold(Path::new(&disk)).map_err(|why| why.failure(Path::new(&disk), DISK_IN_USE));
    snapshot_disks(context, machine)?.into_iter().map(held).collect()
}

/// Holds all of the machine's disks, so that no VM starts with one until this is dropped, whichever program
/// starts it. For whoever has no more use for qemu-img, which wouldn't open the qcow2 ones either.
pub(crate) fn hold_every_disk(context: &Context, machine: &Machine) -> Result<Vec<HeldDisk>> {
    let mut held = hold_disks(machine, |_| true)?;
    held.extend(hold_snapshot_disks(context, machine)?);
    Ok(held)
}

/// Holds the machine's own disk and the extra ones that are `wanted`, as far as they are raw, so that no VM
/// starts with one until this is dropped. qcow2 disks are left out: qemu-img, which works on those, has locks
/// of its own.
fn hold_raw_disks(machine: &Machine, wanted: impl Fn(&str) -> bool) -> Result<Vec<HeldDisk>> {
    let is_raw = |disk: &str| DiskFormat::of(machine, disk) == DiskFormat::Raw;
    hold_disks(machine, |disk| is_raw(disk) && (disk == machine.disk || wanted(disk)))
}

/// Holds those of the machine's disks that are `wanted`. Refuses if one is in use.
fn hold_disks(machine: &Machine, wanted: impl Fn(&str) -> bool) -> Result<Vec<HeldDisk>> {
    let extra = machine.extra_disks.iter().map(|disk| disk.path.as_str());
    let mut seen = Vec::new();
    std::iter::once(machine.disk.as_str())
        .chain(extra)
        .filter(|disk| wanted(disk))
        // A file two of the machine's disks lead to can't be held twice.
        .filter(|disk| {
            let file = fs::metadata(disk).ok().map(|found| (found.dev(), found.ino()));
            let again = file.is_some() && seen.contains(&file);
            seen.push(file);
            !again
        })
        .map(|disk| hold(Path::new(disk)).map_err(|why| why.failure(Path::new(disk), DISK_IN_USE)))
        .collect()
}

/// `path` in the copy's folder, if it was in the original's.
fn rerooted(path: &str, from: &Path, to: &Path) -> String {
    match Path::new(path).strip_prefix(from) {
        Ok(inside) if !path.is_empty() => to.join(inside).to_string_lossy().into_owned(),
        _ => path.to_owned(),
    }
}

/// Whether one of the machine's extra disks is the file of this name in its folder.
fn is_extra_disk(machine: &Machine, folder: &Path, name: &str) -> bool {
    machine.extra_disks.iter().any(|disk| Path::new(&disk.path) == folder.join(name))
}

/// What the copy's disk is called in its folder where it can't keep its name: the usual, unless an extra
/// disk that is copied along has it.
fn own_disk_name(source: &Machine, from: &Path) -> String {
    let usual = if is_raw(source) { RAW_DISK_FILE } else { DISK_FILE };
    if !is_extra_disk(source, from, usual) {
        return usual.to_owned();
    }
    let ending = usual.trim_start_matches("disk");
    let mut names = (2u32..).map(|number| format!("disk-{number}{ending}"));
    names.find(|name| !from.join(name).exists()).unwrap_or_default()
}

/// The copy's settings: the original's, with its own id, folder, disk and MAC.
fn copy_of(context: &Context, source: &Machine, name: &str, throwaway: bool) -> Machine {
    let id = new_id(context, name);
    let (from, to) = (source.folder(context), context.paths.machines.join(&id));
    let own_disk = own_disk_name(source, &from);
    let disk_name = Path::new(&source.disk).file_name().map_or((&own_disk).into(), |name| name.to_owned());
    let (disk, disk_folder) = match Path::new(&source.disk_folder).parent() {
        Some(place) if !source.disk_folder.is_empty() => {
            let folder = place.join(&id);
            (folder.join(disk_name).to_string_lossy().into_owned(), folder.to_string_lossy().into_owned())
        }
        _ if Path::new(&source.disk).starts_with(&from) => {
            (rerooted(&source.disk, &from, &to), String::new())
        }
        // An imported machine's disk is outside its folder, and the copy's is in its own.
        _ => (to.join(&own_disk).to_string_lossy().into_owned(), String::new()),
    };
    let vars = match source.vars.as_str() {
        "" => String::new(),
        inside if Path::new(inside).starts_with(&from) => rerooted(inside, &from, &to),
        _ => to.join(FIRMWARE_FILE).to_string_lossy().into_owned(),
    };
    let extra_disks = source
        .extra_disks
        .iter()
        .filter(|disk| is_in_own_folders(context, source, &disk.path))
        .map(|disk| match Path::new(&disk.path).starts_with(&from) {
            true => rerooted(&disk.path, &from, &to),
            false => rerooted(&disk.path, Path::new(&source.disk_folder), Path::new(&disk_folder)),
        })
        .map(|path| crate::machine::ExtraDisk { path, made: true })
        .collect();
    Machine {
        id,
        read_from: ReadFrom::default(),
        name: name.trim().to_owned(),
        disk,
        disk_folder,
        vars,
        iso: rerooted(&source.iso, &from, &to),
        opencore: rerooted(&source.opencore, &from, &to),
        android_data: rerooted(&source.android_data, &from, &to),
        mac: unused_mac(context),
        drives: Vec::new(),
        system_drive: None,
        pci_devices: Vec::new(),
        extra_disks,
        start_with_pc: false,
        throwaway: source.throwaway || throwaway,
        // `allow_mcp` stays as it is, so a program that made a throwaway copy can use it. What reaches
        // further, into the guest's commands and this PC's folders, was allowed for the original alone.
        allow_mcp_exec: false,
        allow_mcp_admin: false,
        mcp_folders: Vec::new(),
        mcp_cp_max_mib: None,
        ..source.clone()
    }
}

/// What the disk takes on its drive.
pub(crate) fn taken_gib(path: &str) -> f64 {
    fs::metadata(path).map_or(0.0, |found| (found.blocks() * SECTOR_BYTES) as f64 / GIB as f64)
}

/// Whether a file next to `disk` can be copied into `place` by sharing its blocks. Matches the
/// source's `+C` (`FS_NOCOW_FL`) flag on both empty probe files before testing `FICLONE` so btrfs
/// reflinks succeed even when the source and destination folders differ in NOCOW defaults.
fn shares_blocks(disk: &Path, place: &Path) -> bool {
    let Some(folder) = disk.parent() else { return false };
    let hex = random_hex::<PROBE_RANDOM_BYTES>();
    let (probe, copy) =
        (folder.join(format!("{PROBE_PREFIX}{hex}")), place.join(format!("{PROBE_PREFIX}{hex}-copy")));
    let cloned = (|| {
        let mut probe_file = OpenOptions::new().read(true).write(true).create_new(true).open(&probe).ok()?;
        if let Ok(disk_file) = File::open(disk) {
            match_nocow_flag(&probe_file, &disk_file);
        }
        probe_file.write_all(&vec![0u8; PROBE_BYTES]).ok()?;
        let copy_file = OpenOptions::new().write(true).create_new(true).open(&copy).ok()?;
        match_nocow_flag(&copy_file, &probe_file);
        Some(ioctl_ficlone(&copy_file, &probe_file).is_ok())
    })()
    .unwrap_or(false);
    let _ = fs::remove_file(&probe);
    let _ = fs::remove_file(&copy);
    cloned
}

/// The folder the copy's disk goes in.
fn disk_place(copy: &Machine) -> PathBuf {
    Path::new(&copy.disk).parent().map(Path::to_owned).unwrap_or_default()
}

/// The disks of a raw machine's snapshots. A qcow2 holds its own.
pub(crate) fn snapshot_disks(context: &Context, machine: &Machine) -> Result<Vec<String>> {
    if !is_raw(machine) {
        return Ok(Vec::new());
    }
    let snapshots = read_snapshots(context, machine)?;
    let disk = |tag: &str| snapshot_file(context, machine, tag, DISK_SUFFIX).to_string_lossy().into_owned();
    Ok(snapshots.iter().map(|snapshot| disk(&snapshot.tag)).collect())
}

/// What a copy's disks take, all of them, and where that has to be free: in each folder, what the ones
/// that go there take on its drive, but for those whose blocks can be shared.
fn disk_costs(context: &Context, source: &Machine, place: &Path) -> Result<(f64, Vec<(PathBuf, f64)>)> {
    let machines = &context.paths.machines;
    let extra = source.extra_disks.iter().map(|disk| disk.path.as_str());
    let extra = extra.filter(|disk| is_in_own_folders(context, source, disk)).map(|disk| {
        let near = Path::new(disk).starts_with(source.folder(context));
        (disk, if near { machines.as_path() } else { place })
    });
    // A raw disk's snapshots are files beside it, each as large as what was on the disk then.
    let kept = snapshot_disks(context, source)?;
    let kept = kept.iter().map(|disk| (disk.as_str(), machines.as_path()));
    let mut whole = 0.0;
    let mut needed: Vec<(PathBuf, f64)> = Vec::new();
    for (disk, folder) in std::iter::once((source.disk.as_str(), place)).chain(extra).chain(kept) {
        let gib = taken_gib(disk);
        whole += gib;
        if shares_blocks(Path::new(disk), folder) {
            continue;
        }
        let drive = |folder: &Path| fs::metadata(folder).ok().map(|found| found.dev());
        match needed.iter_mut().find(|(other, _)| drive(other) == drive(folder)) {
            Some((_, needed)) => *needed += gib,
            None => needed.push((folder.to_owned(), gib)),
        }
    }
    Ok((whole, needed))
}

/// What a copy of `source` called `name` would be, or why there can't be one. Nothing is made.
/// A throwaway copy starts clean every time, from the disk as it is now.
pub fn plan_duplicate(
    context: &Context,
    source: &Machine,
    name: &str,
    throwaway: bool,
) -> Result<DuplicatePlan> {
    if name.trim().is_empty() {
        return Err(Failure::new("The copy needs a name."));
    }
    if throwaway {
        crate::qcow2::check_throwaway(source)?;
    }
    if let Some(problem) = refusal(context, source) {
        return Err(problem);
    }
    let copy = copy_of(context, source, name, throwaway);
    if let Some(problem) = copy.problems(max_vram_gib_for(context, &copy)).into_iter().next() {
        return Err(Failure(problem));
    }
    // The disk's own folder on another drive is made beside the original's.
    let place = if copy.disk_folder.is_empty() {
        context.paths.machines.clone()
    } else {
        let place = disk_place(&copy).parent().map(Path::to_owned).unwrap_or_default();
        if !place.is_dir() {
            return Err(Failure(format!("{} is not there. Is its drive plugged in?", place.display())));
        }
        if Path::new(&copy.disk_folder).exists() {
            return Err(Failure(format!("{} is already there. Choose another name.", copy.disk_folder)));
        }
        place
    };
    fs::create_dir_all(&place)?;
    let (disk_gib, needed) = disk_costs(context, source, &place)?;
    for (folder, gib) in &needed {
        let free = free_gib(folder)?;
        if free < gib + SPARE_GIB {
            return Err(Failure(format!(
                "The copy needs {:.0} GiB free in {}, and there is {free:.0} GiB.",
                (gib + SPARE_GIB).ceil(),
                folder.display()
            )));
        }
    }
    let extra = source.extra_disks.iter().map(|disk| &disk.path);
    Ok(DuplicatePlan {
        copy,
        shares_blocks: needed.is_empty(),
        disk_gib,
        disks_left_out: extra.filter(|disk| !is_in_own_folders(context, source, disk)).cloned().collect(),
        drives_left_out: source.drives.len(),
        pci_devices_left_out: source.pci_devices.len(),
        delete_when_stopped: false,
        lease: None,
    })
}

/// A copy, an import or a new machine being built, and the lock that says its task is still at it.
pub(crate) struct Staging {
    pub(crate) root: PathBuf,
    /// Where the disk is built if it goes on another drive.
    other: Option<OtherDrive>,
    _lock: Lock,
}

impl Staging {
    pub(crate) fn folder(&self) -> PathBuf {
        self.root.join(STAGED_FOLDER)
    }

    /// Nothing if the copy's name is another's by now: see [`crate::new_folder`].
    pub(crate) fn new(context: &Context, copy: &Machine) -> Result<Option<Self>> {
        let root = staging_root(context).join(&copy.id);
        let Some(lock) = Self::take(context, &root)? else { return Ok(None) };
        let mut staging = Self { root, other: None, _lock: lock };
        let begun = staging.begin(context, copy);
        if !matches!(begun, Ok(true)) {
            staging.take_away(context);
        }
        Ok(begun?.then_some(staging))
    }

    fn begin(&mut self, context: &Context, copy: &Machine) -> Result<bool> {
        if copy.folder(context).exists() {
            return Ok(false);
        }
        fs::create_dir(self.folder())?;
        if !copy.disk_folder.is_empty() {
            let made = OtherDrive::make(Path::new(&copy.disk_folder))?;
            // Noted once it is there, as a sweep goes by which folder it is.
            made.note(&self.root).inspect_err(|_| made.remove())?;
            self.other = Some(made);
        }
        Ok(true)
    }

    /// What is built, as a machine in a context of its own: its folder is here, and so are its files.
    pub(crate) fn as_a_machine(&self, context: &Context, copy: &Machine) -> (Context, Machine) {
        let mut there = context.clone();
        there.paths.machines.clone_from(&self.root);
        let (from, to) = (copy.folder(context), self.folder());
        let inside = |path: &str| rerooted(path, &from, &to);
        let mut built = Machine {
            id: STAGED_FOLDER.to_owned(),
            disk: inside(&copy.disk),
            vars: inside(&copy.vars),
            iso: inside(&copy.iso),
            opencore: inside(&copy.opencore),
            android_data: inside(&copy.android_data),
            ..copy.clone()
        };
        if let Some(other) = &self.other {
            built.disk = rerooted(&copy.disk, Path::new(&copy.disk_folder), &other.path);
            built.disk_folder = other.path.to_string_lossy().into_owned();
        }
        (there, built)
    }

    /// Puts what was built in place: its disk on another drive first, then the machine, which the library sees
    /// from then on.
    pub(crate) fn put_in_place(&self, context: &Context, copy: &Machine) -> Result<()> {
        if let Some(other) = &self.other {
            put_in_its_place(&other.path, Path::new(&copy.disk_folder))?;
        }
        put_in_its_place(&self.folder(), &copy.folder(context)).inspect_err(|_| {
            // Back to where it goes with the rest.
            if let Some(other) = &self.other {
                let _ = fs::rename(&copy.disk_folder, &other.path);
            }
        })
    }

    /// Takes away what is still here, which after [`Staging::put_in_place`] is nothing of the machine.
    pub(crate) fn take_away(&self, context: &Context) {
        if let Some(other) = &self.other {
            other.remove();
        }
        let _ = fs::remove_dir_all(&self.root);
        let _ = fs::remove_dir(staging_root(context));
    }

    /// Makes `root` and has its lock, unless somebody has one of that name. Another copy that has ended takes
    /// the folder that all are in away if it finds nothing there, and a sweep one that has no owner yet.
    fn take(context: &Context, root: &Path) -> Result<Option<Lock>> {
        fs::create_dir_all(staging_root(context))?;
        let file = root.join(LOCK_FILE);
        let made = fs::create_dir(root).and_then(|()| File::create(&file));
        let lock = match made {
            Err(why) if matches!(why.kind(), ErrorKind::AlreadyExists | ErrorKind::NotFound) => {
                return Ok(None);
            }
            made => made?,
        };
        Ok(left_over::take(lock, &file))
    }

    /// Where an extra disk of the copy's is built. None for one whose way there isn't plain.
    fn extra_disk(&self, copy: &Machine, context: &Context, disk: &str) -> Option<PathBuf> {
        let (home, staged) = match &self.other {
            Some(other) if is_beside_far_disk(copy, disk) => {
                (PathBuf::from(&copy.disk_folder), other.path.clone())
            }
            _ => (copy.folder(context), self.folder()),
        };
        let inside = Path::new(disk).strip_prefix(home).ok()?;
        let plain = inside.components().all(|part| matches!(part, Component::Normal(_)));
        plain.then(|| staged.join(inside))
    }

    /// Where the disk is built.
    fn disk(&self, copy: &Machine, context: &Context) -> PathBuf {
        let name = Path::new(&copy.disk).file_name().unwrap_or_default();
        match &self.other {
            Some(other) => other.path.join(name),
            None => self
                .folder()
                .join(Path::new(&copy.disk).strip_prefix(copy.folder(context)).unwrap_or(name.as_ref())),
        }
    }
}

/// Copies one file, sharing its blocks where the drive can, keeping what it's allowed to be.
fn copy_file(from: &Path, to: &Path) -> Result<()> {
    if fs::metadata(from)?.len() < BIG_FILE_BYTES {
        fs::copy(from, to)?;
        return Ok(());
    }
    copy_with_cp(from, to)
}

/// A disk goes this way whatever its size, as it may be nearly all holes, which stay holes.
/// Tries a direct `FICLONE` with matched `+C` (`FS_NOCOW_FL`) first so btrfs reflinks succeed
/// across mixed COW/NOCOW directories, falling back to `cp --reflink=auto --preserve=mode`.
fn copy_with_cp(from: &Path, to: &Path) -> Result<()> {
    let mode = fs::metadata(from)?.mode() & 0o7777;
    if let Ok(src) = File::open(from)
        && let Ok(dst) = OpenOptions::new().write(true).create_new(true).mode(mode).open(to)
    {
        match_nocow_flag(&dst, &src);
        if ioctl_ficlone(&dst, &src).is_ok() {
            fs::set_permissions(to, fs::Permissions::from_mode(mode))?;
            return Ok(());
        }
        drop(dst);
        let _ = fs::remove_file(to);
    }
    let done = Command::new("cp")
        .args(["--reflink=auto", "--preserve=mode"])
        .arg("--")
        .arg(from)
        .arg(to)
        .output()?;
    if !done.status.success() {
        let said = String::from_utf8_lossy(&done.stderr);
        return Err(Failure(format!("{} could not be copied: {}", from.display(), said.trim())));
    }
    Ok(())
}

/// Copies a folder and what is in it, but for `skipped` at its top and the files `left_out`. A link
/// isn't followed: what it leads to isn't the machine's own.
fn copy_folder(
    context: &Context,
    from: &Path,
    to: &Path,
    skipped: &[&str],
    left_out: &[PathBuf],
) -> Result<()> {
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let name = entry.file_name();
        let (path, target) = (entry.path(), to.join(&name));
        let kind = entry.file_type()?;
        if skipped.iter().any(|skip| name == *skip) || left_out.contains(&path) {
            continue;
        }
        if kind.is_symlink() {
            let _ = write_log(context, &format!("A copy left out the link {}", path.display()));
        } else if kind.is_dir() {
            fs::create_dir(&target)?;
            fs::set_permissions(&target, fs::Permissions::from_mode(entry.metadata()?.mode()))?;
            copy_folder(context, &path, &target, &[], left_out)?;
        } else {
            copy_file(&path, &target)?;
        }
    }
    Ok(())
}

/// Refuses to copy a disk whose header names other files than the original's settings do, as the
/// copy's settings name the same ones.
fn check_backing_files(source: &Machine) -> Result<()> {
    if is_raw(source) {
        return Ok(());
    }
    check_before_use(&source.disk, &source.backing_files, "The copy was not made")
}

/// The copy names the backing file the original's settings name, if there is one, by its full path,
/// so it reads the same file the original does from its own folder.
fn keep_backing_file(source: &Machine, copy: &Path) -> Result<()> {
    let Some(backing) = source.backing_files.first().filter(|_| !is_raw(source)) else { return Ok(()) };
    let done = Command::new("qemu-img")
        .args(["rebase", "-u", "-f", "qcow2", "-F", &backing.format, "-b", &backing.path])
        .arg(copy)
        .output()?;
    if !done.status.success() {
        return Err(Failure(format!(
            "The copy's disk could not name its backing file: {}",
            String::from_utf8_lossy(&done.stderr).trim()
        )));
    }
    Ok(())
}

/// Refuses a copy whose settings name a disk that didn't come along, or one file as two disks.
fn check_disks(context: &Context, copy: &Machine, staging: &Staging) -> Result<()> {
    let mut disks = vec![(Path::new(&copy.disk), Some(staging.disk(copy, context)))];
    let extra = copy.extra_disks.iter().map(|disk| &disk.path);
    disks.extend(extra.map(|disk| (Path::new(disk), staging.extra_disk(copy, context, disk))));
    let mut found = Vec::new();
    for (disk, file) in disks {
        let name = disk.file_name().unwrap_or_default().display();
        let there = file.and_then(|file| fs::symlink_metadata(file).ok()).filter(fs::Metadata::is_file);
        let Some(there) = there else {
            return Err(Failure(format!("The copy was not made, as the VM's disk {name} is missing.")));
        };
        let file = (there.dev(), there.ino());
        if found.contains(&file) {
            return Err(Failure(format!("The copy was not made, as {name} would be two of its disks.")));
        }
        found.push(file);
    }
    Ok(())
}

/// Copies the extra disks the machine has beside its disk on another drive. Those in its folder come
/// with the folder.
fn copy_far_disks(context: &Context, source: &Machine, copy: &Machine, staging: &Staging) -> Result<()> {
    let near = source.folder(context);
    let far = source.extra_disks.iter().map(|disk| disk.path.as_str());
    for disk in far.filter(|disk| is_beside_far_disk(source, disk) && !Path::new(disk).starts_with(&near)) {
        let copied = rerooted(disk, Path::new(&source.disk_folder), Path::new(&copy.disk_folder));
        // One that is missing or oddly named is refused with the rest of them.
        let Some(target) = staging.extra_disk(copy, context, &copied).filter(|_| Path::new(disk).is_file())
        else {
            continue;
        };
        if let Some(folder) = target.parent() {
            fs::create_dir_all(folder)?;
        }
        if target.exists() {
            return Err(Failure(format!("The copy was not made, as {disk} would be two of its disks.")));
        }
        copy_with_cp(Path::new(disk), &target)?;
    }
    Ok(())
}

/// What of the machine's folder is no part of the machine as it is, and goes in no copy and no export: any disk
/// that isn't one of its own, snapshots of such a disk, and what only its own next task needs.
pub(crate) fn no_part_of_it(context: &Context, machine: &Machine) -> Result<Vec<PathBuf>> {
    let is_attached = |file: &PathBuf| machine.extra_disks.iter().any(|disk| Path::new(&disk.path) == file);
    let mut found = others_in_folder(context, machine)?;
    found.retain(|file| !is_attached(file));
    found.extend(files_of_others(context, machine)?);
    found.extend(crate::own_files::notes(context, machine));
    found.extend(crate::lease::file_in(&machine.folder(context))?);
    Ok(found)
}

/// The copy's files, all in the staging folder.
fn build(
    context: &Context,
    task: &Task,
    source: &Machine,
    plan: &DuplicatePlan,
    staging: &Staging,
    waiting_before: bool,
) -> Result<()> {
    let copy = &plan.copy;
    let staged_disk = staging.disk(copy, context);
    let gib = plan.disk_gib;
    task.step(&if plan.shares_blocks {
        "Copying the disk".to_owned()
    } else {
        format!("Copying the disk, {gib:.1} GiB")
    });
    check_backing_files(source)?;
    copy_with_cp(Path::new(&source.disk), &staged_disk)?;
    keep_backing_file(source, &staged_disk)?;
    copy_far_disks(context, source, copy, staging)?;
    task.step("Copying the machine's files");
    let from = source.folder(context);
    if from.is_dir() {
        fs::set_permissions(staging.folder(), fs::metadata(&from)?.permissions())?;
        let mut files = no_part_of_it(context, source)?;
        files.push(PathBuf::from(&source.disk));
        if plan.goes_again() {
            // Somebody's own of that name stays with the original.
            files.push(from.join(crate::lease::LEASE_FILE));
        }
        // Nor an earlier one of any size, whose name the copy's disk can have, unless it is an extra one.
        let earlier =
            [DISK_FILE, RAW_DISK_FILE].into_iter().filter(|name| !is_extra_disk(source, &from, name));
        files.extend(earlier.map(|name| from.join(name)));
        copy_folder(context, &from, &staging.folder(), &NOT_COPIED, &files)?;
    }
    check_disks(context, copy, staging)?;
    if !source.vars.is_empty() && !Path::new(&source.vars).starts_with(&from) {
        fs::copy(&source.vars, staging.folder().join(FIRMWARE_FILE))?;
    }
    if copy.throwaway && !source.throwaway {
        crate::throwaway::keep_notes(&staging.folder())?;
    }
    let token_file = staging.folder().join(copy.token_file(context).file_name().unwrap_or_default());
    if !waiting_before {
        // The original's waiting token was made by this duplicate, while it was off, so no guest can
        // have it yet. The copy plans one of its own, and moves to it in one change, not two.
        let _ = fs::remove_file(next_token_file_at(&token_file));
    }
    plan_token_change_at(&token_file)?;
    crate::actions::copy_identity::plan_at(&staging.folder(), copy.kind)?;
    if let Some(problem) = copy.problems(max_vram_gib_for(context, copy)).into_iter().next() {
        return Err(Failure(problem));
    }
    write_json(&staging.folder().join(MACHINE_FILE), copy)?;
    if plan.goes_again() {
        // Last, as it holds for the settings as they are now.
        crate::lease::write(&staging.folder(), &copy.id, plan.lease.as_deref(), plan.delete_when_stopped)?;
    }
    Ok(())
}

/// Builds the copy and puts it in place, with the original's disks held.
fn make(
    context: &Context,
    task: &Task,
    source: &Machine,
    plan: &DuplicatePlan,
    staging: &Staging,
) -> Result<()> {
    let _held = hold_raw_disks(source, |disk| is_in_own_folders(context, source, disk))?;
    let _snapshots = hold_snapshot_disks(context, source)?;
    // A waiting token from before may be the original guest's already, after a change cut short, so
    // the copy keeps it to reach its guest, and both move on from it once more.
    let waiting_before = crate::token_change::next_token_file(context, source).exists();
    // Before the copy, so a crash once it's in place can't leave the original on the shared token.
    // A copy that then fails costs the original no more than a change of token it didn't need.
    crate::token_change::plan_token_change(context, source)?;
    build(context, task, source, plan, staging, waiting_before)?;
    staging.put_in_place(context, &plan.copy)
}

/// The duplicate task, by its words: the copy's name, which can be any, and after it what the copy is to be.
pub(crate) fn run(task: &mut Task, words: &[String]) -> Result<()> {
    let (name, rest) = words.split_first().map_or(("", words), |(name, rest)| (name.as_str(), rest));
    let said = |word: &str| rest.iter().any(|given| given == word);
    duplicate_for(task, name, said(THROWAWAY_WORD), said(DELETE_WORD), crate::lease::said(rest))
}

/// Makes the copy called `name`. The original is only read, but for a new token
/// its guest is moved to at its next start.
pub fn duplicate(task: &mut Task, name: &str, throwaway: bool, delete_when_stopped: bool) -> Result<()> {
    duplicate_for(task, name, throwaway, delete_when_stopped, None)
}

/// The same for a program that gets `lease` for the copy, which is a throwaway then.
fn duplicate_for(
    task: &mut Task,
    name: &str,
    throwaway: bool,
    delete_when_stopped: bool,
    lease: Option<&str>,
) -> Result<()> {
    let (context, source) = (task.context, task.machine.clone());
    sweep_abandoned(context);
    if delete_when_stopped && !throwaway {
        return Err(Failure::new("Only a throwaway copy can be deleted once it has stopped."));
    }
    if lease.is_some_and(|lease| !throwaway || !crate::lease::is_lease(lease)) {
        return Err(Failure::new(NO_LEASE));
    }
    let plan = || {
        let plan = plan_duplicate(context, &source, name, throwaway)?;
        let plan = DuplicatePlan { delete_when_stopped, lease: lease.map(str::to_owned), ..plan };
        plan.check_goes_again(context)?;
        Ok(plan)
    };
    let (plan, staging) = with_a_free_name(plan, |plan| Staging::new(context, &plan.copy))?;
    let made = make(context, task, &source, &plan, &staging);
    staging.take_away(context);
    made?;
    let _ = write_log(context, &format!("{} was copied to {}", source.id, plan.copy.id));
    for disk in &plan.disks_left_out {
        let _ = write_log(context, &format!("Its disk {disk} was not copied"));
    }
    Ok(())
}

#[cfg(test)]
mod tests;
