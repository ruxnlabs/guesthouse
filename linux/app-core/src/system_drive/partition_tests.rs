//! A machine on some partitions of a drive, and drives' partitions beside a disk.

use super::*;
use crate::host_drives::partitions::tests::{DISK, ESP, LINUX, WINDOWS, pc_with_a_gpt_disk};
use crate::host_drives::tests::running;
use crate::host_drives::{add_drive, drive_problems, remove_partition, why_partition_not_offered};
use crate::machine::load;
use crate::testing::Scratch;

/// A Windows machine with its folder, on a PC with one GPT disk.
fn pc_and_machine(scratch: &Scratch, id: &str) -> (Context, Machine) {
    let context = pc_with_a_gpt_disk(scratch);
    let machine = saved(&context, id);
    (context, machine)
}

fn saved(context: &Context, id: &str) -> Machine {
    let folder = context.paths.machines.join(id);
    fs::create_dir_all(&folder).unwrap();
    let disk = folder.join("disk.qcow2").display().to_string();
    let machine = Machine::new(id, id, &disk, &folder.join("vars.fd").display().to_string());
    machine.save(context).unwrap();
    machine
}

fn windows_partitions() -> Drive {
    Drive::partitions(DISK, vec![ESP.into(), WINDOWS.into()])
}

#[test]
fn partitions_are_chosen_by_their_paths_or_guids_and_shown_as_set_takes_them() {
    let scratch = Scratch::new();
    let (context, mut machine) = pc_and_machine(&scratch, "win");
    let by_path = format!(
        "{},{}",
        context.partition_ids.join(ESP).display(),
        context.partition_ids.join(WINDOWS).display()
    );
    // A path that isn't a link under by-partuuid is found by its device number, which a test's
    // stand-in nodes don't have: the GUIDs and their links are what a test can show.
    for given in [format!("{ESP},{WINDOWS}"), format!("{ESP}, {WINDOWS},{ESP}")] {
        machine.system_drive = None;
        choose(&context, &mut machine, &given).unwrap();
        assert_eq!(load(&context, "win").unwrap().system_drive, Some(windows_partitions()), "{given}");
    }
    assert_eq!(shown(&machine), format!("{ESP},{WINDOWS}"));
    let error = choose(&context, &mut machine, &by_path).unwrap_err().0;
    assert!(error.contains("not a partition of this PC"), "{error}");
    choose(&context, &mut machine, WINDOWS).unwrap();
    assert_eq!(
        machine.system_drive,
        Some(Drive::partitions(DISK, vec![WINDOWS.into()])),
        "one partition alone"
    );
}

#[test]
fn a_partition_the_host_has_mounted_or_of_an_mbr_is_not_chosen() {
    let scratch = Scratch::new();
    let (context, mut machine) = pc_and_machine(&scratch, "win");
    scratch.write("mountinfo", "36 1 259:13 / / rw - btrfs /dev/nvme0n1p3 rw\n");
    let error = choose(&context, &mut machine, &format!("{ESP},{LINUX}")).unwrap_err().0;
    assert!(error.contains("is in use, as nvme0n1p3 is mounted at /"), "{error}");
    // The others of the same drive can still be had: the host's use of one isn't the drive's.
    choose(&context, &mut machine, &format!("{ESP},{WINDOWS}")).unwrap();
    let udev = scratch.path("udev/b259:13");
    fs::write(&udev, fs::read_to_string(&udev).unwrap().replace("SCHEME=gpt", "SCHEME=dos")).unwrap();
    let error = choose(&context, &mut machine, LINUX).unwrap_err().0;
    assert!(error.contains("MBR"), "{error}");
}

#[test]
fn two_machines_can_have_different_partitions_of_one_drive_but_not_the_same() {
    let scratch = Scratch::new();
    let (context, mut windows) = pc_and_machine(&scratch, "win");
    choose(&context, &mut windows, &format!("{ESP},{WINDOWS}")).unwrap();
    let mut linux = saved(&context, "lin");
    add_drive(&context, &mut linux, Drive::partitions(DISK, vec![LINUX.into()])).unwrap();
    let mut other = saved(&context, "other");
    let error = add_drive(&context, &mut other, Drive::partitions(DISK, vec![WINDOWS.into()])).unwrap_err().0;
    assert!(error.contains("win starts from the drive"), "{error}");
    let error = add_drive(&context, &mut other, Drive::new(DISK)).unwrap_err().0;
    assert!(error.contains("win starts from the drive"), "the whole drive has theirs in it: {error}");
    let error = choose(&context, &mut other, LINUX).unwrap_err().0;
    assert!(error.contains("lin has the drive"), "{error}");
    let host = &crate::host_drives::host_drives(&context)[0];
    let others = crate::host_drives::OtherMachines::read(&context, &other);
    let note = |number: usize| why_partition_not_offered(host, &host.partitions[number], &other, &others);
    assert_eq!(note(1).as_deref(), Some("win starts from it."));
    assert_eq!(note(2), None, "lin is off, and has it beside its disk");
    let others = crate::host_drives::OtherMachines { running: vec![linux.clone()], all: others.all.clone() };
    let note = |number: usize| why_partition_not_offered(host, &host.partitions[number], &other, &others);
    assert_eq!(note(2).as_deref(), Some("In use by lin, which is running."));
}

#[test]
fn more_partitions_of_a_drive_join_those_the_machine_has_as_one_disk() {
    let scratch = Scratch::new();
    let (context, mut machine) = pc_and_machine(&scratch, "win");
    add_drive(&context, &mut machine, Drive::partitions(DISK, vec![LINUX.into()])).unwrap();
    add_drive(&context, &mut machine, Drive::partitions(DISK, vec![ESP.into(), LINUX.into()])).unwrap();
    let drives = load(&context, "win").unwrap().drives;
    assert_eq!(drives, [Drive::partitions(DISK, vec![LINUX.into(), ESP.into()])]);
    let host = &crate::host_drives::host_drives(&context)[0];
    let others = crate::host_drives::OtherMachines::read(&context, &machine);
    let whole = crate::host_drives::why_not_offered(host, &machine, &others).unwrap();
    assert_eq!(whole, "This machine has some of its partitions. Remove them to give all of it.");
    let twice =
        Machine { drives: vec![drives[0].clone(), Drive::partitions(DISK, vec![WINDOWS.into()])], ..machine };
    assert!(
        twice.problems(32).iter().any(|problem| problem == &format!("{DISK} is given twice.")),
        "one GUID, two disks"
    );
    let beside =
        Machine { system_drive: Some(windows_partitions()), drives: vec![drives[0].clone()], ..twice };
    assert!(beside.problems(32).iter().any(|problem| problem.contains("is already its system drive")));
}

#[test]
fn a_start_says_what_keeps_it_from_its_partitions() {
    let scratch = Scratch::new();
    let (context, machine) = pc_and_machine(&scratch, "win");
    let machine = Machine { system_drive: Some(windows_partitions()), ..machine };
    let problems = drive_problems(&context, &machine, &running(&[]));
    // The stand-in nodes are this user's files, so only the GPU and sector checks are left, and pass.
    assert_eq!(problems, Vec::<String>::new());
    scratch.write("mountinfo", "36 1 259:12 / /mnt/c rw - ntfs3 /dev/nvme0n1p2 rw\n");
    let problems = drive_problems(&context, &machine, &running(&[]));
    assert_eq!(
        problems,
        [format!(
            "The drive {DISK} (partitions {ESP}, {WINDOWS}) is in use, as nvme0n1p2 is mounted at /mnt/c. Unmount \
             it, or stop what else has it, first."
        )]
    );
    fs::remove_file(context.partition_ids.join(ESP)).unwrap();
    let problems = drive_problems(&context, &machine, &running(&[]));
    assert!(problems[0].contains(&format!("partition {ESP} of the drive {DISK} is missing")), "{problems:?}");
}

#[test]
fn a_whole_drive_is_written_as_before_and_partitions_only_when_given() {
    let whole = serde_json::to_string(&Drive::new(DISK)).unwrap();
    assert_eq!(whole, format!("{{\"id\":\"{DISK}\"}}"), "an older build still reads it");
    let some = serde_json::to_value(Drive::partitions(DISK, vec![ESP.into()])).unwrap();
    assert_eq!(some["partitions"], serde_json::json!([ESP]));
    let bad = Machine {
        drives: vec![Drive::partitions(DISK, vec!["../x".into(), ESP.into(), ESP.into()])],
        ..Machine::new("w", "W", "/d", "/v")
    };
    let problems = bad.problems(32);
    assert!(
        problems.iter().any(|problem| problem.contains("one of the names under /dev/disk/by-partuuid")),
        "{problems:?}"
    );
    assert!(
        problems.iter().any(|problem| problem.contains(&format!("partition {ESP} of {DISK} is given twice"))),
        "{problems:?}"
    );
}

#[test]
fn a_partition_is_taken_out_alone_and_the_drive_with_its_last() {
    let scratch = Scratch::new();
    let (context, mut machine) = pc_and_machine(&scratch, "win");
    add_drive(&context, &mut machine, Drive::partitions(DISK, vec![ESP.into(), LINUX.into()])).unwrap();
    add_drive(&context, &mut machine, Drive::new("ata-Other_Disk")).unwrap();
    remove_partition(&context, &mut machine, DISK, ESP).unwrap();
    let drives = load(&context, "win").unwrap().drives;
    assert_eq!(drives, [Drive::partitions(DISK, vec![LINUX.into()]), Drive::new("ata-Other_Disk")]);
    remove_partition(&context, &mut machine, DISK, LINUX).unwrap();
    assert_eq!(load(&context, "win").unwrap().drives, [Drive::new("ata-Other_Disk")], "not the whole drive");
    remove_partition(&context, &mut machine, "ata-Other_Disk", ESP).unwrap();
    assert_eq!(load(&context, "win").unwrap().drives, [Drive::new("ata-Other_Disk")], "a whole drive stays");
}
