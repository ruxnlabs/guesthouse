//! Extra virtual disks and mounting an ISO on machines that have an AHCI controller.
//!
//! Host drives and extra virtual disks share the free ports on the machine's SATA/AHCI controller
//! (`MAX_DRIVES`). Snapshots and Throwaway apply to the main disk only.

use crate::context::Context;
use crate::cut;
use crate::disk_image::backing::{check_before_use, checked_chain};
use crate::disk_image::format::DiskFormat;
use crate::disk_image::header::looks_like_qcow2;
use crate::disk_image::hold::hold;
use crate::disk_image::whole::{make_empty, put_in_new_place};
use crate::disk_image::{NOT_LARGER, disk_info, disk_size_gib, lengthen};
use crate::disk_users::{self, But, is_same_file};
use crate::duplicate::{disk_in_use, disk_is_free, is_being_built};
use crate::failure::{Failure, Result};
use crate::host::GIB;
use crate::library::{MAX_DISK_GIB, MIN_PLAIN_DISK_GIB};
use crate::machine::{ExtraDisk, Kind, MACHINE_FILE, MAX_DRIVES, Machine, load_all, load_known};
use crate::machine_save::Held;
use crate::native_limits::{check_growing, disk_ending, raw_problem};
use crate::own_files::{self, FileId, KnownFile, Unfinished};
use crate::processes::running_vms;
use crate::tasks::{State, status};
use crate::which_machine::WhichMachine;
use std::fs;
use std::path::{Path, PathBuf};

const SHUT_DOWN_FIRST: &str = "Shut the VM down first.";
const IN_USE: &str = "That disk is in use by a running VM.";
const PART_SUFFIX: &str = ".part";

/// Whether a machine's QEMU has an AHCI/SATA controller and drivers for extra virtual disks.
pub fn can_have_extra_disks(machine: &Machine) -> bool {
    machine.kind != Kind::Linux && !machine.android()
}

/// Whether a user can choose an ISO to mount as a DVD on this machine.
pub fn can_mount_iso(machine: &Machine) -> bool {
    machine.kind != Kind::Linux && !machine.android() && !machine.macos()
}

fn ensure_off(context: &Context, machine: &Machine) -> Result<()> {
    let found = status(context, machine);
    if found.state != State::Off || found.busy {
        return Err(Failure::new(SHUT_DOWN_FIRST));
    }
    Ok(())
}

fn ensure_ready_for_change(context: &Context, machine: &Machine, what: &str) -> Result<()> {
    if machine.installing {
        return Err(Failure(format!("{what} can be changed once the install finishes.")));
    }
    ensure_off(context, machine)
}

/// Sets the ISO file mounted as the guest's optical drive (`cd0`) while the machine is off.
pub fn mount_iso(context: &Context, machine: &mut Machine, path: &str) -> Result<()> {
    machine.change(context, |machine| {
        if !can_mount_iso(machine) {
            return Err(Failure::new("An ISO can only be mounted on a Windows or plain machine."));
        }
        ensure_ready_for_change(context, machine, "The ISO")?;
        let file = Path::new(path);
        if !file.is_absolute() {
            return Err(Failure(format!("{path} must be a full path on this PC.")));
        }
        if !file.is_file() {
            return Err(Failure(format!("{path} is not a file on this PC.")));
        }
        path.clone_into(&mut machine.iso);
        Ok(())
    })
}

fn ensure_slot_available(machine: &Machine) -> Result<()> {
    if !can_have_extra_disks(machine) {
        return Err(Failure::new("Virtual disks are not supported on this kind of machine."));
    }
    if machine.drives.len() + machine.extra_disks.len() >= MAX_DRIVES {
        return Err(Failure(format!("A machine can have {MAX_DRIVES} drives at most.")));
    }
    Ok(())
}

fn target_folder(context: &Context, machine: &Machine, folder: Option<&Path>) -> Result<PathBuf> {
    if let Some(dir) = folder {
        if !dir.is_absolute() {
            return Err(Failure(format!("{} must be a full path on this PC.", dir.display())));
        }
        if !dir.is_dir() {
            return Err(Failure(format!("{} is not a folder on this PC.", dir.display())));
        }
        return Ok(dir.to_owned());
    }
    if !machine.disk_folder.is_empty() {
        return Ok(PathBuf::from(&machine.disk_folder));
    }
    Ok(machine.folder(context))
}

fn next_disk_path(machine: &Machine, folder: &Path) -> PathBuf {
    for number in 2u32.. {
        let candidate = folder.join(format!("disk-{number}{}", disk_ending(machine)));
        let text = candidate.to_string_lossy();
        let taken = candidate.exists()
            || machine.disk == text.as_ref()
            || machine.extra_disks.iter().any(|disk| disk.path == text.as_ref());
        if !taken {
            return candidate;
        }
    }
    unreachable!("unbounded range")
}

fn ensure_room_for_disk(context: &Context, machine: &Machine) -> Result<()> {
    ensure_ready_for_change(context, machine, "Virtual disks")?;
    ensure_slot_available(machine)
}

/// Creates a new standalone virtual disk and attaches it to the machine.
///
/// It is made under a name of its own. It gets the one it is known by with the settings held, so nobody
/// finds it before it is the machine's.
pub fn add_virtual_disk(
    context: &Context,
    machine: &mut Machine,
    gib: u32,
    folder: Option<&Path>,
) -> Result<ExtraDisk> {
    ensure_room_for_disk(context, machine)?;
    if !(MIN_PLAIN_DISK_GIB..=MAX_DISK_GIB).contains(&gib) {
        return Err(Failure(format!(
            "The disk size must be a whole number from {MIN_PLAIN_DISK_GIB} to {MAX_DISK_GIB} GiB."
        )));
    }
    let dir = target_folder(context, machine, folder)?;
    fs::create_dir_all(&dir)?;
    check_not_being_built(context, &dir)?;
    let format = DiskFormat::for_new(machine);
    let made = own_files::begin(context, machine, &dir.join("disk"), PART_SUFFIX)?;
    let added = make_empty(&made.file.path, format, u64::from(gib) * GIB)
        .map_err(|failure| Failure(format!("The virtual disk could not be made: {}", failure.0)))
        .and_then(|()| put_in_machine(context, machine, &made, &dir, format));
    if added.is_err() {
        made.give_up();
    }
    added
}

fn check_not_being_built(context: &Context, path: &Path) -> Result<()> {
    if !is_being_built(context, path)? {
        return Ok(());
    }
    Err(Failure(format!(
        "{} is where a machine is being made, or was when that was cut short, and goes with it.",
        path.display()
    )))
}

/// Gives the disk `made` its name in `dir` and the machine the disk, or takes away what is still nobody's.
fn put_in_machine(
    context: &Context,
    machine: &mut Machine,
    made: &Unfinished,
    dir: &Path,
    format: DiskFormat,
) -> Result<ExtraDisk> {
    let mut held = Held::of(context, &machine.which())?;
    ensure_room_for_disk(context, &held.machine)?;
    check_format(&held.machine, format)?;
    let path = next_disk_path(&held.machine, dir);
    let added = ExtraDisk { path: path.to_string_lossy().into_owned(), made: true };
    held.machine.extra_disks.push(added.clone());
    made.is_to_be(&path, &held.machine.folder(context).join(MACHINE_FILE))?;
    let mut put = || {
        cut::io()?;
        put_in_new_place(&made.file.path, &path)?;
        cut::io()?;
        held.save()
    };
    // It can have its name by the time either of them fails.
    if let Err(failure) = put() {
        if disk_users::check_file(context, &path, But::Nobody).is_ok() {
            KnownFile { path, id: made.file.id.clone() }.remove();
        }
        return Err(failure);
    }
    cut::point();
    // While nobody can take the disk off the machine.
    made.end();
    *machine = held.release();
    Ok(added)
}

/// Refuses a disk that was made or looked at as `format` for a machine that has gone to its other backend.
fn check_format(machine: &Machine, format: DiskFormat) -> Result<()> {
    if DiskFormat::for_new(machine) == format {
        return Ok(());
    }
    Err(Failure::new("The machine was switched to its other backend meanwhile. Try again."))
}

/// Attaches an existing standalone virtual disk file to the machine. Which format it is read in is the
/// machine's, and never what the file looks like: one of the other format is refused.
pub fn attach_virtual_disk(context: &Context, machine: &mut Machine, path: &str) -> Result<ExtraDisk> {
    let format = DiskFormat::for_new(machine);
    check_to_attach(context, machine, path)?;
    let file = Path::new(path);
    // These can wait for a program that has the disk, or read all of its header.
    if format == DiskFormat::Raw {
        if let Some(problem) = raw_problem(file) {
            return Err(Failure(problem));
        }
        hold(file).map_err(|why| why.failure(file, IN_USE))?;
    } else {
        if !looks_like_qcow2(file) {
            return Err(Failure(format!("{path} must be a qcow2 virtual disk.")));
        }
        checked_chain(file, &[])?;
        disk_info(path, DiskFormat::Qcow2)?;
    }
    let added = ExtraDisk::attached(path.to_owned());
    machine.change(context, |machine| {
        check_to_attach(context, machine, path)?;
        check_format(machine, format)?;
        machine.extra_disks.push(added.clone());
        Ok(())
    })?;
    Ok(added)
}

/// All that stands against the disk but what is in it.
fn check_to_attach(context: &Context, machine: &Machine, path: &str) -> Result<()> {
    ensure_room_for_disk(context, machine)?;
    let file = Path::new(path);
    if !file.is_absolute() {
        return Err(Failure(format!("{path} must be a full path on this PC.")));
    }
    if !file.is_file() {
        return Err(Failure(format!("{path} is not a file on this PC.")));
    }
    if is_same_file(file, machine.disk.as_ref()) {
        return Err(Failure(format!("{path} is already this machine's main disk.")));
    }
    if machine.extra_disks.iter().any(|disk| is_same_file(file, disk.path.as_ref())) {
        return Err(Failure(format!("{path} is already attached to this machine.")));
    }
    disk_users::check_stands_by_itself(context, file)?;
    check_not_being_built(context, file)?;
    if own_files::is_unfinished(context, file) {
        return Err(Failure(format!(
            "{path} is a file Guesthouse is still at work on, or was when it was cut short."
        )));
    }
    let has_it = |other: &Machine| {
        let extra = other.extra_disks.iter().map(|disk| &disk.path);
        extra.chain([&other.disk]).any(|disk| is_same_file(file, disk.as_ref()))
    };
    // In any slot: whoever attaches a disk has none, and is no task in one either.
    let running = running_vms(context);
    let runs = |other: &Machine| other.id != machine.id && running.values().any(|vm| vm.runs(other));
    match load_all(context).0.into_iter().filter(runs).find(has_it) {
        Some(other) => Err(Failure(format!("{path} is in use by {}, which is running.", other.name))),
        None => Ok(()),
    }
}

/// An extra disk that its user chose something for: which machine's, by which name, and which file that was.
/// That is what is done, or nothing: by then the name can be another disk's, and the id another machine's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChosenDisk {
    pub which: WhichMachine,
    pub path: String,
    file: Option<FileId>,
}

impl ChosenDisk {
    pub fn of(machine: &Machine, path: &str) -> Self {
        Self { which: machine.which(), path: path.to_owned(), file: FileId::of(Path::new(path)).ok() }
    }

    /// Refuses if the machine doesn't have it, or if that name is another file's by now. A disk whose drive was
    /// away then or is now can only be let go of (`may_be_away`).
    fn check(&self, machine: &Machine, may_be_away: bool) -> Result<()> {
        let path = &self.path;
        if !machine.extra_disks.iter().any(|disk| disk.path == *path) {
            return Err(Failure(format!("{path} is not attached to this machine.")));
        }
        let now = FileId::of(Path::new(path)).ok();
        let is_it = match (&self.file, &now) {
            (Some(then), Some(now)) => then.is_same(now),
            (None, None) => true,
            _ => may_be_away,
        };
        if is_it {
            return Ok(());
        }
        Err(Failure(format!(
            "{path} is not the disk it was when you chose it, so nothing was done. Look again."
        )))
    }
}

/// [`remove_chosen_disk`] for the disk that the machine has by this name now.
pub fn remove_virtual_disk(
    context: &Context,
    machine: &mut Machine,
    path: &str,
    delete_file: bool,
) -> Result<()> {
    *machine = remove_chosen_disk(context, &ChosenDisk::of(machine, path), delete_file)?;
    Ok(())
}

/// Detaches an extra virtual disk from its machine, optionally deleting its image file. That goes while the
/// settings are still held, so nobody attaches it again first.
pub fn remove_chosen_disk(context: &Context, chosen: &ChosenDisk, delete_file: bool) -> Result<Machine> {
    let path = chosen.path.as_str();
    let format = DiskFormat::of(&load_known(context, &chosen.which)?, path);
    // Kept from any VM until it is gone. Whoever has it now is waited for a moment.
    let kept_off = if delete_file && format == DiskFormat::Raw {
        Some(hold(Path::new(path)).map_err(|why| why.failure(Path::new(path), IN_USE)))
    } else if delete_file {
        disk_in_use(path, format, IN_USE).map(Err)
    } else {
        None
    };
    let mut held = Held::of(context, &chosen.which)?;
    ensure_off(context, &held.machine)?;
    chosen.check(&held.machine, !delete_file)?;
    held.machine.extra_disks.retain(|disk| disk.path != path);
    if delete_file {
        disk_users::check_file(context, Path::new(path), But::After(&held.machine))?;
    }
    let _kept_off = kept_off.transpose()?;
    own_files::let_go(context, &held.machine, Path::new(path))?;
    held.save()?;
    let gone = if delete_file && Path::new(path).exists() { fs::remove_file(path) } else { Ok(()) };
    let machine = held.release();
    gone?;
    Ok(machine)
}

/// [`grow_chosen_disk`] for the disk that the machine has by this name now.
pub fn grow_virtual_disk(context: &Context, machine: &Machine, path: &str, new_gib: u32) -> Result<()> {
    grow(context, machine, &ChosenDisk::of(machine, path), new_gib)
}

/// Grows an attached extra virtual disk to `new_gib` GiB while the VM is off.
pub fn grow_chosen_disk(context: &Context, chosen: &ChosenDisk, new_gib: u32) -> Result<()> {
    grow(context, &load_known(context, &chosen.which)?, chosen, new_gib)
}

fn grow(context: &Context, machine: &Machine, chosen: &ChosenDisk, new_gib: u32) -> Result<()> {
    let path = chosen.path.as_str();
    ensure_ready_for_change(context, machine, "Virtual disks")?;
    chosen.check(machine, false)?;
    check_growing(machine, path)?;
    if new_gib > MAX_DISK_GIB {
        return Err(Failure(format!("The largest disk here is {MAX_DISK_GIB} GiB.")));
    }
    let format = DiskFormat::of(machine, path);
    if format == DiskFormat::Qcow2 {
        check_before_use(path, &[], NOT_LARGER)?;
    }
    if !disk_is_free(path, format) {
        return Err(Failure::new(IN_USE));
    }
    let size = disk_size_gib(path, format)?;
    if f64::from(new_gib) <= size {
        return Err(Failure(format!("That disk is already {size} GiB, and it can only grow.")));
    }
    lengthen(machine, path, new_gib)
        .map_err(|failure| Failure(format!("The virtual disk did not grow: {}", failure.0)))
}

#[cfg(test)]
#[path = "extra_disks_tests.rs"]
mod making_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::machine::Drive;
    use crate::processes::stand_in::fake_process;
    use crate::slots;
    use crate::testing::{Scratch, scratch_context};
    use std::io::{Read, Write};
    use std::process::Command;

    fn machine(context: &Context, id: &str) -> Machine {
        let disk = context.paths.machines.join(id).join("disk.qcow2");
        let vars = context.paths.machines.join(id).join("vars.fd");
        fs::create_dir_all(disk.parent().unwrap()).unwrap();
        let vm = Machine::new(id, id, &disk.to_string_lossy(), &vars.to_string_lossy());
        vm.save(context).unwrap();
        vm
    }

    fn run(context: &Context, vm: &Machine) {
        let qemu = context.paths.qemu.display().to_string();
        let drive = format!("file={},format=qcow2", vm.disk);
        let socket =
            format!("unix:{}/qmp.sock,server=on", context.paths.run_folder(slots::first()).display());
        fake_process(context, 70, &[&qemu, "-qmp", &socket, "-drive", &drive], &[], "");
    }

    #[test]
    fn mount_iso_checks_machine_kind_file_and_running_state() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let mut vm = machine(&context, "win");
        let iso = scratch.write("tools.iso", "disc");
        mount_iso(&context, &mut vm, iso.to_str().unwrap()).unwrap();
        assert_eq!(vm.iso, iso.to_str().unwrap());

        assert!(mount_iso(&context, &mut vm, "relative.iso").is_err());
        assert!(mount_iso(&context, &mut vm, scratch.path("missing.iso").to_str().unwrap()).is_err());
        assert!(mount_iso(&context, &mut vm, scratch.path("").to_str().unwrap()).is_err());

        run(&context, &vm);
        assert!(mount_iso(&context, &mut vm, iso.to_str().unwrap()).is_err());

        let mut ubuntu = Machine { kind: Kind::Linux, ..machine(&context, "ub") };
        ubuntu.save(&context).unwrap();
        assert!(mount_iso(&context, &mut ubuntu, iso.to_str().unwrap()).is_err());

        let mut android =
            Machine { kind: Kind::Plain, android_data: "/a.qcow2".into(), ..machine(&context, "and") };
        android.save(&context).unwrap();
        assert!(mount_iso(&context, &mut android, iso.to_str().unwrap()).is_err());

        let mut mac = Machine { kind: Kind::Plain, opencore: "/oc.qcow2".into(), ..machine(&context, "mac") };
        mac.save(&context).unwrap();
        assert!(mount_iso(&context, &mut mac, iso.to_str().unwrap()).is_err());
    }

    #[test]
    fn add_grow_and_remove_virtual_disks_respect_limits_and_cleanup() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let mut vm = machine(&context, "win");

        assert!(add_virtual_disk(&context, &mut vm, 0, None).is_err());
        assert!(add_virtual_disk(&context, &mut vm, MAX_DISK_GIB + 1, None).is_err());

        let d1 = add_virtual_disk(&context, &mut vm, 1, None).unwrap();
        assert!(d1.path.ends_with("disk-2.qcow2"));
        assert!(Path::new(&d1.path).is_file());
        assert_eq!(disk_size_gib(&d1.path, DiskFormat::Qcow2).unwrap(), 1.0);

        let custom = scratch.path("extra-folder");
        fs::create_dir_all(&custom).unwrap();
        let d2 = add_virtual_disk(&context, &mut vm, 1, Some(&custom)).unwrap();
        assert_eq!(Path::new(&d2.path).parent().unwrap(), custom);
        assert!(d2.path.ends_with("disk-2.qcow2"));

        vm.drives.push(Drive::new("host-drive"));
        vm.save(&context).unwrap();
        assert!(add_virtual_disk(&context, &mut vm, 1, None).is_err(), "combined limit reached");
        vm.drives.clear();
        vm.save(&context).unwrap();

        grow_virtual_disk(&context, &vm, &d1.path, 2).unwrap();
        assert_eq!(disk_size_gib(&d1.path, DiskFormat::Qcow2).unwrap(), 2.0);
        assert!(grow_virtual_disk(&context, &vm, &d1.path, 2).is_err(), "cannot shrink or stay same");
        assert!(grow_virtual_disk(&context, &vm, &d1.path, 1).is_err());

        remove_virtual_disk(&context, &mut vm, &d2.path, false).unwrap();
        assert!(Path::new(&d2.path).exists(), "detach keeps file");

        attach_virtual_disk(&context, &mut vm, &d2.path).unwrap();
        assert!(attach_virtual_disk(&context, &mut vm, &d2.path).is_err(), "duplicate refused");
        let main_disk = vm.disk.clone();
        assert!(attach_virtual_disk(&context, &mut vm, &main_disk).is_err(), "main disk refused");

        remove_virtual_disk(&context, &mut vm, &d2.path, true).unwrap();
        assert!(!Path::new(&d2.path).exists(), "delete removes file");
        remove_virtual_disk(&context, &mut vm, &d1.path, true).unwrap();
        assert!(vm.extra_disks.is_empty());
    }

    #[test]
    fn attach_refuses_backing_chains_and_non_qcow2() {
        let scratch = Scratch::new();
        // A note of the user's beside the machines is none.
        scratch.write("machines/notes.txt", "mine");
        let context = scratch_context(&scratch);
        let mut vm = machine(&context, "win");

        let raw = scratch.write("raw.img", "raw");
        assert!(attach_virtual_disk(&context, &mut vm, raw.to_str().unwrap()).is_err());

        let base = scratch.path("base.qcow2");
        let child = scratch.path("child.qcow2");
        assert!(
            Command::new("qemu-img")
                .args(["create", "-q", "-f", "qcow2", base.to_str().unwrap(), "1G"])
                .status()
                .unwrap()
                .success()
        );
        assert!(
            Command::new("qemu-img")
                .args([
                    "create",
                    "-q",
                    "-f",
                    "qcow2",
                    "-F",
                    "qcow2",
                    "-b",
                    base.to_str().unwrap(),
                    child.to_str().unwrap(),
                ])
                .status()
                .unwrap()
                .success()
        );
        assert!(attach_virtual_disk(&context, &mut vm, child.to_str().unwrap()).is_err());
    }

    #[test]
    fn a_machine_on_qemu_adds_and_attaches_raw_disks_after_a_direct_switch() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let mut vm = machine(&context, "win");
        let qcow2 = add_virtual_disk(&context, &mut vm, 1, None).unwrap();
        remove_virtual_disk(&context, &mut vm, &qcow2.path, false).unwrap();
        vm.disk = scratch.write("boot.raw", [0; 512]).display().to_string();
        vm.disk_format = Some(DiskFormat::Raw);
        vm.vmm_backend = crate::vmm_backend::VmmBackend::Qemu;
        vm.save(&context).unwrap();
        let made = add_virtual_disk(&context, &mut vm, 1, None).unwrap();
        assert!(made.path.ends_with("disk-2.raw"), "{}", made.path);
        assert_eq!(fs::metadata(&made.path).unwrap().len(), GIB);
        assert!(!looks_like_qcow2(Path::new(&made.path)));
        let refused = attach_virtual_disk(&context, &mut vm, &qcow2.path).unwrap_err();
        assert!(refused.0.contains("is a qcow2 disk"), "{refused}");
        let other = scratch.write("other.raw", [1; 512]);
        let attached = attach_virtual_disk(&context, &mut vm, other.to_str().unwrap()).unwrap();
        assert_eq!(crate::machine::load(&context, "win").unwrap().extra_disks, [made, attached]);
    }

    #[test]
    fn a_native_machine_has_raw_disks_and_takes_no_other() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let mut vm = machine(&context, "win");
        let qcow2 = add_virtual_disk(&context, &mut vm, 1, None).unwrap();
        remove_virtual_disk(&context, &mut vm, &qcow2.path, false).unwrap();
        vm.disk = vm.folder(&context).join("disk.raw").display().to_string();
        vm.vmm_backend = crate::vmm_backend::VmmBackend::Native;
        vm.save(&context).unwrap();
        fs::write(&vm.disk, [0; 512]).unwrap();
        let made = add_virtual_disk(&context, &mut vm, 1, None).unwrap();
        assert!(made.path.ends_with("disk-2.raw"));
        let found = fs::metadata(&made.path).unwrap();
        assert_eq!(found.len(), 1 << 30);
        assert!(crate::disk_image::whole::taken_bytes(Path::new(&made.path)).unwrap() < 1 << 20);
        fs::File::options().write(true).open(&made.path).unwrap().write_all(b"first").unwrap();
        grow_virtual_disk(&context, &vm, &made.path, 2).unwrap();
        assert_eq!(fs::metadata(&made.path).unwrap().len(), 2 << 30);
        let mut first = [0; 5];
        fs::File::open(&made.path).unwrap().read_exact(&mut first).unwrap();
        assert_eq!(&first, b"first");
        assert!(grow_virtual_disk(&context, &vm, &made.path, 1).unwrap_err().0.contains("only grow"));
        // A qcow2, by its name or only by its start, a file of no whole sectors, and the machine's own disk
        // by another name.
        let forged = scratch.write("forged.raw", fs::read(&qcow2.path).unwrap());
        let odd = scratch.write("odd.raw", [1; 700]);
        let empty = scratch.write("empty.raw", "");
        let link = scratch.path("link.raw");
        std::os::unix::fs::symlink(&vm.disk, &link).unwrap();
        for (path, why) in [
            (Path::new(&qcow2.path), "is a qcow2 disk"),
            (&forged, "is a qcow2 disk"),
            (&odd, "whole number of sectors"),
            (&empty, "whole number of sectors"),
            (&link, "main disk"),
        ] {
            let refused = attach_virtual_disk(&context, &mut vm, path.to_str().unwrap()).unwrap_err().0;
            assert!(refused.contains(why), "{refused}");
        }
        remove_virtual_disk(&context, &mut vm, &made.path, false).unwrap();
        let user = crate::disk_image::hold::tests::RawDiskUser::of(Path::new(&made.path));
        assert!(attach_virtual_disk(&context, &mut vm, &made.path).unwrap_err().0.contains("in use"));
        drop(user);
        attach_virtual_disk(&context, &mut vm, &made.path).unwrap();
        assert_eq!(
            crate::machine::load(&context, "win").unwrap().extra_disks,
            [ExtraDisk::attached(made.path)]
        );
    }

    /// A raw disk's guest writes its first bytes, and the machine then goes back to QEMU.
    #[test]
    fn a_disk_whose_header_names_another_file_is_neither_grown_nor_opened() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let users = scratch.path("users.img");
        fs::File::create(&users).unwrap().set_len(3 << 30).unwrap();
        let forged = scratch.path("data.raw").display().to_string();
        let data = format!("data_file={},data_file_raw=on", users.display());
        let mut made = Command::new("qemu-img");
        made.args(["create", "-q", "-f", "qcow2", "-o", &data, &forged, "1G"]);
        assert!(made.status().unwrap().success());
        fs::File::options().write(true).open(&users).unwrap().set_len(3 << 30).unwrap();
        let vm = Machine {
            extra_disks: vec![ExtraDisk::attached(forged.clone())],
            disk: forged.clone(),
            ..machine(&context, "win")
        };
        fs::write(&vm.vars, "firmware settings").unwrap();
        let refused = grow_virtual_disk(&context, &vm, &forged, 2).unwrap_err().0;
        assert!(refused.starts_with("The VM did not get a larger disk, as"), "{refused}");
        let host = crate::vm_host::stand_in::RecordingHost::default();
        let mut task = crate::actions::Task::new(&context, &host, "grow", vm);
        assert_eq!(crate::actions::grow(&mut task, 2).unwrap_err().0, refused);
        assert!(disk_size_gib(&forged, DiskFormat::Qcow2).unwrap_err().0.contains("another file"));
        assert!(
            crate::snapshots::take_snapshot(&mut task, "Mine").unwrap_err().0.contains("did not change, as")
        );
        assert_eq!(fs::metadata(&users).unwrap().len(), 3 << 30, "the user's file is as it was");
    }

    #[test]
    fn a_raw_disk_a_vm_has_is_not_deleted() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let own = scratch.write("data.raw", vec![7; 4096]);
        let path = own.display().to_string();
        let mut vm = Machine {
            vmm_backend: crate::vmm_backend::VmmBackend::Native,
            extra_disks: vec![ExtraDisk::attached(path.clone())],
            ..machine(&context, "win")
        };
        vm.save(&context).unwrap();
        let other = crate::disk_image::hold::tests::RawDiskUser::of(&own);
        assert!(remove_virtual_disk(&context, &mut vm, &path, true).unwrap_err().0.contains("in use"));
        assert!(own.exists() && vm.extra_disks.len() == 1);
        drop(other);
        remove_virtual_disk(&context, &mut vm, &path, true).unwrap();
        assert!(!own.exists() && vm.extra_disks.is_empty());
    }

    #[test]
    fn machine_problems_validates_extra_disks() {
        let mut vm = Machine::new("win", "Win", "/m/disk.qcow2", "/m/vars.fd");
        vm.extra_disks.push(ExtraDisk::attached("/m/extra.qcow2".into()));
        assert!(vm.problems(28).is_empty());

        vm.extra_disks.push(ExtraDisk::attached("/m/extra.qcow2".into()));
        assert!(vm.problems(28).iter().any(|p| p.contains("attached twice")));

        vm.extra_disks = vec![ExtraDisk::attached("relative.qcow2".into())];
        assert!(vm.problems(28).iter().any(|p| p.contains("full path")));

        vm.extra_disks = vec![ExtraDisk::attached("/m/disk.qcow2".into())];
        assert!(vm.problems(28).iter().any(|p| p.contains("main disk")));

        vm.kind = Kind::Linux;
        assert!(vm.problems(28).iter().any(|p| p.contains("Extra virtual disks")));
    }

    /// Which one program was told, and the next is not. A test can't change its own environment, so this one
    /// runs itself again.
    #[test]
    fn a_disk_added_while_starts_are_sent_elsewhere_is_one_the_machines_own_backend_takes() {
        const SELF: &str = "extra_disks::tests::a_disk_added_while_starts_are_sent_elsewhere_is_one_the_machines_own_backend_takes";
        if std::env::var_os(crate::vmm_backend::VMM_BACKEND_ENV).is_none() {
            let mut again = Command::new(std::env::current_exe().unwrap());
            again.args(["--exact", SELF]).env(crate::vmm_backend::VMM_BACKEND_ENV, "native");
            let said = again.output().unwrap();
            assert!(said.status.success(), "{}", String::from_utf8_lossy(&said.stdout));
            assert!(String::from_utf8_lossy(&said.stdout).contains("1 passed"));
            return;
        }
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let mut vm = machine(&context, "win");
        let added = add_virtual_disk(&context, &mut vm, 1, None).unwrap();
        assert!(added.path.ends_with(".qcow2") && looks_like_qcow2(Path::new(&added.path)));
        // Nor is one it has by another name read as raw.
        assert_eq!(DiskFormat::of(&vm, "/m/disk.img"), DiskFormat::Qcow2);
    }

    /// Whoever looks for disks to attach finds none that is still being made, and none is taken away again.
    #[test]
    fn a_new_disk_has_its_name_only_once_it_is_the_machines() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let mut vm = Machine { kind: Kind::Plain, ..machine(&context, "lab") };
        vm.save(&context).unwrap();
        let folder = vm.folder(&context);
        let names = || crate::machine::sorted_names(&folder);
        let before = names();
        let held = Held::of(&context, &vm.which()).unwrap();
        std::thread::scope(|scope| {
            let adding = scope.spawn(|| add_virtual_disk(&context, &mut vm.clone(), 1, None));
            let end = std::time::Instant::now() + std::time::Duration::from_secs(10);
            let is_made = |name: &String| name.ends_with(PART_SUFFIX) && looks_like_qcow2(&folder.join(name));
            while !names().iter().any(is_made) && std::time::Instant::now() < end {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            assert!(!names().contains(&"disk-2.qcow2".to_owned()), "{:?}", names());
            drop(held);
            let added = adding.join().unwrap().unwrap();
            assert!(looks_like_qcow2(Path::new(&added.path)));
        });
        assert_eq!(names().len(), before.len() + 1, "the disk and nothing beside it: {:?}", names());
        // The machine went to its other backend while the next one was made.
        let copy = crate::machine::load(&context, "lab").unwrap();
        let after = names();
        vm.change(&context, |machine| {
            machine.vmm_backend = crate::vmm_backend::VmmBackend::Native;
            machine.disk_format = Some(DiskFormat::Raw);
            Ok(())
        })
        .unwrap();
        let refused = add_virtual_disk(&context, &mut copy.clone(), 1, None).unwrap_err();
        assert!(refused.0.contains("other backend meanwhile"), "{refused}");
        assert_eq!(names(), after);
    }
}
