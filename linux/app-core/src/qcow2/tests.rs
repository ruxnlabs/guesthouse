use super::*;
use crate::processes::stand_in::fake_process;
use crate::processes::{closing_images, running_machine};
use crate::run_files::plant_note;
use crate::slots;
use crate::testing::{Scratch, scratch_context};
use crate::vm_host::MACHINE_NOTE;
use std::fs;

fn native() -> Machine {
    Machine {
        vmm_backend: VmmBackend::Native,
        disk_format: Some(DiskFormat::Qcow2),
        ..Machine::new("one", "One", "/disk.qcow2", "/vars.fd")
    }
}

#[test]
fn only_an_explicit_native_qcow2_uses_the_helper() {
    let machine = native();
    assert!(uses_helper(&machine));
    assert!(!uses_helper(&Machine { disk_format: None, ..machine.clone() }));
    assert!(!uses_helper(&Machine { disk_format: Some(DiskFormat::Raw), ..machine.clone() }));
    assert!(!uses_helper(&Machine { vmm_backend: VmmBackend::Qemu, ..machine }));
}

#[test]
fn a_throwaway_without_the_qcow2_opt_in_is_refused_before_any_file_is_made() {
    if enabled() {
        let run = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", std::thread::current().name().unwrap()])
            .env_remove(ENABLE)
            .output()
            .unwrap();
        assert!(run.status.success() && String::from_utf8_lossy(&run.stdout).contains("1 passed"), "{run:?}");
        return;
    }
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let mut machine = native();
    machine.save(&context).unwrap();
    let refused = crate::throwaway::set_throwaway(&context, &mut machine, true).unwrap_err();
    assert_eq!(refused.0, THROWAWAY);
    assert!(!machine.throwaway);
    assert_eq!(
        crate::duplicate::plan_duplicate(&context, &machine, "copy", true).err(),
        Some(Failure::new(THROWAWAY))
    );
    assert!(
        matches!(crate::throwaway::ThrowawayRun::prepare(&context, &machine, VmmBackend::Native), Err(why) if why.0 == THROWAWAY)
    );
}

#[test]
fn the_throwaway_size_limit_is_checked_before_switching_and_only_applies_to_the_overlay() {
    let scratch = Scratch::new();
    let disk = scratch.path("large.qcow2").display().to_string();
    crate::disk_image::qemu_img(&["create", "-q", "-f", "qcow2", &disk, "17T"], &[]).unwrap();
    let mut machine = Machine { disk, ..native() };
    checked_images(&machine).unwrap();
    machine.throwaway = true;
    assert!(checked_images(&machine).unwrap_err().0.contains("16 TiB"));
}

#[test]
fn only_a_throwaway_run_protects_the_main_image_and_a_second_name_cannot_make_it_writable() {
    use crate::machine::ExtraDisk;
    let scratch = Scratch::new();
    let path = |name| scratch.path(name).display().to_string();
    let mut machine =
        Machine { disk: path("boot"), extra_disks: vec![ExtraDisk::attached(path("other"))], ..native() };
    for disk in [&machine.disk, &machine.extra_disks[0].path] {
        crate::disk_image::qemu_img(&["create", "-q", "-f", "qcow2", disk, "1G"], &[]).unwrap();
    }
    for (throwaway, installing, clean) in [(true, false, true), (true, true, false), (false, false, false)] {
        machine.throwaway = throwaway;
        machine.installing = installing;
        let images = checked_images(&machine).unwrap();
        assert_eq!(images.len(), 2);
        assert_eq!(images[0].read_only, clean);
        assert!(!images[1].read_only);
    }
    machine.throwaway = true;
    fs::hard_link(&machine.disk, path("linked")).unwrap();
    machine.extra_disks[0].path = path("linked");
    let why = checked_images(&machine).unwrap_err();
    assert!(why.0.contains("part of the clean disk"), "{why}");
}

#[test]
fn the_verified_slot_identifies_the_machine_from_start_to_the_last_close() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let slot = slots::number(2);
    let run = context.paths.run_folder(slot);
    // Machine IDs are folder names, and can be longer than a note holding a PID and start time.
    let machine = Machine { id: "n".repeat(255), ..native() };
    let other = Machine { id: "two".into(), ..machine.clone() };
    let spec = format!(r#"{{"kind":"nbd-image","fd":{FIRST_FD},"controller":"nvme"}}"#);
    let words = ["guesthouse-vmm", "--run-dir", run.to_str().unwrap(), "--disk-spec", &spec];
    let wrapper = [["guesthouse-task", RUN].as_slice(), &words].concat();
    plant_note(&run, MACHINE_NOTE, &machine.id);
    fake_process(&context, 111, &wrapper, &[], "");
    let found = |vm| running_machine(&context, vm).map(|(slot, vm)| (slot, vm.seen.pid));
    assert_eq!(found(&machine), None, "a wrapper with no verified PID is not a VM");
    let file = context.paths.notes_folder(slot).join(crate::native_vmm::VMM_NOTE_FILE);
    fs::write(&file, "111 111\n").unwrap();
    assert_eq!(found(&machine), Some((2, 111)));
    assert!(closing_images(&context, 111));
    fake_process(&context, 112, &words, &[], "");
    assert_eq!(found(&machine), Some((2, 112)));
    assert!(!closing_images(&context, 112));
    assert_eq!(found(&other), None);
    fs::remove_dir_all(context.processes.join("112")).unwrap();
    assert_eq!(found(&machine), Some((2, 111)), "the daemon still has the disk");
    fs::write(&file, "111 110\n").unwrap();
    assert_eq!(found(&machine), None, "the PID was recycled");
}

#[test]
fn a_lost_image_overrides_the_guests_power_off_message() {
    let log = format!("guesthouse-vmm: VM stopped (guest power off)\n{LOST} Cannot close the image.\n");
    assert_eq!(crate::stopped::failed_end(&log), Some(crate::stopped::NOT_SAVED));
}

#[test]
fn a_guest_disk_must_have_a_qcow2_header_and_only_files_are_pinned() {
    let scratch = Scratch::new();
    let file = scratch.write("boot", [0; 512]);
    let image = Image { path: file.display().to_string(), backing: vec![], read_only: false };
    assert!(image.check("").is_err());
    let mut header = [0; 128];
    header[..4].copy_from_slice(&crate::disk_image::header::QCOW2_MAGIC);
    header[7] = 3;
    header[79] = 4;
    fs::write(&file, header).unwrap();
    assert!(image.check("").unwrap_err().0.contains("data in another file"));
    header[79] = 0;
    header[15] = 120;
    header[19] = 4;
    header[120..124].copy_from_slice(b"file");
    fs::write(&file, header).unwrap();
    assert!(image.check("").unwrap_err().0.contains("settings don't name"));
    let device = Image { path: "/dev/null".into(), backing: vec![], read_only: false };
    assert!(device.check("").unwrap_err().0.contains("not a regular disk file"));
}

mod cleanup;
