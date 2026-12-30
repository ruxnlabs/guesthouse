use super::tcp::{TcpExecConnector, UNSUPPORTED_AGENT_MESSAGE};
use super::*;
use crate::agent::{TcpAgent, make_token};
use crate::context::Context;
use crate::guest_exec::tests::{command, quick};
use crate::machine::{Kind, Machine};
use crate::monitor::MAIN_SOCKET;
use crate::network::GUEST_AGENT_PORT;
use crate::processes::stand_in::fake_process;
use crate::slots;
use crate::testing::{Scratch, UnheardPort, act_as_qemu, scratch_context};
use crate::text::base64_decode;
use crate::token_change::next_token_file;
use guesthouse_basics::capped_line::read_capped_line;
use guesthouse_guest_exec::frame::encode_hello;
use guesthouse_guest_exec::{
    BrokerEvent, BrokerSession, ExecError, ExecResultPayload, Frame, FrameDecoder, FrameType, Hello,
    OpenKind, ResultPayload, encode_frame, map_cli_exit_code,
};
use std::collections::VecDeque;
use std::fs;
use std::io::{self, BufReader, ErrorKind, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::os::unix::fs::symlink;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

pub(super) fn make_machine(context: &Context, id: &str, kind: Kind) -> Machine {
    let machine = Machine { kind, ..Machine::new(id, id, &format!("/d/{id}.qcow2"), "/v") };
    fs::create_dir_all(machine.folder(context)).unwrap();
    machine.save(context).unwrap();
    machine
}

pub(super) fn mark_running(context: &Context, machine: &Machine, pid: u32, slot: Option<u8>) {
    let slot_obj = slot.map(slots::number);
    let qemu = context.paths.qemu.display().to_string();
    let monitor = format!("unix:{}/qmp.sock,server=on", context.run_folder(slot_obj).display());
    let disk = format!("file={},format=qcow2", machine.disk);
    fake_process(context, pid, &[&qemu, "-qmp", &monitor, &disk], &[], "");
}

/// Reads one newline-terminated line byte-by-byte without read-ahead so any binary bytes arriving
/// after `\n` stay untouched in `stream`.
fn read_line_unbuffered(stream: &mut TcpStream) -> io::Result<String> {
    let mut bytes = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        match stream.read(&mut byte) {
            Ok(0) => break,
            Ok(_) => {
                bytes.push(byte[0]);
                if byte[0] == b'\n' {
                    break;
                }
            }
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

fn read_frame(stream: &mut TcpStream, decoder: &mut FrameDecoder, pending: &mut Vec<u8>) -> Option<Frame> {
    loop {
        let mut left = &pending[..];
        if let Some(frame) = decoder.next_frame(&mut left).ok()? {
            *pending = left.to_vec();
            return Some(frame);
        }
        *pending = left.to_vec();
        let mut chunk = [0u8; 4096];
        match stream.read(&mut chunk) {
            Ok(0) => return None,
            Ok(n) => pending.extend_from_slice(&chunk[..n]),
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            Err(_) => return None,
        }
    }
}

struct SharedBuf(Arc<Mutex<Vec<u8>>>);

impl Write for SharedBuf {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Serves one framed v1 exec session after validating `TOKEN frames1\n`, coalescing the reply line
/// and an initial server `HELLO` frame into a single TCP write.
fn serve_coalesced_exec(
    mut stream: TcpStream,
    expected_token: &str,
    ok_line: &[u8],
    stdout_bytes: &[u8],
    stderr_bytes: &[u8],
    result: ExecResultPayload,
) {
    let line = read_line_unbuffered(&mut stream).unwrap();
    assert_eq!(line, format!("{expected_token} frames1\n"));

    let mut coalesced = Vec::new();
    coalesced.extend_from_slice(ok_line);
    coalesced.extend_from_slice(&encode_hello(&Hello::new(0x5151_5151_5151_5151, 32)));
    stream.write_all(&coalesced).unwrap();

    let mut session = BrokerSession::new(32);
    let mut decoder = FrameDecoder::new();
    let mut pending = Vec::new();
    loop {
        let Some(frame) = read_frame(&mut stream, &mut decoder, &mut pending) else { return };
        match session.receive(frame).unwrap() {
            BrokerEvent::Connected { hello, .. } => {
                stream.write_all(&encode_hello(&hello.echo(32))).unwrap();
            }
            BrokerEvent::Open { stream_id, open: OpenKind::Exec(_) } => {
                if !stdout_bytes.is_empty() {
                    session.send_output(stream_id, stdout_bytes.len()).unwrap();
                    stream
                        .write_all(&encode_frame(FrameType::Stdout, stream_id, stdout_bytes).unwrap())
                        .unwrap();
                }
                if !stderr_bytes.is_empty() {
                    session.send_output(stream_id, stderr_bytes.len()).unwrap();
                    stream
                        .write_all(&encode_frame(FrameType::Stderr, stream_id, stderr_bytes).unwrap())
                        .unwrap();
                }
                assert!(session.finish(stream_id));
                let payload = ResultPayload::Exec(result).encode().unwrap();
                stream.write_all(&encode_frame(FrameType::Result, stream_id, &payload).unwrap()).unwrap();
                return;
            }
            BrokerEvent::Credit { .. } | BrokerEvent::Dropped => {}
            other => panic!("unexpected broker event: {other:?}"),
        }
    }
}

#[test]
fn upgrade_coalesced_ok_and_hello_loses_zero_bytes_and_runs_exec_end_to_end() {
    let token = "0123456789abcdef0123456789abcdef";

    // 1. Direct byte-level verification: HELLO bytes written in the exact same write_all behind
    //    `OK frames1\n` and `OK frames1\r\n` remain completely untouched in the upgraded TcpStream.
    for ok_line in [b"OK frames1\n".as_slice(), b"OK frames1\r\n".as_slice()] {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        let expected_hello = encode_hello(&Hello::new(0x0102_0304_0506_0708, 32));
        let ok_for_server = ok_line.to_vec();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let line = read_line_unbuffered(&mut stream).unwrap();
            assert_eq!(line, format!("{token} frames1\n"));
            let mut combined = Vec::with_capacity(ok_for_server.len() + expected_hello.len());
            combined.extend_from_slice(&ok_for_server);
            combined.extend_from_slice(&expected_hello);
            stream.write_all(&combined).unwrap();
            stream
        });

        let connector = TcpExecConnector::for_address(addr, token, Arc::new(AtomicBool::new(false)));
        let mut guest_stream = connector.connect_tcp().unwrap();
        let mut received = vec![0u8; expected_hello.len()];
        guest_stream.read_exact(&mut received).unwrap();
        assert_eq!(received, expected_hello, "HELLO bytes lost behind {ok_line:?}");
        drop(guest_stream);
        let _server_stream = server.join().unwrap();
    }

    // 2. Full end-to-end `run_exec` over loopback TCP with coalesced `OK frames1\n` + `HELLO`
    //    and all 256 byte values on stdout/stderr.
    for ok_line in [b"OK frames1\n".as_slice(), b"OK frames1\r\n".as_slice()] {
        let mut raw_stdout: Vec<u8> = (0u8..=255).collect();
        raw_stdout.extend_from_slice(&[0xFF, 0xFE, 0x00, 0x1B]);
        let raw_stderr = b"\x80bad-utf8-err\n".to_vec();
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        let ok_owned = ok_line.to_vec();
        let out_owned = raw_stdout.clone();
        let err_owned = raw_stderr.clone();
        let server = thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            serve_coalesced_exec(
                stream,
                token,
                &ok_owned,
                &out_owned,
                &err_owned,
                ExecResultPayload { exit_code: Some(0), duration_ms: 9, ..Default::default() },
            );
        });

        let options = quick();
        let connector = TcpExecConnector::for_address(addr, token, options.cancel.clone());
        let got_out = Arc::new(Mutex::new(Vec::new()));
        let got_err = Arc::new(Mutex::new(Vec::new()));
        let result = run_exec(
            &connector,
            command("cmd.exe", &["/d", "/c", "echo", "ok"]),
            Output::Live {
                stdout: Box::new(SharedBuf(got_out.clone())),
                stderr: Box::new(SharedBuf(got_err.clone())),
            },
            &options,
        );
        server.join().unwrap();

        assert_eq!(result.exit_code(), Some(0), "{result:?}");
        assert_eq!(result.error(), None);
        assert_eq!(*got_out.lock().unwrap(), raw_stdout);
        assert_eq!(*got_err.lock().unwrap(), raw_stderr);
    }
}

#[test]
fn upgrade_configures_nodelay_resets_timeouts_and_stream_enforces_timeouts() {
    let token = "aabbccddeeff00112233445566778899";
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let addr = listener.local_addr().unwrap();
    let (peer_done_tx, peer_done_rx) = mpsc::channel();
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let line = read_line_unbuffered(&mut stream).unwrap();
        assert_eq!(line, format!("{token} frames1\n"));
        stream.write_all(b"OK frames1\n").unwrap();
        let mut buf = [0u8; 16];
        let n = stream.read(&mut buf).unwrap();
        let _ = peer_done_tx.send(n);
    });

    let connector = TcpExecConnector::for_address(addr, token, Arc::new(AtomicBool::new(false)));
    let mut stream = connector.connect_tcp().unwrap();
    assert!(stream.nodelay().unwrap(), "Nagle must be disabled after upgrade");
    assert_eq!(stream.read_timeout().unwrap(), None, "handshake read timeout must be cleared");
    assert_eq!(stream.write_timeout().unwrap(), None, "handshake write timeout must be cleared");

    assert_eq!(
        stream.set_timeouts(Duration::ZERO, Duration::from_millis(50)).unwrap_err().kind(),
        ErrorKind::InvalidInput
    );
    assert_eq!(
        stream.set_timeouts(Duration::from_millis(50), Duration::ZERO).unwrap_err().kind(),
        ErrorKind::InvalidInput
    );

    stream.set_timeouts(Duration::from_millis(40), Duration::from_millis(100)).unwrap();
    let started = Instant::now();
    let mut buf = [0u8; 16];
    let err = stream.read(&mut buf).unwrap_err();
    assert!(
        matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut),
        "expected read timeout, got {err:?}"
    );
    assert!(started.elapsed() >= Duration::from_millis(20), "returned too early: {:?}", started.elapsed());
    assert!(started.elapsed() < Duration::from_secs(2), "returned too late: {:?}", started.elapsed());

    stream.shutdown_both().unwrap();
    assert_eq!(peer_done_rx.recv_timeout(Duration::from_secs(2)).unwrap(), 0);
    server.join().unwrap();
}

#[test]
fn old_agent_rejection_variants_return_agent_unreachable_without_leaking_token() {
    let secret_token = "SECRETTOKEN0123456789ABCDEF99887";

    type ReplyHandler = Box<dyn FnOnce(TcpStream) + Send>;

    let spawn_reply = |handler: ReplyHandler| -> (SocketAddr, thread::JoinHandle<()>) {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let _ = read_line_unbuffered(&mut stream);
            handler(stream);
        });
        (addr, handle)
    };

    // 1. Old agent closes immediately with empty EOF (rejecting non-base64 `frames1`).
    // 2. Old/custom agent replies with error text that even echoes the secret token back.
    // 3. Partial response without trailing `\n`.
    // 4. Wrong protocol version `OK frames2\n`.
    // 5. Slow-sending > 256 bytes without `\n` (bounded cap enforced promptly).
    let cases: Vec<(&str, ReplyHandler)> = vec![
        ("empty_eof", Box::new(drop)),
        (
            "error_line_echoing_token",
            Box::new(move |mut stream| {
                let _ = stream.write_all(format!("ERROR: unknown command for {secret_token}\n").as_bytes());
            }),
        ),
        (
            "partial_without_newline",
            Box::new(|mut stream| {
                let _ = stream.write_all(b"OK frames1");
            }),
        ),
        (
            "wrong_version",
            Box::new(|mut stream| {
                let _ = stream.write_all(b"OK frames2\n");
            }),
        ),
        (
            "slow_over_256_bytes",
            Box::new(move |mut stream| {
                let chunk = format!("{secret_token}XXXXXXXX");
                for _ in 0..10 {
                    if stream.write_all(chunk.as_bytes()).is_err() {
                        break;
                    }
                    thread::sleep(Duration::from_millis(5));
                }
            }),
        ),
    ];

    for (name, handler) in cases {
        let (addr, server) = spawn_reply(handler);
        let connector = TcpExecConnector::for_address(addr, secret_token, Arc::new(AtomicBool::new(false)));
        let err = connector.connect().err().unwrap_or_else(|| panic!("{name} must fail"));
        let _ = server.join();
        assert_eq!(err.error, ExecError::AgentUnreachable, "{name}: {err:?}");
        assert_eq!(err.message, UNSUPPORTED_AGENT_MESSAGE, "{name}: {err:?}");
        assert!(!err.message.contains(secret_token), "{name} leaked token: {err:?}");

        let (addr2, server2) = spawn_reply(Box::new(drop));
        let connector2 = TcpExecConnector::for_address(addr2, secret_token, Arc::new(AtomicBool::new(false)));
        let result = run_exec(&connector2, command("whoami", &[]), Output::Kept { limit: 1024 }, &quick());
        let _ = server2.join();
        assert_eq!(result.error(), Some(ExecError::AgentUnreachable));
        assert_eq!(map_cli_exit_code(&result), (125, None));
        assert!(!result.message.as_deref().unwrap_or("").contains(secret_token));
    }

    // 6. Server stalls past handshake timeout -> AgentUnreachable (exit 125), no token leak.
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let addr = listener.local_addr().unwrap();
    let (done_tx, done_rx) = mpsc::channel::<()>();
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let _ = read_line_unbuffered(&mut stream);
        let _ = done_rx.recv_timeout(Duration::from_secs(5));
    });
    let connector = TcpExecConnector::for_address(addr, secret_token, Arc::new(AtomicBool::new(false)))
        .with_handshake_timeout(Duration::from_millis(120));
    let started = Instant::now();
    let result = run_exec(&connector, command("whoami", &[]), Output::Kept { limit: 1024 }, &quick());
    let _ = done_tx.send(());
    server.join().unwrap();
    assert!(started.elapsed() < Duration::from_secs(2), "timeout took {:?}", started.elapsed());
    assert_eq!(result.error(), Some(ExecError::AgentUnreachable), "{result:?}");
    assert_eq!(map_cli_exit_code(&result), (125, None));
    assert!(!result.message.as_deref().unwrap_or("").contains(secret_token));
}

#[test]
fn cancellation_during_handshake_returns_cancelled_exit_130() {
    let token = "11223344556677889900aabbccddeeff";

    // 1. Pre-cancelled before connect never even dials the listener.
    {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let cancel = Arc::new(AtomicBool::new(true));
        let connector = TcpExecConnector::for_address(addr, token, cancel);
        let err = connector.connect().err().expect("pre-cancelled must fail");
        assert_eq!(err.error, ExecError::Cancelled);
        assert_eq!(listener.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
    }

    // 2. Server accepts, reads the upgrade line, and stalls before sending `OK frames1\n`.
    {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        let (accepted_tx, accepted_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let line = read_line_unbuffered(&mut stream).unwrap();
            assert_eq!(line, format!("{token} frames1\n"));
            let _ = accepted_tx.send(());
            let _ = release_rx.recv_timeout(Duration::from_secs(5));
        });

        let options = quick();
        let cancel = options.cancel.clone();
        let connector = TcpExecConnector::for_address(addr, token, cancel.clone());
        let worker = thread::spawn(move || {
            run_exec(&connector, command("whoami", &[]), Output::Kept { limit: 1024 }, &options)
        });

        accepted_rx.recv_timeout(Duration::from_secs(3)).unwrap();
        let started = Instant::now();
        cancel.store(true, Ordering::Release);
        let result = worker.join().unwrap();
        let elapsed = started.elapsed();
        let _ = release_tx.send(());
        server.join().unwrap();

        assert!(elapsed < Duration::from_secs(1), "handshake cancellation took {elapsed:?}");
        assert_eq!(result.error(), Some(ExecError::Cancelled), "{result:?}");
        assert_eq!(map_cli_exit_code(&result), (130, None));
    }
}

#[test]
fn stopped_non_windows_and_missing_token_machines_report_expected_errors() {
    // 1. Stopped Windows VM -> VmNotRunning (exit 125).
    {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let machine = make_machine(&context, "win", Kind::Windows);
        let connector = TcpExecConnector::new(context, machine);
        let result = run_exec(&connector, command("whoami", &[]), Output::Kept { limit: 1024 }, &quick());
        assert_eq!(result.error(), Some(ExecError::VmNotRunning), "{result:?}");
        assert_eq!(map_cli_exit_code(&result), (125, None));
        assert!(result.message.as_deref().unwrap_or("").contains("not running"), "{result:?}");
    }

    // 2. Running Linux and Plain VMs -> AgentUnreachable.
    for kind in [Kind::Linux, Kind::Plain] {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let machine = make_machine(&context, "box", kind);
        mark_running(&context, &machine, 40, None);
        let err = TcpExecConnector::new(context, machine).connect().err().unwrap();
        assert_eq!(err.error, ExecError::AgentUnreachable);
        assert_eq!(err.message, "No guest agent is available for this machine.");
    }

    // 3. Running Windows VM with missing or blank token file -> AgentUnreachable.
    {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let machine = make_machine(&context, "win", Kind::Windows);
        mark_running(&context, &machine, 40, None);
        let err = TcpExecConnector::new(context.clone(), machine.clone()).connect().err().unwrap();
        assert_eq!(err.error, ExecError::AgentUnreachable);
        assert!(err.message.contains("no guest agent token"), "{err:?}");

        fs::write(machine.token_file(&context), "   \n").unwrap();
        let err2 = TcpExecConnector::new(context.clone(), machine.clone()).connect().err().unwrap();
        assert_eq!(err2.error, ExecError::AgentUnreachable);
        assert!(err2.message.contains("no guest agent token"), "{err2:?}");
    }

    // 4. Running Windows VM with token, QMP active, but no forward for port 8765 -> AgentUnreachable.
    {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let machine = make_machine(&context, "win", Kind::Windows);
        make_token(&context, &machine).unwrap();
        mark_running(&context, &machine, 40, None);
        let _qemu = act_as_qemu(&context, &machine, None, &[(22, 41234)]);
        let err = TcpExecConnector::new(context, machine).connect().err().unwrap();
        assert_eq!(err.error, ExecError::AgentUnreachable);
        assert!(err.message.contains("no such forward"), "{err:?}");
    }
}

#[test]
fn full_machine_path_with_verified_qemu_forward_runs_exec_on_slot() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let machine = make_machine(&context, "win-slot2", Kind::Windows);
    let token = make_token(&context, &machine).unwrap();
    let slot = slots::number(2);
    mark_running(&context, &machine, 40, Some(2));

    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let host_port = listener.local_addr().unwrap().port();
    let _qemu = act_as_qemu(&context, &machine, Some(slot), &[(GUEST_AGENT_PORT, host_port)]);

    let token_for_server = token.clone();
    let server = thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        serve_coalesced_exec(
            stream,
            &token_for_server,
            b"OK frames1\n",
            b"hello from windows\r\n",
            b"",
            ExecResultPayload { exit_code: Some(0), duration_ms: 6, ..Default::default() },
        );
    });

    let options = quick();
    let connector = TcpExecConnector::new(context, machine).with_cancel(options.cancel.clone());
    let result = run_exec(&connector, command("whoami", &[]), Output::Kept { limit: 1024 }, &options);
    server.join().unwrap();

    assert_eq!(result.exit_code(), Some(0), "{result:?}");
    assert_eq!(result.error(), None);
    assert_eq!(result.stdout, "hello from windows\r\n");
}

#[test]
fn peer_verification_refuses_unowned_loopback_listener_before_sending_token() {
    // Case 1: Another process owns the loopback listener QEMU claims to forward to port 8765.
    //         GuestEnd::connect must refuse BEFORE a single byte of the token is sent!
    {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let machine = make_machine(&context, "win", Kind::Windows);
        let token = make_token(&context, &machine).unwrap();
        mark_running(&context, &machine, 40, None);

        let port_file = scratch.path("foreign.port");
        let heard_file = scratch.path("foreign.heard");
        let foreign_script = r#"import socket, sys
s = socket.socket()
s.bind(('127.0.0.1', 0))
s.listen(1)
with open(sys.argv[1], 'w') as f:
    f.write(str(s.getsockname()[1]))
s.settimeout(5.0)
conn, _ = s.accept()
conn.settimeout(2.0)
data = b''
try:
    while True:
        chunk = conn.recv(4096)
        if not chunk:
            break
        data += chunk
except OSError:
    pass
conn.close()
s.close()
with open(sys.argv[2], 'w') as f:
    f.write(str(len(data)))
"#;
        let mut foreign = Command::new("python3")
            .args(["-c", foreign_script])
            .arg(&port_file)
            .arg(&heard_file)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();

        let deadline = Instant::now() + Duration::from_secs(3);
        let foreign_port = loop {
            if let Ok(text) = fs::read_to_string(&port_file)
                && let Ok(port) = text.trim().parse::<u16>()
            {
                break port;
            }
            assert!(Instant::now() < deadline, "foreign listener did not report its port");
            thread::sleep(Duration::from_millis(10));
        };

        let _qemu = act_as_qemu(&context, &machine, None, &[(GUEST_AGENT_PORT, foreign_port)]);
        let connector = TcpExecConnector::new(context, machine);
        let err = connector.connect().err().expect("foreign listener must be refused");

        let status = foreign.wait().unwrap();
        assert!(status.success(), "foreign listener exited abnormally: {status}");
        let heard = fs::read_to_string(&heard_file).unwrap();
        assert_eq!(heard.trim(), "0", "token bytes leaked to unowned listener: heard {heard} bytes");
        assert_eq!(err.error, ExecError::AgentUnreachable);
        assert!(!err.message.contains(&token), "token leaked in error: {err:?}");
    }

    // Case 2: Nothing listens on the forwarded port at all.
    {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let machine = make_machine(&context, "win", Kind::Windows);
        let token = make_token(&context, &machine).unwrap();
        mark_running(&context, &machine, 40, None);
        let unheard = UnheardPort::take();
        let _qemu = act_as_qemu(&context, &machine, None, &[(GUEST_AGENT_PORT, unheard.port)]);
        let err = TcpExecConnector::new(context, machine).connect().err().expect("unheard port must fail");
        assert_eq!(err.error, ExecError::AgentUnreachable);
        assert!(!err.message.contains(&token));
    }
}

#[test]
fn token_recovery_uses_waiting_token_after_interrupted_rotation() {
    let scratch = Scratch::new();
    let mut context = scratch_context(&scratch);
    context.agent = Arc::new(TcpAgent);
    let machine = make_machine(&context, "win", Kind::Windows);
    let old_token = make_token(&context, &machine).unwrap();
    let new_token = "fedcba9876543210fedcba9876543210";
    fs::write(next_token_file(&context, &machine), format!("{new_token}\n")).unwrap();
    mark_running(&context, &machine, 40, None);

    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let host_port = listener.local_addr().unwrap().port();
    let _qemu = act_as_qemu(&context, &machine, None, &[(GUEST_AGENT_PORT, host_port)]);

    let old_for_server = old_token.clone();
    let server = thread::spawn(move || {
        // 1st connection: host tries old token for `frames1`; guest rejects with empty close.
        let (mut first, _) = listener.accept().unwrap();
        assert_eq!(read_line_unbuffered(&mut first).unwrap(), format!("{old_for_server} frames1\n"));
        drop(first);

        // 2nd connection: host probes waiting token with PowerShell `'up'`.
        let (mut probe, _) = listener.accept().unwrap();
        let probe_line = read_line_unbuffered(&mut probe).unwrap();
        let (got_token, encoded) = probe_line.trim().split_once(' ').unwrap();
        assert_eq!(got_token, new_token);
        assert_eq!(base64_decode(encoded).unwrap(), b"'up'");
        probe.write_all(b"up\r\n").unwrap();
        drop(probe);

        // 3rd connection: host upgrades with the recovered token and runs the command.
        let (stream, _) = listener.accept().unwrap();
        serve_coalesced_exec(
            stream,
            new_token,
            b"OK frames1\n",
            b"recovered\n",
            b"",
            ExecResultPayload { exit_code: Some(0), duration_ms: 4, ..Default::default() },
        );
    });

    let options = quick();
    let connector =
        TcpExecConnector::new(context.clone(), machine.clone()).with_cancel(options.cancel.clone());
    let result = run_exec(&connector, command("whoami", &[]), Output::Kept { limit: 1024 }, &options);
    server.join().unwrap();

    assert_eq!(result.exit_code(), Some(0), "{result:?}");
    assert_eq!(result.stdout, "recovered\n");
    assert_eq!(fs::read_to_string(machine.token_file(&context)).unwrap().trim(), new_token);
    assert!(!next_token_file(&context, &machine).exists());
}

enum MonitorAction {
    /// Answer QMP `info usernet` pointing `GUEST_AGENT_PORT` to `host_port`, optionally setting
    /// `cancel` right before replying so cancellation arrives inside `GuestEnd::connect`.
    Forward { host_port: u16, set_cancel: bool },
    /// Accept the monitor socket, optionally set `cancel`, and close without a QMP greeting so
    /// `GuestEnd::connect` fails inside `ask_qemu`.
    DropMonitor { set_cancel: bool },
}

struct ScriptedQemuMonitor {
    monitor: PathBuf,
    stop: Arc<AtomicBool>,
    handled: Arc<AtomicUsize>,
    thread: Option<thread::JoinHandle<()>>,
}

impl ScriptedQemuMonitor {
    fn start(
        context: &Context,
        machine: &Machine,
        cancel: Arc<AtomicBool>,
        actions: Vec<MonitorAction>,
    ) -> Self {
        context.make_run_folder(None).unwrap();
        let pid = std::process::id();
        let folder = context.processes.join(pid.to_string());
        fs::create_dir_all(&folder).unwrap();
        let words = format!("qemu\0-drive\0file={},format=qcow2\0", crate::text::qemu_value(&machine.disk));
        fs::write(folder.join("cmdline"), words).unwrap();
        let _ = symlink(format!("/proc/{pid}/fd"), folder.join("fd"));
        let _ = symlink("/proc/net", context.processes.join("net"));
        let monitor = context.run_folder(None).join(MAIN_SOCKET);
        let _ = fs::remove_file(&monitor);
        let listener = UnixListener::bind(&monitor).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_for_thread = stop.clone();
        let handled = Arc::new(AtomicUsize::new(0));
        let handled_for_thread = handled.clone();
        let mut queue = VecDeque::from(actions);

        let thread = thread::spawn(move || {
            for stream in listener.incoming().map_while(Result::ok) {
                if stop_for_thread.load(Ordering::Acquire) {
                    return;
                }
                let Some(action) = queue.pop_front() else {
                    return;
                };
                handled_for_thread.fetch_add(1, Ordering::AcqRel);
                match action {
                    MonitorAction::DropMonitor { set_cancel } => {
                        if set_cancel {
                            cancel.store(true, Ordering::Release);
                        }
                        drop(stream);
                    }
                    MonitorAction::Forward { host_port, set_cancel } => {
                        let Ok(mut writer) = stream.try_clone() else { continue };
                        let _ = writer.write_all(b"{\"QMP\": {\"version\": {}, \"capabilities\": []}}\n");
                        let mut reader = BufReader::new(stream);
                        let table = format!(
                            "Protocol[State] FD Source-Address Port Dest.-Address Port RecvQ SendQ\n\
                             TCP[HOST_FORWARD] 13 127.0.0.1 {host_port} 10.0.2.15 {GUEST_AGENT_PORT} 0 0\n"
                        );
                        while let Ok(Some(line)) = read_capped_line(&mut reader, 1 << 16) {
                            let request: serde_json::Value = serde_json::from_str(&line).unwrap_or_default();
                            let words = request["arguments"]["command-line"].as_str();
                            let answer = if (request["execute"].as_str(), words)
                                == (Some("human-monitor-command"), Some("info usernet"))
                            {
                                if set_cancel {
                                    cancel.store(true, Ordering::Release);
                                }
                                serde_json::json!({"return": table})
                            } else {
                                serde_json::json!({"return": {}})
                            };
                            let _ = writeln!(writer, "{}", guesthouse_basics::json_text::compact(&answer));
                        }
                    }
                }
            }
        });

        Self { monitor, stop, handled, thread: Some(thread) }
    }

    fn handled_count(&self) -> usize {
        self.handled.load(Ordering::Acquire)
    }
}

impl Drop for ScriptedQemuMonitor {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = UnixStream::connect(&self.monitor);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

#[test]
fn cancel_during_failing_connect_returns_cancelled_exit_130() {
    // 1. Cancel arrives while GuestEnd::connect is talking to QMP and QMP drops/fails.
    {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let machine = make_machine(&context, "win", Kind::Windows);
        make_token(&context, &machine).unwrap();
        mark_running(&context, &machine, 40, None);

        let options = quick();
        let monitor = ScriptedQemuMonitor::start(
            &context,
            &machine,
            options.cancel.clone(),
            vec![MonitorAction::DropMonitor { set_cancel: true }],
        );
        let connector = TcpExecConnector::new(context, machine).with_cancel(options.cancel.clone());
        let result = run_exec(&connector, command("whoami", &[]), Output::Kept { limit: 1024 }, &options);

        assert_eq!(monitor.handled_count(), 1, "must have entered GuestEnd::connect");
        assert_eq!(result.error(), Some(ExecError::Cancelled), "{result:?}");
        assert_eq!(map_cli_exit_code(&result), (130, None));
    }

    // 2. Cancel arrives inside GuestEnd::connect before TCP dial to an unheard port fails with ECONNREFUSED.
    {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let machine = make_machine(&context, "win", Kind::Windows);
        make_token(&context, &machine).unwrap();
        mark_running(&context, &machine, 40, None);
        let unheard = UnheardPort::take();

        let options = quick();
        let monitor = ScriptedQemuMonitor::start(
            &context,
            &machine,
            options.cancel.clone(),
            vec![MonitorAction::Forward { host_port: unheard.port, set_cancel: true }],
        );
        let connector = TcpExecConnector::new(context, machine).with_cancel(options.cancel.clone());
        let result = run_exec(&connector, command("whoami", &[]), Output::Kept { limit: 1024 }, &options);

        assert_eq!(monitor.handled_count(), 1, "must have entered GuestEnd::connect");
        assert_eq!(result.error(), Some(ExecError::Cancelled), "{result:?}");
        assert_eq!(map_cli_exit_code(&result), (130, None));
    }

    // 3. Cancel arrives right as the peer closes the upgrade handshake with empty EOF.
    {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let machine = make_machine(&context, "win", Kind::Windows);
        let token = make_token(&context, &machine).unwrap();
        mark_running(&context, &machine, 40, None);

        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let host_port = listener.local_addr().unwrap().port();
        let _qemu = act_as_qemu(&context, &machine, None, &[(GUEST_AGENT_PORT, host_port)]);

        let options = quick();
        let cancel_for_server = options.cancel.clone();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            assert_eq!(read_line_unbuffered(&mut stream).unwrap(), format!("{token} frames1\n"));
            cancel_for_server.store(true, Ordering::Release);
            drop(stream);
        });

        let connector = TcpExecConnector::new(context, machine).with_cancel(options.cancel.clone());
        let result = run_exec(&connector, command("whoami", &[]), Output::Kept { limit: 1024 }, &options);
        server.join().unwrap();

        assert_eq!(result.error(), Some(ExecError::Cancelled), "{result:?}");
        assert_eq!(map_cli_exit_code(&result), (130, None));
    }

    // 4. Cancel arrives while initial read_token is reading an unreadable/empty token file.
    {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let machine = make_machine(&context, "win", Kind::Windows);
        mark_running(&context, &machine, 40, None);
        let token_path = machine.token_file(&context);
        assert!(Command::new("mkfifo").arg(&token_path).status().unwrap().success());

        let options = quick();
        let cancel_for_writer = options.cancel.clone();
        let writer = thread::spawn(move || {
            let _fifo = fs::OpenOptions::new().write(true).open(&token_path).unwrap();
            cancel_for_writer.store(true, Ordering::Release);
        });

        let connector = TcpExecConnector::new(context, machine).with_cancel(options.cancel.clone());
        let result = run_exec(&connector, command("whoami", &[]), Output::Kept { limit: 1024 }, &options);
        writer.join().unwrap();

        assert_eq!(result.error(), Some(ExecError::Cancelled), "{result:?}");
        assert_eq!(map_cli_exit_code(&result), (130, None));
    }
}

fn spawn_recovery_probe_server(
    listener: TcpListener,
    old_token: String,
    new_token: &'static str,
    cancel: Option<Arc<AtomicBool>>,
    probe_reply: Option<&'static [u8]>,
) -> thread::JoinHandle<TcpListener> {
    thread::spawn(move || {
        let (mut first, _) = listener.accept().unwrap();
        assert_eq!(read_line_unbuffered(&mut first).unwrap(), format!("{old_token} frames1\n"));
        drop(first);

        let (mut probe, _) = listener.accept().unwrap();
        let probe_line = read_line_unbuffered(&mut probe).unwrap();
        let (got_token, encoded) = probe_line.trim().split_once(' ').unwrap();
        assert_eq!(got_token, new_token);
        assert_eq!(base64_decode(encoded).unwrap(), b"'up'");
        if let Some(flag) = cancel {
            flag.store(true, Ordering::Release);
        }
        if let Some(reply) = probe_reply {
            probe.write_all(reply).unwrap();
        }
        drop(probe);
        listener
    })
}

fn setup_recovery_machine(new_token: &str) -> (Scratch, Context, Machine, String) {
    let scratch = Scratch::new();
    let mut context = scratch_context(&scratch);
    context.agent = Arc::new(TcpAgent);
    let machine = make_machine(&context, "win", Kind::Windows);
    let old_token = make_token(&context, &machine).unwrap();
    fs::write(next_token_file(&context, &machine), format!("{new_token}\n")).unwrap();
    mark_running(&context, &machine, 40, None);
    (scratch, context, machine, old_token)
}

#[test]
fn cancel_during_token_recovery_returns_cancelled_exit_130_and_skips_retry() {
    // 1. Cancel set while the waiting-token probe fails (empty EOF -> recovered_token returns None).
    // 2. Cancel set while the waiting-token probe succeeds (`up` -> recovered_token returns Some).
    for (name, new_token, probe_reply, expect_old_kept) in [
        ("probe_empty_eof", "fedcba9876543210fedcba9876543210", None, true),
        ("probe_succeeds", "00112233445566778899aabbccddeeff", Some(b"up\r\n".as_slice()), false),
    ] {
        let (_scratch, context, machine, old_token) = setup_recovery_machine(new_token);
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let host_port = listener.local_addr().unwrap().port();
        let _qemu = act_as_qemu(&context, &machine, None, &[(GUEST_AGENT_PORT, host_port)]);

        let options = quick();
        let server = spawn_recovery_probe_server(
            listener,
            old_token.clone(),
            new_token,
            Some(options.cancel.clone()),
            probe_reply,
        );
        let connector =
            TcpExecConnector::new(context.clone(), machine.clone()).with_cancel(options.cancel.clone());
        let result = run_exec(&connector, command("whoami", &[]), Output::Kept { limit: 1024 }, &options);
        let listener = server.join().unwrap();

        assert_eq!(result.error(), Some(ExecError::Cancelled), "{name}: {result:?}");
        assert_eq!(map_cli_exit_code(&result), (130, None), "{name}");
        listener.set_nonblocking(true).unwrap();
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            ErrorKind::WouldBlock,
            "{name}: retry connection must be skipped after cancellation"
        );
        if expect_old_kept {
            assert_eq!(fs::read_to_string(machine.token_file(&context)).unwrap().trim(), old_token);
            assert!(next_token_file(&context, &machine).exists());
        }
    }

    // 3. Cancel set during a failing retry connect after token recovery succeeded ->
    //    must return Cancelled (130), NOT AgentUnreachable (125).
    {
        let new_token = "a1b2c3d4e5f60718293a4b5c6d7e8f90";
        let (_scratch, context, machine, old_token) = setup_recovery_machine(new_token);
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let host_port = listener.local_addr().unwrap().port();
        let unheard = UnheardPort::take();

        let options = quick();
        let monitor = ScriptedQemuMonitor::start(
            &context,
            &machine,
            options.cancel.clone(),
            vec![
                MonitorAction::Forward { host_port, set_cancel: false },
                MonitorAction::Forward { host_port, set_cancel: false },
                MonitorAction::Forward { host_port: unheard.port, set_cancel: true },
            ],
        );
        let server = spawn_recovery_probe_server(listener, old_token, new_token, None, Some(b"up\r\n"));
        let connector = TcpExecConnector::new(context, machine).with_cancel(options.cancel.clone());
        let result = run_exec(&connector, command("whoami", &[]), Output::Kept { limit: 1024 }, &options);
        let listener = server.join().unwrap();

        assert_eq!(monitor.handled_count(), 3, "retry connect must have reached monitor");
        assert_eq!(result.error(), Some(ExecError::Cancelled), "{result:?}");
        assert_eq!(map_cli_exit_code(&result), (130, None));
        listener.set_nonblocking(true).unwrap();
        assert_eq!(listener.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
    }
}
