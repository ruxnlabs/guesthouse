use super::*;
use crate::actions::{Task, grow, install};
use crate::host_drives::tests::{fake_disk, name_it, pc_with_a_disk, running};
use crate::host_drives::{add_drive, drive_problems, why_not_offered};
use crate::machine::{Kind, load};
use crate::testing::Scratch;
use crate::vm_host::stand_in::RecordingHost;
use std::process::Command;

const DISK: &str = "ata-Samsung_SSD_860_S3Z";

/// A Windows machine with its folder, on a PC with one disk.
fn pc_and_machine(scratch: &Scratch) -> (Context, Machine) {
    let context = pc_with_a_disk(scratch);
    let folder = context.paths.machines.join("win");
    fs::create_dir_all(&folder).unwrap();
    let disk = folder.join("disk.qcow2").display().to_string();
    let machine = Machine::new("win", "Win", &disk, &folder.join("vars.fd").display().to_string());
    machine.save(&context).unwrap();
    (context, machine)
}

fn on_drive(machine: &Machine) -> Machine {
    Machine { system_drive: Some(Drive { id: DISK.into() }), ..machine.clone() }
}

fn says(found: &[String], text: &str) -> bool {
    found.iter().any(|problem| problem.contains(text))
}

/// Why the machine can't start from its drives now, with these machines running and no others.
fn start_problems(context: &Context, machine: &Machine, others: &[Machine]) -> Vec<String> {
    drive_problems(context, machine, &running(others))
}

/// Another machine, saved, so it counts on or off.
fn saved_other(context: &Context, other: Machine) -> Machine {
    fs::create_dir_all(other.folder(context)).unwrap();
    other.save(context).unwrap();
    other
}

/// A block device of this PC, by its path and its number, to stand in for a drive's node. None in a
/// place with none to see.
fn some_block_device() -> Option<(String, String)> {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};
    for entry in fs::read_dir("/dev").ok()?.flatten() {
        let Ok(found) = entry.metadata() else { continue };
        if found.file_type().is_block_device() {
            let number = rustix::fs::Dev::from(found.rdev());
            let dev = format!("{}:{}", rustix::fs::major(number), rustix::fs::minor(number));
            return Some((entry.path().display().to_string(), dev));
        }
    }
    None
}

#[test]
fn a_drive_is_chosen_by_its_name_or_link_and_kept_by_its_name_under_by_id() {
    let scratch = Scratch::new();
    let (context, mut machine) = pc_and_machine(&scratch);
    let by_id = context.drive_ids.join(DISK).display().to_string();
    for given in [DISK, by_id.as_str()] {
        machine.system_drive = None;
        machine.save(&context).unwrap();
        choose(&context, &mut machine, given).unwrap();
        assert_eq!(load(&context, "win").unwrap().system_drive, Some(Drive { id: DISK.into() }), "{given}");
    }
    assert_eq!(shown(&machine), DISK);
    choose(&context, &mut machine, "none").unwrap();
    assert_eq!(load(&context, "win").unwrap().system_drive, None);
    assert_eq!(shown(&machine), NONE);
}

#[test]
fn a_path_is_the_drive_only_if_it_is_the_device_with_the_drives_number() {
    let scratch = Scratch::new();
    let (context, mut machine) = pc_and_machine(&scratch);
    // A file named as the disk is, anywhere, is not the disk.
    let lookalike = scratch.path("elsewhere/sda");
    scratch.write("elsewhere/sda", "");
    let refused = choose(&context, &mut machine, &lookalike.display().to_string()).unwrap_err();
    assert!(refused.0.contains("is not one of this PC's drives"), "{refused}");
    // Nor is a relative path that ends in a drive's name under by-id.
    let relative = choose(&context, &mut machine, &format!("elsewhere/{DISK}")).unwrap_err();
    assert!(relative.0.contains("is not one of this PC's drives"), "{relative}");
    assert_eq!(load(&context, "win").unwrap().system_drive, None);
    // The disk is found by the device's number, whatever its name.
    let Some((device, number)) = some_block_device() else { return };
    fake_disk(&scratch, "sdz", &number, 1_000, "Some Disk");
    name_it(&scratch, "ata-Some_Disk_1", "sdz");
    choose(&context, &mut machine, &device).unwrap();
    assert_eq!(load(&context, "win").unwrap().system_drive, Some(Drive { id: "ata-Some_Disk_1".into() }));
}

#[test]
fn a_partition_or_a_name_that_is_no_drive_is_refused() {
    let scratch = Scratch::new();
    let (context, mut machine) = pc_and_machine(&scratch);
    let partition = choose(&context, &mut machine, &format!("{DISK}-part1")).unwrap_err();
    assert!(partition.0.contains("is a partition"), "{partition}");
    let gone = choose(&context, &mut machine, "ata-Gone").unwrap_err();
    assert!(gone.0.contains("is not one of this PC's drives"), "{gone}");
    scratch.write("block/loop0/dev", "7:0\n");
    scratch.write("block/loop0/size", "100\n");
    name_it(&scratch, "virtual-loop0", "loop0");
    let refused = choose(&context, &mut machine, "virtual-loop0").unwrap_err();
    assert!(refused.0.contains("is not a drive"), "{refused}");
    assert_eq!(load(&context, "win").unwrap().system_drive, None, "a refusal saves nothing");
}

#[test]
fn a_drive_the_host_uses_or_another_machine_has_beside_its_disk_is_refused() {
    let scratch = Scratch::new();
    let (context, mut machine) = pc_and_machine(&scratch);
    scratch.write("mountinfo", "22 1 8:2 / /mnt/c rw - ntfs3 /dev/sda2 rw\n");
    let mounted = choose(&context, &mut machine, DISK).unwrap_err();
    assert!(mounted.0.contains("is in use, as sda2 is mounted at /mnt/c. Unmount it"), "{mounted}");
    scratch.write("mountinfo", "");
    let other =
        Machine { drives: vec![Drive { id: DISK.into() }], ..Machine::new("data", "Data", "/d", "/v") };
    saved_other(&context, other);
    let beside = choose(&context, &mut machine, DISK).unwrap_err();
    assert!(beside.0.contains("Data has the drive"), "{beside}");
    assert_eq!(load(&context, "win").unwrap().system_drive, None, "a refusal saves nothing");
}

#[test]
fn two_machines_never_start_from_one_drive() {
    let scratch = Scratch::new();
    let (context, mut machine) = pc_and_machine(&scratch);
    saved_other(&context, on_drive(&Machine::new("games", "Games", "/g", "/v")));
    let refused = choose(&context, &mut machine, DISK).unwrap_err();
    assert!(refused.0.contains("Games starts from the drive"), "{refused}");
    assert_eq!(load(&context, "win").unwrap().system_drive, None);
    let found = drive_problems(
        &context,
        &on_drive(&machine),
        &crate::host_drives::OtherMachines::read(&context, &machine),
    );
    assert!(says(&found, "Games starts from the drive"), "even with Games off: {found:?}");
}

#[test]
fn a_drive_another_machine_starts_from_is_never_given_beside_a_disk_even_with_that_machine_off() {
    let scratch = Scratch::new();
    let (context, machine) = pc_and_machine(&scratch);
    saved_other(&context, on_drive(&Machine::new("games", "Games", "/g", "/v")));
    let others = crate::host_drives::OtherMachines::read(&context, &machine);
    let listed = &crate::host_drives::host_drives(&context)[0];
    assert_eq!(why_not_offered(listed, &machine, &others).as_deref(), Some("Games starts from it."));
    let beside = Machine { drives: vec![Drive { id: DISK.into() }], ..machine.clone() };
    assert!(says(&drive_problems(&context, &beside, &others), "Games starts from the drive"));
    let mut adding = machine.clone();
    let refused = add_drive(&context, &mut adding, Drive { id: DISK.into() }).unwrap_err();
    assert!(refused.0.contains("Games starts from the drive"), "{refused}");
    assert!(load(&context, "win").unwrap().drives.is_empty(), "nothing was saved");
}

#[test]
fn drives_beside_two_machines_disks_may_still_be_shared_while_one_runs_at_a_time() {
    let scratch = Scratch::new();
    let (context, machine) = pc_and_machine(&scratch);
    let data =
        Machine { drives: vec![Drive { id: DISK.into() }], ..Machine::new("data", "Data", "/d", "/v") };
    saved_other(&context, data);
    let mut adding = machine.clone();
    add_drive(&context, &mut adding, Drive { id: DISK.into() }).unwrap();
    let others = crate::host_drives::OtherMachines::read(&context, &adding);
    assert_eq!(drive_problems(&context, &adding, &others), Vec::<String>::new());
}

#[test]
fn a_drive_this_user_cannot_open_is_kept_and_the_steps_to_open_it_are_given() {
    use std::os::unix::fs::PermissionsExt;
    // Root opens anything, so only a user that isn't root can see this.
    if rustix::process::getuid().is_root() {
        return;
    }
    let scratch = Scratch::new();
    let (context, mut machine) = pc_and_machine(&scratch);
    scratch.write("udev/b8:0", "E:ID_SERIAL=Samsung_SSD_860_S3Z\n");
    fs::set_permissions(scratch.path("dev/sda"), fs::Permissions::from_mode(0o000)).unwrap();
    let notes = choose(&context, &mut machine, DISK).unwrap();
    assert!(says(&notes, "can't read and write") && says(&notes, "sudo udevadm"), "{notes:?}");
    assert_eq!(load(&context, "win").unwrap().system_drive, Some(Drive { id: DISK.into() }));
    let found = start_problems(&context, &machine, &[]);
    assert!(says(&found, "guesthouse-vm set win system-drive"), "{found:?}");
}

#[test]
fn a_start_from_a_drive_that_is_there_and_free_has_nothing_against_it() {
    let scratch = Scratch::new();
    let (context, machine) = pc_and_machine(&scratch);
    assert_eq!(start_problems(&context, &machine, &[]), Vec::<String>::new());
    assert_eq!(start_problems(&context, &on_drive(&machine), &[]), Vec::<String>::new());
}

#[test]
fn a_start_is_refused_while_the_drive_is_gone_used_by_the_host_or_by_another_machine() {
    let scratch = Scratch::new();
    let (context, machine) = pc_and_machine(&scratch);
    let machine = on_drive(&machine);
    scratch.write("swaps", "Filename Type Size Used Priority\n/dev/sda2 partition 8 0 -2\n");
    assert!(says(&start_problems(&context, &machine, &[]), "is in use, as sda2 is used for swap"));
    scratch.write("swaps", "");
    scratch.write("block/sda/holders/dm-0/x", "");
    assert!(says(&start_problems(&context, &machine, &[]), "is held by dm-0"));
    fs::remove_dir_all(scratch.path("block/sda/holders")).unwrap();
    let games = Machine { name: "Games".into(), ..Machine::new("games", "Games", "/g", "/v") };
    assert!(says(&start_problems(&context, &machine, &[on_drive(&games)]), "Games starts from the drive"));
    let beside = Machine { drives: vec![Drive { id: DISK.into() }], ..games.clone() };
    assert!(says(&start_problems(&context, &machine, &[beside]), "Games has the drive"));
    fs::remove_file(context.drive_ids.join(DISK)).unwrap();
    let missing = start_problems(&context, &machine, &[]);
    assert!(says(&missing, "The system drive ata-Samsung_SSD_860_S3Z is missing"), "{missing:?}");
    assert!(says(&missing, "guesthouse-vm set win system-drive none"), "{missing:?}");
}

#[test]
fn a_start_is_refused_while_another_machine_has_the_drive_beside_its_disk_even_when_off() {
    let scratch = Scratch::new();
    let (context, machine) = pc_and_machine(&scratch);
    let other =
        Machine { drives: vec![Drive { id: DISK.into() }], ..Machine::new("data", "Data", "/d", "/v") };
    saved_other(&context, other);
    let others = crate::host_drives::OtherMachines::read(&context, &machine);
    assert!(says(&drive_problems(&context, &on_drive(&machine), &others), "Data has the drive"));
}

#[test]
fn a_partition_named_as_the_system_drive_is_refused_at_the_start() {
    let scratch = Scratch::new();
    let (context, machine) = pc_and_machine(&scratch);
    let machine = Machine { system_drive: Some(Drive { id: format!("{DISK}-part2") }), ..machine };
    assert!(says(&start_problems(&context, &machine, &[]), "is a partition"));
}

#[test]
fn the_whole_start_check_does_not_miss_the_image_a_machine_on_a_drive_has_no_use_for() {
    let scratch = Scratch::new();
    let (context, machine) = pc_and_machine(&scratch);
    let found = crate::start_checks::start_problems(&context, &on_drive(&machine)).unwrap();
    assert!(!says(&found, "disk.qcow2"), "{found:?}");
    let found = crate::start_checks::start_problems(&context, &machine).unwrap();
    assert!(says(&found, "disk.qcow2"), "the check itself must work: {found:?}");
}

#[test]
fn a_machine_on_a_drive_is_windows_installed_and_kept_whole() {
    let machine = on_drive(&Machine::new("win", "Win", "/m/disk.qcow2", "/m/vars.fd"));
    assert_eq!(machine.problems(28), Vec::<String>::new());
    let backing = crate::disk_image::backing::BackingFile { path: "/b".into(), format: "qcow2".into() };
    for (changed, said) in [
        (Machine { kind: Kind::Plain, ..machine.clone() }, "for Windows machines"),
        (Machine { installing: true, ..machine.clone() }, "can't install one"),
        (Machine { throwaway: true, ..machine.clone() }, "can't be a throwaway"),
        (Machine { backing_files: vec![backing], ..machine.clone() }, "no disk image to be built on"),
        (Machine { drives: vec![Drive { id: DISK.into() }], ..machine.clone() }, "already its system drive"),
        (Machine { system_drive: Some(Drive { id: "../sda".into() }), ..machine.clone() }, "names under"),
    ] {
        assert!(says(&changed.problems(28), said), "{said}: {:?}", changed.problems(28));
    }
}

#[test]
fn the_setting_is_left_out_of_the_file_until_there_is_one() {
    let machine = Machine::new("win", "Win", "/m/disk.qcow2", "/m/vars.fd");
    assert!(!serde_json::to_string(&machine).unwrap().contains("system_drive"));
    let text = serde_json::to_string(&on_drive(&machine)).unwrap();
    assert!(text.contains(&format!(r#""system_drive":{{"id":"{DISK}"}}"#)), "{text}");
    let read: Machine = serde_json::from_str(&text).unwrap();
    assert_eq!(read.system_drive, Some(Drive { id: DISK.into() }));
}

#[test]
fn the_app_finds_a_qemu_by_the_drive_and_not_by_the_image_left_behind() {
    let machine = on_drive(&Machine::new("win", "Win", "/m/disk.qcow2", "/m/vars.fd"));
    let marked = format!("fd=40,set=40,opaque=guesthouse-system-drive:win:{DISK}");
    assert!(crate::processes::opens_disk(marked.as_bytes(), &machine));
    let image = r#"{"driver":"qcow2","file":{"driver":"file","filename":"/m/disk.qcow2"},"node-name":"hd0"}"#;
    assert!(!crate::processes::opens_disk(image.as_bytes(), &machine));
    let on_image = Machine { system_drive: None, ..machine.clone() };
    assert!(!crate::processes::opens_disk(marked.as_bytes(), &on_image));
    let other = Machine { id: "games".into(), ..machine };
    assert!(!crate::processes::opens_disk(marked.as_bytes(), &other), "another machine's note isn't its own");
}

/// What only a disk image can have done to it is refused for a machine on a drive, even with the image
/// it had still beside it.
#[test]
fn what_needs_a_disk_image_is_refused_and_leaves_the_image_alone() {
    let scratch = Scratch::new();
    let (context, machine) = pc_and_machine(&scratch);
    let made = Command::new("qemu-img").args(["create", "-q", "-f", "qcow2", &machine.disk, "1G"]).status();
    assert!(made.unwrap().success());
    let mut machine = on_drive(&machine);
    machine.save(&context).unwrap();
    let before = fs::read(&machine.disk).unwrap();
    let host = RecordingHost::default();
    let task = || Task::new(&context, &host, "test", machine.clone());
    let refusals = [
        crate::snapshots::take_snapshot(&mut task(), "Before").unwrap_err(),
        crate::snapshots::go_back(&mut task(), "1").unwrap_err(),
        crate::snapshots::delete_snapshot(&mut task(), "1").unwrap_err(),
        grow(&mut task(), 4).unwrap_err(),
        install(&mut task()).unwrap_err(),
        crate::export::plan_export(&context, &machine, &scratch.path("win.ghx")).unwrap_err(),
        crate::duplicate::plan_duplicate(&context, &machine, "Copy", false).unwrap_err(),
        crate::throwaway::set_throwaway(&context, &mut machine, true).unwrap_err(),
        crate::throwaway::ThrowawayRun::prepare(&context, &machine).err().unwrap(),
    ];
    for refused in refusals {
        assert!(
            refused.0.starts_with("Win starts from the drive ata-Samsung_SSD_860_S3Z, not a disk image"),
            "{refused}"
        );
    }
    assert!(crate::snapshots::list_snapshots(&context, &machine).is_empty());
    assert!(!crate::auto_snapshot::applies_to(&machine) && !crate::auto_snapshot::disk_can_hold(&machine));
    assert_eq!(crate::auto_snapshot::restore_point(&context, &machine), None);
    assert_eq!(fs::read(&machine.disk).unwrap(), before, "the image is as it was");
    assert!(!load(&context, "win").unwrap().throwaway);
}

#[test]
fn a_system_drive_is_not_offered_beside_a_disk_and_holds_back_a_start_that_has_it_there() {
    use crate::host_drives::host_drives;
    let scratch = Scratch::new();
    let (context, machine) = pc_and_machine(&scratch);
    let listed = &host_drives(&context)[0];
    let own = on_drive(&machine);
    let nobody = crate::host_drives::OtherMachines::default();
    assert_eq!(why_not_offered(listed, &own, &nobody).as_deref(), Some("This machine starts from it."));
    let games = on_drive(&Machine::new("games", "Games", "/g", "/v"));
    let other = Machine::new("data", "Data", "/d", "/v");
    let offered = why_not_offered(listed, &other, &running(std::slice::from_ref(&games)));
    assert_eq!(offered.as_deref(), Some("Games starts from it."));
    let beside = Machine { drives: vec![Drive { id: DISK.into() }], ..other };
    assert!(says(&start_problems(&context, &beside, &[games]), "Games starts from the drive"));
}

#[test]
fn an_nvidia_machine_set_on_a_drive_has_the_nvapi_wrapper_off_until_the_user_turns_it_on() {
    let scratch = Scratch::new();
    let (context, mut machine) = pc_and_machine(&scratch);
    assert!(machine.nvapi_wrapper());
    let notes = choose(&context, &mut machine, DISK).unwrap();
    assert!(says(&notes, "set win dlss on"), "{notes:?}");
    assert!(!load(&context, "win").unwrap().nvapi_wrapper());
    machine.nvapi_wrapper_off = false;
    machine.save(&context).unwrap();
    let notes = choose(&context, &mut machine, DISK).unwrap();
    assert!(
        notes.is_empty() && load(&context, "win").unwrap().nvapi_wrapper(),
        "the same drive again keeps it"
    );
}

#[test]
fn the_guest_is_shown_the_drives_controller_and_sectors() {
    let scratch = Scratch::new();
    let (context, _) = pc_and_machine(&scratch);
    let drive = Drive { id: DISK.into() };
    let plain = Shape::of(&context, &drive);
    assert_eq!(plain, Shape { nvme: false, logical_sector: 512, physical_sector: 512 });
    assert_eq!(plain.sector_words(), "");
    assert_eq!(sector_problem(&context, &drive), None);
    scratch.write("block/sda/queue/physical_block_size", "4096\n");
    assert_eq!(Shape::of(&context, &drive).sector_words(), ",physical_block_size=4096");
    assert_eq!(sector_problem(&context, &drive), None, "SATA can show larger physical sectors");
    fake_disk(&scratch, "nvme0n1", "259:0", 1_000, "Samsung SSD 970");
    name_it(&scratch, "nvme-Samsung_SSD_970_1", "nvme0n1");
    scratch.write("block/nvme0n1/queue/logical_block_size", "4096\n");
    scratch.write("block/nvme0n1/queue/physical_block_size", "4096\n");
    let nvme = Drive { id: "nvme-Samsung_SSD_970_1".into() };
    let shape = Shape::of(&context, &nvme);
    assert!(shape.nvme);
    assert_eq!(shape.sector_words(), ",logical_block_size=4096,physical_block_size=4096");
    assert_eq!(sector_problem(&context, &nvme), None);
    assert!(Shape::of(&context, &Drive { id: "nvme-Gone".into() }).nvme, "a drive that's gone");
}

#[test]
fn a_sata_drive_with_large_sectors_is_refused() {
    let scratch = Scratch::new();
    let (context, mut machine) = pc_and_machine(&scratch);
    scratch.write("block/sda/queue/logical_block_size", "4096\n");
    let refused = choose(&context, &mut machine, DISK).unwrap_err();
    assert!(refused.0.contains("has 4096-byte sectors"), "{refused}");
    assert!(says(&start_problems(&context, &on_drive(&machine), &[]), "has 4096-byte sectors"));
}
