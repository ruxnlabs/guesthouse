// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
use super::*;

fn launch() -> Launch {
    Launch {
        kind: WINDOWS.into(),
        scale: DEFAULT_SCALE,
        keyboard: None,
        sound: false,
        sound_on: true,
        tso: false,
        large_mtu: false,
        memory_give_back: false,
        nested: false,
        host_swap_mb: 0,
        guesthouse_bus: false,
        bus_services: BusServices::default(),
        bus_fs_bin: None,
        kosm_rom: Some("/s/Run/win/kosmfb.rom".into()),
        hostmem_mb: 0,
        cores: 4,
        memory_mb: 6144,
        disk: "/m/win/disk.img".into(),
        disk_flush: DiskFlush::Fsync,
        system_disk_virtio: false,
        firmware_code: "/f/edk2-aarch64-code.fd".into(),
        firmware_vars: "/m/win/edk2-arm-vars.fd".into(),
        stick: None,
        manual_linux: false,
        disk_first: false,
        installer: None,
        disc: None,
        answer_disc: None,
        installer_boot: None,
        modes: vec!["1024x768@60".into()],
        frame_name: "guesthouse.win".into(),
        run_dir: "/s/Run/win".into(),
        control_socket: "/s/Run/win/vmm.sock".into(),
        clipboard_socket: "/s/Run/win/clipboard.sock".into(),
        guest_agent_socket: "/s/Run/win/agent.sock".into(),
        app_windows_socket: None,
        host_socket: "/s/Run/win/host.sock".into(),
        host_control: "/s/Run/win/control.sock".into(),
        shared_folder: None,
        extra_disks: vec![],
        network: crate::network::NetworkSettings::default(),
        tpm_state: None,
        tpm_socket: None,
        secure_boot: false,
        vmm: crate::vmm::VmmPreference::Auto,
        hdr: None,
    }
}

#[test]
fn the_graphics_process_gets_its_sockets_frame_name_and_modes() {
    let mut launch = launch();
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
    assert!(
        !host_args(&launch).iter().any(|arg| arg == "--window" || arg == "--kosm-only" || arg == "--hdr")
    );
    launch.hdr = Some(true);
    assert!(host_args(&launch).ends_with(&["--hdr".into(), "on".into()]));
    launch.hdr = Some(false);
    assert!(host_args(&launch).ends_with(&["--hdr".into(), "off".into()]));
}

#[test]
fn the_graphics_sockets_count_for_length() {
    let mut long = launch();
    long.host_control = PathBuf::from("/x".repeat(60));
    assert!(long.problem().unwrap().contains("too long"));
}

#[test]
fn modes_at_refresh_updates_rate_and_clamps_bounds() {
    let base = vec!["1280x800@60".into(), "1920x1080@120".into(), "plain".into()];
    assert_eq!(modes_at_refresh(&base, 240), vec!["1280x800@240", "1920x1080@240", "plain"]);
    assert_eq!(modes_at_refresh(&base, 0), vec!["1280x800@60", "1920x1080@60", "plain"]);
    assert_eq!(modes_at_refresh(&base, 500), vec!["1280x800@240", "1920x1080@240", "plain"]);
}

#[test]
fn long_socket_paths_and_missing_files_are_reported_before_starting() {
    let mut long = launch();
    long.control_socket = PathBuf::from("/x".repeat(60));
    assert!(long.problem().unwrap().contains("too long"));
    // The files in the fixture do not exist.
    assert!(launch().problem().unwrap().contains("is not there"));
}

#[test]
fn share_env_sets_access_and_quarantine_flags() {
    let share = SharedFolder {
        path: PathBuf::from("/Users/alex/Shared Files"),
        read_only: true,
        quarantine: true,
        way: ShareWay::WebDav {
            program: "/bin/share".into(),
            key: "k1".into(),
            socket: true,
            folders: vec![],
        },
    };
    let env = share_env(&share, "k1", Path::new("/s/Run/win"));
    assert!(env.contains(&("SHARE_ACCESS", "read-only-quarantine".into())));
}

#[test]
fn long_native_helper_and_vmm_sockets_in_run_dir_are_validated_against_max_socket_path() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let disk = dir.path().join("disk.img");
    let code = dir.path().join("code.fd");
    let vars = dir.path().join("vars.fd");
    std::fs::write(&disk, b"").unwrap();
    std::fs::write(&code, b"").unwrap();
    std::fs::write(&vars, b"").unwrap();

    // Build a run_dir where shorter sockets (`control.sock` = 12 B, `clip.sock` = 9 B) fit within
    // MAX_SOCKET_PATH (103), while `audio-sup.sock` (14 B) overflows by 1 byte (89 + 1 + 14 = 104).
    let run_89 = PathBuf::from(format!("/{}", "a".repeat(88)));
    assert_eq!(run_89.as_os_str().len(), 89);
    let make_for_run_dir = |run_dir: &Path| Launch {
        disk: disk.clone(),
        firmware_code: code.clone(),
        firmware_vars: vars.clone(),
        run_dir: run_dir.to_path_buf(),
        control_socket: run_dir.join(crate::vmm::NATIVE_CONTROL_SOCKET),
        clipboard_socket: run_dir.join("clip.sock"),
        guest_agent_socket: run_dir.join("agent.sock"),
        host_socket: run_dir.join("host.sock"),
        host_control: run_dir.join("control.sock"),
        ..launch()
    };

    let problem = make_for_run_dir(&run_89).problem().expect("audio-sup.sock (104 B) must fail validation");
    assert!(problem.contains("audio-sup.sock"), "{problem}");
    assert!(problem.contains("too long"), "{problem}");

    // 88 + 1 + 14 = 103 == MAX_SOCKET_PATH fits cleanly for every native socket name.
    let run_88 = PathBuf::from(format!("/{}", "a".repeat(87)));
    assert_eq!(run_88.as_os_str().len(), 88);
    assert_eq!(make_for_run_dir(&run_88).problem(), None);

    // Symlinked parent expansion (`/tmp` -> `/private/tmp`, +8 bytes) must be caught by launch
    // validation before `agent-broker` canonicalizes and rejects it.
    let tmp_run = PathBuf::from(format!("/tmp/{}", "a".repeat(83)));
    assert_eq!(tmp_run.join("agent-v2g.sock").as_os_str().len(), 103);
    let tmp_problem =
        make_for_run_dir(&tmp_run).problem().expect("canonicalized /private/tmp socket > 103 B must fail");
    assert!(tmp_problem.contains("too long"), "{tmp_problem}");

    // Every required native socket name is present in the validated list.
    for required in [
        "audio-sup.sock",
        "dns-watch.sock",
        "fsd-sup.sock",
        "net-sup.sock",
        "net-ctl.sock",
        "usb-sup.sock",
        "camera.sock",
        "vmm.sock",
        "mic.sock",
        "vdec.sock",
        "share.sock",
        "agent-v2g.sock",
        "agent-v2.sock",
    ] {
        assert!(
            validate::NATIVE_RUN_SOCKETS.contains(&required),
            "missing {required} from NATIVE_RUN_SOCKETS"
        );
    }
}

#[path = "kosm_tests.rs"]
mod kosm_tests;

#[test]
fn bus_services_override_defaults_to_input_stream_and_parses_wave2_services() {
    assert_eq!(
        bus_services(None),
        BusServices { input: true, stream: true, fs: false, net: false, audio: false }
    );
    assert_eq!(
        bus_services(Some("")),
        BusServices { input: true, stream: true, fs: false, net: false, audio: false }
    );
    assert_eq!(
        bus_services(Some("input+stream+fs+net+audio")),
        BusServices { input: true, stream: true, fs: true, net: true, audio: true }
    );
    assert_eq!(
        bus_services(Some("fs:net|audio")),
        BusServices { input: false, stream: false, fs: true, net: true, audio: true }
    );
    assert_eq!(
        bus_services(Some("unknown")),
        BusServices { input: true, stream: true, fs: false, net: false, audio: false }
    );
}
