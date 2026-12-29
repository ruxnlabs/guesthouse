// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
use super::*;
use crate::launch::{BusServices, DiskFlush};
use crate::network::{NetworkMode, NetworkSettings};
use crate::vmm::{VmmPreference, native::command_args_with_helpers};
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;

fn write_executable_script(path: &Path, body: &str) {
    fs::write(path, body).unwrap();
    let mut perms = fs::metadata(path).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(path, perms).unwrap();
}

fn offline_launch(kind: &str, run_dir: &Path) -> Launch {
    Launch {
        kind: kind.to_owned(),
        scale: launch::DEFAULT_SCALE,
        keyboard: None,
        sound: false,
        sound_on: false,
        tso: false,
        nested: false,
        large_mtu: false,
        memory_give_back: false,
        host_swap_mb: 0,
        guesthouse_bus: true,
        bus_services: BusServices::default(),
        bus_fs_bin: None,
        kosm_rom: None,
        hostmem_mb: 0,
        cores: 2,
        memory_mb: 2048,
        disk: run_dir.join("disk.raw"),
        disk_flush: DiskFlush::Fsync,
        system_disk_virtio: kind == launch::LINUX,
        firmware_code: run_dir.join("code.fd"),
        firmware_vars: run_dir.join("vars.fd"),
        stick: None,
        manual_linux: false,
        installer: None,
        disk_first: true,
        disc: None,
        answer_disc: None,
        installer_boot: None,
        modes: vec!["1280x800@60".to_owned()],
        frame_name: "test.frame".to_owned(),
        run_dir: run_dir.to_path_buf(),
        control_socket: run_dir.join(crate::vmm::NATIVE_CONTROL_SOCKET),
        clipboard_socket: run_dir.join("clip.sock"),
        guest_agent_socket: run_dir.join("agent.sock"),
        app_windows_socket: None,
        host_socket: run_dir.join("host.sock"),
        host_control: run_dir.join("host-control.sock"),
        shared_folder: None,
        extra_disks: Vec::new(),
        network: NetworkSettings { mode: NetworkMode::None, ..Default::default() },
        tpm_state: None,
        tpm_socket: None,
        secure_boot: false,
        vmm: VmmPreference::Auto,
        hdr: None,
    }
}

/// Multi-subcommand Python stub supporting both `usb-helper` (`--sock`) and `agent-broker`
/// (`--client-socket`), atomically recording arguments and cleanly staying alive until `SIGTERM`.
const MULTI_HELPER_STUB: &str = concat!(
    "#!/usr/bin/python3\n",
    "import os, signal, socket, sys, time\n",
    "args = sys.argv[1:]\n",
    "subcmd = args[0]\n",
    "def record(directory, name):\n",
    "    tmp = os.path.join(directory, name + '.tmp')\n",
    "    with open(tmp, 'w') as f:\n",
    "        f.write('\\n'.join(args) + '\\n')\n",
    "    os.replace(tmp, os.path.join(directory, name))\n",
    "if subcmd == 'agent-broker':\n",
    "    client_sock = args[args.index('--client-socket') + 1]\n",
    "    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)\n",
    "    s.bind(client_sock)\n",
    "    s.listen(4)\n",
    "    record(os.path.dirname(client_sock), 'agent-broker.args')\n",
    "    def stop(*_):\n",
    "        s.close()\n",
    "        sys.exit(0)\n",
    "    signal.signal(signal.SIGTERM, stop)\n",
    "    while True:\n",
    "        time.sleep(0.05)\n",
    "sock_path = args[args.index('--sock') + 1]\n",
    "record(os.path.dirname(sock_path), subcmd + '.args')\n",
    "s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)\n",
    "s.bind(sock_path)\n",
    "s.listen(8)\n",
    "def stop(*_):\n",
    "    s.close()\n",
    "    sys.exit(0)\n",
    "signal.signal(signal.SIGTERM, stop)\n",
    "while True:\n",
    "    conn, _ = s.accept()\n",
    "    conn.close()\n",
);

fn wait_for_file(path: &Path) {
    let deadline = Instant::now() + Duration::from_secs(3);
    while !path.is_file() {
        assert!(Instant::now() < deadline, "timed out waiting for {}", path.display());
        thread::sleep(Duration::from_millis(15));
    }
}

#[test]
fn offline_linux_vm_skips_required_helpers_but_runs_optional_usb_helper() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let bin_dir = dir.path().join("bin");
    let run_dir = dir.path().join("run");
    fs::create_dir_all(&bin_dir).unwrap();
    fs::create_dir_all(&run_dir).unwrap();
    let vmm_bin = bin_dir.join("guesthouse-vmm");
    write_executable_script(&vmm_bin, "#!/bin/sh\nexit 0\n");

    let launch = offline_launch(launch::LINUX, &run_dir);
    assert!(!HelperPlan::from_launch(&launch).needs_any());

    // Missing helper binary must not fail closed for an offline/silent/no-share VM.
    preflight(&vmm_bin, &launch, true).unwrap();
    assert_eq!(optional_usb_helper_bin(&vmm_bin, true), None);
    let guard = BusHelperGuard::start(&vmm_bin, &launch, &run_dir, true).unwrap();
    assert_eq!(guard.sockets().fs, None);
    assert_eq!(guard.sockets().audio, None);
    assert_eq!(guard.sockets().net, None);
    assert_eq!(guard.sockets().usb, None);
    assert!(named(&run_dir).is_empty());
    drop(guard);

    // When guesthouse-bus-helper is present beside guesthouse-vmm, usb-helper and agent-broker start.
    let helper_bin = bin_dir.join(crate::tools::BUS_HELPER_BINARY);
    write_executable_script(&helper_bin, MULTI_HELPER_STUB);

    assert_eq!(optional_usb_helper_bin(&vmm_bin, true), Some(helper_bin));
    let guard = BusHelperGuard::start(&vmm_bin, &launch, &run_dir, true)
        .expect("offline muted VM must start usb-helper when helper binary exists");
    let sockets = guard.sockets();
    assert_eq!(sockets.fs, None);
    assert_eq!(sockets.audio, None);
    assert_eq!(sockets.net, None);
    let usb_sock = run_dir.join(USB_SUP_SOCK);
    assert_eq!(sockets.usb, Some(usb_sock.as_path()));

    let vmm_args = command_args_with_helpers(&launch, &run_dir, None, launch.bus_services, sockets);
    assert!(
        vmm_args.windows(2).any(|w| w == ["--usb-helper-sock", usb_sock.to_str().unwrap()]),
        "{vmm_args:?}"
    );
    assert!(vmm_args.windows(2).any(|w| w == ["--xhci", "1"]), "{vmm_args:?}");
    assert!(
        vmm_args.windows(2).any(|w| w == ["--camera-sock", run_dir.join("camera.sock").to_str().unwrap()]),
        "{vmm_args:?}"
    );

    let recorded = fs::read_to_string(run_dir.join("usb-helper.args")).unwrap();
    assert!(recorded.starts_with("usb-helper\n"), "{recorded}");

    let broker_args_file = run_dir.join("agent-broker.args");
    wait_for_file(&broker_args_file);
    let broker_log = fs::read_to_string(run_dir.join("agent-broker.log")).unwrap();
    assert!(broker_log.is_empty(), "agent-broker stub logged errors: {broker_log}");

    drop(guard);
    assert!(!usb_sock.exists(), "usb-sup.sock should be cleaned up on drop");
    assert!(!run_dir.join(USB_SUP_PID).exists(), "usb-helper.pid should be cleaned up on drop");
    assert!(!run_dir.join(AGENT_BROKER_PID).exists(), "agent-broker.pid should be cleaned up on drop");
    assert!(
        !run_dir.join(crate::guest_exec::AGENT_V2_SOCKET_NAME).exists(),
        "agent-v2.sock should be cleaned up on drop"
    );
}

#[test]
fn agent_broker_starts_for_offline_linux_and_windows_tracks_pid_and_cleans_up_on_drop() {
    for kind in [launch::LINUX, launch::WINDOWS] {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let bin_dir = dir.path().join("bin");
        let run_dir = dir.path().join("run");
        fs::create_dir_all(&bin_dir).unwrap();
        fs::create_dir_all(&run_dir).unwrap();
        let vmm_bin = bin_dir.join("guesthouse-vmm");
        write_executable_script(&vmm_bin, "#!/bin/sh\nexit 0\n");
        let helper_bin = bin_dir.join(crate::tools::BUS_HELPER_BINARY);
        write_executable_script(&helper_bin, MULTI_HELPER_STUB);

        let launch = offline_launch(kind, &run_dir);
        assert!(!HelperPlan::from_launch(&launch).needs_any(), "{kind}");

        let guard = BusHelperGuard::start(&vmm_bin, &launch, &run_dir, true)
            .unwrap_or_else(|e| panic!("{kind}: start failed: {e}"));

        let broker_pid_path = run_dir.join(AGENT_BROKER_PID);
        let broker_pid = process::read_file(&broker_pid_path)
            .unwrap_or_else(|| panic!("{kind}: missing agent-broker.pid"));
        assert!(named(&run_dir).iter().any(|p| p.pid == broker_pid.pid), "{kind}: named() missing broker");
        assert!(run_dir.join("agent-broker.log").is_file(), "{kind}: missing agent-broker.log");

        let broker_args_file = run_dir.join("agent-broker.args");
        wait_for_file(&broker_args_file);
        let got_args: Vec<String> =
            fs::read_to_string(&broker_args_file).unwrap().lines().map(str::to_owned).collect();
        let expected_args = vec![
            "agent-broker".to_owned(),
            "--guest-socket".to_owned(),
            run_dir.join(AGENT_GUEST_SOCK).display().to_string(),
            "--client-socket".to_owned(),
            run_dir.join(crate::guest_exec::AGENT_V2_SOCKET_NAME).display().to_string(),
            "--vmm-pid-file".to_owned(),
            run_dir.join(crate::vmm::NATIVE_PID_FILE).display().to_string(),
        ];
        assert_eq!(got_args, expected_args, "{kind}: unexpected agent-broker argv");
        assert!(process::is_running(&broker_pid), "{kind}: agent-broker should still be running");
        let client_sock = run_dir.join(crate::guest_exec::AGENT_V2_SOCKET_NAME);
        assert!(client_sock.exists(), "{kind}: stub should have created agent-v2.sock");
        let log_txt = fs::read_to_string(run_dir.join("agent-broker.log")).unwrap();
        assert!(log_txt.is_empty(), "{kind}: unexpected agent-broker.log output: {log_txt}");

        drop(guard);
        assert!(!process::is_running(&broker_pid), "{kind}: agent-broker must stop on drop");
        assert!(!broker_pid_path.exists(), "{kind}: agent-broker.pid must be removed on drop");
        assert!(!client_sock.exists(), "{kind}: agent-v2.sock must be removed on drop");
    }
}

#[test]
fn spawn_one_waits_for_listen_and_keeps_single_session_helper_alive() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let run_dir = dir.path().join("run");
    fs::create_dir_all(&run_dir).unwrap();

    let helper_bin = dir.path().join("single-session-helper");
    // Reproduces the bind()->listen() window (150 ms delay) AND single-session helper
    // semantics: an unauthenticated EOF probe must NOT terminate the helper, while a
    // real session sending HELLO completes and exits cleanly.
    let script = concat!(
        "#!/usr/bin/python3\n",
        "import socket, sys, time\n",
        "sock_path = sys.argv[2]\n",
        "s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)\n",
        "s.bind(sock_path)\n",
        "time.sleep(0.15)\n",
        "s.listen(8)\n",
        "while True:\n",
        "    conn, _ = s.accept()\n",
        "    data = conn.recv(64)\n",
        "    if not data:\n",
        "        conn.close()\n",
        "        continue\n",
        "    if data == b'HELLO':\n",
        "        conn.sendall(b'OK')\n",
        "        conn.close()\n",
        "        s.close()\n",
        "        sys.exit(0)\n",
        "    conn.close()\n",
    );
    write_executable_script(&helper_bin, script);

    let sock = run_dir.join("single.sock");
    let pid_file = run_dir.join("single.pid");
    let args = vec!["single-session".to_owned(), sock.display().to_string()];

    let started = Instant::now();
    let mut child =
        spawn_one(&helper_bin, &args, &run_dir, &sock, &pid_file, "single.log", HELPER_READY_TIMEOUT)
            .expect("spawn_one should wait until listen()");
    assert!(
        started.elapsed() >= Duration::from_millis(120),
        "spawn_one returned before helper finished bind->listen delay ({:?})",
        started.elapsed()
    );

    // Helper must still be alive after the readiness probe and accept the real session immediately.
    assert!(child.try_wait().unwrap().is_none(), "readiness probe killed single-session helper");
    let mut client = UnixStream::connect(&sock).expect("immediate VMM connect must not hit ECONNREFUSED");
    client.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    client.write_all(b"HELLO").unwrap();
    let mut reply = [0u8; 2];
    client.read_exact(&mut reply).unwrap();
    assert_eq!(&reply, b"OK");

    let status = child.wait().unwrap();
    assert!(status.success(), "single-session helper did not exit cleanly after real session: {status}");
}

#[test]
fn stop_leftovers_terminates_recorded_helper_and_cleans_pid_and_socket_files() {
    let dir = std::env::temp_dir().join(format!("gh-bus-leftover-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();

    let mut sleeper = std::process::Command::new("/bin/sleep").arg("30").spawn().unwrap();
    let pid = crate::process::identify(sleeper.id() as i32).unwrap();
    crate::process::write_file(&dir.join(AUDIO_SUP_PID), &pid).unwrap();
    let mut broker_sleeper = std::process::Command::new("/bin/sleep").arg("30").spawn().unwrap();
    let broker_pid = crate::process::identify(broker_sleeper.id() as i32).unwrap();
    crate::process::write_file(&dir.join(AGENT_BROKER_PID), &broker_pid).unwrap();

    fs::write(dir.join(AUDIO_SUP_SOCK), b"").unwrap();
    fs::write(dir.join(MIC_SOCK), b"").unwrap();
    fs::write(dir.join(AGENT_GUEST_SOCK), b"").unwrap();
    fs::write(dir.join(crate::guest_exec::AGENT_V2_SOCKET_NAME), b"").unwrap();
    fs::write(dir.join(NET_SUP_PID), b"999999 0.0\n").unwrap();

    stop_leftovers(&dir);

    for (label, child) in [("audio", &mut sleeper), ("agent-broker", &mut broker_sleeper)] {
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut exited = false;
        while Instant::now() < deadline {
            if let Ok(Some(_)) = child.try_wait() {
                exited = true;
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        if !exited {
            let _ = child.kill();
        }
        let _ = child.wait();
        assert!(exited, "stop_leftovers must terminate recorded {label} helper");
    }
    for name in ALL_PID_FILES {
        assert!(!dir.join(name).exists(), "{name} should be removed");
    }
    for name in ALL_SOCK_FILES {
        assert!(!dir.join(name).exists(), "{name} should be removed");
    }
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn stop_leftovers_escalates_to_sigkill_when_helper_ignores_sigterm() {
    use std::os::unix::process::ExitStatusExt;

    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let ready = dir.path().join("trapped");
    let mut child = std::process::Command::new("/bin/sh")
        .args(["-c", &format!("trap '' TERM; : > '{}'; exec sleep 30", ready.display())])
        .spawn()
        .unwrap();
    let ready_deadline = Instant::now() + Duration::from_secs(3);
    while !ready.exists() {
        assert!(Instant::now() < ready_deadline, "helper never installed SIGTERM trap");
        thread::sleep(Duration::from_millis(10));
    }

    let pid = crate::process::identify(child.id() as i32).unwrap();
    crate::process::write_file(&dir.path().join(NET_SUP_PID), &pid).unwrap();
    fs::write(dir.path().join(NET_SUP_SOCK), b"").unwrap();

    stop_leftovers_with_timeout(dir.path(), Duration::from_millis(200));

    let status = child.wait().unwrap();
    assert_eq!(status.signal(), Some(libc::SIGKILL));
    assert!(!dir.path().join(NET_SUP_PID).exists());
    assert!(!dir.path().join(NET_SUP_SOCK).exists());
}
