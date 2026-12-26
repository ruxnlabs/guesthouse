//! Machines of the native backend, whose raw disks go without their holes and stay raw.

use super::tests::{crafted, nothing_left, roomy_pc};
use super::*;
use crate::actions::Task;
use crate::disk_image::packed::Packing;
use crate::disk_image::whole::taken_bytes;
use crate::disk_image::whole::tests::{sparse, with_only};
use crate::export::tests::exported;
use crate::machine::load;
use crate::snapshots::raw::tests::{live_on, native, time_of};
use crate::snapshots::{go_back, list_snapshots, take_snapshot};
use crate::testing::{Scratch, with_native_backend};
use crate::vm_host::stand_in::RecordingHost;
use std::io::Read;
use std::process::Command;

const MIB: u64 = 1 << 20;

fn packed(scratch: &Scratch, byte: u8) -> Vec<u8> {
    let disk = scratch.path("to-pack.raw");
    sparse(&disk, 4, byte);
    let mut bytes = Vec::new();
    Packing::of(File::open(disk).unwrap()).unwrap().reader().unwrap().read_to_end(&mut bytes).unwrap();
    bytes
}

fn raw_settings() -> Machine {
    Machine {
        kind: Kind::Plain,
        vmm_backend: VmmBackend::Native,
        ..Machine::new("", "From Afar", RAW_DISK_FILE, FIRMWARE_FILE)
    }
}

#[test]
fn a_native_machine_is_whole_on_another_pc_with_its_snapshots_and_says_what_runs_it() {
    let (here, there) = (Scratch::new(), Scratch::new());
    let (from, to) = (roomy_pc(&here), roomy_pc(&there));
    let machine = native(&from);
    let host = RecordingHost::default();
    let mut task = Task::new(&from, &host, "take_snapshot", machine.clone());
    for (name, byte) in [("One", 2), ("Two", 3)] {
        take_snapshot(&mut task, name).unwrap();
        live_on(&from, &machine, byte);
    }
    // Neither is a snapshot, and nothing of the PC's own goes.
    let snapshots = machine.folder(&from).join("snapshots");
    fs::write(snapshots.join("guesthouse-0a1b2c3d.raw.part"), vec![1; 1 << 20]).unwrap();
    fs::write(snapshots.join("other.raw"), vec![1; 1 << 20]).unwrap();
    let file = here.path("raw.guesthouse");
    exported(&from, &machine, &file).unwrap();
    assert!(fs::metadata(&file).unwrap().len() < MIB, "three disks of 64 MiB, without their holes");
    let made = import(&to, &file, None, &mut |_| {}).unwrap();
    let copy = load(&to, "raw").unwrap();
    assert_eq!((copy.vmm_backend, &made.machine), (VmmBackend::Native, &copy));
    assert_eq!(made.notes.len(), 1);
    let said = &made.notes[0];
    assert!(said.contains("can't start on it here") && said.contains("set raw backend qemu"), "{said}");
    with_native_backend(&there, &to);
    there.program("program/guesthouse-bus-helper", "#!/bin/sh\nexit 1\n");
    let again = import(&to, &file, Some("Second"), &mut |_| {}).unwrap();
    assert_eq!(again.notes, ["It runs on the native backend, as it did there."]);
    assert!(copy.disk.ends_with("/raw/disk.raw") && copy.owns_files(&to));
    assert_eq!(time_of(&to, &copy), (3, true));
    assert_eq!(fs::read(&copy.disk).unwrap(), fs::read(&machine.disk).unwrap());
    assert!(taken_bytes(Path::new(&copy.disk)).unwrap() < MIB);
    let names: Vec<String> = list_snapshots(&to, &copy).into_iter().map(|kept| kept.name).collect();
    assert_eq!(names, ["One", "Two"], "in the order they were taken");
    let tag = list_snapshots(&to, &copy)[0].tag.clone();
    let mut task = Task::new(&to, &host, "go_back", copy.clone());
    go_back(&mut task, &tag).unwrap();
    assert_eq!(time_of(&to, &copy), (1, true));
}

/// All of it is the guest's, so what it looks like says nothing, and nothing it names is opened.
#[test]
fn a_raw_disk_that_begins_as_a_qcow2_stays_a_raw_one() {
    let scratch = Scratch::new();
    let context = roomy_pc(&scratch);
    let secret = scratch.write("secret.img", "the user's");
    let forged = scratch.path("forged.raw");
    let made = Command::new("qemu-img")
        .args(["create", "-q", "-f", "qcow2", "-F", "raw", "-b"])
        .args([&secret, &forged])
        .arg("64M")
        .status();
    assert!(made.unwrap().success());
    File::options().write(true).open(&forged).unwrap().set_len(MIB).unwrap();
    let mut bytes = Vec::new();
    Packing::of(File::open(&forged).unwrap()).unwrap().reader().unwrap().read_to_end(&mut bytes).unwrap();
    let file = crafted(&scratch, &raw_settings(), &[("vars.fd", b"v".to_vec()), ("disk.raw.packed", bytes)]);
    let made = import(&context, &file, None, &mut |_| {}).unwrap().machine;
    assert!(fs::read(&made.disk).unwrap() == fs::read(&forged).unwrap());
    let format = crate::disk_image::format::DiskFormat::of_main(&made);
    assert_eq!(format, crate::disk_image::format::DiskFormat::Raw);
}

#[test]
fn a_packed_raw_disk_and_its_snapshots_round_trip_on_qemu() {
    let (here, there) = (Scratch::new(), Scratch::new());
    let (from, to) = (roomy_pc(&here), roomy_pc(&there));
    let machine =
        Machine { vmm_backend: VmmBackend::Qemu, disk_format: Some(DiskFormat::Raw), ..native(&from) };
    machine.save(&from).unwrap();
    let host = RecordingHost::default();
    let mut task = Task::new(&from, &host, "take_snapshot", machine.clone());
    take_snapshot(&mut task, "Before").unwrap();
    let file = here.path("raw.guesthouse");
    exported(&from, &machine, &file).unwrap();
    let copy = import(&to, &file, None, &mut |_| {}).unwrap().machine;
    assert_eq!(copy.vmm_backend, VmmBackend::Qemu);
    assert_eq!(copy.disk_format, Some(DiskFormat::Raw));
    assert_eq!(fs::read(&copy.disk).unwrap(), fs::read(&machine.disk).unwrap());
    let snapshot = &list_snapshots(&to, &copy)[0];
    assert_eq!(snapshot.name, "Before");
    let file = crate::snapshots::snapshot_file(&to, &copy, &snapshot.tag, ".json");
    let note: serde_json::Value = serde_json::from_slice(&fs::read(file).unwrap()).unwrap();
    assert_eq!(note["backend"], "qemu");
}

#[test]
fn a_raw_disk_is_only_taken_packed_whole_and_with_raw_settings() {
    let scratch = Scratch::new();
    let context = roomy_pc(&scratch);
    let good = packed(&scratch, 7);
    let vars = ("vars.fd", b"v".to_vec());
    let refused = |settings: &Machine, files: &[(&str, Vec<u8>)], why: &str| {
        let file = crafted(&scratch, settings, files);
        let said = import(&context, &file, None, &mut |_| {}).unwrap_err().0;
        assert!(said.contains(why), "{said}");
        nothing_left(&context);
    };
    let cut = good[..good.len() - 1].to_vec();
    refused(&raw_settings(), &[vars.clone(), ("disk.raw.packed", cut)], "is damaged");
    refused(&raw_settings(), &[vars.clone(), ("disk.raw.packed", b"QFI\xfb".repeat(20))], "is damaged");
    refused(&raw_settings(), &[vars.clone(), ("disk.raw", vec![7; 4096])], "The export has no disk.raw");
    let qemu = Machine { vmm_backend: VmmBackend::Qemu, ..raw_settings() };
    refused(&qemu, &[vars.clone(), ("disk.raw.packed", good.clone())], "The export has no disk.qcow2");
    let twice = [vars, ("disk.raw.packed", good.clone()), ("disk.raw.packed", good)];
    refused(&raw_settings(), &twice, "more than once");
}

#[test]
fn a_snapshot_without_its_other_files_is_left_out_and_does_not_keep_the_machine_from_being_switched() {
    let scratch = Scratch::new();
    let context = roomy_pc(&scratch);
    let disk = packed(&scratch, 7);
    let tag = |number: u32| format!("snapshots/guesthouse-0a1b2c{number:02x}");
    let names: Vec<(String, Vec<u8>)> = vec![
        ("vars.fd".into(), b"v".to_vec()),
        (format!("{}.raw.packed", tag(1)), disk.clone()),
        (format!("{}.raw.packed", tag(2)), disk.clone()),
        (format!("{}.json", tag(2)), br#"{"name": "No firmware"}"#.to_vec()),
        (format!("{}.raw.packed", tag(3)), disk.clone()),
        (format!("{}.json", tag(3)), br#"{"name": "Whole"}"#.to_vec()),
        (format!("{}.fd", tag(3)), b"v".to_vec()),
        ("disk.raw.packed".into(), disk),
    ];
    let files: Vec<(&str, Vec<u8>)> =
        names.iter().map(|(name, data)| (name.as_str(), data.clone())).collect();
    let file = crafted(&scratch, &raw_settings(), &files);
    let made = import(&context, &file, None, &mut |_| {}).unwrap();
    assert!(made.notes.iter().any(|note| note.contains("was not whole")), "{:?}", made.notes);
    let names: Vec<String> =
        list_snapshots(&context, &made.machine).into_iter().map(|one| one.name).collect();
    assert_eq!(names, ["Whole"]);
    let left = crate::machine::sorted_names(&made.machine.folder(&context).join("snapshots"));
    assert_eq!(left.iter().filter(|name| name.ends_with(".raw")).count(), 1, "{left:?}");
}

#[test]
fn a_small_export_of_a_disk_that_would_fill_the_drive_leaves_nothing() {
    let scratch = Scratch::new();
    let context = roomy_pc(&scratch);
    let two = |first: [u8; 8], second: u64| [first, second.to_le_bytes()].concat();
    let mut disk = two(*b"GHRAW\0\0\x01", 64 * MIB);
    for block in 0..1000u64 {
        disk.extend(two((block * 8192).to_le_bytes(), 1));
        disk.push(1);
    }
    let files = [("vars.fd", b"v".to_vec()), ("disk.raw.packed", disk)];
    let file = crafted(&scratch, &raw_settings(), &files);
    let refused = with_only(0.001, || import(&context, &file, None, &mut |_| {})).unwrap_err().0;
    assert!(refused.contains("more room than there is"), "{refused}");
    nothing_left(&context);
    // Each has room by itself, and all of them don't.
    let disk = packed(&scratch, 7);
    let mut files = vec![("vars.fd", b"v".to_vec()), ("disk.raw.packed", disk.clone())];
    let names: Vec<String> =
        (1..=8).map(|at| format!("snapshots/guesthouse-0a1b2c0{at}.raw.packed")).collect();
    files.extend(names.iter().map(|name| (name.as_str(), disk.clone())));
    let file = crafted(&scratch, &raw_settings(), &files);
    let refused = with_only(0.001, || import(&context, &file, None, &mut |_| {})).unwrap_err().0;
    assert!(refused.contains("more room than there is"), "{refused}");
    nothing_left(&context);
}

/// The size is what the file says, and nothing of it has to be there.
#[test]
fn a_file_of_an_impossible_size_is_refused_and_leaves_nothing() {
    let scratch = Scratch::new();
    let context = roomy_pc(&scratch);
    let qemu = Machine { vmm_backend: VmmBackend::Qemu, disk: DISK_FILE.into(), ..raw_settings() };
    let file = crafted(&scratch, &qemu, &[("disk.qcow2", vec![7; 10])]);
    let bytes = fs::read(&file).unwrap();
    let (said, huge) = (&br#""size":10"#[..], format!(r#""size":{}"#, u64::MAX));
    let at = bytes.windows(said.len()).position(|part| part == said).unwrap();
    fs::write(&file, [&bytes[..at], huge.as_bytes(), &bytes[at + said.len()..]].concat()).unwrap();
    let refused = import(&context, &file, None, &mut |_| {}).unwrap_err().0;
    assert!(refused.contains("more room than there is"), "{refused}");
    nothing_left(&context);
}

#[cfg(target_arch = "x86_64")]
#[test]
fn imported_native_windows_can_boot_and_switch_back_even_from_before_the_hyper_v_setting() {
    use crate::backend_switch::{check_to_native, switch};
    use crate::network_settings::network_start_problems;

    for netvsp in [true, false] {
        let (here, there) = (Scratch::new(), Scratch::new());
        let (from, to) = (roomy_pc(&here), roomy_pc(&there));
        let machine = Machine { nvme: true, virtio_disk: true, netvsp, ..native(&from) };
        machine.save(&from).unwrap();
        let file = here.path("win.guesthouse");
        exported(&from, &machine, &file).unwrap();
        let mut reader = Reader::new(BufReader::new(File::open(&file).unwrap())).unwrap();
        assert_eq!(read_settings(&mut reader).unwrap().netvsp, netvsp);
        with_native_backend(&there, &to);
        let made = import(&to, &file, None, &mut |_| {}).unwrap();
        let copy = load(&to, &made.machine.id).unwrap();
        assert!(copy.netvsp && !copy.virtio_net && copy.virtio_disk);
        assert!(made.notes.iter().any(|note| note.contains("guesthouse-bus-helper")));
        assert!(
            network_start_problems(&to, &copy, &[]).iter().any(|why| why.contains("guesthouse-bus-helper"))
        );
        there.program("program/guesthouse-bus-helper", "#!/bin/sh\nexit 1\n");
        assert_eq!(network_start_problems(&to, &copy, &[]), Vec::<String>::new());
        check_to_native(&to, &copy).unwrap();

        // The native start can now move the boot disk to NVMe before switching, as instructed.
        let host = RecordingHost::default();
        let mut task = Task::new(&to, &host, "switch", copy);
        assert!(switch(&mut task, VmmBackend::Qemu).unwrap_err().0.contains("virtio-disk off"));
        crate::actions::leave_virtio(&to, &task.machine).unwrap();
        task.machine.virtio_disk = false;
        task.machine.save_whole(&to).unwrap();
        crate::actions::leave_virtio(&to, &task.machine).unwrap();
        switch(&mut task, VmmBackend::Qemu).unwrap();
        assert_eq!(task.machine.vmm_backend, VmmBackend::Qemu);
        assert!(network_start_problems(&to, &task.machine, &[]).is_empty());
        assert!(crate::old_disk::old_disk(&to, &task.machine).is_none());
        assert_eq!(task.machine.disk_format, Some(DiskFormat::Raw));
        switch(&mut task, VmmBackend::Native).unwrap();
        let back = load(&to, &task.machine.id).unwrap();
        assert!(back.netvsp && !back.virtio_net && back.vmm_backend == VmmBackend::Native);
        assert!(network_start_problems(&to, &back, &[]).is_empty());
    }
}

#[test]
fn imported_native_windows_on_virtio_or_trial_without_vmm_does_not_suggest_switching_to_qemu() {
    let (here, there) = (Scratch::new(), Scratch::new());
    let (from, to) = (roomy_pc(&here), roomy_pc(&there));

    // Case 1: Windows on native virtio_disk imported where guesthouse-vmm is absent.
    let virtio_vm = Machine { nvme: true, virtio_disk: true, ..native(&from) };
    virtio_vm.save(&from).unwrap();
    let file = here.path("win-virtio.guesthouse");
    exported(&from, &virtio_vm, &file).unwrap();
    let made = import(&to, &file, None, &mut |_| {}).unwrap();
    let note = made.notes.iter().find(|n| n.contains("can't start on it here")).unwrap();
    assert!(!note.contains("backend qemu"), "set backend qemu would fail here: {note}");
    assert!(
        note.contains("virtio-disk off") && note.contains("source PC") && note.contains("native backend"),
        "{note}"
    );

    // Case 2: Windows with a pending controller trial imported where guesthouse-vmm is absent.
    let trial_vm = Machine { nvme: true, virtio_disk: false, ..native(&from) };
    trial_vm.save(&from).unwrap();
    let [nvme_trial, _] = crate::actions::nvme_state_files(&from, &trial_vm);
    fs::write(nvme_trial, "").unwrap();
    let trial_file = here.path("win-trial.guesthouse");
    exported(&from, &trial_vm, &trial_file).unwrap();
    let made = import(&to, &trial_file, Some("Trial"), &mut |_| {}).unwrap();
    let note = made.notes.iter().find(|n| n.contains("can't start on it here")).unwrap();
    assert!(!note.contains("backend qemu"), "pending trial blocks switching to QEMU: {note}");
    assert!(note.contains("unfinished disk controller move") && note.contains("source PC"), "{note}");
}

#[test]
fn imported_native_windows_on_virtio_or_trial_with_native_backend_present_keeps_actionable_fix() {
    let (here, there) = (Scratch::new(), Scratch::new());
    let from = roomy_pc(&here);
    let mut to = roomy_pc(&there);
    to.cpus = crate::host::stand_in::fake_cpus(&there, "cpus", &[32768; 192]);
    with_native_backend(&there, &to);
    there.program("program/guesthouse-bus-helper", "#!/bin/sh\nexit 1\n");

    // Case 1: 80 cores on a 128-core host with native backend installed and virtio_disk=true.
    let virtio_vm = Machine { nvme: true, virtio_disk: true, cores: 80, ..native(&from) };
    virtio_vm.save(&from).unwrap();
    let file = here.path("win-virtio-80c.guesthouse");
    exported(&from, &virtio_vm, &file).unwrap();
    let made = import(&to, &file, None, &mut |_| {}).unwrap();
    let note = made.notes.iter().find(|n| n.contains("can't start on it here")).unwrap();
    assert!(
        note.contains("Lower its cores to 64 or fewer.")
            && note.contains("can't switch to QEMU before moving back to NVMe"),
        "{note}"
    );
    assert!(
        !note.contains("provide the native backend")
            && !note.contains("or use the QEMU backend")
            && !note.contains("backend qemu"),
        "must not contradict itself when native backend is present: {note}"
    );

    // Case 2: Pending controller trial with >255 GiB RAM on a 512 GiB host and native backend installed.
    to.ram_limit = None;
    to.meminfo = there.write("meminfo-512g", "MemTotal: 536870912 kB\nMemAvailable: 500000000 kB\n");
    let trial_vm = Machine { nvme: true, virtio_disk: false, ram_gib: 300, ..native(&from) };
    trial_vm.save(&from).unwrap();
    let [nvme_trial, _] = crate::actions::nvme_state_files(&from, &trial_vm);
    fs::write(nvme_trial, "").unwrap();
    let trial_file = here.path("win-trial-300g.guesthouse");
    exported(&from, &trial_vm, &trial_file).unwrap();
    let made = import(&to, &trial_file, Some("TrialBig"), &mut |_| {}).unwrap();
    let note = made.notes.iter().find(|n| n.contains("can't start on it here")).unwrap();
    assert!(
        note.contains("Lower its RAM to 255 GiB or less.")
            && note.contains("unfinished disk controller move")
            && note.contains("can't switch to QEMU before finishing it on the native backend"),
        "{note}"
    );
    assert!(
        !note.contains("provide the native backend")
            && !note.contains("or use the QEMU backend")
            && !note.contains("backend qemu"),
        "must not contradict itself when native backend is present: {note}"
    );

    // Case 3: Firmware that this PC has only as something the native backend can't take.
    let odd = there.write("firmware/odd.qcow2", "nothing");
    to.paths.firmware.code = odd.clone();
    to.paths.firmware.code_secure = odd;
    let small = Machine { nvme: true, virtio_disk: true, ..native(&from) };
    small.save(&from).unwrap();
    let small_file = here.path("win-firmware.guesthouse");
    exported(&from, &small, &small_file).unwrap();
    let made = import(&to, &small_file, Some("Firmware"), &mut |_| {}).unwrap();
    let note = made.notes.iter().find(|n| n.contains("can't start on it here")).unwrap();
    assert!(note.contains("odd.qcow2") && note.contains("can't switch to QEMU"), "{note}");
    assert!(!note.contains("the QEMU backend"), "must not offer what it rules out: {note}");
}

#[test]
fn imported_netvsp_choice_is_preserved_across_backends_and_explains_incompatible_targets() {
    use crate::native_vmm::NativeVmmLaunchPlan;
    use crate::network_settings::network_start_problems;
    use crate::slots;
    use crate::vm_args::{Boot, VmPlan};

    let (here, there) = (Scratch::new(), Scratch::new());
    let (from, to) = (roomy_pc(&here), roomy_pc(&there));

    // 1. Native raw Plain with explicit netvsp=true preserves netvsp and reports missing helper/arch.
    let plain_native = Machine { kind: Kind::Plain, netvsp: true, nvme: false, tpm: false, ..native(&from) };
    plain_native.save(&from).unwrap();
    let plain_file = here.path("plain-netvsp.guesthouse");
    exported(&from, &plain_native, &plain_file).unwrap();
    let mut reader = Reader::new(BufReader::new(File::open(&plain_file).unwrap())).unwrap();
    assert!(read_settings(&mut reader).unwrap().netvsp);

    with_native_backend(&there, &to);
    let no_helper = import(&to, &plain_file, Some("PlainNoHelper"), &mut |_| {}).unwrap();
    let copy_no_helper = load(&to, &no_helper.machine.id).unwrap();
    assert!(copy_no_helper.netvsp && copy_no_helper.vmm_backend == VmmBackend::Native);
    let expected_missing = if cfg!(target_arch = "x86_64") { "guesthouse-bus-helper" } else { "x86-64" };
    assert!(no_helper.notes.iter().any(|n| n.contains(expected_missing)), "{:?}", no_helper.notes);
    assert!(network_start_problems(&to, &copy_no_helper, &[]).iter().any(|p| p.contains(expected_missing)));

    there.program("program/guesthouse-bus-helper", "#!/bin/sh\nexit 1\n");
    let with_helper = import(&to, &plain_file, Some("PlainNetvsp"), &mut |_| {}).unwrap();
    let copy = load(&to, &with_helper.machine.id).unwrap();
    assert!(copy.netvsp && copy.vmm_backend == VmmBackend::Native);
    if cfg!(target_arch = "x86_64") {
        assert!(
            with_helper.notes.iter().any(|n| n.contains("runs on the native backend, as it did there")),
            "{:?}",
            with_helper.notes
        );
        assert!(network_start_problems(&to, &copy, &[]).is_empty());
        let bins = crate::vmm_backend::find_native_vmm_binaries(&to.paths).unwrap();
        let plan = VmPlan::new(&to, &copy, Boot::Plain { iso: String::new() }, slots::first(), 0);
        let launch = NativeVmmLaunchPlan::build(&plan, &copy, &bins).unwrap();
        assert!(launch.args.windows(2).any(|w| w == ["--net-card", "netvsp"]), "{:?}", launch.args);
        assert!(launch.args.windows(2).any(|w| w == ["--hyperv", "on"]), "{:?}", launch.args);
    } else {
        assert!(with_helper.notes.iter().any(|n| n.contains("x86-64")), "{:?}", with_helper.notes);
    }

    // 2. QEMU-backed Windows and Plain exports with netvsp=true preserve netvsp across QEMU import
    // and warn on incompatible targets (missing VMM, missing helper, or ARM64).
    for (label, kind) in [("QemuWin", Kind::Windows), ("QemuPlain", Kind::Plain)] {
        let qemu_vm = Machine {
            kind,
            vmm_backend: VmmBackend::Qemu,
            disk_format: Some(DiskFormat::Raw),
            netvsp: true,
            virtio_net: false,
            tpm: false,
            ..native(&from)
        };
        qemu_vm.save(&from).unwrap();
        let file = here.path(&format!("{label}.guesthouse"));
        exported(&from, &qemu_vm, &file).unwrap();

        let bare_scratch = Scratch::new();
        let bare = roomy_pc(&bare_scratch);
        let imported_bare = import(&bare, &file, Some(label), &mut |_| {}).unwrap();
        assert!(imported_bare.machine.netvsp && imported_bare.machine.vmm_backend == VmmBackend::Qemu);
        let want_bare = if cfg!(target_arch = "x86_64") { "guesthouse-vmm was not found" } else { "x86-64" };
        assert!(
            imported_bare
                .notes
                .iter()
                .any(|n| n.contains(want_bare) && n.contains("On QEMU that setting is unused")),
            "{label}: {:?}",
            imported_bare.notes
        );

        with_native_backend(&bare_scratch, &bare);
        let imported_no_helper =
            import(&bare, &file, Some(&format!("{label}NoHelper")), &mut |_| {}).unwrap();
        assert!(imported_no_helper.machine.netvsp);
        assert!(
            imported_no_helper.notes.iter().any(|n| n.contains(expected_missing)),
            "{label}: {:?}",
            imported_no_helper.notes
        );

        bare_scratch.program("program/guesthouse-bus-helper", "#!/bin/sh\nexit 1\n");
        let imported_ok = import(&bare, &file, Some(&format!("{label}Ok")), &mut |_| {}).unwrap();
        assert!(imported_ok.machine.netvsp);
        assert_eq!(
            imported_ok.notes.iter().any(|n| n.contains("On QEMU that setting is unused")),
            !cfg!(target_arch = "x86_64"),
            "{label}: {:?}",
            imported_ok.notes
        );
    }

    // 3. Plain without netvsp stays netvsp=false, and ineligible kinds drop netvsp.
    let plain_off = Machine { kind: Kind::Plain, netvsp: false, tpm: false, ..native(&from) };
    plain_off.save(&from).unwrap();
    let plain_off_file = here.path("plain-off.guesthouse");
    exported(&from, &plain_off, &plain_off_file).unwrap();
    let imported_off = import(&to, &plain_off_file, Some("PlainOff"), &mut |_| {}).unwrap();
    assert!(!imported_off.machine.netvsp);

    let linux_gpu_crafted = crafted(
        &here,
        &Machine { linux_gpu: true, netvsp: true, tpm: false, ..raw_settings() },
        &[("disk.raw.packed", packed(&here, 1)), ("vars.fd", vec![0; 16])],
    );
    let imported_lgpu = import(&to, &linux_gpu_crafted, Some("PlainGpu"), &mut |_| {}).unwrap();
    assert!(!imported_lgpu.machine.netvsp);
}
