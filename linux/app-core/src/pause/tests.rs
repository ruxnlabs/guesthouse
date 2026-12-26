use super::*;
use crate::machine::Kind;
use crate::monitor::stand_in::RecordingMonitor;
use crate::slots;
use crate::testing::{Scratch, scratch_context};
use serde_json::json;
use std::sync::Arc;

fn plain() -> Machine {
    Machine { kind: Kind::Plain, ..Machine::new("lab", "Lab", "/d", "/v") }
}

#[test]
fn the_note_is_the_machines_own_and_in_its_own_slot() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let (lab, other) = (plain(), Machine { id: "other".into(), ..plain() });
    assert!(!on_purpose(&context, &lab, None));
    write_note(&context, &lab).unwrap();
    assert!(on_purpose(&context, &lab, None) && on_purpose(&context, &lab, Some(slots::first())));
    assert!(!on_purpose(&context, &other, None), "a slot is any machine's");
    assert!(!on_purpose(&context, &lab, Some(slots::number(1))));
    remove_note(&context).unwrap();
    assert!(!on_purpose(&context, &lab, None));
    remove_note(&context).unwrap();
}

#[test]
fn a_machine_paused_on_purpose_is_not_resumed_and_one_left_paused_is() {
    let scratch = Scratch::new();
    let mut context = scratch_context(&scratch);
    let monitor = Arc::new(RecordingMonitor::answering(Some(json!({"return": {"status": "paused"}}))));
    context.monitor = monitor.clone();
    let lab = plain();
    assert!(left_paused(&context, &lab, None), "held, and nobody said so");
    write_note(&context, &lab).unwrap();
    assert!(!left_paused(&context, &lab, None), "held on purpose");
    monitor.set_answer(Some(json!({"return": {"status": "running"}})));
    remove_note(&context).unwrap();
    assert!(!left_paused(&context, &lab, None), "running");
    monitor.set_answer(None);
    assert!(!left_paused(&context, &lab, None), "a busy monitor says nothing");
}

#[test]
fn which_machines_can_be_paused() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let windows = |maker| Machine { kind: Kind::Windows, gpu_maker: Some(maker), ..plain() };
    let refused = |maker: GpuMaker| Some(format!("Pause has not been tested on {} cards yet.", maker.name()));
    assert_eq!(refusal(&context, &plain()), None, "no GPU");
    assert_eq!(refusal(&context, &Machine { opencore: "/oc.img".into(), ..plain() }), None, "macOS");
    assert_eq!(refusal(&context, &windows(GpuMaker::Amd)), None);
    assert_eq!(refusal(&context, &windows(GpuMaker::Nvidia)), None);
    assert_eq!(refusal(&context, &windows(GpuMaker::Intel)), refused(GpuMaker::Intel));
    let native = |machine| Machine { vmm_backend: crate::vmm_backend::VmmBackend::Native, ..machine };
    for maker in TESTED_ON {
        assert_eq!(refusal(&context, &native(windows(maker))), None, "{maker:?} on the native backend");
    }
    assert_eq!(refusal(&context, &native(plain())), None, "it has no card");
    // A Windows machine from before makers were saved is on NVIDIA's card.
    let before = Machine { kind: Kind::Windows, ..plain() };
    assert_eq!(refusal(&context, &before), None);
    // Linux guests: ask gpu_choice so a guest whose configured card is inactive still pauses.
    let mut linux_ctx = context.clone();
    linux_ctx.drm_class = scratch.path("drm");
    linux_ctx.paths.qemu = scratch.program("qemu-gl", "#!/bin/sh\necho 'drm_native_context=<bool>'\n");
    let linux = Machine { kind: Kind::Linux, gpu_preview: true, ..plain() };
    assert_eq!(refusal(&linux_ctx, &linux), None);
    assert_eq!(refusal(&linux_ctx, &Machine { linux_gpu: true, ..plain() }), None);
    let on_card = Machine { amd_gpu: "0000:03:00.0".into(), ..linux.clone() };
    assert_eq!(refusal(&linux_ctx, &on_card), None, "missing card means no GPU");
    // Intel card on i915 is not offered to Linux guests, so pause stays allowed.
    crate::linux::amd::stand_in::fake_render_node(&scratch, 128, "0000:03:00.0", "0x8086", 0xe20b);
    crate::linux::xe::stand_in::fake_driver(&scratch, "0000:03:00.0", "i915");
    assert_eq!(refusal(&linux_ctx, &on_card), None, "i915 is not active for Linux guests");
    // Intel card on xe with GL-capable QEMU is active, so pause is refused.
    std::fs::remove_file(scratch.path("pci/0000:03:00.0/driver")).unwrap();
    crate::linux::xe::stand_in::fake_driver(&scratch, "0000:03:00.0", "xe");
    assert_eq!(refusal(&linux_ctx, &on_card), refused(GpuMaker::Intel));
    // A Linux guest with its GPU preview off has no GPU, even with an active Intel xe card.
    assert_eq!(refusal(&linux_ctx, &Machine { gpu_preview: false, ..on_card.clone() }), None);
    // OwnLinux on native with Intel xe: refused only when worker + non-SMM firmware + no TPM are ready.
    let mut native_linux = Machine {
        vmm_backend: crate::vmm_backend::VmmBackend::Native,
        kind: Kind::Plain,
        linux_gpu: true,
        gpu_preview: true,
        amd_gpu: "0000:03:00.0".into(),
        tpm: false,
        ..plain()
    };
    assert_eq!(refusal(&linux_ctx, &native_linux), None, "no native binaries / worker yet");
    crate::testing::with_native_backend(&scratch, &linux_ctx);
    scratch.program("program/guesthouse-virgl-worker", "#!/bin/sh\nexit 0\n");
    linux_ctx.paths.firmware.code_without_smm = Some(scratch.write("firmware/code-nosmm.fd", "fw"));
    assert_eq!(refusal(&linux_ctx, &native_linux), refused(GpuMaker::Intel));
    native_linux.tpm = true;
    assert_eq!(refusal(&linux_ctx, &native_linux), None, "TPM disables native Linux GPU");
    native_linux.tpm = false;
    native_linux.gpu_preview = false;
    assert_eq!(refusal(&linux_ctx, &native_linux), None, "gpu_preview off disables OwnLinux GPU");
    let installing = Machine { installing: true, ..plain() };
    assert_eq!(
        refusal(&context, &installing).as_deref(),
        Some("The machine is being installed, so it can't be paused.")
    );
}

#[test]
fn a_paused_machine_says_so_on_its_row_and_keeps_its_slot() {
    use crate::processes::stand_in::fake_process;
    use crate::tasks::{State, status};
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    context.make_run_folder(None).unwrap();
    let lab = plain();
    let qemu = context.paths.qemu.display().to_string();
    let socket = format!("unix:{}/qmp.sock,server=on", context.run_folder(None).display());
    fake_process(&context, 40, &[&qemu, "-qmp", &socket, "file=/d,format=qcow2"], &[], "");
    assert_eq!(status(&context, &lab).state, State::Running);
    write_note(&context, &lab).unwrap();
    let found = status(&context, &lab);
    assert_eq!((found.state, found.slot), (State::Paused, Some(0)));
    assert_eq!(found.state.name(), "Paused");
    // A note whose QEMU has gone is no pause.
    std::fs::remove_dir_all(context.processes.join("40")).unwrap();
    assert_eq!(status(&context, &lab).state, State::Off);
}

#[test]
fn a_running_linux_machine_decides_pause_from_its_live_process_not_disk_programs() {
    use crate::processes::stand_in::fake_process;

    let scratch = Scratch::new();
    let mut context = scratch_context(&scratch);
    context.make_run_folder(None).unwrap();
    let refused_intel = Some("Pause has not been tested on Intel cards yet.".to_owned());

    // Host has an Intel xe card and an AMD card.
    crate::linux::amd::stand_in::fake_render_node(&scratch, 128, "0000:03:00.0", "0x8086", 0xe20b);
    crate::linux::xe::stand_in::fake_driver(&scratch, "0000:03:00.0", "xe");
    crate::linux::amd::stand_in::fake_render_node(&scratch, 129, "0000:04:00.0", "0x1002", 0x7550);

    // Replace QEMU on disk with one that has no GL support at all: a running QEMU with virtio-vga-gl
    // on an Intel card must STILL refuse pause.
    context.paths.qemu = scratch.program("qemu-nogl", "#!/bin/sh\nexit 1\n");
    let qemu = context.paths.qemu.display().to_string();
    let socket = format!("unix:{}/qmp.sock,server=on", context.run_folder(None).display());

    let intel_ubu =
        Machine { kind: Kind::Linux, gpu_preview: true, amd_gpu: "0000:03:00.0".into(), ..plain() };
    fake_process(
        &context,
        50,
        &[&qemu, "-qmp", &socket, "file=/d,format=qcow2", "-global", "virtio-vga-gl.drm_native_context=on"],
        &[],
        "",
    );
    assert_eq!(refusal(&context, &intel_ubu), refused_intel);

    // Same running process on an AMD card allows pause without probing QEMU.
    let amd_ubu = Machine { amd_gpu: "0000:04:00.0".into(), ..intel_ubu.clone() };
    assert_eq!(refusal(&context, &amd_ubu), None);

    // Running QEMU booted WITHOUT a GPU (-vga std) allows pause even with Intel xe + GL-capable QEMU on disk.
    std::fs::remove_dir_all(context.processes.join("50")).unwrap();
    context.paths.qemu = scratch.program("qemu-gl", "#!/bin/sh\necho 'drm_native_context=<bool>'\n");
    let qemu_gl = context.paths.qemu.display().to_string();
    fake_process(&context, 51, &[&qemu_gl, "-qmp", &socket, "file=/d,format=qcow2", "-vga", "std"], &[], "");
    assert_eq!(refusal(&context, &intel_ubu), None, "running without GPU allows pause");
    std::fs::remove_dir_all(context.processes.join("51")).unwrap();

    // Native OwnLinux running with --virgl-sock on Intel xe must STILL refuse pause even when
    // guesthouse-virgl-worker is gone, non-SMM firmware is unset, and tpm is true on disk.
    let run_dir = context.run_folder(None).display().to_string();
    let virgl_sock = format!("{run_dir}/virgl.sock");
    let native_intel = Machine {
        vmm_backend: crate::vmm_backend::VmmBackend::Native,
        kind: Kind::Plain,
        linux_gpu: true,
        gpu_preview: true,
        amd_gpu: "0000:03:00.0".into(),
        tpm: true,
        ..plain()
    };
    fake_process(
        &context,
        52,
        &["guesthouse-vmm", "--run-dir", &run_dir, "--disk", "/d", "--virgl-sock", &virgl_sock],
        &[],
        "",
    );
    assert_eq!(refusal(&context, &native_intel), refused_intel);

    // Running native VM with NVIDIA --nvfwd-sock or with no GPU flags allows pause.
    std::fs::remove_dir_all(context.processes.join("52")).unwrap();
    let nvfwd_sock = format!("{run_dir}/nvfwd.sock");
    fake_process(
        &context,
        53,
        &["guesthouse-vmm", "--run-dir", &run_dir, "--disk", "/d", "--nvfwd-sock", &nvfwd_sock],
        &[],
        "",
    );
    assert_eq!(refusal(&context, &native_intel), None);
    std::fs::remove_dir_all(context.processes.join("53")).unwrap();
    fake_process(&context, 54, &["guesthouse-vmm", "--run-dir", &run_dir, "--disk", "/d"], &[], "");
    assert_eq!(refusal(&context, &native_intel), None);
}
