//! A real seed and installer pair, with the VM's two logs standing in for the live system.

use super::*;
use crate::context::Context;
use crate::iso::stand_in::make_iso;
use crate::machine::{Kind, Machine, load};
use crate::testing::{Scratch, scratch_context, with_native_backend};
use crate::vm_args::OUTPUT_FILE;
use crate::vm_host::stand_in::RecordingHost;
use crate::vmm_backend::VmmBackend;

const OFF: &str = "guesthouse-vmm: VM stopped (guest power off)";
const MARK: &str = "nvfwd-install-finished\r\n";

fn ready(scratch: &Scratch) -> (Context, Machine) {
    let mut context = scratch_context(scratch);
    // The port-in-use test binds the first slot's SSH port while these installs start their guest.
    context.slot = crate::slots::number(3);
    context.cpus = crate::host::stand_in::fake_cpus(scratch, "cpus", &[32768; 8]);
    context.meminfo = scratch.write("meminfo", "MemTotal: 33554432 kB\nMemAvailable: 31457280 kB\n");
    with_native_backend(scratch, &context);
    scratch.program("program/guesthouse-bus-helper", "#!/bin/sh\nexit 1\n");
    crate::linux::seed::tests::with_sources(scratch);
    let iso = make_iso(
        scratch,
        "server",
        &[
            ("pool/main/l/linux-signed/linux-image-7.0.0-30-generic_x.deb", b"package"),
            ("casper/vmlinuz", b"kernel"),
            ("casper/initrd", b"initrd"),
        ],
    );
    let folder = context.paths.machines.join("ubuntu");
    fs::create_dir_all(&folder).unwrap();
    let disk = folder.join("disk.raw");
    let vars = folder.join("vars.fd");
    let machine = Machine {
        kind: Kind::Linux,
        cores: 2,
        ram_gib: 2,
        installing: true,
        iso,
        gpu_preview: false,
        disk_format: Some(DiskFormat::Raw),
        vmm_backend: VmmBackend::Native,
        ..Machine::new("ubuntu", "Ubuntu", &disk.to_string_lossy(), &vars.to_string_lossy())
    };
    make_disk(&context, &machine, 1).unwrap();
    machine.save(&context).unwrap();
    context.make_run_folder(None).unwrap();
    (context, machine)
}

#[test]
fn lowering_the_machines_ram_cannot_help_the_ubuntu_installer() {
    let scratch = Scratch::new();
    let (mut context, machine) = ready(&scratch);
    context.clock = std::sync::Arc::new(crate::actions::tests::FakeClock::default());
    context.ram_limit = None;
    for (available, starts) in [(3, false), (5, true)] {
        let kib = available << 20;
        fs::write(&context.meminfo, format!("MemTotal: 33554432 kB\nMemAvailable: {kib} kB\n")).unwrap();
        let host = RecordingHost::default();
        let mut task = Task::new(&context, &host, "install", machine.clone());
        let why = install(&mut task).unwrap_err().0;
        assert_eq!(!host.said().is_empty(), starts, "{why}");
        assert!(why.contains("Ubuntu's installer") && why.contains("8 GiB of RAM"), "{why}");
        assert!(!why.contains("give it less") && !why.contains("give the machine less"), "{why}");
        assert_eq!(task.ram_this_run, None);
    }
}

#[test]
fn only_a_saved_shutdown_and_the_serial_marker_finish_a_native_ubuntu_install() {
    let scratch = Scratch::new();
    let (context, machine) = ready(&scratch);
    let not_saved = format!("{OFF}\n{}", crate::stopped::tests::GAVE_UP);
    for (serial, log, why) in [
        ("", OFF, "install failed"),
        (MARK, "guesthouse-vmm: VM stopped (quit requested)", "without confirming shutdown"),
        (MARK, &not_saved, crate::stopped::NOT_SAVED),
    ] {
        let host = RecordingHost::default();
        let mut task = Task::new(&context, &host, "install", machine.clone());
        fs::write(task.run_file(OUTPUT_FILE), log).unwrap();
        fs::write(task.run_file(INSTALL_LOG), serial).unwrap();
        let refused = install(&mut task).unwrap_err().0;
        assert!(refused.contains(why), "{refused}");
        assert_eq!(host.plans.lock().unwrap().len(), 1);
        let saved = load(&context, "ubuntu").unwrap();
        assert!(saved.installing && saved.iso == machine.iso);
        assert!(!saved.network_by_name_marker(&context).exists());
    }
    let log = crate::log::read_log(&context);
    assert!(log.contains(&machine.id) && log.contains(crate::stopped::tests::GAVE_UP), "{log}");
}

#[test]
fn native_ubuntu_starts_from_the_new_disk_with_its_own_ram_and_the_requested_snapshot() {
    let scratch = Scratch::new();
    let (context, mut machine) = ready(&scratch);
    machine.start_snapshots = 1;
    machine.save(&context).unwrap();
    let host = RecordingHost::default();
    let mut task = Task::new(&context, &host, "install", machine.clone());
    fs::write(task.run_file(OUTPUT_FILE), OFF).unwrap();
    fs::write(task.run_file(INSTALL_LOG), MARK).unwrap();
    install(&mut task).unwrap();
    let plans = host.plans.lock().unwrap();
    let [live, first] = plans.as_slice() else { panic!("{:?}", host.said()) };
    let Boot::UbuntuInstall(install) = &live.boot else { panic!() };
    assert!(install.seed.is_file());
    assert_eq!((live.ram.as_str(), first.ram.as_str()), ("8G", "2G"));
    assert_eq!((&live.disk, &live.vars), (&first.disk, &first.vars));
    let Boot::Ubuntu(UbuntuBoot::NoGpu { reason_file }) = &first.boot else { panic!() };
    assert!(fs::read_to_string(reason_file).unwrap().contains(GUEST_TURNED_OFF));
    let saved = load(&context, "ubuntu").unwrap();
    assert!(saved.iso.is_empty() && !saved.installing && saved.network_by_name_marker(&context).is_file());
    assert_eq!(saved.vmm_backend, VmmBackend::Native);
    let snapshots = crate::snapshots::list_snapshots(&context, &saved);
    assert_eq!(snapshots.len(), 1, "{}", task.error);
    assert!(snapshots[0].automatic);
}

#[test]
fn a_wrong_iso_leaves_the_native_ubuntu_disk_and_firmware_alone() {
    let scratch = Scratch::new();
    let (context, mut machine) = ready(&scratch);
    machine.iso = make_iso(&scratch, "other", &[("boot/bootx64.efi", b"other")]);
    let host = RecordingHost::default();
    let mut task = Task::new(&context, &host, "install", machine.clone());
    fs::write(&machine.disk, [7; 512]).unwrap();
    fs::write(&machine.vars, "kept").unwrap();
    assert!(install(&mut task).unwrap_err().0.contains("not an Ubuntu server ISO"));
    assert_eq!(fs::read(&machine.disk).unwrap(), [7; 512]);
    assert_eq!(fs::read_to_string(&machine.vars).unwrap(), "kept");
    assert!(host.said().is_empty());
}

#[test]
fn a_missing_worker_never_tells_a_native_ubuntu_guest_or_its_owner_to_use_qemu() {
    let scratch = Scratch::new();
    let (context, mut machine) = ready(&scratch);
    machine.installing = false;
    machine.gpu_preview = true;
    let host = RecordingHost::default();
    let mut task = Task::new(&context, &host, "start", machine);
    let UbuntuBoot::NoGpu { reason_file } = gpu_boot(&mut task).unwrap() else { panic!() };
    let guest = fs::read_to_string(reason_file).unwrap();
    assert!(guest.starts_with(GUEST_NO_NATIVE_GPU) && !guest.contains("worker"), "{guest}");
    assert!(task.error.contains("worker") && !task.error.contains("QEMU"), "{}", task.error);
}

#[test]
fn reinstalling_a_native_throwaway_keeps_the_new_clean_state_and_its_recipe_waits() {
    use crate::recipe::{Chosen, Outcome, Recipe, Source, read_outcome, write_chosen, write_outcome};

    let scratch = Scratch::new();
    let (context, mut machine) = ready(&scratch);
    machine.throwaway = true;
    machine.start_snapshots = 1;
    machine.save(&context).unwrap();
    let recipe = Recipe::parse(
        "name = \"Box\"\ndescription = \"Ubuntu.\"\nguest = \"ubuntu\"\n[steps]\npackages = [\"git\"]\n",
    )
    .unwrap();
    let chosen = Chosen { source: Source::Yours, file: "box.toml".into(), recipe };
    write_chosen(&context, &machine, &chosen).unwrap();
    write_outcome(&context, &machine, &Outcome::Done).unwrap();
    let host = RecordingHost::default();
    let mut task = Task::new(&context, &host, "install", machine.clone());
    fs::write(task.run_file(OUTPUT_FILE), OFF).unwrap();
    fs::write(task.run_file(INSTALL_LOG), MARK).unwrap();
    install(&mut task).unwrap();
    assert!(task.error.contains("a throwaway loses what they install"), "{}", task.error);
    assert_eq!(read_outcome(&context, &machine), Outcome::Pending);
    let clean = crate::throwaway::clean_folder(&context, &machine);
    assert!(clean.is_dir());
    assert_eq!(
        fs::read(clean.join(crate::recipe::OUTCOME_FILE)).unwrap(),
        fs::read(machine.folder(&context).join(crate::recipe::OUTCOME_FILE)).unwrap()
    );
    assert!(crate::snapshots::list_snapshots(&context, &machine).is_empty());
}
