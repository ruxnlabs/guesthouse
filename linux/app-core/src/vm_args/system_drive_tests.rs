use super::*;
use crate::machine::Drive;
use crate::slots;
use crate::testing::{Scratch, scratch_context};
use guesthouse_jail::Grant;

const SAMSUNG: &str = "nvme-Samsung_SSD_970_EVO_Plus_1TB_S1";

/// A machine on a drive that isn't on this PC, which goes on NVMe.
fn on_drive() -> Machine {
    Machine {
        system_drive: Some(Drive::new(SAMSUNG)),
        ..Machine::new("win", "Win", "/m/disk.qcow2", "/m/vars.fd")
    }
}

fn plan_of(machine: &Machine) -> (Scratch, VmPlan) {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let plan = VmPlan::new(&context, machine, Boot::Gpu, slots::first(), 0);
    (scratch, plan)
}

fn jail() -> QemuJail {
    QemuJail {
        launcher: "/p/guesthouse-jail".into(),
        namespaces: true,
        qemu_sandbox: true,
        sound_socket: None,
        backing_files: Vec::new(),
    }
}

#[test]
fn the_system_drive_is_handed_over_first_and_is_the_disk_the_guest_had() {
    let (_scratch, plan) = plan_of(&on_drive());
    let arguments = plan.qemu_arguments();
    super::drive_rules::check(&arguments);
    let at = arguments.iter().position(|word| word.starts_with("fd=40,")).unwrap() - 1;
    assert_eq!(
        arguments[at..at + 6],
        [
            "-add-fd",
            &format!("fd=40,set=40,opaque=guesthouse-system-drive:win:{SAMSUNG}"),
            "-blockdev",
            "driver=host_device,node-name=hd0,filename=/dev/fdset/40,cache.direct=on,discard=unmap",
            "-device",
            "nvme,serial=guesthouse,drive=hd0,bootindex=1",
        ]
    );
    assert!(!arguments.iter().any(|word| word.contains("disk.qcow2")), "{arguments:?}");
}

#[test]
fn the_drive_goes_on_the_controller_of_its_kind_whatever_the_image_had() {
    let scratch = Scratch::new();
    let context = crate::host_drives::tests::pc_with_a_disk(&scratch);
    let device = |machine: &Machine| {
        let arguments = VmPlan::new(&context, machine, Boot::Gpu, slots::first(), 0).qemu_arguments();
        arguments.into_iter().find(|word| word.contains("drive=hd0,")).unwrap()
    };
    assert_eq!(
        device(&Machine { nvme: false, ..on_drive() }),
        "nvme,serial=guesthouse,drive=hd0,bootindex=1"
    );
    let sata =
        Machine { system_drive: Some(Drive::new("ata-Samsung_SSD_860_S3Z")), nvme: true, ..on_drive() };
    assert_eq!(device(&sata), "ide-hd,bus=ahci.0,drive=hd0,bootindex=1");
    scratch.write("block/sda/queue/physical_block_size", "4096\n");
    assert_eq!(device(&sata), "ide-hd,bus=ahci.0,drive=hd0,bootindex=1,physical_block_size=4096");
    let image = Machine { system_drive: None, ..sata };
    assert_eq!(device(&image), "nvme,serial=guesthouse,drive=hd0,bootindex=1", "an image keeps its own");
}

#[test]
fn the_words_before_and_after_the_disk_are_those_of_a_machine_on_an_image() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let plan =
        |machine: &Machine| VmPlan::new(&context, machine, Boot::Gpu, slots::first(), 0).qemu_arguments();
    let image = Machine { system_drive: None, nvme: true, ..on_drive() };
    let (image, drive) = (plan(&image), plan(&on_drive()));
    let node = image.iter().position(|word| word.contains("disk.qcow2")).unwrap();
    assert_eq!(image[..node - 1], drive[..node - 1]);
    assert_eq!(image[node + 1..], drive[node + 3..]);
}

#[test]
fn drives_beside_it_take_the_numbers_after_it() {
    let machine = Machine { drives: vec![Drive::new("ata-Other")], ..on_drive() };
    let (_scratch, plan) = plan_of(&machine);
    assert_eq!(plan.opened_drives(), [Drive::new(SAMSUNG), Drive::new("ata-Other")]);
    let arguments = plan.qemu_arguments();
    assert!(arguments.iter().any(|word| word == "fd=41,set=41"));
    assert!(
        arguments
            .iter()
            .any(|word| word.starts_with("driver=host_device,node-name=drive1,filename=/dev/fdset/41,"))
    );
    assert!(arguments.iter().any(|word| word == "ide-hd,bus=ahci.3,drive=drive1"));
}

#[test]
fn a_qemu_the_app_does_not_start_opens_it_by_its_name() {
    let (_scratch, plan) = plan_of(&on_drive());
    let files = memory_files_in(Path::new("/dev/shm"), slots::first());
    let arguments = plan.standalone(files, Path::new("/dev/disk/by-id")).qemu_arguments();
    let node = format!(
        "driver=host_device,node-name=hd0,filename=/dev/disk/by-id/{SAMSUNG},cache.direct=on,discard=unmap"
    );
    assert!(arguments.contains(&node), "{arguments:?}");
    assert!(!arguments.iter().any(|word| word == "-add-fd" || word.contains("fdset")));
}

#[test]
fn the_jail_grants_nothing_for_an_image_it_does_not_have() {
    let (_scratch, plan) = plan_of(&on_drive());
    assert!(plan.disk.is_empty());
    let rules = plan.qemu_jail_plan(&jail());
    assert!(!rules.paths.iter().any(|(_, path)| path.ends_with("disk.qcow2")), "{:?}", rules.paths);
    assert!(rules.paths.contains(&(Grant::Write, "/m/vars.fd".into())));
}

#[test]
fn a_missing_image_is_no_reason_to_refuse_a_start_from_a_drive() {
    let (_scratch, plan) = plan_of(&on_drive());
    assert_eq!(plan.checked_backing_files().unwrap(), Vec::<PathBuf>::new());
}

#[test]
fn the_app_finds_the_machine_its_qemu_runs_by_the_drive() {
    let marked = format!("fd=40,set=40,opaque=guesthouse-system-drive:win:{SAMSUNG}");
    assert!(names_system_drive(marked.as_bytes(), "win", SAMSUNG));
    assert!(!names_system_drive(marked.as_bytes(), "games", SAMSUNG), "it is one machine's");
    assert!(!names_system_drive(marked.as_bytes(), "in", SAMSUNG));
    assert!(!names_system_drive(marked.as_bytes(), "win", "nvme-Samsung_SSD_970_EVO_Plus_1TB"));
    let by_path = format!("driver=host_device,node-name=hd0,filename=/ids/{SAMSUNG},cache.direct=on");
    assert!(names_system_drive(by_path.as_bytes(), "win", SAMSUNG));
    let longer = format!("driver=host_device,node-name=hd0,filename=/ids/{SAMSUNG},,2,cache.direct=on");
    assert!(!names_system_drive(longer.as_bytes(), "win", SAMSUNG), "a doubled comma goes on with the name");
    let beside = format!("driver=host_device,node-name=drive1,filename=/ids/{SAMSUNG},cache.direct=on");
    assert!(
        !names_system_drive(beside.as_bytes(), "win", SAMSUNG),
        "a drive beside a disk isn't a system drive"
    );
    assert!(!names_system_drive(b"fd=40,set=40", "win", SAMSUNG));
}

/// A machine on some partitions of a drive.
fn on_partitions() -> Machine {
    let drive = Drive::partitions(SAMSUNG, vec!["aaaa-1".into(), "bbbb-2".into()]);
    Machine { system_drive: Some(drive), ..on_drive() }
}

#[test]
fn partitions_are_a_disk_on_the_socket_qemu_is_handed_with_no_set() {
    let machine =
        Machine { drives: vec![Drive::partitions("ata-Other", vec!["cccc-3".into()])], ..on_partitions() };
    let (_scratch, plan) = plan_of(&machine);
    let arguments = plan.qemu_arguments();
    super::drive_rules::check(&arguments);
    let system = format!(
        "driver=nbd,node-name=hd0,server.type=fd,server.str=40,export=guesthouse-system-drive:win:{SAMSUNG}"
    );
    let at = arguments.iter().position(|word| *word == system).unwrap();
    assert_eq!(arguments[at - 1], "-blockdev");
    assert_eq!(arguments[at + 1..at + 3], ["-device", "nvme,serial=guesthouse,drive=hd0,bootindex=1"]);
    let beside = "driver=nbd,node-name=drive1,server.type=fd,server.str=41";
    assert!(arguments.iter().any(|word| word == beside), "{arguments:?}");
    assert!(arguments.iter().any(|word| word == "ide-hd,bus=ahci.3,drive=drive1"));
    // QEMU closes what it puts in a set before the disk is opened, and the socket would be gone.
    assert!(
        !arguments.iter().any(|word| word.starts_with("fd=40,") || word.starts_with("fd=41,")),
        "{arguments:?}"
    );
}

#[test]
fn the_app_finds_the_machine_on_partitions_by_the_export() {
    let exported = format!(
        "driver=nbd,node-name=hd0,server.type=fd,server.str=40,export=guesthouse-system-drive:win:{SAMSUNG}"
    );
    assert!(names_system_drive(exported.as_bytes(), "win", SAMSUNG));
    assert!(!names_system_drive(exported.as_bytes(), "games", SAMSUNG));
    assert!(!names_system_drive(b"driver=nbd,node-name=drive1,server.type=fd,server.str=41", "win", SAMSUNG));
}
