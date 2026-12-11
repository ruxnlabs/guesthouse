// SPDX-License-Identifier: GPL-2.0-or-later
use super::*;

fn launch() -> Launch {
    Launch {
        kind: "windows".into(),
        scale: DEFAULT_SCALE,
        keyboard: None,
        sound: false,
        sound_on: true,
        tso: false,
        guest_graphics: None,
        memory_give_back: false,
        graphics_device: None,
        kosm_device: false,
        kosm_rom: None,
        cores: 4,
        memory_mb: 6144,
        disk: "/m/win/win.img".into(),
        firmware_code: "/m/win/code.fd".into(),
        firmware_vars: "/m/win/vars.fd".into(),
        stick: None,
        installer: None,
        answer_disc: None,
        installer_boot: None,
        option_rom: Some("/m/win/pvgfb.rom".into()),
        modes: vec!["1024x768@60".into()],
        frame_name: "guesthouse.win".into(),
        run_dir: "/s/Run/win".into(),
        control_socket: "/s/Run/win/qmp.sock".into(),
        input_socket: "/s/Run/win/input.sock".into(),
        remote_socket: "/s/Run/win/remote.sock".into(),
        clipboard_socket: "/s/Run/win/clip.sock".into(),
        guest_agent_socket: "/s/Run/win/agent.sock".into(),
        graphics: Graphics::Qemu,
        host_socket: "/s/Run/win/host.sock".into(),
        host_control: "/s/Run/win/control.sock".into(),
        shared_folder: None,
        extra_disks: vec![],
        network: Default::default(),
        tpm_state: None,
        tpm_socket: None,
        secure_boot: false,
    }
}

fn guarded() -> Launch {
    Launch { graphics: Graphics::Guarded, ..launch() }
}

/// The clipboard and guest-agent ports, which a Windows or Linux machine gets after everything run.sh has.
const CLIPBOARD_PORT_ARGS: [&str; 14] = [
    "-device",
    "virtio-serial-pci,id=ports",
    "-chardev",
    "socket,id=clipboard,path=/s/Run/win/clip.sock,server=on,wait=off",
    "-device",
    "virtserialport,chardev=clipboard,name=com.ruxn.guesthouse.clipboard",
    "-chardev",
    "socket,id=guestagent,path=/s/Run/win/agent.sock,server=on,wait=off",
    "-device",
    "virtserialport,chardev=guestagent,name=com.ruxn.guesthouse.agent",
    "-chardev",
    "socket,id=vdec,path=/s/Run/win/vdec.sock,server=on,wait=off",
    "-device",
    "virtserialport,chardev=vdec,name=com.ruxn.guesthouse.vdec",
];

fn with_clipboard_port<T: ToString>(run_sh: &[T]) -> Vec<String> {
    let mut line: Vec<String> = run_sh.iter().map(ToString::to_string).collect();
    line.extend(CLIPBOARD_PORT_ARGS.map(String::from));
    line
}

/// What run.sh passes for `WIN_PVG=host WIN_RMHOST=guesthouse.win WIN_MODES=1024x768@60
/// WIN_ROM=/m/win/pvgfb.rom` with `-m 6144 -smp 4`: the same as the QEMU path from the
/// second `-M` to the input sockets, with the shared memory first and `pvg-fwd` last in
/// place of `apple-gfx-pci`, and the sockets made absolute.
fn expected_guarded_like_run_sh() -> Vec<String> {
    let mut want: Vec<String> = expected_like_run_sh().iter().map(|a| a.to_string()).collect();
    want.pop();
    want.push("pvg-fwd,id=pvg,socket=/s/Run/win/host.sock,romfile=/m/win/pvgfb.rom".into());
    let mut first: Vec<String> =
        ["-M", "virt,memory-backend=ram", "-object", "memory-backend-shm,id=ram,size=6144M"]
            .iter()
            .map(|a| a.to_string())
            .collect();
    first.extend(want);
    first
}

#[test]
fn the_guarded_qemu_line_matches_run_sh_argument_by_argument() {
    let got = qemu_args(&guarded());
    let want = with_clipboard_port(&expected_guarded_like_run_sh());
    for (index, (got, want)) in got.iter().zip(&want).enumerate() {
        assert_eq!(got, want, "argument {index}");
    }
    assert_eq!(got.len(), want.len());
    // Nothing of QEMU's own device is left, and no frame export on QEMU.
    assert!(!got.iter().any(|a| a.contains("apple-gfx") || a.contains("frame-export")));
}

#[test]
fn the_graphics_process_gets_its_sockets_frame_name_and_modes_as_run_sh_gives_them() {
    let mut launch = guarded();
    launch.modes = vec!["1024x768@60".into(), "640x480@60".into()];
    assert_eq!(
        host_args(&launch),
        [
            "--socket",
            "/s/Run/win/host.sock",
            "--control",
            "/s/Run/win/control.sock",
            "--frames",
            "guesthouse.win",
            "--modes",
            "1024x768@60,640x480@60"
        ]
    );
    assert!(!host_args(&launch).contains(&"--window".to_string()));
}

#[test]
fn without_an_option_rom_pvg_fwd_has_no_romfile_and_the_graphics_sockets_count_for_length() {
    let mut plain = guarded();
    plain.option_rom = None;
    let device = qemu_args(&plain).into_iter().find(|arg| arg.starts_with("pvg-fwd")).unwrap();
    assert_eq!(device, "pvg-fwd,id=pvg,socket=/s/Run/win/host.sock");
    let mut long = guarded();
    long.host_control = PathBuf::from("/x".repeat(60));
    assert!(long.problem().unwrap().contains("too long"));
    // On the QEMU path that socket is not used, so its length does not matter.
    long.graphics = Graphics::Qemu;
    assert!(long.problem().unwrap().contains("is not there"));
}

/// What run.sh passes for `WIN_PVG=qemu WIN_RAMFB=no WIN_RMHOST=guesthouse.win
/// WIN_MODES=1024x768@60 WIN_ROM=/m/win/pvgfb.rom` with `-m 6144 -smp 4`, read off its lines
/// in order, with its relative names (qmp.sock, serial.log, rmhost-qmp.sock) made absolute
/// as above. The trace options it adds for debugging (`-trace 'apple_gfx*' -D trace.log`)
/// are left out on purpose. The app's Windows machine has the clipboard's port after these.
fn expected_like_run_sh() -> Vec<&'static str> {
    vec![
        "-M",
        "virt",
        "-accel",
        "hvf",
        "-cpu",
        "host",
        "-m",
        "6144",
        "-smp",
        "4",
        "-drive",
        "if=pflash,format=raw,readonly=on,file=/m/win/code.fd",
        "-drive",
        "if=pflash,format=raw,file=/m/win/vars.fd",
        "-display",
        "none",
        "-qmp",
        "unix:/s/Run/win/qmp.sock,server,nowait",
        "-serial",
        "file:/s/Run/win/serial.log",
        "-netdev",
        "user,id=net,host-loopback=off",
        "-device",
        "virtio-net-pci,netdev=net,romfile=",
        "-rtc",
        "base=localtime",
        "-device",
        "qemu-xhci,id=xhci",
        "-device",
        "usb-kbd",
        "-device",
        "usb-tablet",
        "-device",
        "usb-mouse",
        "-audiodev",
        "none,id=silent",
        "-device",
        "ich9-intel-hda",
        "-device",
        "hda-output,audiodev=silent",
        "-drive",
        "if=none,id=hd,format=raw,file=/m/win/win.img,discard=unmap",
        "-device",
        "nvme,drive=hd,serial=win0,bootindex=1",
        "-qmp",
        "unix:/s/Run/win/input.sock,server,nowait",
        "-qmp",
        "unix:/s/Run/win/remote.sock,server,nowait",
        "-device",
        r#"{"driver":"apple-gfx-pci","id":"pvg","display-modes":["1024x768@60"],"romfile":"/m/win/pvgfb.rom","frame-export":"guesthouse.win"}"#,
    ]
}

#[test]
fn matches_run_sh_argument_by_argument() {
    let got = qemu_args(&launch());
    let want = with_clipboard_port(&expected_like_run_sh());
    for (index, (got, want)) in got.iter().zip(&want).enumerate() {
        assert_eq!(got, want, "argument {index}");
    }
    assert_eq!(got.len(), want.len());
}

/// A Linux machine's line is the Windows one with the clock in UTC and the scale file after
/// `-rtc`, on either path; both get the user-mode network, `virtio-net-pci`, the sound card and
/// the clipboard's port at the end.
#[test]
fn a_linux_machine_gets_a_network_its_scale_and_sound_and_nothing_else_changes() {
    for (graphics, windows) in
        [(Graphics::Qemu, qemu_args(&launch())), (Graphics::Guarded, qemu_args(&guarded()))]
    {
        let linux = Launch { graphics, kind: LINUX.into(), scale: 1, ..launch() };
        let got = qemu_args(&linux);
        let mut want = windows.clone();
        let rtc = want.iter().position(|arg| arg == "-rtc").unwrap();
        assert_eq!(want[rtc + 1], "base=localtime");
        want[rtc + 1] = "base=utc".into();
        let scale = ["-fw_cfg", "name=opt/com.ruxn.guesthouse/scale,string=1"];
        want.splice(rtc + 2..rtc + 2, scale.map(String::from));
        want.truncate(want.len() - 4);
        for (index, (got, want)) in got.iter().zip(&want).enumerate() {
            assert_eq!(got, want, "argument {index}");
        }
        assert_eq!(got.len(), want.len());
    }
}

/// The port comes after every device a Windows machine had before it, on either path, so
/// that each keeps its slot; a machine of a kind the app did not make gets none, and its
/// socket's length is then not a reason it cannot start.
#[test]
fn a_windows_machine_gets_the_clipboard_port_last_and_other_kinds_none() {
    for windows in [launch(), guarded()] {
        let args = qemu_args(&windows);
        assert!(args.ends_with(&CLIPBOARD_PORT_ARGS.map(String::from)), "{args:?}");
        let graphics = args.iter().position(|arg| arg.contains("apple-gfx") || arg.starts_with("pvg-fwd"));
        assert_eq!(graphics, Some(args.len() - CLIPBOARD_PORT_ARGS.len() - 1));
        let other = Launch { kind: "other".into(), ..windows.clone() };
        assert!(
            !qemu_args(&other).iter().any(|arg| arg.contains("virtio-serial") || arg.contains("clipboard"))
        );
        let linux = Launch { kind: LINUX.into(), ..windows.clone() };
        assert!(
            !qemu_args(&linux).iter().any(|arg| arg.contains("com.ruxn.guesthouse.vdec")),
            "Linux guests do not get the Windows vdec port"
        );
    }
    let long_socket = PathBuf::from("/x".repeat(60));
    let windows = Launch { clipboard_socket: long_socket.clone(), ..launch() };
    assert!(windows.problem().unwrap().contains("too long"));
    let other = Launch { kind: "other".into(), clipboard_socket: long_socket, ..launch() };
    assert!(other.problem().unwrap().contains("is not there"));
}

#[test]
fn a_linux_machine_is_told_the_mac_s_keyboard_after_its_scale_and_other_kinds_are_not() {
    let linux = Launch { kind: LINUX.into(), keyboard: Some("ch fr".into()), ..guarded() };
    let args = qemu_args(&linux);
    let scale = args.iter().position(|arg| arg.contains("guesthouse/scale")).unwrap();
    assert_eq!(args[scale + 1], "-fw_cfg");
    assert_eq!(args[scale + 2], "name=opt/com.ruxn.guesthouse/keyboard,string=ch fr");
    let windows = Launch { keyboard: Some("de".into()), ..guarded() };
    assert!(!qemu_args(&windows).iter().any(|arg| arg.contains("keyboard")));
}

#[test]
fn sound_plays_on_the_mac_only_through_a_qemu_that_can_for_both_windows_and_linux() {
    let after = |args: &[String], option: &str| {
        args.iter().position(|arg| arg == option).map(|at| args[at + 1].clone())
    };
    for kind in ["windows", LINUX] {
        let silent = qemu_args(&Launch { kind: kind.into(), ..guarded() });
        assert_eq!(after(&silent, "-audiodev").as_deref(), Some("none,id=silent"), "{kind}");
        assert!(silent.contains(&"hda-output,audiodev=silent".to_string()), "{kind}");
        let playing = qemu_args(&Launch { kind: kind.into(), sound: true, ..guarded() });
        assert_eq!(after(&playing, "-audiodev").as_deref(), Some("coreaudio,id=sound"), "{kind}");
        assert!(playing.contains(&"hda-output,audiodev=sound".to_string()), "{kind}");
        // No input on the card: nothing of the machine's asks for the microphone.
        assert!(!playing.iter().any(|arg| arg.contains("hda-duplex") || arg.contains("hda-micro")), "{kind}");
    }
}

#[test]
fn a_sharp_linux_machine_is_told_2_and_other_kinds_are_told_nothing() {
    let linux = Launch { kind: LINUX.into(), ..guarded() };
    assert!(qemu_args(&linux).contains(&"name=opt/com.ruxn.guesthouse/scale,string=2".to_string()));
    for kind in ["windows", "Linux", "other"] {
        let other = Launch { kind: kind.into(), scale: 1, ..guarded() };
        let args = qemu_args(&other);
        assert!(!args.iter().any(|arg| arg == "-fw_cfg"), "{kind}");
        assert!(args.windows(2).any(|pair| pair == ["-netdev", NETWORK]), "{kind}");
        assert!(args.windows(2).any(|pair| pair == ["-device", NETWORK_DEVICE]), "{kind}");
    }
}

/// A Linux machine that asks runs every processor in x86's ordering and is told so after its
/// keyboard; without the key, and for any other kind, the line is as before.
#[test]
fn a_linux_machine_that_asks_for_x86_ordering_gets_it_and_is_told_and_no_other_machine_is() {
    let linux = Launch { kind: LINUX.into(), keyboard: Some("de".into()), ..guarded() };
    let plain = qemu_args(&linux);
    let ordered = qemu_args(&Launch { tso: true, ..linux.clone() });
    let accel = |args: &[String]| args.windows(2).find(|pair| pair[0] == "-accel").unwrap()[1].clone();
    assert_eq!(accel(&plain), "hvf");
    assert_eq!(accel(&ordered), "hvf,tso=on");
    assert!(!plain.iter().any(|arg| arg.contains("tso")));
    let keyboard = ordered.iter().position(|arg| arg.contains("guesthouse/keyboard")).unwrap();
    assert_eq!(ordered[keyboard + 1..keyboard + 3], ["-fw_cfg", "name=opt/com.ruxn.guesthouse/tso,string=1"]);
    // Nothing else moves.
    let mut want = plain.clone();
    let hvf = want.iter().position(|arg| arg == "hvf").unwrap();
    want[hvf] = "hvf,tso=on".into();
    want.splice(
        keyboard + 1..keyboard + 1,
        ["-fw_cfg", "name=opt/com.ruxn.guesthouse/tso,string=1"].map(String::from),
    );
    assert_eq!(ordered, want);
    for kind in ["windows", "Linux", "other"] {
        let other = qemu_args(&Launch { kind: kind.into(), tso: true, ..guarded() });
        assert!(!other.iter().any(|arg| arg.contains("tso")), "{kind}");
    }
}

/// A Linux machine that names its way to the GPU is told it last of its firmware files, and
/// nothing else moves; without one, or for any other kind, the line is as before. A value the
/// guest does not take is never passed, and stops the start.
#[test]
fn a_linux_machine_is_told_its_way_to_the_gpu_last_and_a_wrong_one_is_refused() {
    let linux = Launch { kind: LINUX.into(), tso: true, ..guarded() };
    let plain = qemu_args(&linux);
    assert!(!plain.iter().any(|arg| arg.contains("guesthouse/graphics")));
    for way in ["pvg", "kosm"] {
        let told = Launch { guest_graphics: Some(way.into()), ..linux.clone() };
        assert!(!told.problem().is_some_and(|problem| problem.contains("GPU")), "{way}");
        let got = qemu_args(&told);
        let mut want = plain.clone();
        let tso = want.iter().position(|arg| arg.contains("guesthouse/tso")).unwrap();
        let file = format!("name=opt/com.ruxn.guesthouse/graphics,string={way}");
        want.splice(tso + 1..tso + 1, ["-fw_cfg".to_string(), file]);
        assert_eq!(got, want, "{way}");
    }
    for wrong in ["", "Kosm", "zink", "kosm,file=/etc/passwd"] {
        let told = Launch { guest_graphics: Some(wrong.into()), ..linux.clone() };
        assert!(told.problem().unwrap().contains("pvg or kosm"), "{wrong:?}");
        assert_eq!(qemu_args(&told), plain, "{wrong:?}");
    }
    for kind in ["windows", "Linux", "other"] {
        let other = Launch { kind: kind.into(), guest_graphics: Some("kosm".into()), ..guarded() };
        assert!(!qemu_args(&other).iter().any(|arg| arg.contains("graphics,string")), "{kind}");
    }
}

#[test]
fn modes_at_refresh_updates_rate_and_clamps_bounds() {
    let base = vec!["1280x800@60".into(), "1920x1080@120".into(), "plain".into()];
    assert_eq!(modes_at_refresh(&base, 240), vec!["1280x800@240", "1920x1080@240", "plain"]);
    assert_eq!(modes_at_refresh(&base, 0), vec!["1280x800@60", "1920x1080@60", "plain"]);
    assert_eq!(modes_at_refresh(&base, 500), vec!["1280x800@240", "1920x1080@240", "plain"]);
}

#[test]
fn a_stick_comes_after_the_disk_and_before_the_input_socket() {
    let mut with_stick = launch();
    with_stick.stick = Some("/m/win/stick.img".into());
    let got = qemu_args(&with_stick);
    let mut want = expected_like_run_sh();
    let at = want.iter().position(|arg| arg.starts_with("unix:/s/Run/win/input")).unwrap() - 1;
    want.splice(
        at..at,
        [
            "-drive",
            "if=none,id=stick,format=raw,file=/m/win/stick.img",
            "-device",
            "usb-storage,drive=stick,removable=on",
        ],
    );
    assert_eq!(got, with_clipboard_port(&want));
}

/// Every path in one of QEMU's `key=value,...` options has its commas doubled, so that a
/// file's name stays one value. The serial file's path is QEMU's as written.
#[test]
fn a_comma_in_a_path_stays_part_of_the_path() {
    let folder = PathBuf::from("/m/a,b");
    let at = |name: &str| folder.join(name);
    let mut launch = Launch {
        kind: LINUX.into(),
        keyboard: Some("ch,fr".into()),
        disk: at("win.img"),
        firmware_code: at("code.fd"),
        firmware_vars: at("vars.fd"),
        stick: Some(at("stick.img")),
        installer: Some(at("Windows 11, ARM.iso")),
        answer_disc: Some(at("answers.iso")),
        option_rom: Some(at("pvgfb.rom")),
        run_dir: at("run"),
        control_socket: at("qmp.sock"),
        input_socket: at("input.sock"),
        remote_socket: at("remote.sock"),
        clipboard_socket: at("clip.sock"),
        guest_agent_socket: at("agent.sock"),
        host_socket: at("host.sock"),
        ..guarded()
    };
    let args = qemu_args(&launch);
    let doubled = "/m/a,,b";
    for (option, start) in [
        ("-drive", "if=pflash,format=raw,readonly=on,file="),
        ("-drive", "if=pflash,format=raw,file="),
        ("-drive", "if=none,id=hd,format=raw,file="),
        ("-drive", "if=none,id=answers,format=raw,media=cdrom,readonly=on,file="),
        ("-drive", "if=none,id=stick,format=raw,file="),
        ("-qmp", "unix:"),
        ("-chardev", "socket,id=clipboard,path="),
        ("-device", "pvg-fwd,id=pvg,socket="),
    ] {
        let found = args.windows(2).filter(|pair| pair[0] == option && pair[1].starts_with(start));
        for pair in found {
            assert!(pair[1].starts_with(&format!("{start}{doubled}/")), "{pair:?}");
        }
    }
    let cd = "if=none,id=cd,format=raw,media=cdrom,readonly=on,file=/m/a,,b/Windows 11,, ARM.iso";
    assert!(args.iter().any(|arg| arg == cd), "{args:?}");
    assert!(args.iter().any(|arg| arg.ends_with(",romfile=/m/a,,b/pvgfb.rom")), "{args:?}");
    assert!(args.iter().any(|arg| arg == "name=opt/com.ruxn.guesthouse/keyboard,string=ch,,fr"), "{args:?}");
    assert!(args.iter().any(|arg| arg == "file:/m/a,b/run/serial.log"), "{args:?}");
    // With QEMU's own device the ROM goes in JSON, which takes a comma as it is.
    launch.graphics = Graphics::Qemu;
    let device = qemu_args(&launch).into_iter().find(|arg| arg.contains("apple-gfx-pci")).unwrap_or_default();
    assert!(device.contains(r#""romfile":"/m/a,b/pvgfb.rom""#), "{device}");
}

/// run.sh's WIN_ISO then WIN_STICK, after the disk: the installer boots first, and the answers
/// are a disc of their own.
#[test]
fn an_installer_and_its_answers_come_after_the_disk_and_before_the_stick() {
    let mut installing = launch();
    installing.installer = Some("/m/win/Win11.iso".into());
    installing.answer_disc = Some("/m/win/answers.iso".into());
    installing.stick = Some("/m/win/stick.img".into());
    let got = qemu_args(&installing);
    let mut want: Vec<String> = expected_like_run_sh().iter().map(|a| a.to_string()).collect();
    let at = want.iter().position(|arg| arg.starts_with("unix:/s/Run/win/input")).unwrap() - 1;
    let extra = [
        "-drive",
        "if=none,id=cd,format=raw,media=cdrom,readonly=on,file=/m/win/Win11.iso",
        "-device",
        "usb-storage,drive=cd,bootindex=0",
        "-drive",
        "if=none,id=answers,format=raw,media=cdrom,readonly=on,file=/m/win/answers.iso",
        "-device",
        "usb-storage,drive=answers",
        "-drive",
        "if=none,id=stick,format=raw,file=/m/win/stick.img",
        "-device",
        "usb-storage,drive=stick,removable=on",
    ];
    want.splice(at..at, extra.iter().map(|a| a.to_string()));
    let mut want = with_clipboard_port(&want);
    // The installed machine drops this whole tail without changing the slots of its GPU or ports.
    want.extend(
        [
            "-drive",
            "if=none,id=cd-sata,format=raw,media=cdrom,readonly=on,file=/m/win/Win11.iso",
            "-device",
            "ich9-ahci,id=sata",
            "-device",
            "ide-cd,drive=cd-sata,bus=sata.0",
        ]
        .map(String::from),
    );
    assert_eq!(got, want);
}

/// Ubuntu's installer: its disc and answers as Windows', then its kernel, initrd and kernel
/// line for the firmware, and nothing else changed.
#[test]
fn an_installer_kernel_comes_right_after_the_installer_disc() {
    let mut installing = launch();
    installing.kind = LINUX.into();
    installing.installer = Some("/m/u/ubuntu.iso".into());
    installing.answer_disc = Some("/m/u/answers.iso".into());
    installing.installer_boot = Some(InstallerBoot {
        kernel: "/m/u/installer-boot/casper/vmlinuz".into(),
        initrd: "/m/u/installer-boot/casper/initrd".into(),
        command_line: "autoinstall ds=nocloud ---".into(),
    });
    let got = qemu_args(&installing);
    let mut without = installing.clone();
    without.installer_boot = None;
    let mut want = qemu_args(&without);
    // The answers tell cloud-init by the firmware that they are its seed.
    let answers = want.iter().position(|arg| arg == "usb-storage,drive=answers").unwrap();
    assert_eq!(want[answers + 1..answers + 3], ["-smbios", NOCLOUD_SMBIOS]);
    let at = want.iter().position(|arg| arg == "usb-storage,drive=cd,bootindex=0").unwrap() + 1;
    let extra = [
        "-kernel",
        "/m/u/installer-boot/casper/vmlinuz",
        "-initrd",
        "/m/u/installer-boot/casper/initrd",
        "-append",
        "autoinstall ds=nocloud ---",
    ];
    want.splice(at..at, extra.iter().map(|a| a.to_string()));
    assert_eq!(got, want);
    assert!(!qemu_args(&launch()).contains(&"-kernel".to_string()));
    // Ubuntu's installer reads its disc fast enough over USB: no second copy on SATA.
    assert!(!got.iter().any(|arg| arg.contains("cd-sata")));
    // Neither without the answers nor for Windows.
    let mut after = installing.clone();
    after.answer_disc = None;
    assert!(!qemu_args(&after).contains(&"-smbios".to_string()));
}

#[test]
fn no_option_rom_leaves_romfile_out_and_several_modes_are_listed_in_order() {
    let mut plain = launch();
    plain.option_rom = None;
    plain.modes = DEFAULT_MODES.iter().map(|mode| mode.to_string()).collect();
    let device = qemu_args(&plain).into_iter().find(|arg| arg.contains("apple-gfx-pci")).unwrap();
    assert_eq!(
        device,
        r#"{"driver":"apple-gfx-pci","id":"pvg","display-modes":["640x480@60","1024x768@60","1280x800@60","1920x1080@60"],"frame-export":"guesthouse.win"}"#
    );
    let parsed: serde_json::Value = serde_json::from_str(&device).unwrap();
    assert_eq!(parsed["display-modes"].as_array().unwrap().len(), 4);
}

#[test]
fn paths_with_quotes_or_spaces_stay_valid_json_and_one_argument() {
    let mut odd = launch();
    odd.option_rom = Some("/m/my \"rom\".rom".into());
    odd.disk = "/m/My Disk.img".into();
    let args = qemu_args(&odd);
    let device = args.iter().find(|arg| arg.contains("apple-gfx-pci")).unwrap();
    let device: serde_json::Value = serde_json::from_str(device).unwrap();
    assert_eq!(device["romfile"], "/m/my \"rom\".rom");
    assert!(args.contains(&"if=none,id=hd,format=raw,file=/m/My Disk.img,discard=unmap".to_string()));
}

#[test]
fn long_socket_paths_and_missing_files_are_reported_before_starting() {
    let mut long = launch();
    long.input_socket = PathBuf::from("/x".repeat(60));
    assert!(long.problem().unwrap().contains("too long"));
    // The files in the fixture do not exist.
    assert!(launch().problem().unwrap().contains("is not there"));
}

#[test]
fn windows_shared_folder_adds_guestfwd_keeps_loopback_off_and_passes_key_in_env() {
    let mut win = guarded();
    win.shared_folder = Some(SharedFolder {
        path: PathBuf::from("/Users/alex/Shared Files"),
        read_only: true,
        way: ShareWay::WebDav {
            program: PathBuf::from("/Applications/Guesthouse.app/Contents/Helpers/guesthouse-share"),
            key: "secretkey123".into(),
        },
    });
    let args = qemu_args(&win);
    let netdev = args.windows(2).find(|p| p[0] == "-netdev").unwrap()[1].clone();
    assert!(netdev.contains("host-loopback=off"), "{netdev}");
    assert!(netdev.contains("guestfwd=tcp:10.0.2.4:80-cmd:"), "{netdev}");
    assert!(!args.iter().any(|arg| arg.contains("secretkey123")));

    let env = qemu_env(&win);
    assert_eq!(
        env,
        vec![
            ("SHARE", "/Users/alex/Shared Files".to_string()),
            ("SHARE_KEY", "secretkey123".to_string()),
            ("SHARE_ACCESS", "read-only".to_string()),
        ]
    );
}

#[test]
fn linux_shared_folder_adds_fw_cfg_and_virtio_9p_device() {
    let mut linux = Launch { kind: LINUX.into(), ..guarded() };
    linux.shared_folder = Some(SharedFolder {
        path: PathBuf::from("/Users/alex/Work,Temp"),
        read_only: true,
        way: ShareWay::Virtio9p { mount_tag: SHARE_MOUNT_TAG.into() },
    });
    let args = qemu_args(&linux);
    assert!(args.contains(&format!("name={SHARE_FILE},string={SHARE_MOUNT_TAG}")));
    assert!(
        args.contains(
            &"local,id=share,path=/Users/alex/Work,,Temp,security_model=none,readonly=on".to_string()
        )
    );
    assert!(args.contains(&format!("virtio-9p-pci,fsdev=share,mount_tag={SHARE_MOUNT_TAG}")));
    assert!(qemu_env(&linux).is_empty());
}

#[test]
fn extra_disks_append_nvme_drives_after_existing_devices() {
    let mut vm = guarded();
    vm.extra_disks = vec![
        ExtraDiskLaunch { path: PathBuf::from("/Volumes/Fast,SSD/games.img"), read_only: false },
        ExtraDiskLaunch { path: PathBuf::from("/m/win/archive.img"), read_only: true },
    ];
    let args = qemu_args(&vm);
    let n = args.len();
    assert_eq!(
        &args[n - 8..],
        &[
            "-drive",
            "if=none,id=extra1,format=raw,file=/Volumes/Fast,,SSD/games.img,discard=unmap",
            "-device",
            "nvme,drive=extra1,serial=extra1",
            "-drive",
            "if=none,id=extra2,format=raw,file=/m/win/archive.img,discard=unmap,readonly=on",
            "-device",
            "nvme,drive=extra2,serial=extra2",
        ]
    );
}

#[test]
fn network_modes_forwards_and_custom_mac_build_expected_args() {
    use crate::network::{NetworkMode, NetworkSettings, PortForward, Protocol};

    let mut nat = guarded();
    nat.network = NetworkSettings {
        mode: NetworkMode::Nat,
        mac: Some("52:54:00:ab:cd:ef".into()),
        forwards: vec![
            PortForward { protocol: Protocol::Tcp, host: 2222, guest: 22 },
            PortForward { protocol: Protocol::Udp, host: 5000, guest: 5001 },
        ],
        bridge_interface: None,
    };
    let args = qemu_args(&nat);
    let netdev = args.windows(2).find(|p| p[0] == "-netdev").unwrap()[1].clone();
    assert!(netdev.contains("host-loopback=off"), "{netdev}");
    assert!(netdev.contains("hostfwd=tcp:127.0.0.1:2222-:22"), "{netdev}");
    assert!(netdev.contains("hostfwd=udp:127.0.0.1:5000-:5001"), "{netdev}");
    assert!(args.contains(&"virtio-net-pci,netdev=net,romfile=,mac=52:54:00:ab:cd:ef".to_string()));

    let mut bridged = guarded();
    bridged.network = NetworkSettings {
        mode: NetworkMode::Bridged,
        mac: Some("52:54:00:11:22:33".into()),
        forwards: vec![],
        bridge_interface: Some("en0".into()),
    };
    let b_args = qemu_args(&bridged);
    assert!(b_args.contains(&"vmnet-bridged,id=net,ifname=en0".to_string()));
    assert!(b_args.contains(&"virtio-net-pci,netdev=net,romfile=,mac=52:54:00:11:22:33".to_string()));

    let mut offline = guarded();
    offline.network = NetworkSettings { mode: NetworkMode::None, ..Default::default() };
    let o_args = qemu_args(&offline);
    assert!(o_args.windows(2).any(|p| p == ["-nic", "none"]));
    assert!(!o_args.contains(&"-netdev".to_string()));
    assert!(!o_args.iter().any(|a| a.contains("virtio-net-pci")));
}

#[test]
fn tpm_adds_emulator_chardev_and_tis_device_last() {
    let mut with_tpm = launch();
    with_tpm.tpm_socket = Some("/s/Run/win/tpm.sock".into());
    with_tpm.tpm_state = Some("/m/win/tpm".into());
    let args = qemu_args(&with_tpm);
    assert!(args.ends_with(&[
        "-chardev".to_owned(),
        "socket,id=tpm,path=/s/Run/win/tpm.sock".to_owned(),
        "-tpmdev".to_owned(),
        "emulator,id=tpm0,chardev=tpm".to_owned(),
        "-device".to_owned(),
        "tpm-tis-device,tpmdev=tpm0".to_owned(),
    ]));
}

/// A Linux machine that asks for its memory to be given back gets the balloon after every other
/// device, so no device before it moves on the bus; without the key, and for any other kind, the
/// line is as before.
#[test]
fn a_linux_machine_that_gives_memory_back_gets_the_balloon_last_and_nothing_moves() {
    let linux = Launch {
        kind: LINUX.into(),
        tso: true,
        guest_graphics: Some("kosm".into()),
        tpm_socket: Some("/s/Run/win/tpm.sock".into()),
        extra_disks: vec![ExtraDiskLaunch { path: "/m/win/extra.img".into(), read_only: false }],
        ..guarded()
    };
    let plain = qemu_args(&linux);
    assert!(!plain.iter().any(|arg| arg.contains("balloon")));
    let given = qemu_args(&Launch { memory_give_back: true, ..linux.clone() });
    let mut want = plain.clone();
    want.extend(["-device", BALLOON_DEVICE].map(String::from));
    assert_eq!(given, want);
    assert_eq!(BALLOON_DEVICE, "virtio-balloon-pci,id=balloon,free-page-reporting=on,deflate-on-oom=on");
    for kind in ["windows", "Linux", "other"] {
        let other = Launch { kind: kind.into(), memory_give_back: true, ..guarded() };
        assert!(!qemu_args(&other).iter().any(|arg| arg.contains("balloon")), "{kind}");
    }
}

/// A machine without `graphics_device`, or with `pvg`, starts with the same QEMU and helper
/// arguments as before the key was there.
#[test]
fn a_machine_without_a_graphics_device_or_with_pvg_starts_as_before() {
    let want = with_clipboard_port(&expected_guarded_like_run_sh());
    let pvg = Launch { graphics_device: Some("pvg".into()), ..guarded() };
    for launch in [guarded(), pvg] {
        assert_eq!(qemu_args(&launch), want);
        assert_eq!(host_args(&launch), host_args(&guarded()));
        assert_eq!(host_args(&launch).len(), 8);
        assert!(!host_args(&launch).contains(&KOSM_ONLY_ARG.to_string()));
    }
    let linux = Launch { kind: LINUX.into(), guest_graphics: Some("kosm".into()), ..guarded() };
    let pvg = Launch { graphics_device: Some("pvg".into()), ..linux.clone() };
    assert_eq!(qemu_args(&pvg), qemu_args(&linux));
    assert!(pvg.problem().unwrap().contains("is not there"));
}

/// A device of Kosmodrom's alone is `pvg-fwd` with `kosm-only=on` and no option ROM, and the
/// helper is told `--kosm-only` last; nothing else moves. A machine that names no way to the GPU
/// is told `kosm`.
#[test]
fn a_kosm_device_says_kosm_only_has_no_rom_and_the_helper_is_told_last() {
    let linux = Launch { kind: LINUX.into(), guest_graphics: Some("kosm".into()), ..guarded() };
    let kosm = Launch { graphics_device: Some("kosm".into()), kosm_device: true, ..linux.clone() };
    assert!(kosm.problem().unwrap().contains("is not there"));
    let want: Vec<String> = qemu_args(&linux)
        .into_iter()
        .map(|arg| {
            if arg.starts_with("pvg-fwd") {
                "pvg-fwd,id=pvg,socket=/s/Run/win/host.sock,kosm-only=on".into()
            } else {
                arg
            }
        })
        .collect();
    assert_eq!(qemu_args(&kosm), want);
    assert!(!qemu_args(&kosm).iter().any(|arg| arg.contains("romfile=/m")));
    let mut host = host_args(&linux);
    host.push("--kosm-only".into());
    assert_eq!(host_args(&kosm), host);
    let unnamed = Launch { guest_graphics: None, ..kosm.clone() };
    assert_eq!(qemu_args(&unnamed), qemu_args(&kosm));
    // Its own ROM, where there is one, and never the one that drives Apple's device.
    let with_rom = Launch { kosm_rom: Some("/m/kosmfb.rom".into()), ..kosm.clone() };
    let device = "pvg-fwd,id=pvg,socket=/s/Run/win/host.sock,kosm-only=on,romfile=/m/kosmfb.rom";
    assert!(qemu_args(&with_rom).contains(&device.to_string()));
}

/// Guarded Windows and Linux accept Kosmodrom. Other modes and conflicting choices are refused.
#[test]
fn a_kosm_device_elsewhere_or_a_wrong_value_is_refused() {
    let kosm = |launch: Launch| Launch { graphics_device: Some("kosm".into()), ..launch };
    let refused = |launch: Launch| launch.graphics_device_problem().unwrap();
    assert!(kosm(guarded()).graphics_device_problem().is_none());
    assert!(refused(kosm(Launch { kind: "other".into(), ..guarded() })).contains("Windows or Linux"));
    assert!(refused(kosm(Launch { kind: LINUX.into(), ..launch() })).contains("guarded graphics"));
    let pvg =
        Launch { kind: LINUX.into(), guest_graphics: Some("pvg".into()), kosm_device: true, ..guarded() };
    assert!(refused(kosm(pvg)).contains("no way to the GPU through pvg"));
    for wrong in ["", "Kosm", "apple", "kosm,romfile=/x"] {
        let linux = Launch { kind: LINUX.into(), graphics_device: Some(wrong.into()), ..guarded() };
        assert!(refused(linux).contains("pvg or kosm"), "{wrong:?}");
    }
}
