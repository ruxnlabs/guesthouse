//! A real process disappears at each boundary. Two new ones do the same recovery as the next task.

use super::*;
use crate::actions::{finish_all_cut_short, leave_virtio};
use crate::disk_image::header::QCOW2_MAGIC;
use rustix::io::Errno;
use std::os::unix::process::ExitStatusExt;
use std::process::Command;

fn raw(scratch: &Scratch, context: &Context, backend: VmmBackend) -> Machine {
    with_native_backend(scratch, context);
    let folder = context.paths.machines.join("win");
    fs::create_dir_all(folder.join("tpm")).unwrap();
    let name = |file: &str| folder.join(file).display().to_string();
    fs::write(folder.join("disk.raw"), [4; 8192]).unwrap();
    fs::write(folder.join("data.raw"), [7; 4096]).unwrap();
    fs::write(folder.join("tpm/state"), "tpm").unwrap();
    fs::write(folder.join("vars.fd"), settings()).unwrap();
    let before = Machine {
        nvme: true,
        tpm: true,
        virtio_net: true,
        vmm_backend: backend,
        disk_format: (backend == VmmBackend::Qemu).then_some(DiskFormat::Raw),
        extra_disks: vec![ExtraDisk::attached(name("data.raw"))],
        ..Machine::new("win", "Win", &name("disk.raw"), &name("vars.fd"))
    };
    before.save(context).unwrap();
    before.with_its_folder(context)
}

fn identity(machine: &Machine) -> Vec<(u64, u64)> {
    Setup::of(machine)
        .disks()
        .map(|name| {
            let found = fs::metadata(name).unwrap();
            (found.dev(), found.ino())
        })
        .collect()
}

#[test]
fn the_direct_switch_preserves_all_disks_snapshots_and_the_format_on_return() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let before = raw(&scratch, &context, VmmBackend::Native);
    let files = identity(&before);
    leave_virtio(&context, &before).unwrap();
    let [_, kept] = virtio_disk_state_files(&context, &before);
    take_snapshot(&mut task(&context, "take_snapshot"), "First").unwrap();
    for to in [VmmBackend::Qemu, VmmBackend::Native, VmmBackend::Qemu] {
        let mut changing = task(&context, SWITCH_TASK);
        switch(&mut changing, to).unwrap();
        let saved = load(&context, "win").unwrap();
        assert_eq!(saved, changing.machine);
        assert_eq!(saved.disk_format, Some(DiskFormat::Raw));
        assert_eq!(saved.vmm_backend, to);
        assert!(kept.exists(), "Windows has not started yet");
        assert_eq!(files, identity(&saved));
        assert!(old_disk(&context, &saved).is_none());
        assert_eq!(snapshot_disks(&context, &saved).unwrap().len(), 1);
    }
}

#[test]
fn an_explicit_copy_keeps_the_whole_raw_set_and_can_go_back() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let before = raw(&scratch, &context, VmmBackend::Qemu);
    let saved = switched(&context, VmmBackend::Native).unwrap();
    for (old, new) in Setup::of(&before).disks().zip(Setup::of(&saved).disks()) {
        assert_ne!(fs::metadata(old).unwrap().ino(), fs::metadata(new).unwrap().ino());
        assert_eq!(fs::read(old).unwrap(), fs::read(new).unwrap());
        fs::write(new, [0; 4096]).unwrap();
    }
    assert!(switch(&mut task(&context, SWITCH_TASK), VmmBackend::Qemu).unwrap_err().0.contains("still kept"));
    gone_back(&context).unwrap();
    assert_eq!(load(&context, "win").unwrap(), before);
    assert_eq!(fs::read(before.disk).unwrap(), [4; 8192]);
    assert_eq!(fs::read(&before.extra_disks[0].path).unwrap(), [7; 4096]);
}

#[test]
fn the_direct_switch_checks_virtio_busy_disks_real_files_and_native_headers() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let before = raw(&scratch, &context, VmmBackend::Qemu);
    let refused = || switch(&mut task(&context, SWITCH_TASK), VmmBackend::Native).unwrap_err().0;
    Machine { virtio_disk: true, nvme: false, ..before.clone() }.save_whole(&context).unwrap();
    assert!(refused().contains("virtio-disk off"));
    Machine { disk: "/dev/null".into(), ..before.clone() }.save_whole(&context).unwrap();
    assert!(refused().contains("regular file"));
    before.save_whole(&context).unwrap();
    let mut vars = settings();
    vars[..4].copy_from_slice(&QCOW2_MAGIC);
    fs::write(&before.vars, &vars).unwrap();
    assert!(refused().contains("UEFI NVRAM vars"));
    assert_eq!(fs::read(&before.vars).unwrap(), vars);
    fs::write(&before.vars, settings()).unwrap();
    for path in Setup::of(&before).disks() {
        let running = RawDiskUser::of(Path::new(path));
        assert_eq!(refused(), DISK_IN_USE);
        drop(running);
        let mut all = fs::read(path).unwrap();
        let original = all.clone();
        all[..4].copy_from_slice(&QCOW2_MAGIC);
        fs::write(path, all).unwrap();
        assert!(refused().contains("qcow2 name or header"));
        fs::write(path, original).unwrap();
        assert_eq!(load(&context, "win").unwrap(), before);
    }
}

#[test]
fn a_qcow2_needs_an_explicit_copy_before_it_can_go_native() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let before = on_qemu(&scratch, &context);
    let files = sorted_names(&before.folder(&context));
    let refused = switch(&mut task(&context, SWITCH_TASK), VmmBackend::Native).unwrap_err();
    assert_eq!(
        refused.0,
        "The native backend cannot open this qcow2 disk directly. To make a raw copy and keep \
         the current disk, run guesthouse-vm backend win native --keep-old."
    );
    assert!(!crate::headless::USAGE.contains("GUESTHOUSE_VMM_QCOW2"));
    assert_eq!(files, sorted_names(&before.folder(&context)));
    assert_eq!(load(&context, "win").unwrap(), before);
}

const WORK: &str = "GUESTHOUSE_SWITCH_TEST_ROOT";
const KEEP: &str = "GUESTHOUSE_SWITCH_TEST_KEEP";
const AT: &str = "GUESTHOUSE_SWITCH_TEST_AT";
const ERRNO: &str = "GUESTHOUSE_SWITCH_TEST_ERRNO";

#[test]
fn switch_worker() {
    let Some(place) = std::env::var_os(WORK) else { return };
    let scratch = Scratch::in_folder(Path::new(&place));
    let mut context = scratch_context(&scratch);
    with_native_backend(&scratch, &context);
    context.paths.machines = PathBuf::from(place);
    let mut changing = task(&context, SWITCH_TASK);
    finish_all_cut_short(&mut changing).unwrap();
    let Ok(at) = std::env::var(AT) else {
        assert!(left_unfinished(&context).is_empty());
        return;
    };
    let errno = std::env::var(ERRNO).unwrap().parse().unwrap();
    let to = crate::backend_offer::other(&changing.machine);
    cut::interrupt_after(at.parse().unwrap(), errno);
    let keep = std::env::var(KEEP).unwrap() == "true";
    let change = if keep { switch_keeping } else { switch };
    if let Err(failure) = change(&mut changing, to) {
        assert_ne!(errno, 0, "{failure:?}");
        assert!(failure.0.contains(&format!("os error {errno}")), "{failure:?}");
        assert_eq!(load(&context, "win").unwrap(), changing.machine);
        std::process::exit(42);
    }
}

fn one_attempt(from: VmmBackend, errno: i32, at: usize, keep: bool) -> bool {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let before = raw(&scratch, &context, from);
    let files = identity(&before);
    let other = crate::backend_offer::other(&before);
    leave_virtio(&context, &Machine { vmm_backend: other, ..before.clone() }).unwrap();
    let child = || {
        let mut run = Command::new(std::env::current_exe().unwrap());
        run.args(["--exact", "backend_switch::tests::direct_tests::switch_worker", "--nocapture"])
            .env(WORK, &context.paths.machines)
            .env(KEEP, keep.to_string());
        run
    };
    let done = child().env(AT, at.to_string()).env(ERRNO, errno.to_string()).output().unwrap();
    if !done.status.success() {
        let expected =
            if errno == 0 { done.status.signal() == Some(9) } else { done.status.code() == Some(42) };
        assert!(expected, "{at} {errno}: {done:?}");
    }
    let committed = load(&context, "win").unwrap();
    if done.status.success() {
        assert_eq!(committed.vmm_backend, other);
    }
    let copied = keep && committed != before;
    if copied {
        assert_eq!(committed.vmm_backend, other);
        assert_eq!(committed.disk_format, Some(DiskFormat::on(other)));
        assert_ne!(identity(&committed), files);
    } else {
        let after = Machine { vmm_backend: other, disk_format: Some(DiskFormat::Raw), ..before.clone() };
        assert!(committed == before || committed == after);
    }
    for _ in 0..2 {
        let recovered = child().output().unwrap();
        assert!(recovered.status.success(), "{at} {errno}: {recovered:?}");
        assert_eq!(load(&context, "win").unwrap(), committed);
        assert_eq!(identity(&before), files);
        assert_eq!(fs::read(&before.disk).unwrap(), [4; 8192]);
        assert_eq!(fs::read(&before.extra_disks[0].path).unwrap(), [7; 4096]);
        if copied {
            let format = DiskFormat::of_main(&committed);
            assert_eq!(contents(&committed.disk, format), [4; 8192]);
            assert_eq!(contents(&committed.extra_disks[0].path, format), [7; 4096]);
        } else {
            assert_eq!(identity(&committed), files);
        }
        assert_eq!(fs::read(&committed.vars).unwrap(), settings());
        assert_eq!(fs::read(before.folder(&context).join("tpm/state")).unwrap(), b"tpm");
        assert_eq!(old_disk(&context, &committed).map(|pair| pair.kept), copied.then(|| Setup::of(&before)));
        if committed == before {
            assert!(virtio_disk_state_files(&context, &before)[1].exists());
        }
    }
    done.status.success()
}

#[test]
fn every_boundary_survives_kill_no_space_and_io_failure_and_two_fresh_loads() {
    for from in [VmmBackend::Native, VmmBackend::Qemu] {
        for errno in [0, Errno::NOSPC.raw_os_error(), Errno::IO.raw_os_error()] {
            for keep in [false, true] {
                let passed = (0..MOST_POINTS).find(|at| one_attempt(from, errno, *at, keep)).unwrap();
                assert!(passed >= if keep { 10 } else { 13 }, "skipped switch worker or boundaries");
                eprintln!("{from:?} keep {keep} errno {errno}: {passed} boundaries, each recovered twice");
            }
        }
    }
}

#[test]
fn the_two_raw_sets_do_not_inherit_one_anothers_snapshots() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let mut before = raw(&scratch, &context, VmmBackend::Qemu);
    before.extra_disks.clear();
    before.save(&context).unwrap();
    let saved = switched(&context, VmmBackend::Native).unwrap();
    take_snapshot(&mut task(&context, "take_snapshot"), "New").unwrap();
    let old = old_disk(&context, &saved).unwrap();
    assert_eq!(old.files(&context, &saved).len(), 1);
    assert!(gone_back(&context).unwrap_err().0.contains("current raw disk"));
    assert_eq!(load(&context, "win").unwrap(), saved);
    assert_eq!(snapshot_disks(&context, &saved).unwrap().len(), 1);
}

#[test]
fn a_pair_saved_before_disk_format_can_still_go_back_and_forth() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let before = on_qemu(&scratch, &context);
    let mut native = switched(&context, VmmBackend::Native).unwrap();
    let record = before.folder(&context).join("old-disk/record.json");
    let mut saved: serde_json::Value = serde_json::from_slice(&fs::read(&record).unwrap()).unwrap();
    for key in ["now", "kept"] {
        saved[key].as_object_mut().unwrap().remove("disk_format");
    }
    fs::write(record, serde_json::to_vec(&saved).unwrap()).unwrap();
    native.disk_format = None;
    native.save(&context).unwrap();
    assert!(old_disk(&context, &native).is_some());
    gone_back(&context).unwrap();
    let original = load(&context, "win").unwrap();
    assert_eq!(original.disk_format, None);
    assert_eq!(DiskFormat::of_main(&original), DiskFormat::Qcow2);
    gone_back(&context).unwrap();
    let again = load(&context, "win").unwrap();
    assert_eq!(again.disk_format, None);
    assert_eq!(DiskFormat::of_main(&again), DiskFormat::Raw);
}

#[test]
fn a_missing_disk_or_firmware_is_named_before_switching() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let before = raw(&scratch, &context, VmmBackend::Qemu);
    for file in [&before.disk, &before.extra_disks[0].path, &before.vars] {
        let bytes = fs::read(file).unwrap();
        fs::remove_file(file).unwrap();
        let why = switch(&mut task(&context, SWITCH_TASK), VmmBackend::Native).unwrap_err();
        assert!(why.0.contains(file), "{why}");
        assert_eq!(load(&context, "win").unwrap(), before);
        fs::write(file, bytes).unwrap();
    }
}

#[test]
fn the_same_name_and_backend_do_not_make_a_different_format_part_of_a_pair() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    on_qemu(&scratch, &context);
    let native = switched(&context, VmmBackend::Native).unwrap();
    assert!(old_disk(&context, &native).is_some());
    let other = Machine { disk_format: Some(DiskFormat::Qcow2), ..native };
    assert!(old_disk(&context, &other).is_none());
}

#[test]
fn a_raw_machine_on_qemu_opens_even_qcow2_looking_firmware_settings_as_raw() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let machine = Machine { disk_format: Some(DiskFormat::Raw), ..on_qemu(&scratch, &context) };
    assert!(looks_like_qcow2(Path::new(&machine.vars)));
    let plan =
        crate::vm_args::VmPlan::new(&context, &machine, crate::vm_args::Boot::Gpu, crate::slots::first(), 0);
    let args = plan.qemu_arguments();
    assert!(args.contains(&format!("if=pflash,format=raw,unit=1,file={}", machine.vars)));
}

#[test]
fn a_qemu_snapshot_restores_its_firmware_as_raw_on_the_native_backend() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let saved = on_qemu(&scratch, &context);
    let before = identity(&saved);
    let tag =
        crate::snapshots::make_snapshot(&mut task(&context, "take_snapshot"), "On QEMU", false).unwrap();
    let native = Machine { vmm_backend: VmmBackend::Native, disk_format: Some(DiskFormat::Qcow2), ..saved };
    native.save_whole(&context).unwrap();
    fs::write(&native.vars, [6; 512]).unwrap();
    fs::write(native.tpm_folder(&context).join("state"), "later").unwrap();
    crate::snapshots::go_back(&mut task(&context, "go_back"), &tag).unwrap();
    assert_eq!(fs::read(&native.vars).unwrap(), settings());
    assert_eq!(fs::read(native.tpm_folder(&context).join("state")).unwrap(), b"tpm then");
    assert_eq!(identity(&native), before);
    let mut leaving = task(&context, SWITCH_TASK);
    switch(&mut leaving, VmmBackend::Qemu).unwrap();
    assert_eq!(leaving.machine.disk_format, Some(DiskFormat::Qcow2));
    assert_eq!(identity(&leaving.machine), before);
    let snapshots = crate::snapshots::list_snapshots(&context, &leaving.machine);
    assert_eq!(snapshots[0].tag, tag);
    crate::snapshots::go_back(&mut task(&context, "go_back"), &tag).unwrap();
    assert!(looks_like_qcow2(Path::new(&native.vars)));
}

/// The images are looked at and synced before the settings are held.
#[test]
fn a_throwaway_made_during_a_direct_switch_stops_it() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let machine = on_qemu(&scratch, &context);
    crate::throwaway::set_throwaway(&context, &mut machine.clone(), true).unwrap();
    let setup =
        Setup { backend: VmmBackend::Native, disk_format: Some(DiskFormat::Qcow2), ..Setup::of(&machine) };
    assert!(put_on(&context, &machine, &setup).unwrap_err().0.contains("Throwaway changed"));
    assert_eq!(load(&context, "win").unwrap().vmm_backend, machine.vmm_backend);
}

#[test]
fn returning_to_qemu_can_also_keep_a_separate_native_qcow2() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let native = Machine {
        vmm_backend: VmmBackend::Native,
        disk_format: Some(DiskFormat::Qcow2),
        ..on_qemu(&scratch, &context)
    };
    native_settings(&context, &native, Path::new(&native.vars)).unwrap();
    native.save_whole(&context).unwrap();
    assert!(!crate::backend_offer::copy_only(&native));
    let copied = switched(&context, VmmBackend::Qemu).unwrap();
    assert_ne!(identity(&copied), identity(&native));
    assert_eq!(contents(&copied.disk, DiskFormat::Qcow2), guest_sees(1));
    gone_back(&context).unwrap();
    assert_eq!(load(&context, "win").unwrap(), native);
}
