//! Making an extra disk, cut short anywhere, and attaching a file that is somebody else's.

use super::*;
use crate::cut::run_cut_at;
use crate::machine::{load, sorted_names};
use crate::own_files::remove_unfinished;
use crate::processes::stand_in::fake_process;
use crate::testing::{Scratch, scratch_context};

const MOST_POINTS: usize = 20;

fn machine(context: &Context, id: &str) -> Machine {
    let disk = context.paths.machines.join(id).join("disk.qcow2");
    let vm = Machine { kind: Kind::Plain, ..Machine::new(id, id, &disk.to_string_lossy(), "") };
    vm.save(context).unwrap();
    make_empty(&disk, DiskFormat::Qcow2, GIB).unwrap();
    load(context, id).unwrap()
}

/// Whatever moment it is, the machine has the whole disk or there is none after the next look.
#[test]
fn a_new_disk_cut_short_anywhere_is_the_machines_or_goes() {
    let mut taken_up = 0;
    for points in 0..MOST_POINTS {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let vm = machine(&context, "lab");
        let folder = vm.folder(&context);
        let before = sorted_names(&folder);
        let done = run_cut_at(points, || add_virtual_disk(&context, &mut vm.clone(), 1, None).unwrap());
        let now = load(&context, "lab").unwrap();
        remove_unfinished(&context, &now).unwrap();
        let mut names = sorted_names(&folder);
        if now.extra_disks.is_empty() {
            assert_eq!(names, before, "cut at {points}");
        } else {
            taken_up += 1;
            assert_eq!(
                now.extra_disks,
                [ExtraDisk { path: folder.join("disk-2.qcow2").display().to_string(), made: true }]
            );
            names.retain(|name| name != "disk-2.qcow2");
            assert_eq!(names, before, "cut at {points}: the disk and nothing beside it");
        }
        if done.is_some() {
            assert!(points > 5 && taken_up > 1, "cut at {points}, {taken_up}");
            return;
        }
    }
    panic!("it has more places to be cut at than were tried");
}

/// The crash came right after the settings were saved, and then the user took the disk off again.
#[test]
fn a_disk_its_user_kept_is_never_taken_for_a_leftover() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let mut vm = machine(&context, "lab");
    let cut = (0..MOST_POINTS).any(|points| {
        run_cut_at(points, || add_virtual_disk(&context, &mut vm.clone(), 1, None).unwrap());
        !load(&context, "lab").unwrap().extra_disks.is_empty()
    });
    assert!(cut);
    let path = load(&context, "lab").unwrap().extra_disks[0].path.clone();
    remove_virtual_disk(&context, &mut vm, &path, false).unwrap();
    remove_unfinished(&context, &vm).unwrap();
    assert!(Path::new(&path).is_file());
    attach_virtual_disk(&context, &mut vm, &path).unwrap();
}

#[test]
fn a_file_guesthouse_is_at_work_on_is_attached_by_no_name() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let (vm, mut other) = (machine(&context, "lab"), machine(&context, "other"));
    let made = own_files::begin(&context, &vm, &vm.folder(&context).join("disk"), PART_SUFFIX).unwrap();
    make_empty(&made.file.path, DiskFormat::Qcow2, GIB).unwrap();
    let link = scratch.path("link.qcow2");
    fs::hard_link(&made.file.path, &link).unwrap();
    for path in [&made.file.path, &link] {
        let refused = attach_virtual_disk(&context, &mut other, path.to_str().unwrap()).unwrap_err().0;
        assert!(refused.contains("still at work on"), "{refused}");
    }
    made.end();
    attach_virtual_disk(&context, &mut other, link.to_str().unwrap()).unwrap();
}

/// Two machines that are off may name one disk, whatever each calls it. The second to start may not.
#[test]
fn a_disk_of_a_running_machine_is_known_by_the_file_and_not_by_its_name() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let (mut first, mut second) = (machine(&context, "first"), machine(&context, "second"));
    let shared = add_virtual_disk(&context, &mut first, 1, None).unwrap().path;
    let link = scratch.path("link.qcow2");
    std::os::unix::fs::symlink(&shared, &link).unwrap();
    let link = link.to_str().unwrap();
    attach_virtual_disk(&context, &mut second, link).unwrap();
    // As the task that starts it does, in a slot of its own.
    let mut starting = context.clone();
    starting.slot = crate::slots::number(1);
    let in_use = |machine: &Machine| {
        let found = crate::start_checks::start_problems(&starting, machine).unwrap();
        found.iter().any(|problem| problem.contains("is running"))
    };
    assert!(!in_use(&second));
    let qemu = context.paths.qemu.display().to_string();
    let socket = format!("unix:{}/qmp.sock,server=on", context.run_folder(None).display());
    let drive = format!("file={},format=qcow2", first.disk);
    fake_process(&context, 70, &[&qemu, "-qmp", &socket, "-drive", &drive], &[], "");
    assert!(in_use(&second));
    remove_virtual_disk(&context, &mut second, link, false).unwrap();
    let refused = attach_virtual_disk(&context, &mut second, link).unwrap_err().0;
    assert!(refused.contains("in use by first"), "{refused}");
}

/// The crash came right after the settings were saved, so a note of the disk's making is still there.
fn added_and_cut(scratch: &Scratch, context: &Context) -> (Machine, String) {
    let vm = machine(context, "lab");
    let folder = scratch.path("external");
    fs::create_dir(&folder).unwrap();
    let is_there = || !load(context, "lab").unwrap().extra_disks.is_empty();
    let add = || add_virtual_disk(context, &mut vm.clone(), 1, Some(&folder)).unwrap();
    let points = (0..MOST_POINTS).find(|points| run_cut_at(*points, add).is_none() && is_there());
    assert!(points.is_some());
    let vm = load(context, "lab").unwrap();
    let path = vm.extra_disks[0].path.clone();
    assert!(own_files::is_unfinished(context, Path::new(&path)));
    (vm, path)
}

#[test]
fn a_disk_kept_while_its_drive_was_away_is_there_when_that_is_back() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let (mut vm, path) = added_and_cut(&scratch, &context);
    fs::rename(scratch.path("external"), scratch.path("away")).unwrap();
    remove_virtual_disk(&context, &mut vm, &path, false).unwrap();
    fs::rename(scratch.path("away"), scratch.path("external")).unwrap();
    remove_unfinished(&context, &vm).unwrap();
    assert!(Path::new(&path).is_file());
    attach_virtual_disk(&context, &mut vm, &path).unwrap();
}

/// As every version before this one does, which knows nothing of the note.
#[test]
fn a_disk_that_only_the_settings_let_go_of_is_no_leftover() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let (vm, path) = added_and_cut(&scratch, &context);
    let without = Machine { extra_disks: Vec::new(), ..vm };
    without.save(&context).unwrap();
    remove_unfinished(&context, &without).unwrap();
    assert!(Path::new(&path).is_file());
    assert!(!own_files::is_unfinished(&context, Path::new(&path)));
}

#[test]
fn what_is_chosen_for_a_disk_is_done_to_that_file_or_not_at_all() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let mut vm = machine(&context, "lab");
    let path = add_virtual_disk(&context, &mut vm, 1, None).unwrap().path;
    let chosen = ChosenDisk::of(&vm, &path);
    // Another file by that name, as another program made it. The first is kept, so that it has its number.
    let first = scratch.path("first.qcow2");
    fs::rename(&path, &first).unwrap();
    fs::copy(&first, &path).unwrap();
    for refused in [
        remove_chosen_disk(&context, &chosen, true).map(drop),
        remove_chosen_disk(&context, &chosen, false).map(drop),
        grow_chosen_disk(&context, &chosen, 2),
    ] {
        assert!(refused.unwrap_err().0.contains("not the disk it was"));
    }
    assert!(Path::new(&path).is_file() && load(&context, "lab").unwrap().extra_disks.len() == 1);
    // With its drive away it can only be let go of.
    fs::remove_file(&path).unwrap();
    assert!(remove_chosen_disk(&context, &chosen, true).is_err());
    assert!(remove_chosen_disk(&context, &chosen, false).unwrap().extra_disks.is_empty());
}
