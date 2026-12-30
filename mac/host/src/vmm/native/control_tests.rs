// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
use super::super::*;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::fd::{FromRawFd, OwnedFd};
use std::os::unix::net::UnixListener;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const TEST_WAIT: Duration = Duration::from_secs(5);

fn serve_with_deadline(
    listener: UnixListener,
    done: Arc<AtomicBool>,
    mut handle: impl FnMut(UnixStream, usize) -> bool + Send + 'static,
) -> thread::JoinHandle<usize> {
    listener.set_nonblocking(true).unwrap();
    thread::spawn(move || {
        let deadline = Instant::now() + TEST_WAIT;
        let mut count = 0usize;
        loop {
            match listener.accept() {
                Ok((stream, _)) => {
                    let _ = stream.set_nonblocking(false);
                    let _ = stream.set_read_timeout(Some(TEST_WAIT));
                    let keep_going = handle(stream, count);
                    count += 1;
                    if !keep_going {
                        return count;
                    }
                }
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                    if done.load(Ordering::Acquire) {
                        return count;
                    }
                    assert!(Instant::now() < deadline, "test server timed out after {count} requests");
                    thread::sleep(Duration::from_millis(5));
                }
                Err(err) => panic!("test server accept failed: {err}"),
            }
        }
    })
}

fn recv_line_and_fd(stream: &UnixStream) -> (String, Option<OwnedFd>) {
    let mut data = Vec::new();
    let mut received_fd: Option<OwnedFd> = None;
    let mut chunk = [0u8; 4096];
    let mut control = [0u64; 8];
    // SAFETY: `CMSG_SPACE` is a pure size calculation on a constant.
    let room = unsafe { libc::CMSG_SPACE(std::mem::size_of::<libc::c_int>() as u32) } as usize;
    debug_assert!(room <= std::mem::size_of_val(&control));

    while !data.contains(&b'\n') {
        let mut iov = libc::iovec { iov_base: chunk.as_mut_ptr().cast(), iov_len: chunk.len() };
        // SAFETY: zeroed `msghdr` populated with valid `chunk` and `control` buffers.
        let mut hdr: libc::msghdr = unsafe { std::mem::zeroed() };
        hdr.msg_iov = &raw mut iov;
        hdr.msg_iovlen = 1;
        hdr.msg_control = control.as_mut_ptr().cast();
        hdr.msg_controllen = room as _;

        // SAFETY: `stream` is a live Unix socket and `hdr` references valid buffers.
        let n = unsafe { libc::recvmsg(stream.as_raw_fd(), &raw mut hdr, 0) };
        if n <= 0 {
            break;
        }
        data.extend_from_slice(&chunk[..n as usize]);
        // SAFETY: walking kernel-populated cmsg headers within `control`.
        unsafe {
            let mut cmsg = libc::CMSG_FIRSTHDR(&raw const hdr);
            while !cmsg.is_null() {
                if (*cmsg).cmsg_level == libc::SOL_SOCKET && (*cmsg).cmsg_type == libc::SCM_RIGHTS {
                    let fd = std::ptr::read_unaligned(libc::CMSG_DATA(cmsg).cast::<libc::c_int>());
                    received_fd = Some(OwnedFd::from_raw_fd(fd));
                }
                cmsg = libc::CMSG_NXTHDR(&raw const hdr, cmsg);
            }
        }
    }
    (String::from_utf8(data).unwrap(), received_fd)
}

#[test]
fn native_control_handles_full_json_rpc_surface_over_unix_socket() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let sock = dir.path().join("vmm.sock");
    let demo_iso = dir.path().join("demo.iso");
    std::fs::write(&demo_iso, b"demo-iso-bytes").unwrap();
    let listener = UnixListener::bind(&sock).unwrap();

    #[derive(Default)]
    struct FakeVmmState {
        running: bool,
        level: u8,
        muted: bool,
        disc: Option<String>,
        locked: bool,
        ops: Vec<String>,
    }

    let state =
        Arc::new(Mutex::new(FakeVmmState { running: true, level: 80, muted: false, ..Default::default() }));
    let server_state = Arc::clone(&state);

    let done = Arc::new(AtomicBool::new(false));
    let server = serve_with_deadline(listener, Arc::clone(&done), move |mut stream, _idx| {
        let (line, fd) = recv_line_and_fd(&stream);
        if line.is_empty() {
            return true;
        }
        let req: Value = serde_json::from_str(&line).unwrap();
        let op = req["op"].as_str().unwrap_or_default().to_string();
        let mut st = server_state.lock().unwrap();
        st.ops.push(op.clone());
        let reply = match op.as_str() {
            "status" => json!({"ok": true, "running": st.running}),
            "stop" => {
                st.running = false;
                json!({"ok": true})
            }
            "cont" => {
                st.running = true;
                json!({"ok": true})
            }
            "powerdown" | "reset" => json!({"ok": true}),
            "send_key" => {
                assert_eq!(req["qcode"], "spc");
                json!({"ok": true})
            }
            "blockstats" => json!({"ok": true, "hd_wr_bytes": 123_456, "cd_rd_bytes": 789_012}),
            "audio_mixer" => {
                if let Some(lvl) = req["level"].as_u64() {
                    st.level = lvl as u8;
                }
                if let Some(m) = req["muted"].as_bool() {
                    st.muted = m;
                }
                json!({"ok": true, "level": st.level, "muted": st.muted})
            }
            "disc_change" => {
                let force = req["force"].as_bool().unwrap_or(false);
                if st.locked && !force {
                    json!({"ok": false, "locked": true, "error": "tray is locked"})
                } else if req["use_fd"].as_bool() == Some(true) {
                    let mut text = String::new();
                    File::from(fd.expect("SCM_RIGHTS fd")).read_to_string(&mut text).unwrap();
                    st.disc = Some(text);
                    json!({"ok": true})
                } else {
                    st.disc = req["path"].as_str().map(str::to_owned);
                    json!({"ok": true})
                }
            }
            "disc_eject" => {
                st.locked = false;
                st.disc = None;
                json!({"ok": true})
            }
            "quit" => {
                // Simulate a VMM exiting cleanly before flushing a reply.
                return false;
            }
            other => json!({"ok": false, "error": format!("unknown op: {other}")}),
        };
        drop(st);
        let _ = writeln!(stream, "{reply}");
        true
    });

    let ctrl = NativeControl::new(sock);
    ctrl.ping().unwrap();
    assert_eq!(ctrl.is_running().unwrap(), Some(true));
    assert!(matches!(ctrl.stop().unwrap(), Stop::Held));
    assert_eq!(ctrl.is_running().unwrap(), Some(false));
    ctrl.cont().unwrap();
    assert_eq!(ctrl.is_running().unwrap(), Some(true));
    ctrl.powerdown().unwrap();
    ctrl.reset().unwrap();
    ctrl.send_key("spc").unwrap();
    assert_eq!(ctrl.bytes_written().unwrap(), Some(123_456));
    assert_eq!(ctrl.disc_bytes_read().unwrap(), Some(789_012));
    assert_eq!(ctrl.audio_mixer(None).unwrap(), Output::Mixer { level: 80, muted: false });
    assert_eq!(ctrl.audio_mixer(Some((45, true))).unwrap(), Output::Mixer { level: 45, muted: true });

    ctrl.change_disc(Some(demo_iso.to_str().unwrap()), false).unwrap();
    assert_eq!(state.lock().unwrap().disc.as_deref(), Some("demo-iso-bytes"));
    state.lock().unwrap().locked = true;
    assert_eq!(ctrl.change_disc(None, false).unwrap_err(), DISC_LOCKED);
    ctrl.ask_guest_to_eject().unwrap();
    assert_eq!(state.lock().unwrap().disc, None);

    ctrl.quit().unwrap();
    done.store(true, Ordering::Release);
    server.join().unwrap();
    let ops = &state.lock().unwrap().ops;
    for expected in [
        "status",
        "stop",
        "cont",
        "powerdown",
        "reset",
        "send_key",
        "blockstats",
        "audio_mixer",
        "disc_change",
        "disc_eject",
        "quit",
    ] {
        assert!(ops.iter().any(|op| op == expected), "missing op {expected} in {ops:?}");
    }
}

#[test]
fn native_control_propagates_explicit_error_responses() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let sock = dir.path().join("vmm.sock");
    let listener = UnixListener::bind(&sock).unwrap();

    let done = Arc::new(AtomicBool::new(false));
    let server = serve_with_deadline(listener, Arc::clone(&done), |mut stream, _idx| {
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        writeln!(stream, r#"{{"ok":false,"error":"backend busy"}}"#).unwrap();
        false
    });

    let ctrl = NativeControl::new(sock);
    let err = ctrl.reset().unwrap_err();
    assert_eq!(err.to_string(), "backend busy");
    done.store(true, Ordering::Release);
    assert_eq!(server.join().unwrap(), 1);
}

#[test]
fn native_control_change_disc_passes_readonly_fd_via_scm_rights_and_rejects_symlinks() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let iso = dir.path().join("guest-tools.iso");
    std::fs::write(&iso, b"ISO9660-SCM-RIGHTS-TEST").unwrap();
    let sym = dir.path().join("link.iso");
    std::os::unix::fs::symlink(&iso, &sym).unwrap();
    let subdir = dir.path().join("folder");
    std::fs::create_dir(&subdir).unwrap();

    // Symlink and directory must be rejected BEFORE touching vmm.sock (even when socket absent).
    let absent_ctrl = NativeControl::new(dir.path().join("never-created.sock"));
    let sym_err = absent_ctrl.change_disc(Some(sym.to_str().unwrap()), false).unwrap_err();
    assert!(sym_err.contains("Cannot change the disc"), "{sym_err}");
    let dir_err = absent_ctrl.change_disc(Some(subdir.to_str().unwrap()), false).unwrap_err();
    assert!(dir_err.contains("not a regular file"), "{dir_err}");

    let sock = dir.path().join("vmm.sock");
    let listener = UnixListener::bind(&sock).unwrap();
    let done = Arc::new(AtomicBool::new(false));
    let server = serve_with_deadline(listener, Arc::clone(&done), |mut stream, idx| match idx {
        0 => {
            // 1. Insert with SCM_RIGHTS FD.
            let (line1, fd1) = recv_line_and_fd(&stream);
            let req1: Value = serde_json::from_str(&line1).unwrap();
            assert_eq!(req1["op"], "disc_change");
            assert_eq!(req1["use_fd"], true);
            assert_eq!(req1["force"], false);
            assert!(req1.get("path").is_none());
            let fd = fd1.expect("insert must transmit an SCM_RIGHTS fd");
            // SAFETY: `fcntl(F_GETFL)` on a valid received descriptor.
            let flags = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GETFL) };
            assert_eq!(flags & libc::O_ACCMODE, libc::O_RDONLY, "received fd must be read-only");
            let mut content = Vec::new();
            File::from(fd).read_to_end(&mut content).unwrap();
            assert_eq!(content, b"ISO9660-SCM-RIGHTS-TEST");
            writeln!(stream, r#"{{"ok":true}}"#).unwrap();
            true
        }
        1 => {
            // 2. Eject sends path:null with no FD.
            let (line2, fd2) = recv_line_and_fd(&stream);
            let req2: Value = serde_json::from_str(&line2).unwrap();
            assert_eq!(req2, json!({"op": "disc_change", "path": null, "force": true}));
            assert!(fd2.is_none());
            writeln!(stream, r#"{{"ok":true}}"#).unwrap();
            false
        }
        other => panic!("unexpected request index {other}"),
    });

    let ctrl = NativeControl::new(sock);
    ctrl.change_disc(Some(iso.to_str().unwrap()), false).unwrap();
    ctrl.change_disc(None, true).unwrap();
    done.store(true, Ordering::Release);
    assert_eq!(server.join().unwrap(), 2);
}

#[test]
fn native_control_paused_status_cannot_confirm_a_lost_stop_reply() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let sock = dir.path().join("vmm.sock");
    let listener = UnixListener::bind(&sock).unwrap();

    let done = Arc::new(AtomicBool::new(false));
    let server = serve_with_deadline(listener, Arc::clone(&done), |mut stream, idx| {
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        let req: Value = serde_json::from_str(&line).unwrap();
        if idx == 0 {
            assert_eq!(req["op"], "stop");
            // Drop without replying to simulate lost stop response.
            true
        } else {
            assert_eq!(req["op"], "status");
            writeln!(stream, r#"{{"ok":true,"running":false}}"#).unwrap();
            false
        }
    });

    let ctrl = NativeControl::new(sock);
    assert!(matches!(ctrl.stop().unwrap(), Stop::Unconfirmed(_)));
    done.store(true, Ordering::Release);
    assert_eq!(server.join().unwrap(), 2);
}

#[test]
fn native_control_stop_and_stop_once_map_paused_error_to_unconfirmed_and_unpaused_to_err() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let sock = dir.path().join("vmm.sock");
    let listener = UnixListener::bind(&sock).unwrap();

    let replies = [
        r#"{"ok":false,"error":"disk full","paused":true}"#,
        r#"{"ok":false,"error":"disk full","paused":true}"#,
        r#"{"ok":false,"error":"still running","paused":false}"#,
        r#"{"ok":false,"error":"still running","paused":false}"#,
        r#"{"ok":false,"error":"busy"}"#,
        r#"{"ok":false,"error":"busy"}"#,
    ];

    let done = Arc::new(AtomicBool::new(false));
    let server = serve_with_deadline(listener, Arc::clone(&done), move |mut stream, idx| {
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        let req: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(req["op"], "stop");
        writeln!(stream, "{}", replies[idx]).unwrap();
        idx + 1 < replies.len()
    });

    let ctrl = NativeControl::new(sock);

    match ctrl.stop().unwrap() {
        Stop::Unconfirmed(err) => assert_eq!(err.to_string(), "disk full"),
        Stop::Held => panic!("expected Stop::Unconfirmed when paused:true with ok:false"),
    }
    match ctrl.stop_once().unwrap() {
        Stop::Unconfirmed(err) => assert_eq!(err.to_string(), "disk full"),
        Stop::Held => panic!("expected Stop::Unconfirmed from stop_once when paused:true with ok:false"),
    }

    assert_eq!(ctrl.stop().unwrap_err().to_string(), "still running");
    assert_eq!(ctrl.stop_once().unwrap_err().to_string(), "still running");
    assert_eq!(ctrl.stop().unwrap_err().to_string(), "busy");
    assert_eq!(ctrl.stop_once().unwrap_err().to_string(), "busy");

    done.store(true, Ordering::Release);
    assert_eq!(server.join().unwrap(), replies.len());
}

#[test]
fn stop_with_pause_state_reports_exact_confirmation_flag() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let sock = dir.path().join("vmm.sock");
    let listener = UnixListener::bind(&sock).unwrap();

    let done = Arc::new(AtomicBool::new(false));
    let server = serve_with_deadline(listener, Arc::clone(&done), |mut stream, idx| {
        let mut line = String::new();
        BufReader::new(stream.try_clone().unwrap()).read_line(&mut line).unwrap();
        let req: Value = serde_json::from_str(&line).unwrap();
        let op = req["op"].as_str().unwrap();
        match idx + 1 {
            1 => {
                assert_eq!(op, "stop");
                writeln!(stream, r#"{{"ok":true}}"#).unwrap();
            }
            2 => {
                assert_eq!(op, "stop");
                writeln!(stream, r#"{{"ok":false,"paused":true,"error":"flush failed"}}"#).unwrap();
            }
            3 => {
                assert_eq!(op, "stop");
                // Drop without replying to simulate lost stop reply.
            }
            4 => {
                assert_eq!(op, "status");
                writeln!(stream, r#"{{"ok":true,"running":false}}"#).unwrap();
            }
            5 => {
                assert_eq!(op, "stop");
                // Drop without replying.
            }
            6 => {
                assert_eq!(op, "status");
                // Drop status too so pause state stays unknown.
            }
            7 => {
                assert_eq!(op, "stop");
                // Lost reply for stop_once.
            }
            8 => {
                assert_eq!(op, "stop");
                writeln!(stream, r#"{{"ok":false,"paused":true,"error":"flush failed"}}"#).unwrap();
                return false;
            }
            step => panic!("unexpected request step {step}"),
        }
        true
    });

    let ctrl = NativeControl::new(sock);
    assert!(matches!(ctrl.stop_with_pause_state().unwrap(), (Stop::Held, true)));
    assert!(matches!(ctrl.stop_with_pause_state().unwrap(), (Stop::Unconfirmed(_), true)));
    assert!(matches!(ctrl.stop_with_pause_state().unwrap(), (Stop::Unconfirmed(_), true)));
    assert!(matches!(ctrl.stop_with_pause_state().unwrap(), (Stop::Unconfirmed(_), false)));
    assert!(matches!(ctrl.stop_once_with_pause_state().unwrap(), (Stop::Unconfirmed(_), false)));
    assert!(matches!(ctrl.stop_once_with_pause_state().unwrap(), (Stop::Unconfirmed(_), true)));
    done.store(true, Ordering::Release);
    assert_eq!(server.join().unwrap(), 8);
}
