use super::*;
use crate::machine::{Drive, ExtraDisk, Kind};
use crate::slots;
use crate::testing::{Scratch, scratch_context};
use guesthouse_jail::Grant;
use serde_json::Value;
use std::path::PathBuf;
use std::process::Command;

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
fn gpu_mounted_iso_attaches_on_ahci_1_without_bootindex_and_is_readable_in_jail() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let machine =
        Machine { iso: "/iso/a,b.iso".into(), ..Machine::new("win", "Win", "/m/disk.qcow2", "/m/vars.fd") };
    let plan = VmPlan::new(&context, &machine, Boot::Gpu, slots::first(), 0);
    let arguments = plan.qemu_arguments();
    super::drive_rules::check(&arguments);
    assert!(
        arguments
            .iter()
            .any(|word| word == "if=none,id=cd0,format=raw,media=cdrom,readonly=on,file=/iso/a,,b.iso")
    );
    assert!(arguments.iter().any(|word| word == "ide-cd,bus=ahci.1,drive=cd0"));
    assert!(!arguments.iter().any(|word| word.contains("ahci.1") && word.contains("bootindex")));

    let rules = plan.qemu_jail_plan(&jail());
    assert!(rules.paths.contains(&(Grant::Read, PathBuf::from("/iso/a,b.iso"))));
}

#[test]
fn extra_virtual_disks_follow_host_drives_pass_drive_rules_and_get_write_in_jail() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let machine = Machine {
        drives: vec![Drive::new("host-a")],
        extra_disks: vec![
            ExtraDisk::attached("/m/extra-1.qcow2".into()),
            ExtraDisk::attached("/other/extra-2.qcow2".into()),
        ],
        ..Machine::new("win", "Win", "/m/disk.qcow2", "/m/vars.fd")
    };
    let plan = VmPlan::new(&context, &machine, Boot::Gpu, slots::first(), 0);
    let arguments = plan.qemu_arguments();
    super::drive_rules::check(&arguments);

    assert!(arguments.iter().any(|word| word == "ide-hd,bus=ahci.3,drive=drive1"));
    assert!(arguments.iter().any(|word| word == "ide-hd,bus=ahci.4,drive=extra1"));
    assert!(arguments.iter().any(|word| word == "ide-hd,bus=ahci.5,drive=extra2"));

    let extra_nodes: Vec<Value> = arguments
        .windows(2)
        .filter(|pair| pair[0] == "-blockdev" && pair[1].starts_with('{'))
        .map(|pair| serde_json::from_str(&pair[1]).unwrap())
        .filter(|node: &Value| node["node-name"].as_str().is_some_and(|name| name.starts_with("extra")))
        .collect();
    assert_eq!(extra_nodes.len(), 2);
    assert_eq!(extra_nodes[0]["file"]["filename"], "/m/extra-1.qcow2");
    assert_eq!(extra_nodes[0]["backing"], Value::Null);
    assert_eq!(extra_nodes[1]["file"]["filename"], "/other/extra-2.qcow2");
    assert_eq!(extra_nodes[1]["backing"], Value::Null);

    let rules = plan.qemu_jail_plan(&jail());
    assert!(rules.paths.contains(&(Grant::Write, PathBuf::from("/m/extra-1.qcow2"))));
    assert!(rules.paths.contains(&(Grant::Write, PathBuf::from("/other/extra-2.qcow2"))));
}

#[test]
fn ubuntu_and_installing_machines_omit_mounted_iso_and_extra_disks() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let mut machine = Machine {
        iso: "/iso/extra.iso".into(),
        extra_disks: vec![ExtraDisk::attached("/m/extra.qcow2".into())],
        installing: true,
        ..Machine::new("win", "Win", "/m/disk.qcow2", "/m/vars.fd")
    };
    let installing_plan = VmPlan::new(&context, &machine, Boot::Gpu, slots::first(), 0);
    assert!(installing_plan.mounted_iso.is_none());
    assert!(installing_plan.extra_disks.is_empty());

    machine.installing = false;
    machine.kind = Kind::Linux;
    let ubuntu_plan = VmPlan::new(
        &context,
        &machine,
        Boot::Ubuntu(UbuntuBoot::NoGpu { reason_file: "/r".into() }),
        slots::first(),
        0,
    );
    assert!(ubuntu_plan.mounted_iso.is_none());
    assert!(ubuntu_plan.extra_disks.is_empty());
}

#[test]
fn checked_backing_files_refuses_an_extra_disk_with_a_backing_file() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let main = scratch.path("main.qcow2");
    let base = scratch.path("base.qcow2");
    let child = scratch.path("child.qcow2");
    for args in [
        vec!["create", "-q", "-f", "qcow2", main.to_str().unwrap(), "1G"],
        vec!["create", "-q", "-f", "qcow2", base.to_str().unwrap(), "1G"],
        vec![
            "create",
            "-q",
            "-f",
            "qcow2",
            "-F",
            "qcow2",
            "-b",
            base.to_str().unwrap(),
            child.to_str().unwrap(),
        ],
    ] {
        assert!(Command::new("qemu-img").args(args).status().unwrap().success());
    }
    let machine = Machine {
        extra_disks: vec![ExtraDisk::attached(child.to_string_lossy().into_owned())],
        ..Machine::new("win", "Win", &main.to_string_lossy(), "/m/vars.fd")
    };
    let plan = VmPlan::new(&context, &machine, Boot::Gpu, slots::first(), 0);
    assert!(plan.checked_backing_files().is_err());
}

#[test]
fn raw_images_are_locked_flat_nodes_even_during_setup_and_own_their_header() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let primary = scratch.write("a,driver=qcow2.img", [0; 512]);
    let extra = scratch.write("b.raw", [0; 512]);
    let machine = Machine {
        disk_format: Some(DiskFormat::Raw),
        extra_disks: vec![ExtraDisk::attached(extra.display().to_string())],
        ..Machine::new("vm", "VM", &primary.display().to_string(), "/v")
    };
    for boot in [Boot::Gpu, Boot::Install { iso: "/iso".into(), answer: "/answer".into() }] {
        let install = matches!(boot, Boot::Install { .. });
        let plan = VmPlan::new(&context, &machine, boot, slots::first(), 0);
        let args = plan.qemu_arguments();
        super::drive_rules::check(&args);
        let nodes: Vec<Value> = args
            .windows(2)
            .filter(|pair| pair[0] == "-blockdev" && pair[1].starts_with('{'))
            .map(|pair| serde_json::from_str(&pair[1]).unwrap())
            .collect();
        assert_eq!(nodes.len(), if install { 1 } else { 2 });
        for node in nodes {
            assert_eq!(node["driver"], "raw");
            assert!(node.get("backing").is_none());
            assert_eq!(node["file"]["driver"], "file");
            assert_eq!(node["file"]["locking"], "on");
            assert_eq!(node["cache"]["no-flush"], false);
        }
        let jail = plan.with_backing_files(jail()).unwrap();
        let granted = plan.qemu_jail_plan(&jail);
        assert!(granted.paths.contains(&(Grant::Write, primary.clone())));
        assert_eq!(granted.paths.contains(&(Grant::Write, extra.clone())), !install);
    }
    let plan = VmPlan::new(&context, &machine, Boot::Gpu, slots::first(), 0);
    for path in [&primary, &extra] {
        std::fs::write(path, b"QFI\xfb".repeat(128)).unwrap();
        assert!(plan.checked_backing_files().unwrap().is_empty());
        assert_eq!(crate::native_limits::disk_problem(&machine), None);
        std::fs::write(path, [0; 512]).unwrap();
    }
}
