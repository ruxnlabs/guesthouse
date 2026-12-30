use super::*;
use crate::disk_image::backing::BackingFile;
use crate::machine::{ExtraDisk, MACHINE_FILE};
use crate::testing::{Scratch, scratch_context};
use std::fs;
use std::os::unix::fs::symlink;

/// A machine with all of its files in its folder.
fn machine(context: &Context) -> Machine {
    let own = |file: &str| context.paths.machines.join("lab").join(file).display().to_string();
    let machine = Machine::new("lab", "Lab", &own("disk.qcow2"), &own("vars.fd"));
    fs::create_dir_all(machine.folder(context).join("snapshots")).unwrap();
    for file in ["disk.qcow2", "vars.fd", MACHINE_FILE] {
        fs::write(own(file), "").unwrap();
    }
    machine
}

#[test]
fn every_file_of_its_own_counts_wherever_a_setting_names_it_and_what_it_only_reads_does_not() {
    type Change = fn(&mut Machine);
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let whole = machine(&context);
    let found = |machine: &Machine| elsewhere(&context, machine, &machine.folder(&context)).unwrap();
    assert_eq!(found(&whole), None);
    let elsewhere: [(&str, Change); 6] = [
        ("/far/disk.qcow2", |machine| machine.disk = "/far/disk.qcow2".into()),
        ("/far/lab", |machine| machine.disk_folder = "/far/lab".into()),
        ("/far/vars.fd", |machine| machine.vars = "/far/vars.fd".into()),
        ("/far/oc.qcow2", |machine| machine.opencore = "/far/oc.qcow2".into()),
        ("/far/data.qcow2", |machine| machine.android_data = "/far/data.qcow2".into()),
        ("/far/two.qcow2", |machine| {
            machine.extra_disks = vec![ExtraDisk::attached("/far/two.qcow2".into())]
        }),
    ];
    for (path, change) in elsewhere {
        let mut machine = whole.clone();
        change(&mut machine);
        assert_eq!(found(&machine), Some(path.into()));
    }
    // One that begins like the folder's.
    for way_out in ["../other/disk.qcow2", "../lab-2/disk.qcow2"] {
        let disk = whole.folder(&context).join(way_out);
        let machine = Machine { disk: disk.display().to_string(), ..whole.clone() };
        assert_eq!(found(&machine), Some(disk));
    }
    let beside = Machine { disk: whole.disk.replace("/lab/", "/lab-2/"), ..whole.clone() };
    assert!(found(&beside).is_some());
    let reads = Machine {
        name: "/my machine".into(),
        iso: "/srv/linux.iso".into(),
        share: "/srv/share".into(),
        backing_files: vec![BackingFile { path: "/srv/base.qcow2".into(), format: "qcow2".into() }],
        ..whole
    };
    assert_eq!(found(&reads), None);
}

#[test]
fn what_only_a_link_or_another_drive_brings_into_the_folder_is_not_in_it() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let machine = machine(&context);
    let folder = machine.folder(&context);
    let found = || elsewhere(&context, &machine, &folder).unwrap();
    for (link, to) in
        [("disk.qcow2", scratch.path("far.qcow2")), ("snapshots", scratch.path("far")), ("x", "gone".into())]
    {
        let link = folder.join(link);
        let kept = scratch.path("kept");
        let was_there = fs::rename(&link, &kept).is_ok();
        symlink(to, &link).unwrap();
        assert_eq!(found(), Some(link.clone()));
        fs::remove_file(&link).unwrap();
        if was_there {
            fs::rename(&kept, &link).unwrap();
        }
    }
    assert_eq!(found(), None);
    // Its folder moved out of the library is looked at where it is.
    let moved = scratch.path("moved");
    fs::rename(&folder, &moved).unwrap();
    assert_eq!(elsewhere(&context, &machine, &moved).unwrap(), None);
    elsewhere(&context, &machine, &folder).unwrap_err();
    fs::rename(&moved, &folder).unwrap();
    symlink(&folder, &moved).unwrap();
    assert_eq!(elsewhere(&context, &machine, &moved).unwrap(), Some(moved));
    // A drive of its own, which there is one of everywhere.
    let (mounted, root) = (look(Path::new("/proc")).unwrap(), look(Path::new("/")).unwrap());
    for folder in [&mounted, &root] {
        assert!(leads_elsewhere(Path::new("/proc"), &mounted, folder).unwrap().is_some());
    }
}

#[test]
fn a_disk_from_before_a_switch_of_its_backend_counts_and_a_note_that_can_not_be_read_is_no_answer() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let machine = machine(&context);
    let folder = machine.folder(&context);
    let record = folder.join(crate::old_disk::FOLDERS[0]).join(crate::old_disk::RECORD_FILE);
    fs::create_dir_all(record.parent().unwrap()).unwrap();
    let kept = |disk: &Path| format!("{{\"kept\":{{\"disk\":\"{}\",\"extra_disks\":[]}}}}", disk.display());
    fs::write(&record, kept(&folder.join("before.qcow2"))).unwrap();
    assert_eq!(elsewhere(&context, &machine, &folder).unwrap(), None);
    fs::write(&record, kept(Path::new("/far/before.qcow2"))).unwrap();
    assert_eq!(elsewhere(&context, &machine, &folder).unwrap(), Some("/far/before.qcow2".into()));
    fs::write(&record, "{").unwrap();
    elsewhere(&context, &machine, &folder).unwrap_err();
}
