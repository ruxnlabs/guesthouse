use super::*;
use crate::disk_image::format::DiskFormat;
use crate::machine::load;
use crate::vmm_backend::VmmBackend;

fn refused(context: &Context, words: &str) -> String {
    match said(context, words).1 {
        Err(Problem::Failed(failure)) => failure.0,
        other => panic!("{words:?} gave {other:?}"),
    }
}

#[test]
fn native_plain_virtio_net_explains_the_actual_native_card() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let mut machine = make(&context, "work", "Office PC", Kind::Plain);
    machine.vmm_backend = VmmBackend::Native;
    machine.save(&context).unwrap();

    // Without a native binary dir, native defaults to virtio when bus-helper runs.
    let shown = said(&context, "show work").0;
    assert!(shown.contains("virtio-net off (QEMU setting; native uses virtio)\n"), "{shown}");
    let (out, res) = said(&context, "set work virtio-net off");
    assert_eq!(res, Ok(()));
    assert!(
        out.contains("virtio-net is now off.")
            && out.contains("only selects the network card on QEMU")
            && out.contains("native backend a plain machine uses virtio")
            && out.contains("no Intel e1000e")
            && out.contains("switch to QEMU"),
        "{out}"
    );

    // When guesthouse-vmm exists without guesthouse-bus-helper, show and notes reflect the actual
    // launch rules (jail/mode), never promising Guesthouse-Net unless it can actually run.
    crate::testing::with_native_backend(&scratch, &context);
    crate::testing::without_bus_helper(&scratch);
    let jailed = said(&context, "show work").0;
    assert!(
        jailed.contains("virtio-net off (QEMU setting; native uses unavailable (bus helper missing))\n"),
        "{jailed}"
    );
    machine.netvsp = true;
    machine.save(&context).unwrap();
    let (jailed_off, res) = said(&context, "set work netvsp off");
    assert_eq!(res, Ok(()));
    assert!(jailed_off.contains("will be refused"), "{jailed_off}");

    machine.start_without_jail = true;
    machine.netvsp = true;
    machine.save(&context).unwrap();
    let (unjailed_off, res) = said(&context, "set work netvsp off");
    assert_eq!(res, Ok(()));
    assert!(unjailed_off.contains("Guesthouse-Net (no bus helper)"), "{unjailed_off}");
    let unjailed = said(&context, "show work").0;
    assert!(
        unjailed.contains("virtio-net off (QEMU setting; native uses Guesthouse-Net (no bus helper))\n"),
        "{unjailed}"
    );

    machine.start_without_jail = false;
    machine.network_mode = crate::network::Mode::None;
    machine.sound = false;
    machine.netvsp = true;
    machine.save(&context).unwrap();
    let (no_net_off, res) = said(&context, "set work netvsp off");
    assert_eq!(res, Ok(()));
    assert!(no_net_off.contains("starts without a network card"), "{no_net_off}");
    let no_net = said(&context, "show work").0;
    assert!(
        no_net.contains("virtio-net off (QEMU setting; native uses no network card (no bus helper))\n"),
        "{no_net}"
    );

    machine.network_mode = crate::network::Mode::Bridged;
    machine.mac = "52:54:00:ab:cd:ef".into();
    machine.netvsp = false;
    machine.save(&context).unwrap();
    let bridged = said(&context, "show work").0;
    assert!(
        bridged.contains("virtio-net off (QEMU setting; native uses unavailable (bus helper missing))\n"),
        "{bridged}"
    );
}

#[test]
fn native_qcow2_refuses_virtio_disk_on_with_clear_reason() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let mut win = make(&context, "win", "Win", Kind::Windows);
    win.vmm_backend = VmmBackend::Native;
    win.disk_format = Some(DiskFormat::Qcow2);
    win.nvme = true;
    win.save(&context).unwrap();

    let why = refused(&context, "set win virtio-disk on");
    assert!(
        why.contains("native qcow2 stays on NVMe") && why.contains("Switch to raw disks or QEMU"),
        "{why}"
    );
}

#[test]
fn backing_files_refusal_on_raw_disk_names_raw_disks_not_native_backend() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let raw = scratch.write("work/disk.raw", vec![0; 4096]).display().to_string();
    let mut machine = make(&context, "work", "Work", Kind::Plain);
    machine.vmm_backend = VmmBackend::Qemu;
    machine.disk = raw;
    machine.disk_format = Some(DiskFormat::Raw);
    machine.save(&context).unwrap();

    let why = refused(&context, "set work backing-files none");
    assert!(why.contains("raw disks") && !why.contains("native backend"), "{why}");
}

#[test]
fn native_plain_and_own_linux_can_view_and_toggle_sound_without_microphone() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);

    for (id, linux_gpu) in [("plain", false), ("own", true)] {
        let mut machine = make(&context, id, "Native Linux", Kind::Plain);
        machine.vmm_backend = VmmBackend::Native;
        machine.linux_gpu = linux_gpu;
        machine.save(&context).unwrap();

        let shown = said(&context, &format!("show {id}")).0;
        assert!(shown.contains("sound     on\n"), "{id}: {shown}");
        assert!(!shown.contains("microphone"), "{id}: {shown}");

        assert_eq!(
            said(&context, &format!("set {id} sound off")),
            ("sound is now off.\n".to_owned(), Ok(()))
        );
        assert!(!load(&context, id).unwrap().sound);
        assert!(said(&context, &format!("show {id}")).0.contains("sound     off\n"));

        assert_eq!(said(&context, &format!("set {id} sound on")), ("sound is now on.\n".to_owned(), Ok(())));
        assert!(load(&context, id).unwrap().sound);

        assert!(refused(&context, &format!("set {id} microphone on")).contains("only for a Windows machine"));
    }

    // QEMU Plain and Ubuntu still refuse sound with an accurate list of supported kinds.
    make(&context, "qplain", "QEMU Plain", Kind::Plain);
    let qplain_why = refused(&context, "set qplain sound off");
    assert!(
        qplain_why.contains("Windows, macOS, Android, or plain machines on the native backend"),
        "{qplain_why}"
    );
    assert!(!said(&context, "show qplain").0.contains("\nsound "));
    make(&context, "ubu", "Ubuntu", Kind::Linux);
    assert!(
        refused(&context, "set ubu sound off")
            .contains("Windows, macOS, Android, or plain machines on the native backend")
    );
    assert!(!said(&context, "show ubu").0.contains("\nsound "));
}

#[test]
fn macos_and_android_can_view_and_toggle_sound_in_cli_like_the_app() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);

    let mut mac = make(&context, "mac", "Mac", Kind::Plain);
    mac.opencore = "/d/opencore.qcow2".into();
    mac.save(&context).unwrap();

    let mut droid = make(&context, "droid", "Droid", Kind::Plain);
    droid.android_data = "/d/data.qcow2".into();
    droid.save(&context).unwrap();

    for id in ["mac", "droid"] {
        let shown = said(&context, &format!("show {id}")).0;
        assert!(shown.contains("sound     on\n"), "{id}: {shown}");
        assert!(!shown.contains("microphone"), "{id}: {shown}");

        assert_eq!(
            said(&context, &format!("set {id} sound off")),
            ("sound is now off.\n".to_owned(), Ok(()))
        );
        assert!(!load(&context, id).unwrap().sound);
        assert!(said(&context, &format!("show {id}")).0.contains("sound     off\n"));

        assert_eq!(said(&context, &format!("set {id} sound on")), ("sound is now on.\n".to_owned(), Ok(())));
        assert!(load(&context, id).unwrap().sound);

        assert!(refused(&context, &format!("set {id} microphone on")).contains("only for a Windows machine"));
    }
}

#[test]
fn native_passt_on_is_refused_without_blaming_missing_passt_while_off_stays_allowed() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let mut machine = make(&context, "nat", "Native", Kind::Plain);
    machine.vmm_backend = VmmBackend::Native;
    machine.passt = true;
    machine.save(&context).unwrap();

    let shown = said(&context, "show nat").0;
    assert!(shown.contains("passt     on (QEMU setting; native uses its network helper)\n"), "{shown}");

    let why = refused(&context, "set nat passt on");
    assert!(
        why.contains("own network helper")
            && why.contains("Switch to QEMU")
            && !why.contains("not installed"),
        "{why}"
    );
    assert!(load(&context, "nat").unwrap().passt, "refusal must not change saved setting");

    assert_eq!(said(&context, "set nat passt off"), ("passt is now off.\n".to_owned(), Ok(())));
    assert!(!load(&context, "nat").unwrap().passt);
}

#[test]
fn native_ram_cap_is_enforced_in_cli_even_for_existing_machines_above_255_gib() {
    crate::testing::whatever_the_backend_override(|_| native_ram_cap());
}

fn native_ram_cap() {
    let scratch = Scratch::new();
    let mut context = scratch_context(&scratch);
    context.ram_limit = None;
    context.meminfo =
        scratch.write("meminfo-512g", "MemTotal:       536870912 kB\nMemAvailable:   500000000 kB\n");

    let mut machine = make(&context, "big", "Big", Kind::Plain);
    machine.vmm_backend = VmmBackend::Native;
    machine.ram_gib = 300;
    machine.save(&context).unwrap();

    // Setting above 255 GiB is rejected with the native limit explanation even when saved > 255 GiB.
    let over = refused(&context, "set big ram 280");
    assert!(over.contains("at most 255 GiB") && over.contains("QEMU"), "{over}");
    assert_eq!(load(&context, "big").unwrap().ram_gib, 300, "saved value stays untouched on refusal");

    // Lowering to 255 GiB succeeds.
    assert_eq!(said(&context, "set big ram 255").1, Ok(()));
    assert_eq!(load(&context, "big").unwrap().ram_gib, 255);

    // Raising back to 256 GiB is refused.
    let above = refused(&context, "set big ram 256");
    assert!(above.contains("at most 255 GiB") && above.contains("QEMU"), "{above}");

    // On a smaller PC (< 255 GiB host limit), the PC's own range is reported truthfully.
    context.meminfo =
        scratch.write("meminfo-16g", "MemTotal:       16777216 kB\nMemAvailable:   12000000 kB\n");
    let small_host = refused(&context, "set big ram 300");
    assert!(small_host.contains("on this PC"), "{small_host}");
}

#[test]
fn windows_virtio_net_retry_clears_recorded_refusal_and_guards_invalid_states() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let win = make(&context, "win", "Win", Kind::Windows);
    let [_, refused_file] = crate::actions::virtio_net_state_files(&context, &win);
    std::fs::write(&refused_file, "the virtio card has no IPv4 address\n").unwrap();

    // Without NetKVM driver files, show reports the refusal without suggesting retry, and retry fails.
    let shown_no_driver = said(&context, "show win").0;
    assert!(
        shown_no_driver.contains("no IPv4 address")
            && shown_no_driver.contains("no virtio network driver files")
            && !shown_no_driver.contains("virtio-net retry"),
        "{shown_no_driver}"
    );
    assert!(refused(&context, "set win virtio-net retry").contains("no virtio network driver files"));
    assert!(refused_file.exists());

    // Once NetKVM driver files exist, show only suggests retry when all preconditions hold.
    crate::actions::install_test_virtio_net_driver(&context);
    let shown = said(&context, "show win").0;
    assert!(shown.contains("no IPv4 address") && shown.contains("virtio-net retry"), "{shown}");

    // On QEMU, a stored netvsp=true does not hide the still-active refusal note.
    let mut qemu_netvsp = load(&context, "win").unwrap();
    qemu_netvsp.netvsp = true;
    qemu_netvsp.save(&context).unwrap();
    assert!(said(&context, "show win").0.contains("no IPv4 address"));
    qemu_netvsp.netvsp = false;
    qemu_netvsp.save(&context).unwrap();

    // While running on QEMU or native VMM, show must not suggest a refused retry command.
    running(&context, &win, 54);
    let shown_running_qemu = said(&context, "show win").0;
    assert!(
        shown_running_qemu.contains("Shut the VM down before retrying")
            && !shown_running_qemu.contains("guesthouse-vm set win virtio-net retry"),
        "{shown_running_qemu}"
    );
    std::fs::remove_dir_all(context.processes.join("54")).unwrap();

    let mut native_win = load(&context, "win").unwrap();
    native_win.vmm_backend = VmmBackend::Native;
    native_win.save(&context).unwrap();
    let vmm_sock = context.run_folder(None).join(crate::vmm_control::VMM_CONTROL_SOCKET);
    fake_process(
        &context,
        57,
        &["/bin/guesthouse-vmm", "--vmm-sock", &vmm_sock.display().to_string(), "--disk", &native_win.disk],
        &[],
        "",
    );
    let shown_running_native = said(&context, "show win").0;
    assert!(
        shown_running_native.contains("Shut the VM down before retrying")
            && !shown_running_native.contains("guesthouse-vm set win virtio-net retry"),
        "{shown_running_native}"
    );
    std::fs::remove_dir_all(context.processes.join("57")).unwrap();
    native_win.vmm_backend = VmmBackend::Qemu;
    native_win.save(&context).unwrap();

    // While throwaway is on, show tells the user to turn Throwaway off first.
    let mut throwaway_win = load(&context, "win").unwrap();
    throwaway_win.throwaway = true;
    throwaway_win.save(&context).unwrap();
    let shown_throwaway = said(&context, "show win").0;
    assert!(
        shown_throwaway.contains("Turn Throwaway off before retrying")
            && !shown_throwaway.contains("guesthouse-vm set win virtio-net retry"),
        "{shown_throwaway}"
    );
    throwaway_win.throwaway = false;
    throwaway_win.save(&context).unwrap();

    let (out, res) = said(&context, "set win virtio-net retry");
    assert_eq!(res, Ok(()));
    assert!(
        out.contains("Cleared the failed virtio-net attempt") && out.contains("next start on QEMU"),
        "{out}"
    );
    assert!(!refused_file.exists());

    // Calling retry again with no refusal recorded reports that honestly.
    let (out, res) = said(&context, "set win virtio-net retry");
    assert_eq!(res, Ok(()));
    assert!(out.contains("No failed virtio-net attempt was recorded"), "{out}");

    // On native backend, retry checks switchability: ready -> backend qemu; virtio_disk -> move off
    // virtio-disk first (and enable netvsp first if needed on x86-64 with helper).
    crate::testing::with_native_backend(&scratch, &context);
    let mut native = load(&context, "win").unwrap();
    native.vmm_backend = VmmBackend::Native;
    native.disk_format = Some(DiskFormat::Raw);
    native.save(&context).unwrap();
    std::fs::write(&refused_file, "timed out\n").unwrap();
    let (out, res) = said(&context, "set win virtio-net retry");
    assert_eq!(res, Ok(()));
    assert!(out.contains("guesthouse-vm backend win qemu"), "{out}");

    native.virtio_disk = true;
    native.save_whole(&context).unwrap();
    let (out_vdisk, res_vdisk) = said(&context, "set win virtio-net retry");
    assert_eq!(res_vdisk, Ok(()));
    assert!(!out_vdisk.contains("guesthouse-vm backend win qemu"), "{out_vdisk}");
    if cfg!(target_arch = "x86_64") {
        assert!(
            out_vdisk.contains("guesthouse-vm set win netvsp on")
                && out_vdisk.contains("guesthouse-vm set win virtio-disk off"),
            "{out_vdisk}"
        );
    }

    native.netvsp = true;
    native.save_whole(&context).unwrap();
    // On native with active NetVSP (x86-64 + helper), show hides the QEMU-only virtio-net refusal note.
    std::fs::write(&refused_file, "timed out\n").unwrap();
    assert_eq!(said(&context, "show win").0.contains("timed out"), !cfg!(target_arch = "x86_64"));
    let (out_vdisk_netvsp, res_vdisk_netvsp) = said(&context, "set win virtio-net retry");
    assert_eq!(res_vdisk_netvsp, Ok(()));
    assert!(!out_vdisk_netvsp.contains("guesthouse-vm backend win qemu"), "{out_vdisk_netvsp}");
    if cfg!(target_arch = "x86_64") {
        assert!(out_vdisk_netvsp.contains("guesthouse-vm set win virtio-disk off"), "{out_vdisk_netvsp}");
    } else {
        assert!(out_vdisk_netvsp.contains("must move to NVMe"), "{out_vdisk_netvsp}");
    }
    native.virtio_disk = false;
    native.netvsp = true;
    native.save_whole(&context).unwrap();
    // On ARM64 (or without helper), turning netvsp off never recommends turning netvsp back on.
    let (off_arch, off_arch_res) = said(&context, "set win netvsp off");
    assert_eq!(off_arch_res, Ok(()));
    assert_eq!(off_arch.contains("turn netvsp back on"), cfg!(target_arch = "x86_64"), "{off_arch}");
    native.netvsp = false;
    native.save_whole(&context).unwrap();

    // Running, throwaway, and installing machines refuse retry.
    let mut throwaway = load(&context, "win").unwrap();
    throwaway.throwaway = true;
    throwaway.save(&context).unwrap();
    assert!(refused(&context, "set win virtio-net retry").contains("throwaway"));

    let mut moved = load(&context, "win").unwrap();
    moved.throwaway = false;
    moved.virtio_net = true;
    moved.save_whole(&context).unwrap();
    let (out, res) = said(&context, "set win virtio-net retry");
    assert_eq!(res, Ok(()));
    assert!(out.contains("already uses the virtio network card"), "{out}");

    running(&context, &moved, 55);
    assert_eq!(refused(&context, "set win virtio-net retry"), "The VM must be off to change this.");
}

#[cfg(target_arch = "x86_64")]
#[test]
fn windows_netvsp_setting_validates_helper_and_unblocks_native_switch() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let mut win = make(&context, "win", "Win", Kind::Windows);
    let qcow2 = win.folder(&context).join("disk.qcow2");
    assert!(
        std::process::Command::new("qemu-img")
            .args(["create", "-q", "-f", "qcow2"])
            .arg(&qcow2)
            .arg("1M")
            .status()
            .unwrap()
            .success()
    );
    win.disk = qcow2.display().to_string();
    win.save(&context).unwrap();

    // Without guesthouse-vmm installed at all, turning netvsp on is refused and saves nothing.
    assert!(refused(&context, "set win netvsp on").contains("guesthouse-vmm was not found"));
    assert!(!load(&context, "win").unwrap().netvsp);

    // With guesthouse-vmm but without guesthouse-bus-helper, turning netvsp on is refused.
    crate::testing::with_native_backend(&scratch, &context);
    crate::testing::without_bus_helper(&scratch);
    assert!(refused(&context, "set win netvsp on").contains("guesthouse-bus-helper"));
    assert!(!load(&context, "win").unwrap().netvsp);

    // With guesthouse-bus-helper present on a normal QEMU qcow2 disk, turning netvsp on suggests
    // `--keep-old` because direct qcow2->native without opt-in is refused.
    scratch.program("program/guesthouse-bus-helper", "#!/bin/sh\nexit 1\n");
    let (out, res) = said(&context, "set win netvsp on");
    assert_eq!(res, Ok(()));
    assert!(
        out.contains("netvsp is now on.") && out.contains("guesthouse-vm backend win native --keep-old"),
        "{out}"
    );
    assert!(load(&context, "win").unwrap().netvsp);
    assert!(said(&context, "show win").0.contains("netvsp    on\n"));

    // On a raw QEMU disk, direct `backend win native` works so `--keep-old` is not added.
    let raw = win.folder(&context).join("disk.raw");
    std::fs::write(&raw, vec![0u8; 4096]).unwrap();
    let mut raw_qemu = load(&context, "win").unwrap();
    raw_qemu.disk = raw.display().to_string();
    raw_qemu.disk_format = Some(DiskFormat::Raw);
    raw_qemu.netvsp = false;
    raw_qemu.save(&context).unwrap();
    let (raw_out, raw_res) = said(&context, "set win netvsp on");
    assert_eq!(raw_res, Ok(()));
    assert!(
        raw_out.contains("guesthouse-vm backend win native.") && !raw_out.contains("--keep-old"),
        "{raw_out}"
    );

    // Turning netvsp on unblocks check_to_native even when virtio-net-refused exists.
    let [_, refused_file] = crate::actions::virtio_net_state_files(&context, &raw_qemu);
    std::fs::write(&refused_file, "no IPv4\n").unwrap();
    let saved = load(&context, "win").unwrap();
    crate::backend_switch::check_to_native(&context, &saved).unwrap();

    // Direct native Windows install locks netvsp on until installation finishes.
    let mut installing = saved.clone();
    installing.vmm_backend = VmmBackend::Native;
    installing.installing = true;
    installing.save(&context).unwrap();
    assert!(refused(&context, "set win netvsp off").contains("direct Windows install finishes"));
    assert!(load(&context, "win").unwrap().netvsp);

    // Turning netvsp off while on native without virtio-net warns honestly; with virtio_disk it
    // does not claim switching directly to QEMU works.
    let mut native = saved;
    native.vmm_backend = VmmBackend::Native;
    native.virtio_disk = true;
    native.save_whole(&context).unwrap();
    let (vdisk_off, vdisk_res) = said(&context, "set win netvsp off");
    assert_eq!(vdisk_res, Ok(()));
    assert!(
        vdisk_off.contains("turn netvsp back on") && !vdisk_off.contains("switch to QEMU"),
        "{vdisk_off}"
    );

    native.virtio_disk = false;
    native.netvsp = true;
    native.save_whole(&context).unwrap();
    let (out, res) = said(&context, "set win netvsp off");
    assert_eq!(res, Ok(()));
    assert!(out.contains("netvsp is now off.") && out.contains("refused until you switch to QEMU"), "{out}");
    assert!(!load(&context, "win").unwrap().netvsp);

    // Kept for the day a disk or a snapshot without the virtio driver comes back.
    native.virtio_net = true;
    native.netvsp = false;
    native.save_whole(&context).unwrap();
    let (kept, res) = said(&context, "set win netvsp on");
    assert_eq!(res, Ok(()));
    assert!(kept.contains("its card stays as it is"), "{kept}");
    let saved = load(&context, "win").unwrap();
    assert!(saved.netvsp && saved.virtio_net);
}

#[cfg(target_arch = "x86_64")]
#[test]
fn netvsp_off_notes_honestly_when_single_start_env_override_is_active() {
    if std::env::var("GUESTHOUSE_VMM_NET_CARD").as_deref() != Ok("netvsp") {
        let test = std::thread::current();
        let run = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", test.name().unwrap()])
            .env("GUESTHOUSE_VMM_NET_CARD", "netvsp")
            .output()
            .unwrap();
        let output = String::from_utf8_lossy(&run.stdout);
        assert!(run.status.success() && output.contains("1 passed"), "{output}");
        return;
    }

    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    crate::testing::with_native_backend(&scratch, &context);

    let mut win = make(&context, "win", "Win", Kind::Windows);
    win.vmm_backend = VmmBackend::Native;
    win.disk_format = Some(DiskFormat::Raw);
    win.netvsp = true;
    win.save_whole(&context).unwrap();

    let (out, res) = said(&context, "set win netvsp off");
    assert_eq!(res, Ok(()));
    assert!(
        out.contains("This single start still uses Hyper-V NetVSP because GUESTHOUSE_VMM_NET_CARD=netvsp"),
        "{out}"
    );
}

#[cfg(target_arch = "x86_64")]
#[test]
fn plain_netvsp_setting_enables_hyper_v_card_and_rejects_incompatible_machines() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    crate::testing::with_native_backend(&scratch, &context);

    let mut plain = make(&context, "winplain", "Plain Windows", Kind::Plain);
    plain.vmm_backend = VmmBackend::Native;
    plain.save(&context).unwrap();

    // Turning netvsp on explains driver expectations and updates `show` and `virtio-net` note.
    let (out, res) = said(&context, "set winplain netvsp on");
    assert_eq!(res, Ok(()));
    assert!(
        out.contains("netvsp is now on.")
            && out.contains("Hyper-V network card and Hyper-V settings")
            && out.contains("Windows includes the driver"),
        "{out}"
    );
    assert!(load(&context, "winplain").unwrap().netvsp);

    let shown = said(&context, "show winplain").0;
    assert!(shown.contains("netvsp    on\n"), "{shown}");
    assert!(shown.contains("virtio-net off (QEMU setting; native uses Hyper-V NetVSP)\n"), "{shown}");

    let (virtio_out, virtio_res) = said(&context, "set winplain virtio-net on");
    assert_eq!(virtio_res, Ok(()));
    assert!(virtio_out.contains("Hyper-V NetVSP (netvsp is on)"), "{virtio_out}");

    // Turning netvsp back off restores virtio on native.
    let (off_out, off_res) = said(&context, "set winplain netvsp off");
    assert_eq!(off_res, Ok(()));
    assert!(off_out.contains("plain machine now uses virtio"), "{off_out}");
    assert!(!load(&context, "winplain").unwrap().netvsp);

    // Linux GPU plain machine refuses turning netvsp on, while still allowing turning it off.
    let mut gpu_linux = make(&context, "lgpu", "Linux GPU", Kind::Plain);
    gpu_linux.linux_gpu = true;
    gpu_linux.save(&context).unwrap();
    assert!(refused(&context, "set lgpu netvsp on").contains("Linux GPU"));
    gpu_linux.netvsp = true;
    gpu_linux.save(&context).unwrap();
    assert_eq!(said(&context, "set lgpu netvsp off").1, Ok(()));
    assert!(!load(&context, "lgpu").unwrap().netvsp);

    // Ubuntu, macOS, Android, and running machines refuse netvsp.
    make(&context, "ubu", "Ubuntu", Kind::Linux);
    assert!(refused(&context, "set ubu netvsp on").contains("Ubuntu machine's network is fixed"));

    let mut mac = make(&context, "mac", "Mac", Kind::Plain);
    mac.opencore = "/d/opencore.qcow2".into();
    mac.save(&context).unwrap();
    assert!(refused(&context, "set mac netvsp on").contains("macOS or Android"));

    let mut droid = make(&context, "droid", "Droid", Kind::Plain);
    droid.android_data = "/d/data.qcow2".into();
    droid.save(&context).unwrap();
    assert!(refused(&context, "set droid netvsp on").contains("macOS or Android"));

    running(&context, &plain, 56);
    assert_eq!(refused(&context, "set winplain netvsp on"), "The VM must be off to change this.");
}

/// The install goes by the saved card, and would take the machine for one that installs through QEMU.
#[test]
fn a_direct_windows_install_keeps_its_network_card_whatever_the_environment_says() {
    crate::testing::whatever_the_backend_override(|_| {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let win = make(&context, "win", "Win", Kind::Windows);
        let native = VmmBackend::Native;
        Machine { vmm_backend: native, installing: true, netvsp: true, ..win }.save(&context).unwrap();
        assert!(refused(&context, "set win netvsp off").contains("direct Windows install finishes"));
        assert!(load(&context, "win").unwrap().netvsp);
    });
}

#[test]
fn settings_go_by_the_saved_backend_whatever_the_environment_says() {
    crate::testing::whatever_the_backend_override(|_| {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let on_qemu = make(&context, "old", "Old", Kind::Plain);
        let native = Machine { vmm_backend: VmmBackend::Native, ..make(&context, "new", "New", Kind::Plain) };
        native.save(&context).unwrap();
        assert!(refused(&context, "set old sound off").contains("plain machines on the native backend"));
        assert_eq!(said(&context, "set new sound off").1, Ok(()));
        assert!(refused(&context, "set new passt on").contains("own network helper"));
        assert!(!said(&context, "show old").0.contains("native uses"));
        assert!(said(&context, "show new").0.contains("native uses"));
        let most = |machine: &Machine| crate::limits::cores_range(&context, machine).1;
        assert!(most(&native) <= crate::native_limits::MAX_VCPUS && most(&on_qemu) >= most(&native));
    });
}
