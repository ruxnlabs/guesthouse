// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
use super::*;
use std::io::Read;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

const CHILD_ENV: &str = "GH_BUS_HELPER_PPID_WATCH_TEST";

#[test]
fn signal_relay_fires_immediately_when_initial_ppid_is_pid1() {
    let (tx, rx) = mpsc::channel();
    let _relay = SignalRelay::install(1, move || {
        let _ = tx.send(());
    })
    .expect("install SignalRelay with ppid=1");
    assert!(
        rx.recv_timeout(Duration::from_millis(200)).is_ok(),
        "SignalRelay must trigger immediately when orphaned to PID 1"
    );
}

#[test]
fn signal_relay_triggers_on_parent_sigkill() {
    // Spawn a short-lived Python middleman that launches this test binary's helper
    // test, reports both PIDs, and blocks until we SIGKILL the middleman.
    let exe = std::env::current_exe().expect("current_exe");
    let py = concat!(
        "import os, subprocess, sys\n",
        "p = subprocess.Popen([sys.argv[1], '--exact', 'macos::tests::signal_relay_child_helper', '--nocapture'], ",
        "env={**os.environ, 'GH_BUS_HELPER_PPID_WATCH_TEST': '1'}, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL)\n",
        "found = ''\n",
        "for raw in p.stdout:\n",
        "    s = raw.decode(errors='replace').strip()\n",
        "    if 'WATCHING' in s:\n",
        "        found = s\n",
        "        break\n",
        "print(f'CHILD={p.pid} {found}', flush=True)\n",
        "sys.stdin.read()\n",
    );
    let mut mid = Command::new("/usr/bin/python3")
        .arg("-c")
        .arg(py)
        .arg(&exe)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn middleman");

    let mut out = mid.stdout.take().expect("mid stdout");
    let mut buf = [0u8; 256];
    let n = out.read(&mut buf).expect("read middleman ready line");
    let line = String::from_utf8_lossy(&buf[..n]);
    assert!(line.contains("WATCHING"), "child did not reach WATCHING: {line}");
    let child_pid: libc::pid_t = line
        .split_whitespace()
        .find_map(|tok| tok.strip_prefix("CHILD="))
        .expect("CHILD= pid")
        .parse()
        .expect("parse child pid");

    // SIGKILL the middleman parent directly!
    let _ = mid.kill();
    let _ = mid.wait();

    // Grandchild watching its parent via SignalRelay must exit cleanly within 2 s!
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    let mut exited = false;
    while std::time::Instant::now() < deadline {
        // SAFETY: `kill(pid, 0)` probes process existence without sending a signal.
        let rc = unsafe { libc::kill(child_pid, 0) };
        if rc != 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
            exited = true;
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    if !exited {
        // SAFETY: best-effort cleanup if test fails.
        unsafe {
            libc::kill(child_pid, libc::SIGKILL);
        }
    }
    assert!(exited, "child process {child_pid} stayed alive after parent SIGKILL");
}

#[test]
fn signal_relay_child_helper() {
    if std::env::var_os(CHILD_ENV).is_none() {
        return;
    }
    // SAFETY: `getppid` is always safe to call.
    let ppid = unsafe { libc::getppid() };
    let (tx, rx) = mpsc::channel();
    let _relay = SignalRelay::install(ppid, move || {
        let _ = tx.send(());
    })
    .expect("install SignalRelay");
    println!("WATCHING");
    let _ = std::io::Write::flush(&mut std::io::stdout());
    rx.recv_timeout(Duration::from_secs(5)).expect("parent death did not trigger SignalRelay");
}

#[test]
fn signal_relay_guarded_stays_alive_while_connected_and_exits_when_disconnected() {
    let (tx, rx) = mpsc::channel();
    let _relay = SignalRelay::install_guarded(
        1,
        || true,
        move || {
            let _ = tx.send(());
        },
    )
    .expect("install guarded SignalRelay");
    assert!(
        rx.recv_timeout(Duration::from_millis(150)).is_err(),
        "guarded SignalRelay must stay alive when keep_alive() is true"
    );
    drop(_relay);

    let (tx2, rx2) = mpsc::channel();
    let _relay2 = SignalRelay::install_guarded(
        1,
        || false,
        move || {
            let _ = tx2.send(());
        },
    )
    .expect("install guarded SignalRelay disconnected");
    assert!(
        rx2.recv_timeout(Duration::from_millis(200)).is_ok(),
        "guarded SignalRelay must stop immediately when keep_alive() is false"
    );
}

#[test]
fn signal_relay_vmm_pid_file_tracks_live_vmm_and_fires_on_vmm_exit() {
    let dir = std::env::temp_dir().join(format!("gh-sig-vmm-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("mkdir");
    let pid_file = dir.join("vmm.pid");

    // Missing pid file fires immediately when parent is dead (ppid=1).
    let (tx0, rx0) = mpsc::channel();
    let _r0 = SignalRelay::install_with_vmm_pid_file(1, Some(pid_file.clone()), move || {
        let _ = tx0.send(());
    })
    .expect("install missing pid file");
    assert!(rx0.recv_timeout(Duration::from_millis(200)).is_ok());

    // Live VMM process keeps relay alive until that process exits.
    let mut fake_vmm = Command::new("/bin/sleep").arg("10").spawn().expect("spawn sleep");
    std::fs::write(&pid_file, format!("{}\n", fake_vmm.id())).expect("write vmm.pid");
    let (tx1, rx1) = mpsc::channel();
    let _r1 = SignalRelay::install_with_vmm_pid_file(1, Some(pid_file.clone()), move || {
        let _ = tx1.send(());
    })
    .expect("install live vmm pid file");
    assert!(
        rx1.recv_timeout(Duration::from_millis(150)).is_err(),
        "relay must stay alive while VMM PID is running"
    );
    let _ = fake_vmm.kill();
    let _ = fake_vmm.wait();
    assert!(rx1.recv_timeout(Duration::from_secs(2)).is_ok(), "relay must fire once VMM PID exits");
    let _ = std::fs::remove_dir_all(&dir);
}

const HELPER_SUBCMD_ENV: &str = "GH_BUS_HELPER_RUN_SUBCMD";

#[test]
fn jailed_usb_helper_and_fs_supervisor_start_serve_and_unlink_on_sigterm() {
    use guesthouse_bus_host::UsbHelperClient;

    let dir = PathBuf::from(format!("/tmp/gh-kh-sb-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("share")).expect("mkdir");
    let exe = std::env::current_exe().expect("current_exe");

    // 1. Live Seatbelt-confined `usb-helper` with `--vmm-pid-file`.
    let usb_sock = dir.join("usb-sup.sock");
    let vmm_pid_file = dir.join("vmm.pid");
    std::fs::write(&vmm_pid_file, format!("{}\n", std::process::id())).expect("write vmm.pid");
    let mut usb_child = Command::new(&exe)
        .args(["--exact", "macos::tests::jailed_helper_child_entry", "--nocapture"])
        .env(HELPER_SUBCMD_ENV, "usb-helper")
        .env("GH_TEST_SOCK", &usb_sock)
        .env("GH_TEST_VMM_PID", &vmm_pid_file)
        .spawn()
        .expect("spawn usb-helper test child");

    let dl = std::time::Instant::now() + Duration::from_secs(5);
    let client = loop {
        match UsbHelperClient::connect(&usb_sock) {
            Ok(c) => break c,
            Err(_) if std::time::Instant::now() < dl => {
                if let Some(st) = usb_child.try_wait().unwrap() {
                    panic!("jailed usb-helper exited early before binding socket: {st}");
                }
                thread::sleep(Duration::from_millis(15));
            }
            Err(e) => panic!("connect to jailed usb-helper failed: {e}"),
        }
    };
    // Real IOKit open for nonexistent VID/PID inside Seatbelt must fail cleanly (not crash).
    let open_err = client.open("usb-ffff-ffff-0xdeadbeef", 0xffff, 0xffff).unwrap_err();
    assert!(open_err.contains("Could not open host USB device"), "unexpected error: {open_err}");
    drop(client);

    // SAFETY: `usb_child.id()` is our live child process.
    assert_eq!(unsafe { libc::kill(usb_child.id() as libc::pid_t, libc::SIGTERM) }, 0);
    let st = usb_child.wait().expect("wait jailed usb-helper");
    assert!(st.success(), "jailed usb-helper did not exit cleanly on SIGTERM: {st}");
    assert!(!usb_sock.exists(), "jailed usb-helper must unlink usb-sup.sock inside Seatbelt");

    // 2. Live Seatbelt-confined `fs-supervisor` with a 100-byte `/tmp/...` socket path
    //    (which would exceed Darwin's 104-byte `sun_path` if expanded to `/private/tmp/...`
    //    before binding) AND immediate SIGTERM after socket creation.
    let pad_dir_name = format!("gh-long-{:074x}", std::process::id());
    let long_dir = PathBuf::from("/tmp").join(&pad_dir_name);
    let _ = std::fs::remove_dir_all(&long_dir);
    std::fs::create_dir_all(&long_dir).expect("mkdir long_dir");
    let fs_sock = long_dir.join("fsd-sup.sock");
    assert!(
        (97..=103).contains(&fs_sock.as_os_str().len()),
        "test socket path {} must sit in 97..=103 bytes so /private expansion would fail",
        fs_sock.display()
    );
    let share_dir = dir.join("share");
    let mut fs_child = Command::new(&exe)
        .args(["--exact", "macos::tests::jailed_helper_child_entry", "--nocapture"])
        .env(HELPER_SUBCMD_ENV, "fs-supervisor")
        .env("GH_TEST_SOCK", &fs_sock)
        .env("GH_TEST_SHARE", &share_dir)
        .spawn()
        .expect("spawn fs-supervisor test child");

    let dl = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        if std::os::unix::net::UnixStream::connect(&fs_sock).is_ok() {
            break;
        }
        if let Some(st) = fs_child.try_wait().unwrap() {
            panic!("jailed fs-supervisor exited early before binding socket: {st}");
        }
        assert!(std::time::Instant::now() < dl, "timed out waiting for jailed fs-supervisor socket");
        thread::sleep(Duration::from_millis(15));
    }
    // SAFETY: `fs_child.id()` is our live child process.
    assert_eq!(unsafe { libc::kill(fs_child.id() as libc::pid_t, libc::SIGTERM) }, 0);
    let st = fs_child.wait().expect("wait jailed fs-supervisor");
    assert!(st.success(), "jailed fs-supervisor did not exit cleanly on SIGTERM: {st}");
    assert!(!fs_sock.exists(), "jailed fs-supervisor must unlink fsd-sup.sock inside Seatbelt");

    let _ = std::fs::remove_dir_all(&long_dir);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn jailed_helper_child_entry() {
    let Ok(mode) = std::env::var(HELPER_SUBCMD_ENV) else {
        return;
    };
    let sock = std::env::var("GH_TEST_SOCK").expect("GH_TEST_SOCK");
    let args = match mode.as_str() {
        "usb-helper" => vec![
            "usb-helper".to_owned(),
            "--sock".to_owned(),
            sock,
            "--vmm-pid-file".to_owned(),
            std::env::var("GH_TEST_VMM_PID").expect("GH_TEST_VMM_PID"),
        ],
        "fs-supervisor" => vec![
            "fs-supervisor".to_owned(),
            "--sock".to_owned(),
            sock,
            "--share-path".to_owned(),
            std::env::var("GH_TEST_SHARE").expect("GH_TEST_SHARE"),
        ],
        other => panic!("unexpected mode {other}"),
    };
    run(&args).expect("jailed helper child run failed");
}
