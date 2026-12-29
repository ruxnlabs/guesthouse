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
    let args = match mode.as_str() {
        "usb-helper" => vec![
            "usb-helper".to_owned(),
            "--sock".to_owned(),
            std::env::var("GH_TEST_SOCK").expect("GH_TEST_SOCK"),
            "--vmm-pid-file".to_owned(),
            std::env::var("GH_TEST_VMM_PID").expect("GH_TEST_VMM_PID"),
        ],
        "fs-supervisor" => vec![
            "fs-supervisor".to_owned(),
            "--sock".to_owned(),
            std::env::var("GH_TEST_SOCK").expect("GH_TEST_SOCK"),
            "--share-path".to_owned(),
            std::env::var("GH_TEST_SHARE").expect("GH_TEST_SHARE"),
        ],
        "agent-broker" => {
            let mut a = vec![
                "agent-broker".to_owned(),
                "--guest-socket".to_owned(),
                std::env::var("GH_TEST_GUEST_SOCK").expect("GH_TEST_GUEST_SOCK"),
                "--client-socket".to_owned(),
                std::env::var("GH_TEST_CLIENT_SOCK").expect("GH_TEST_CLIENT_SOCK"),
            ];
            if let Ok(pid_file) = std::env::var("GH_TEST_VMM_PID") {
                a.push("--vmm-pid-file".to_owned());
                a.push(pid_file);
            }
            a
        }
        other => panic!("unexpected mode {other}"),
    };
    run(&args).expect("jailed helper child run failed");
}

const FRAME_HELLO: u8 = 1;
const FRAME_OPEN: u8 = 2;
const FRAME_STDOUT: u8 = 3;
const FRAME_RESULT: u8 = 7;

fn try_write_v2_frame(
    stream: &mut impl std::io::Write,
    kind: u8,
    sid: u32,
    payload: &[u8],
) -> std::io::Result<()> {
    let mut hdr = [0u8; 9];
    hdr[0..4].copy_from_slice(&(payload.len() as u32).to_le_bytes());
    hdr[4] = kind;
    hdr[5..9].copy_from_slice(&sid.to_le_bytes());
    stream.write_all(&hdr)?;
    if !payload.is_empty() {
        stream.write_all(payload)?;
    }
    stream.flush()
}

fn write_v2_frame(stream: &mut impl std::io::Write, kind: u8, sid: u32, payload: &[u8]) {
    try_write_v2_frame(stream, kind, sid, payload).expect("write v2 frame");
}

fn read_v2_frame(stream: &mut impl Read) -> std::io::Result<(u8, u32, Vec<u8>)> {
    let mut hdr = [0u8; 9];
    stream.read_exact(&mut hdr)?;
    let len = u32::from_le_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]) as usize;
    let kind = hdr[4];
    let sid = u32::from_le_bytes([hdr[5], hdr[6], hdr[7], hdr[8]]);
    let mut payload = vec![0u8; len];
    if len > 0 {
        stream.read_exact(&mut payload)?;
    }
    Ok((kind, sid, payload))
}

struct TempDirGuard(PathBuf);

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct ChildGuard(Option<std::process::Child>);

impl ChildGuard {
    fn id(&self) -> u32 {
        self.0.as_ref().expect("child owned").id()
    }

    fn wait_within(&mut self, timeout: Duration) -> std::process::ExitStatus {
        let child = self.0.as_mut().expect("child owned");
        let dl = std::time::Instant::now() + timeout;
        while std::time::Instant::now() < dl {
            if let Some(status) = child.try_wait().expect("try_wait child") {
                self.0 = None;
                return status;
            }
            thread::sleep(Duration::from_millis(15));
        }
        let _ = child.kill();
        let status = child.wait().ok();
        self.0 = None;
        panic!("timed out waiting for child after {timeout:?} (killed status: {status:?})");
    }

    fn kill_and_reap(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        self.kill_and_reap();
    }
}

struct PidGuard(Option<libc::pid_t>);

impl PidGuard {
    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for PidGuard {
    fn drop(&mut self) {
        if let Some(pid) = self.0.take() {
            // SAFETY: best-effort cleanup of detached test child process.
            unsafe {
                libc::kill(pid, libc::SIGKILL);
            }
        }
    }
}

fn wait_for_path(path: &Path, exists: bool, timeout: Duration) {
    let dl = std::time::Instant::now() + timeout;
    while std::time::Instant::now() < dl {
        if path.exists() == exists {
            return;
        }
        thread::sleep(Duration::from_millis(15));
    }
    panic!("timed out waiting for {} exists={exists}", path.display());
}

fn wait_for_client_socket(path: &Path, timeout: Duration) {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};
    let dl = std::time::Instant::now() + timeout;
    while std::time::Instant::now() < dl {
        if let Ok(meta) = std::fs::symlink_metadata(path)
            && meta.file_type().is_socket()
            && (meta.mode() & 0o777) == 0o600
        {
            return;
        }
        thread::sleep(Duration::from_millis(15));
    }
    let state = match std::fs::symlink_metadata(path) {
        Ok(meta) => format!("is_socket={}, mode={:o}", meta.file_type().is_socket(), meta.mode() & 0o777),
        Err(err) => err.to_string(),
    };
    panic!("timed out waiting for 0600 socket at {} ({state})", path.display());
}

fn accept_hello_session(
    listener: &std::os::unix::net::UnixListener,
    timeout: Duration,
) -> std::os::unix::net::UnixStream {
    listener.set_nonblocking(true).expect("set_nonblocking on fake guest listener");
    let dl = std::time::Instant::now() + timeout;
    let reply = br#"{"version":2,"features":["exec"],"max_streams":32,"initial_window":262144}"#;
    while std::time::Instant::now() < dl {
        match listener.accept() {
            Ok((mut conn, _)) => {
                conn.set_nonblocking(false).expect("blocking fake guest stream");
                conn.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
                conn.set_write_timeout(Some(Duration::from_secs(2))).unwrap();
                let Ok((kind, sid, payload)) = read_v2_frame(&mut conn) else {
                    continue;
                };
                assert_eq!((kind, sid), (FRAME_HELLO, 0));
                let hello_text = String::from_utf8(payload).expect("Hello UTF-8");
                assert!(hello_text.contains("\"version\":2"), "unexpected Hello: {hello_text}");
                if try_write_v2_frame(&mut conn, FRAME_HELLO, 0, reply).is_ok() {
                    return conn;
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(15));
            }
            Err(err) => panic!("fake guest accept failed: {err}"),
        }
    }
    panic!("timed out waiting for broker Hello handshake after {timeout:?}");
}

fn serve_fake_guest_session(
    listener: &std::os::unix::net::UnixListener,
    stdout_msg: &[u8],
    hold_rx: &mpsc::Receiver<()>,
) {
    let dl = std::time::Instant::now() + Duration::from_secs(8);
    let conn = loop {
        let remaining = dl.saturating_duration_since(std::time::Instant::now());
        assert!(!remaining.is_zero(), "timed out waiting for broker Open frame");
        let mut candidate = accept_hello_session(listener, remaining);
        candidate.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        match read_v2_frame(&mut candidate) {
            Ok((open_kind, open_sid, open_payload)) => {
                assert_eq!(open_kind, FRAME_OPEN);
                assert_ne!(open_sid, 0);
                assert!(String::from_utf8_lossy(&open_payload).contains("\"op\":\"exec\""));

                write_v2_frame(&mut candidate, FRAME_STDOUT, open_sid, stdout_msg);
                let res = br#"{"exit_code":0,"error":null,"duration_ms":1,"stdout":"","stderr":"","truncated":false}"#;
                write_v2_frame(&mut candidate, FRAME_RESULT, open_sid, res);
                break candidate;
            }
            Err(_) => {
                // Stale queued connection whose 1 s broker handshake already timed out; retry.
                continue;
            }
        }
    };

    let _ = hold_rx.recv_timeout(Duration::from_secs(10));
    drop(conn);
}

fn client_exec_exchange(client_sock: &Path, expected_stdout: &[u8]) {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::symlink_metadata(client_sock).expect("stat client_socket");
    assert_eq!(meta.mode() & 0o777, 0o600, "client socket must have mode 0600");

    let mut client = std::os::unix::net::UnixStream::connect(client_sock).expect("connect client_socket");
    client.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    write_v2_frame(&mut client, FRAME_OPEN, 1, br#"{"op":"exec","argv":["echo","hi"]}"#);

    let (kind1, sid1, out1) = read_v2_frame(&mut client).expect("read Stdout");
    assert_eq!((kind1, sid1), (FRAME_STDOUT, 1));
    assert_eq!(out1, expected_stdout);

    let (kind2, sid2, res2) = read_v2_frame(&mut client).expect("read Result");
    assert_eq!((kind2, sid2), (FRAME_RESULT, 1));
    let res_text = String::from_utf8(res2).expect("Result UTF-8");
    assert!(res_text.contains("\"exit_code\":0"), "unexpected Result: {res_text}");
}

#[test]
fn jailed_agent_broker_serves_reconnects_and_unlinks_on_sigterm() {
    let dir = TempDirGuard(PathBuf::from(format!("/tmp/gh-ab-sb-{}", std::process::id())));
    let _ = std::fs::remove_dir_all(&dir.0);
    std::fs::create_dir_all(&dir.0).expect("mkdir");
    let guest_sock = dir.0.join("agent-v2g.sock");
    let client_sock = dir.0.join("agent-v2.sock");
    let vmm_pid_file = dir.0.join("vmm.pid");
    std::fs::write(&vmm_pid_file, format!("{}\n", std::process::id())).expect("write vmm.pid");

    let guest_listener = std::os::unix::net::UnixListener::bind(&guest_sock).expect("bind agent-v2g.sock");
    let (hangup1_tx, hangup1_rx) = mpsc::channel::<()>();
    let (start2_tx, start2_rx) = mpsc::channel::<()>();
    let (finish2_tx, finish2_rx) = mpsc::channel::<()>();

    let guest_thread = thread::spawn(move || {
        serve_fake_guest_session(&guest_listener, b"session-one\n", &hangup1_rx);
        start2_rx.recv_timeout(Duration::from_secs(5)).expect("wait for reconnect gate");
        serve_fake_guest_session(&guest_listener, b"session-two\n", &finish2_rx);
    });

    let exe = std::env::current_exe().expect("current_exe");
    let mut child = ChildGuard(Some(
        Command::new(&exe)
            .args(["--exact", "macos::tests::jailed_helper_child_entry", "--nocapture"])
            .env_remove("GUESTHOUSE_JAIL")
            .env(HELPER_SUBCMD_ENV, "agent-broker")
            .env("GH_TEST_GUEST_SOCK", &guest_sock)
            .env("GH_TEST_CLIENT_SOCK", &client_sock)
            .env("GH_TEST_VMM_PID", &vmm_pid_file)
            .spawn()
            .expect("spawn jailed agent-broker"),
    ));

    // Session 1: wait for 0600 socket, verify client accept and Open/Stdout/Result exchange.
    wait_for_client_socket(&client_sock, Duration::from_secs(5));
    client_exec_exchange(&client_sock, b"session-one\n");

    // Simulate --virtio-serial-session-port guest hangup: client socket must be torn down.
    hangup1_tx.send(()).unwrap();
    wait_for_path(&client_sock, false, Duration::from_secs(5));

    // Allow session 2 handshake: agent-broker must reconnect and re-establish 0600 agent-v2.sock.
    start2_tx.send(()).unwrap();
    wait_for_client_socket(&client_sock, Duration::from_secs(5));
    client_exec_exchange(&client_sock, b"session-two\n");

    // Send SIGTERM while the fake guest stays connected: broker must tear down the active session,
    // unlink agent-v2.sock, and exit cleanly (0) without waiting for the guest to hang up.
    // SAFETY: `child.id()` is our live child process.
    assert_eq!(unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGTERM) }, 0);
    let st = child.wait_within(Duration::from_secs(5));
    assert!(st.success(), "jailed agent-broker did not exit cleanly on SIGTERM: {st}");
    assert!(!client_sock.exists(), "jailed agent-broker must unlink agent-v2.sock on SIGTERM");

    let _ = finish2_tx.send(());
    guest_thread.join().expect("fake guest thread");
}

#[test]
fn jailed_agent_broker_exits_and_unlinks_when_vmm_pid_exits() {
    let dir = TempDirGuard(PathBuf::from(format!("/tmp/gh-ab-vmm-{}", std::process::id())));
    let _ = std::fs::remove_dir_all(&dir.0);
    std::fs::create_dir_all(&dir.0).expect("mkdir");
    let guest_sock = dir.0.join("agent-v2g.sock");
    let client_sock = dir.0.join("agent-v2.sock");
    let vmm_pid_file = dir.0.join("vmm.pid");

    let mut fake_vmm =
        ChildGuard(Some(Command::new("/bin/sleep").arg("15").spawn().expect("spawn fake vmm")));
    std::fs::write(&vmm_pid_file, format!("{}\n", fake_vmm.id())).expect("write vmm.pid");

    let guest_listener = std::os::unix::net::UnixListener::bind(&guest_sock).expect("bind agent-v2g.sock");
    let (done_tx, done_rx) = mpsc::channel::<()>();
    let guest_thread = thread::spawn(move || {
        let _conn = accept_hello_session(&guest_listener, Duration::from_secs(5));
        let _ = done_rx.recv_timeout(Duration::from_secs(10));
    });

    // Spawn jailed agent-broker through a short-lived parent that exits immediately so
    // SignalRelay transitions from parent watch to vmm_pid_file EVFILT_PROC inside Seatbelt.
    let exe = std::env::current_exe().expect("current_exe");
    let py = concat!(
        "import os, subprocess, sys\n",
        "env = {k: v for k, v in os.environ.items() if k != 'GUESTHOUSE_JAIL'}\n",
        "env['GH_BUS_HELPER_RUN_SUBCMD'] = 'agent-broker'\n",
        "env['GH_TEST_GUEST_SOCK'] = sys.argv[2]\n",
        "env['GH_TEST_CLIENT_SOCK'] = sys.argv[3]\n",
        "env['GH_TEST_VMM_PID'] = sys.argv[4]\n",
        "p = subprocess.Popen([sys.argv[1], '--exact', 'macos::tests::jailed_helper_child_entry', '--nocapture'], ",
        "env=env, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)\n",
        "print(p.pid, flush=True)\n",
    );
    let out = Command::new("/usr/bin/python3")
        .arg("-c")
        .arg(py)
        .arg(&exe)
        .arg(&guest_sock)
        .arg(&client_sock)
        .arg(&vmm_pid_file)
        .output()
        .expect("spawn short-lived launcher");
    assert!(out.status.success(), "launcher failed: {}", String::from_utf8_lossy(&out.stderr));
    let broker_pid: libc::pid_t =
        String::from_utf8_lossy(&out.stdout).trim().parse().expect("parse broker pid");
    let mut broker_guard = PidGuard(Some(broker_pid));

    // Broker must stay alive after launcher exit because fake_vmm is still alive.
    wait_for_client_socket(&client_sock, Duration::from_secs(5));

    // Kill fake_vmm while the fake guest stays connected: jailed agent-broker must detect
    // NOTE_EXIT, tear down the active session, unlink agent-v2.sock, and exit.
    fake_vmm.kill_and_reap();

    let dl = std::time::Instant::now() + Duration::from_secs(5);
    let mut exited = false;
    while std::time::Instant::now() < dl {
        // SAFETY: `kill(pid, 0)` probes liveness without sending a signal.
        let rc = unsafe { libc::kill(broker_pid, 0) };
        if rc != 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
            exited = true;
            broker_guard.disarm();
            break;
        }
        thread::sleep(Duration::from_millis(15));
    }
    assert!(exited, "jailed agent-broker {broker_pid} stayed alive after VMM exit");
    assert!(!client_sock.exists(), "jailed agent-broker must unlink agent-v2.sock on VMM exit");

    let _ = done_tx.send(());
    guest_thread.join().expect("fake guest thread");
}
