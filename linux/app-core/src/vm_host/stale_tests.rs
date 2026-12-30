//! What a native start clears of the run before it in its slot.

use super::*;
use crate::kept_logs::kept_folder;
use crate::linux::amd_says;
use crate::machine::Kind;
use crate::run_files::{GUEST_SERIAL, plant_note};
use crate::slots;
use crate::testing::{Scratch, scratch_context};
use crate::vm_args::{Boot, note_passt_remote_view_port, passt_remote_view_port};
use crate::vmm_backend::{NativeVmmBinaries, VmmBackend};
use std::fs;

#[test]
fn a_native_start_takes_nothing_another_machines_guest_left_for_its_own() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let machine = Machine {
        kind: Kind::Plain,
        vmm_backend: VmmBackend::Native,
        sound: false,
        network_mode: crate::network::Mode::None,
        ..Machine::new("native", "Native", "/d", "/v")
    };
    let plan = VmPlan::new(&context, &machine, Boot::Plain { iso: String::new() }, slots::first(), 0);
    let run = &plan.run_folder;
    fs::create_dir_all(run).unwrap();
    plant_note(run, MACHINE_NOTE, "other");
    let share = run.join("hv-share.sock");
    drop(std::os::unix::net::UnixListener::bind(&share).unwrap());
    let other = run.join("hv-agent.sock");
    fs::write(&other, "keep").unwrap();
    let said = "guesthouse-amd failed no such card\n";
    fs::write(run.join(GUEST_SERIAL), said).unwrap();
    note_passt_remote_view_port(run, Some(40124)).unwrap();
    assert!(amd_says::read(run).is_some() && passt_remote_view_port(run).is_some());

    // It ends at once: what matters is what was cleared before it ran.
    let vmm = scratch.program("bin/ends-at-once", "#!/bin/sh\nexit 1\n");
    let binaries = NativeVmmBinaries { vmm, bus_helper: None, nvfwd_worker: None, virgl_worker: None };
    LocalHost::new(&context).start_with_resolution(&plan, &machine, None, Some(binaries)).unwrap_err();
    assert!(!share.exists());
    assert_eq!(fs::read_to_string(other).unwrap(), "keep");
    assert_eq!(amd_says::read(run), None);
    assert_eq!(passt_remote_view_port(run), None);
    let kept = fs::read_to_string(kept_folder(&context, "other").join(GUEST_SERIAL)).unwrap();
    assert_eq!(kept.trim(), said.trim(), "the other machine's log is kept as its own");
}

#[test]
fn a_restart_cannot_override_the_saved_backend_even_with_the_same_disk_format() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    for (saved, wanted) in [(VmmBackend::Qemu, VmmBackend::Native), (VmmBackend::Native, VmmBackend::Qemu)] {
        let machine = Machine {
            kind: Kind::Plain,
            vmm_backend: saved,
            disk_format: Some(crate::disk_image::format::DiskFormat::Raw),
            ..Machine::new("vm", "VM", "/d", "/v")
        };
        let plan = VmPlan::new(&context, &machine, Boot::Plain { iso: String::new() }, slots::first(), 0);
        let why =
            LocalHost::new(&context).start_with_resolution(&plan, &machine, Some(wanted), None).unwrap_err();
        assert!(why.0.contains("GUESTHOUSE_VMM_BACKEND selects a different backend"), "{why}");
        assert!(!plan.run_folder.exists());
    }
}
