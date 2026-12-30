use super::*;
use crate::duplicate::Staging;
use crate::extra_disks::{add_virtual_disk, attach_virtual_disk};
use crate::library::{NewMachine, create};
use crate::machine::{ExtraDisk, Kind, Machine, load};
use crate::remote_access::Access;
use crate::testing::{Scratch, scratch_context};
use std::process::Command;

/// A machine to be, whose disk goes on another drive.
fn plan(context: &Context, scratch: &Scratch) -> Machine {
    fs::create_dir_all(scratch.path("drive")).unwrap();
    let place = scratch.path("drive/lab");
    let vars = context.paths.machines.join("lab/vars.fd").display().to_string();
    Machine {
        kind: Kind::Plain,
        disk_folder: place.display().to_string(),
        ..Machine::new("lab", "Lab", &place.join("disk.qcow2").display().to_string(), &vars)
    }
}

/// What a machine that was being made leaves when its app goes: a disk that is whole, on the other drive.
fn cut_short(context: &Context, scratch: &Scratch) -> PathBuf {
    let staging = Staging::new(context, &plan(context, scratch)).unwrap().unwrap();
    let built = staging.as_a_machine(context, &plan(context, scratch)).1;
    let made = Command::new("qemu-img").args(["create", "-q", "-f", "qcow2", &built.disk, "1G"]).status();
    assert!(made.unwrap().success());
    built.disk.into()
}

fn mine(context: &Context, scratch: &Scratch) -> Machine {
    let new = NewMachine {
        name: "Mine".into(),
        iso: scratch.write("linux.iso", "disc").display().to_string(),
        kind: Kind::Plain,
        windows_disc: false,
        cores: 1,
        ram_gib: 1,
        disk_gib: 1,
        refresh_hz: None,
        user: String::new(),
        password: String::new(),
        amd_gpu: None,
        disk_place: String::new(),
        gpu_maker: None,
        access: Access::NEW,
    };
    create(context, &new).unwrap()
}

#[test]
fn a_disk_that_goes_with_a_machine_being_made_is_given_to_no_other() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let mut mine = mine(&context, &scratch);
    let disk = cut_short(&context, &scratch);
    let link = scratch.path("link.qcow2");
    std::os::unix::fs::symlink(&disk, &link).unwrap();
    for name in [&disk, &link] {
        let refused = attach_virtual_disk(&context, &mut mine, name.to_str().unwrap()).unwrap_err().0;
        assert!(refused.contains("a machine is being made"), "{refused}");
    }
    add_virtual_disk(&context, &mut mine, 1, disk.parent()).unwrap_err();
    sweep_abandoned(&context);
    assert!(!disk.exists() && !staging_root(&context).exists());
    assert!(sorted_names(&scratch.path("drive")).is_empty());
}

/// A machine has it all the same, by a version that didn't ask, and a program has the other one open.
#[test]
fn a_disk_that_is_in_use_is_not_swept_away_and_its_machines_name_is_free() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let before = mine(&context, &scratch);
    let disk = cut_short(&context, &scratch);
    let extra_disks = vec![ExtraDisk::attached(disk.display().to_string())];
    Machine { extra_disks, ..before.clone() }.save(&context).unwrap();
    for _ in 0..2 {
        sweep_abandoned(&context);
        assert!(disk.is_file());
    }
    let waits = "What is left of a machine that was being made, lab, stays for now";
    assert_eq!(crate::log::read_log(&context).matches(waits).count(), 1, "it is said once");
    assert_eq!(crate::library::new_id(&context, "Lab"), "lab");
    before.save(&context).unwrap();
    let user = crate::disk_image::hold::tests::RawDiskUser::of_qcow2(&disk);
    sweep_abandoned(&context);
    assert!(disk.is_file());
    drop(user);
    sweep_abandoned(&context);
    assert!(!disk.exists() && !staging_root(&context).exists());
}

#[test]
fn a_folder_that_only_has_the_name_of_what_was_left_stays() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let disk = cut_short(&context, &scratch);
    let folder = disk.parent().unwrap();
    fs::rename(folder, scratch.path("saved")).unwrap();
    fs::create_dir(folder).unwrap();
    let mut mine = mine(&context, &scratch);
    let added = add_virtual_disk(&context, &mut mine, 1, Some(folder)).unwrap();
    sweep_abandoned(&context);
    assert!(Path::new(&added.path).is_file() && scratch.path("saved/disk.qcow2").is_file());
    assert_eq!(load(&context, "mine").unwrap().extra_disks, [added]);
}

/// Its drive is not plugged in at the next start, and is some days later.
#[test]
fn what_was_left_on_a_drive_that_is_away_goes_once_that_is_back() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let disk = cut_short(&context, &scratch);
    fs::rename(scratch.path("drive"), scratch.path("away")).unwrap();
    for mount_point in [false, true] {
        if mount_point {
            fs::create_dir(scratch.path("drive")).unwrap();
        }
        sweep_abandoned(&context);
        assert_eq!(sorted_names(&staging_root(&context)).len(), 1);
    }
    fs::remove_dir(scratch.path("drive")).unwrap();
    fs::rename(scratch.path("away"), scratch.path("drive")).unwrap();
    assert!(disk.is_file());
    sweep_abandoned(&context);
    assert!(!disk.exists() && !staging_root(&context).exists(), "{}", crate::log::read_log(&context));
}

/// Up to 0.24.0 the note was the folder's name alone, which says nothing of whose it is by now.
#[test]
fn a_folder_noted_by_its_name_alone_is_kept_and_named_in_the_log() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let disk = scratch.write("drive/.duplicate-lab/disk.qcow2", "a disk");
    let folder = disk.parent().unwrap().display().to_string();
    scratch.write(&format!("{}/lab/{NOTE}", staging_root(&context).display()), &folder);
    sweep_abandoned(&context);
    assert!(disk.is_file() && !staging_root(&context).exists());
    assert!(crate::log::read_log(&context).contains(&format!("{folder} may be of a machine")));
}

#[test]
fn a_name_as_long_as_a_folders_can_be_works_on_another_drive_too() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let long = |machine: Machine| Machine {
        id: "a".repeat(255),
        disk_folder: scratch.path("drive").join("a".repeat(255)).display().to_string(),
        ..machine
    };
    let staging = Staging::new(&context, &long(plan(&context, &scratch))).unwrap().unwrap();
    staging.take_away(&context);
    assert!(!staging_root(&context).exists() && sorted_names(&scratch.path("drive")).is_empty());
    // One that can't be begun leaves nothing.
    fs::remove_dir(scratch.path("drive")).unwrap();
    let gone = Machine {
        disk_folder: scratch.path("drive/lab").display().to_string(),
        ..Machine::new("lab", "Lab", "/d", "/v")
    };
    let refused = Staging::new(&context, &gone).err().unwrap().0;
    assert!(
        refused.starts_with(&format!("The disk can't be made in {}", scratch.path("drive").display())),
        "{refused}"
    );
    assert!(!staging_root(&context).exists());
}

/// Whatever became of the note of one, disks can be added to all machines.
#[test]
fn a_note_that_says_nothing_keeps_no_disk_from_being_added() {
    for (note, goes) in [("", true), ("{\"path\":", false)] {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let mut mine = mine(&context, &scratch);
        let place = staging_root(&context).join("old");
        fs::create_dir_all(place.join(STAGED_FOLDER)).unwrap();
        fs::write(place.join(NOTE), note).unwrap();
        add_virtual_disk(&context, &mut mine, 1, None).unwrap();
        sweep_abandoned(&context);
        assert_eq!(staging_root(&context).exists(), !goes, "{note}");
        add_virtual_disk(&context, &mut mine, 1, None).unwrap();
    }
}
