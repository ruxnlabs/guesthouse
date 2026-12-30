//! Switching a stopped machine changes its settings and leaves its raw disks in place. Only
//! an explicit request to keep the previous state writes another set of disks. Those go beside
//! the originals and become the machine's only once whole. See [`crate::old_disk`] for the way back.
//!
//! A Windows that starts from a virtio disk is refused too. Its driver is only set up to load at boot for
//! the device it has met, and QEMU's virtio disk and the native backend's have different PCI IDs. NVMe's
//! and SATA's drivers go by the kind of device, but Windows keeps those of a controller it hasn't seen for
//! a while from loading. So the disk leaves virtio on the backend it is on, where Windows can be readied
//! for it and shows that it starts: `virtio-disk off` has the next start do that.

pub(crate) mod direct;

use crate::actions::{Task, backend_changes, nvme_state_files, virtio_disk_state_files, virtio_scratch_disk};
use crate::context::Context;
use crate::cut;
use crate::disk_image::backing::check_before_use;
use crate::disk_image::convert::{convert_to, needed_bytes};
use crate::disk_image::format::{DiskFormat, RAW_DISK_FILE};
use crate::disk_image::header::looks_like_qcow2;
use crate::disk_image::hold::{HeldDisk, hold};
use crate::disk_image::whole::{check_room, copy_raw, file_of, folder_of, put_in_new_place, taken_bytes};
use crate::duplicate::{DISK_IN_USE, disk_in_use, snapshot_disks};
use crate::failure::{Failure, Result};
use crate::firmware::{settings_as_raw, settings_format};
use crate::host::GIB;
use crate::log::write_log;
use crate::machine::{Kind, Machine, load};
use crate::machine_save::Held;
use crate::made_for_native::is_made_for_native;
use crate::native_limits::{check_native, disk_ending};
use crate::native_vmm::{card_problem, share::share_problem};
use crate::old_disk::{self, NONE_KEPT, OldDisk, Setup, sync_machine_files};
use crate::own_files::{self, KnownFile, Unfinished};
use crate::tasks::{State, status};
use crate::vmm_backend::VmmBackend;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

/// What the app and `guesthouse-vm` ask the task program for: a switch to the backend named after it, going
/// back to the disks from before one, and forgetting those.
pub const SWITCH_TASK: &str = "switch_backend";
pub const COPY_TASK: &str = "switch_keeping_disks";
pub(crate) const INCOMPLETE: &str = "The backend changed, but the switch did not finish.";
pub const PUT_BACK_TASK: &str = "put_old_disk_back";
pub const FORGET_TASK: &str = "forget_old_disk";
/// What a disk's name ends in while a switch writes it.
const PART_SUFFIX: &str = ".part";
const SHUT_DOWN_FIRST: &str = "Shut the VM down first.";
const FIRST_START_DUE: &str = "Windows' disk was moved to another controller, and it has not started from \
                               there yet. Start the machine once where it is, and switch it then.";

/// One disk to write again.
pub(crate) struct Rewrite {
    from: PathBuf,
    format: DiskFormat,
    copy_raw: bool,
    to: PathBuf,
}

pub(crate) fn check_off(context: &Context, machine: &Machine) -> Result<()> {
    if status(context, machine).state != State::Off {
        return Err(Failure::new(SHUT_DOWN_FIRST));
    }
    if crate::processes::another_has_its_disk(context, machine, None) {
        return Err(Failure::new(DISK_IN_USE));
    }
    if machine.kind == Kind::Linux {
        return Err(Failure::new(crate::native_limits::UBUNTU_FIRMWARE));
    }
    if machine.installing {
        return Err(Failure::new(if is_made_for_native(context, machine) {
            "It goes to the native backend by itself once it is installed."
        } else {
            "It has not finished installing. Switch it once it has."
        }));
    }
    Ok(())
}

pub(crate) fn check_no_snapshots(context: &Context, machine: &Machine) -> Result<()> {
    let mut found = Vec::new();
    let mut has_listed = false;
    let mut has_unlisted = false;
    for (index, disk) in Setup::of(machine).disks().enumerate() {
        if DiskFormat::of(machine, disk) != DiskFormat::Qcow2 {
            continue;
        }
        let (count, unlisted) = crate::snapshots::internal_counts(context, machine, disk, index == 0)?;
        if count != 0 {
            has_listed |= count > unlisted;
            has_unlisted |= unlisted != 0;
            let plural = if count == 1 { "" } else { "s" };
            let mut line = format!("{disk} has {count} internal qcow2 snapshot{plural}");
            if unlisted != 0 {
                line.push_str(&format!(" ({unlisted} not listed by Guesthouse)"));
            }
            found.push(line);
        }
    }
    if !found.is_empty() {
        let mut advice = String::new();
        if has_listed {
            advice.push_str(" Delete the listed snapshots in Guesthouse if you no longer need them.");
        }
        if has_unlisted {
            advice.push_str(
                " With the VM off, use qemu-img snapshot -l DISK to review unlisted snapshots and \
                 qemu-img snapshot -d ID DISK to remove only those you no longer need.",
            );
        }
        let direct = if machine.vmm_backend == VmmBackend::Native {
            " To use the same disks on QEMU, switch to QEMU without --keep-old."
        } else if cfg!(target_arch = "x86_64") {
            " If native qcow2 is available, set GUESTHOUSE_VMM_QCOW2=1 for the switch and each start, \
             and switch without --keep-old to use the same disks."
        } else {
            ""
        };
        return Err(Failure(format!(
            "{}. A conversion leaves these snapshots behind.{advice} For a separate disk, copy only the current \
             state with qemu-img convert while the VM is off.{direct}",
            found.join(". ")
        )));
    }
    match snapshot_disks(context, machine)?.len() {
        0 => Ok(()),
        count => Err(Failure(format!(
            "Its disk has {count} snapshot{}, which would be lost. Delete {} first, or switch a copy of the \
             machine.",
            if count == 1 { "" } else { "s" },
            if count == 1 { "it" } else { "them" }
        ))),
    }
}

/// Snapshots of a raw disk the machine had before would be the new one's, as they are found by their place.
pub(crate) fn check_no_raw_snapshots(context: &Context, machine: &Machine) -> Result<()> {
    let disk = RAW_DISK_FILE.to_owned();
    let raw = Machine {
        vmm_backend: VmmBackend::Native,
        disk_format: Some(DiskFormat::Raw),
        disk,
        ..machine.clone()
    };
    match &snapshot_disks(context, &raw)?[..] {
        [] => Ok(()),
        found => Err(Failure(format!(
            "These are snapshots of a disk the machine had on the native backend before: {}. Move them away, or \
             delete them, first.",
            found.join(", ")
        ))),
    }
}

/// Whether Windows has a first start on another disk controller ahead of it, or is being readied for one.
pub(crate) fn first_start_is_due(context: &Context, machine: &Machine) -> bool {
    let [nvme, _] = nvme_state_files(context, machine);
    let [virtio, _] = virtio_disk_state_files(context, machine);
    nvme.exists() || virtio.exists() || virtio_scratch_disk(context, machine).is_some()
}

/// The file `disk` becomes, beside it and with its name but for the ending, or the next one free.
fn new_name(disk: &Path, ending: &str, taken: &[Rewrite]) -> PathBuf {
    let stem = disk.file_stem().unwrap_or_default().to_string_lossy().into_owned();
    let names = std::iter::once(format!("{stem}{ending}"))
        .chain((2u32..).map(|number| format!("{stem}-{number}{ending}")));
    let free =
        |path: &PathBuf| fs::symlink_metadata(path).is_err() && !taken.iter().any(|other| other.to == *path);
    names.map(|name| disk.with_file_name(name)).find(free).unwrap_or_default()
}

/// The copies for an explicit rollback point. A raw disk already in the right format needs a copy too.
pub(crate) fn rewrites(machine: &Machine, next: &Machine) -> Result<Vec<Rewrite>> {
    let mut found: Vec<Rewrite> = Vec::new();
    for disk in Setup::of(machine).disks() {
        let format = DiskFormat::of(machine, disk);
        let copy_raw = format == DiskFormat::Raw
            && next.vmm_backend == VmmBackend::Native
            && machine.vmm_backend != VmmBackend::Native;
        if !copy_raw && format == DiskFormat::on(next.vmm_backend) && !crate::qcow2::uses_helper(machine) {
            continue;
        }
        let from = file_of(Path::new(disk))
            .map_err(|error| Failure(format!("Its disk {disk} can't be found: {error}")))?;
        let to = new_name(&from, disk_ending(next), &found);
        found.push(Rewrite { from, format, copy_raw, to });
    }
    Ok(found)
}

/// Refuses unless every drive has room for all that goes on it. Returns how much that is.
pub(crate) fn check_all_room(rewrites: &[Rewrite]) -> Result<u64> {
    let mut drives: Vec<(u64, &Path, u64)> = Vec::new();
    for rewrite in rewrites {
        let folder = folder_of(&rewrite.to);
        let bytes = if rewrite.copy_raw {
            taken_bytes(&rewrite.from)?
        } else {
            needed_bytes(&rewrite.from, rewrite.format)?
        };
        let drive = fs::metadata(folder)?.dev();
        match drives.iter_mut().find(|(other, ..)| *other == drive) {
            Some((.., needed)) => *needed += bytes,
            None => drives.push((drive, folder, bytes)),
        }
    }
    for (_, folder, bytes) in &drives {
        check_room(folder, *bytes, "The switch")?;
    }
    Ok(drives.iter().map(|(.., bytes)| bytes).sum())
}

/// The disks to write again, where no VM can have them meanwhile. qemu-img keeps VMs off a qcow2 itself.
fn hold_for_rewrite(rewrites: &[Rewrite]) -> Result<Vec<HeldDisk>> {
    let mut held = Vec::new();
    for rewrite in rewrites {
        let disk = &rewrite.from;
        if rewrite.format == DiskFormat::Raw {
            held.push(hold(disk).map_err(|why| why.failure(disk, DISK_IN_USE))?);
        } else if let Some(refused) = disk_in_use(&disk.to_string_lossy(), rewrite.format, DISK_IN_USE) {
            return Err(refused);
        }
    }
    Ok(held)
}

/// The machine as it is on the other backend, but for its disks.
pub(crate) fn wanted(machine: &Machine, to: VmmBackend) -> Result<Machine> {
    if to == VmmBackend::Auto {
        return Err(Failure::new("A machine runs on native or qemu."));
    }
    Ok(Machine { vmm_backend: to, disk_format: Some(DiskFormat::on(to)), ..machine.clone() })
}

/// Whether the native backend can run the machine here with a network. Gives what it goes without there.
pub(crate) fn check_to_native(context: &Context, machine: &Machine) -> Result<Option<String>> {
    check_native(context, machine)?;
    if let Some(problem) = card_problem(context, machine, false) {
        return Err(Failure(problem));
    }
    // Windows starts without the folder, and any other guest would not start.
    match share_problem(context, machine) {
        Some(problem) if machine.kind != Kind::Windows => Err(Failure(problem)),
        without => Ok(without),
    }
}

/// Has the machine run on `to` from its next start.
pub fn switch(task: &mut Task, to: VmmBackend) -> Result<()> {
    check_off(task.context, &task.machine)?;
    switch_when_off(task, to, false)
}

/// Retain the disks and guest state from before the switch.
pub fn switch_keeping(task: &mut Task, to: VmmBackend) -> Result<()> {
    check_off(task.context, &task.machine)?;
    switch_when_off(task, to, true)
}

/// [`switch`] for a task that has shut the machine down itself, and is what [`check_off`] would find busy.
pub(crate) fn switch_when_off(task: &mut Task, to: VmmBackend, keep: bool) -> Result<()> {
    let (context, machine) = (task.context, task.machine.clone());
    crate::qcow2::close_leftovers(context, &machine)?;
    let mut next = wanted(&machine, to)?;
    if to == VmmBackend::Native
        && let Some(without) = check_to_native(context, &machine)?
    {
        task.error = without;
    }
    if let Some(note) = old_disk::undo_cut_short(context, &machine)? {
        task.error = format!("{note} {}", task.error).trim().to_owned();
    }
    // Before the disk is held here.
    own_files::remove_unfinished(context, &machine)?;
    check_formats(&machine, to)?;
    let format = DiskFormat::of_main(&machine);
    if machine.vmm_backend == to && !(keep && to == VmmBackend::Native && format == DiskFormat::Qcow2) {
        return Err(Failure(format!("{} runs on the {} backend already.", machine.name, to.as_str())));
    }
    if let Some(old) = old_disk::old_disk(context, &machine) {
        return Err(Failure(format!(
            "{} is still kept from before the last switch. Go back to it, or have the machine forget it, first: \
             guesthouse-vm old-disk {}.",
            old.kept.disk, machine.id
        )));
    }
    if let Some(folder) = old_disk::of_another_disk(context, &machine) {
        return Err(Failure(format!(
            "{} is of a disk this machine no longer has. Move it away first.",
            folder.display()
        )));
    }
    if first_start_is_due(context, &machine) {
        return Err(Failure::new(FIRST_START_DUE));
    }
    if machine.kind == Kind::Windows
        && machine.virtio_disk
        && (to == VmmBackend::Native || machine.vmm_backend == VmmBackend::Native)
    {
        return Err(Failure(format!(
            "Windows starts from a virtio disk here, and the other backend's is a device it doesn't know and \
             would not start from. Move the disk to NVMe first: guesthouse-vm set {} virtio-disk off, then \
             start the machine once, shut it down, and switch it.",
            machine.id
        )));
    }
    let done = if keep {
        let rewrites = rewrites(&machine, &next)?;
        if rewrites.is_empty() {
            return Err(Failure::new(
                "This switch would not keep an independent copy. Switch without --keep-old.",
            ));
        }
        copy_disks(task, &machine, &mut next, &rewrites)
    } else {
        direct::switch(task, to)
    };
    match done {
        Err(why) if Setup::of(&machine) != Setup::of(&task.machine) => {
            Err(Failure(format!("{INCOMPLETE} {}", why.0)))
        }
        other => other,
    }
}

pub(crate) fn check_formats(machine: &Machine, to: VmmBackend) -> Result<()> {
    if Setup::of(machine).disks().any(|disk| DiskFormat::of(machine, disk) != DiskFormat::of_main(machine)) {
        return Err(Failure(format!(
            "Some of its disks are qcow2 and some are raw, so its settings were changed by hand. Detach its \
             extra disks first: guesthouse-vm disk {} remove PATH. Attach those the {} backend takes again \
             after the switch.",
            machine.id,
            to.as_str()
        )));
    }
    Ok(())
}

fn copy_disks(task: &mut Task, machine: &Machine, next: &mut Machine, rewrites: &[Rewrite]) -> Result<()> {
    let (context, to) = (task.context, next.vmm_backend);
    if let Some(device) = rewrites.iter().find(|rewrite| !rewrite.from.is_file()) {
        let disk = device.from.display();
        return Err(Failure(format!(
            "{disk} is no file, so it can't be written again for the other backend."
        )));
    }
    // Before qemu-img opens them for anything else.
    for (at, disk) in Setup::of(machine).disks().enumerate() {
        if DiskFormat::of(machine, disk) == DiskFormat::Qcow2 {
            let backing = if at == 0 { &machine.backing_files[..] } else { &[] };
            check_before_use(disk, backing, "The machine was not switched")?;
        }
    }
    check_no_snapshots(context, machine)?;
    if to == VmmBackend::Native {
        check_no_raw_snapshots(context, machine)?;
    }
    let _held = hold_for_rewrite(rewrites)?;
    if to == VmmBackend::Native && DiskFormat::of_main(machine) == DiskFormat::Raw {
        direct::check_images(context, machine, to)?;
    }
    let bytes = check_all_room(rewrites)?;
    let mut setup =
        Setup { backend: to, disk_format: next.disk_format, backing_files: Vec::new(), ..Setup::of(machine) };
    let mut left = rewrites.iter();
    let mut to_next = |disk: &mut String| {
        if let Some(rewrite) = left.next() {
            *disk = rewrite.to.to_string_lossy().into_owned();
        }
    };
    to_next(&mut setup.disk);
    // Whose an extra one is stays as it was.
    for disk in &mut setup.extra_disks {
        to_next(&mut disk.path);
    }
    setup.give_to(next);
    next.check_to_save(context)?;
    let mut made = Vec::new();
    let done = write_all(task, rewrites, bytes, setup.clone(), &mut made).and_then(|()| {
        // The one step that switches it. Anything before this left the machine as it was.
        *next = put_on(context, machine, &setup)?;
        Ok(())
    });
    // The settings on the drive say whether it was switched, whatever failed after. If they can't be read,
    // nobody knows, and the new disks stay.
    let as_it_was = || load(context, &machine.id).is_ok_and(|saved| saved.disk == machine.disk);
    if done.is_err() && as_it_was() {
        for (part, rewrite) in made.iter().zip(rewrites) {
            part.give_up();
            KnownFile { path: rewrite.to.clone(), id: part.file.id.clone() }.remove();
        }
        let _ = old_disk::undo_cut_short(context, machine);
    }
    publish(task, done)?;
    backend_changes(context, &task.machine, to)?;
    cut::point();
    crate::disk_image::whole::sync_folder(&task.machine.folder(context))?;
    Ok(write_log(context, &format!("{} runs on the {} backend now", machine.id, to.as_str()))?)
}

/// A failed directory sync can come after rename. Only the settings on disk say what a
/// later start must use. Never retry a start from a stale task, even after an error.
fn publish(task: &mut Task, saved: Result<()>) -> Result<()> {
    task.machine = load(task.context, &task.machine.id)?;
    saved
}

/// Puts the machine on `setup`, whose disks were made or looked at as `before` had them. That can take long,
/// so all else goes by the settings as they are now: what they have for the other backend is asked again, and
/// the disks and the rest that was copied must be the same ones still.
fn put_on(context: &Context, before: &Machine, setup: &Setup) -> Result<Machine> {
    let mut held = Held::of(context, &before.which())?;
    let saved = &held.machine;
    if saved.throwaway != before.throwaway {
        return Err(Failure::new("Throwaway changed during the switch, so the machine was not switched."));
    }
    if Setup::of(saved) != Setup::of(before)
        || saved.vars != before.vars
        || saved.tpm != before.tpm
        || saved.virtio_disk != before.virtio_disk
        || saved.nvme != before.nvme
        || saved.virtio_net != before.virtio_net
        || saved.netvsp != before.netvsp
        || saved.installing != before.installing
        || saved.system_drive != before.system_drive
        || saved.kind != before.kind
    {
        return Err(Failure::new(
            "The machine's disks or firmware changed during the switch, so it was not switched.",
        ));
    }
    if setup.backend == VmmBackend::Native && before.vmm_backend != VmmBackend::Native {
        check_to_native(context, saved)?;
    }
    setup.give_to(&mut held.machine);
    held.save_disks()?;
    Ok(held.release())
}

/// Writes the disks and the firmware settings, and the folder that keeps what there was. `made` gets the file
/// each disk is written to, in the order of `rewrites`.
fn write_all(
    task: &Task,
    rewrites: &[Rewrite],
    bytes: u64,
    setup: Setup,
    made: &mut Vec<Unfinished>,
) -> Result<()> {
    let (context, machine) = (task.context, &task.machine);
    let to = setup.backend;
    for rewrite in rewrites {
        made.push(own_files::begin(context, machine, &rewrite.to, PART_SUFFIX)?);
    }
    old_disk::keep(context, machine, setup)?;
    let format = DiskFormat::on(to).word();
    task.step(&format!("Writing the disk again as {format}, {:.1} GiB", bytes as f64 / GIB as f64));
    for (rewrite, part) in rewrites.iter().zip(&*made) {
        cut::point();
        if rewrite.copy_raw {
            copy_raw(&fs::File::open(&rewrite.from)?, &part.file.path, "The switch", &|_| {})?;
        } else {
            convert_to(&rewrite.from, rewrite.format, &part.file.path, DiskFormat::on(to))?;
        }
    }
    cut::point();
    for (rewrite, part) in rewrites.iter().zip(&*made) {
        put_in_new_place(&part.file.path, &rewrite.to)?;
        part.end();
        cut::point();
    }
    if to == VmmBackend::Native
        && DiskFormat::of_main(machine) == DiskFormat::Qcow2
        && !machine.vars.is_empty()
    {
        settings_to_raw(context, machine)?;
        cut::point();
    }
    old_disk::put_in_force(context, machine)?;
    cut::point();
    sync_machine_files(context, machine)
}

/// Writes the firmware settings again as raw, which QEMU reads too: a switch cut short right after this
/// leaves a machine that starts there as before.
fn settings_to_raw(context: &Context, machine: &Machine) -> Result<()> {
    native_settings(context, machine, Path::new(&machine.vars))
}

pub(crate) fn native_settings(context: &Context, machine: &Machine, file: &Path) -> Result<()> {
    let firmware = &context.paths.firmware;
    let code = if machine.tpm { &firmware.code_secure } else { &firmware.code };
    let vars = fs::canonicalize(file).map_err(|why| Failure(format!("{}: {why}", file.display())))?;
    // QEMU's guest can't change the start of a qcow2, so one without it is raw already.
    if settings_format(code, &vars) != DiskFormat::Qcow2.word() || !looks_like_qcow2(&vars) {
        return Ok(());
    }
    own_files::replace(context, machine, &vars, |new| settings_as_raw(&vars, new))
}

/// Back to `to`, the machine's disk from before the last switch, and what goes with it. The ones the machine has
/// now are kept in their place. One that was cut short is finished by the time this looks, and is not to be
/// undone by asking for it again.
pub fn put_back(task: &mut Task, to: &str) -> Result<()> {
    let (context, machine) = (task.context, task.machine.clone());
    if machine.disk == to {
        return Ok(());
    }
    let old = old_disk::old_disk(context, &machine).filter(|old| old.kept.disk == to);
    let old = old.ok_or_else(|| Failure::new(NONE_KEPT))?;
    check_off(context, &machine)?;
    go_back(task, &old)
}

/// Checks whether returning to a kept native disk produces a startable native machine, using the
/// kept disk's driver state together with today's card and host settings.
pub(crate) fn check_go_back_to_native(context: &Context, target: &Machine) -> Result<Option<String>> {
    check_native(context, target)?;
    if let Some(problem) = card_problem(context, target, false) {
        if target.kind == Kind::Windows && !target.virtio_net && !target.netvsp {
            if card_problem(context, &Machine { netvsp: true, ..target.clone() }, false).is_none() {
                return Err(Failure(format!(
                    "Windows on the kept native disk has no driver for a network card enabled by default on \
                     the native backend. Enable the Hyper-V network card (Windows includes the driver) first \
                     with guesthouse-vm set {} netvsp on, then go back to it.",
                    target.id
                )));
            }
            return Err(Failure::new(
                "Windows on the kept native disk has no driver for a network card of the native backend \
                 here.",
            ));
        }
        return Err(Failure(problem));
    }
    match share_problem(context, target) {
        Some(problem) if target.kind != Kind::Windows => Err(Failure(problem)),
        without => Ok(without),
    }
}

/// [`put_back`] to `old`, for a machine that is off.
pub(crate) fn go_back(task: &mut Task, old: &OldDisk) -> Result<()> {
    let (context, machine, to) = (task.context, task.machine.clone(), &old.kept.disk);
    let share_without = if old.kept.backend == VmmBackend::Native {
        let target = old_disk::preview_go_back(context, &machine, &old.kept)?;
        check_go_back_to_native(context, &target)?
    } else {
        None
    };
    task.step(&format!("Going back to {to}"));
    let left = old.left_by_going_back(&machine);
    let said = old_disk::put_back(context, &mut task.machine)?;
    let without = (!left.is_empty())
        .then(|| format!("No longer attached, as the other backend can't read it: {}.", left.join(", ")));
    task.error = without.into_iter().chain(share_without).chain(said).collect::<Vec<_>>().join(" ");
    Ok(write_log(context, &format!("{} is back on {to}", machine.id))?)
}

/// Has the machine forget its disks from before the last switch, which stay where they are. `asked` are the
/// disk it has and the one it kept as they were when the user was shown them, as either can be another by now.
pub fn forget_old(task: &mut Task, asked: &[String]) -> Result<()> {
    let old = old_disk::old_disk(task.context, &task.machine).ok_or_else(|| Failure::new(NONE_KEPT))?;
    if asked != [task.machine.disk.clone(), old.kept.disk] {
        return Err(Failure::new("What the machine keeps has changed since. Look at it again."));
    }
    task.error = old_disk::forget(task.context, &task.machine)?.unwrap_or_default();
    Ok(())
}

#[cfg(test)]
#[path = "backend_switch_tests.rs"]
mod tests;
