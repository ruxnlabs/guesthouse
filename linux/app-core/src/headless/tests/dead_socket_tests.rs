//! Dead `<run_dir>/agent.sock` (nobody listening, as after `kill -9` on `guesthouse-agent-broker`)
//! must fall back identically to a missing socket for `exec`, `cp`, and `mcp-agent`, with and
//! without `--wait`, without deleting the socket or weakening unprivileged/`--desktop` guarantees.

use super::exec_tests::strings;
use super::mcp_agent_tests::{code, result};
use super::*;
use crate::agent::make_token;
use crate::agent_broker::{AwayNote, CLIENT_SOCKET, PID_FILE, PROGRAM};
use crate::daemon::detached;
use crate::guest_exec::promise::{NO_DESKTOP, NO_SOCKET};
use crate::guest_exec::{
    AgentOrFallback, AgentSockConnector, ConnectError, CpOptions, ExecOptions, GuestConnector,
    GuestPathStyle, GuestStream, Output, run_cp_get, run_cp_put, run_exec,
};
use crate::headless::exec::connector_for;
use crate::headless::mcp_agent::serve;
use crate::machine::{McpFolder, McpFolderMode};
use crate::network::GUEST_AGENT_PORT;
use crate::paths::notes_beside;
use crate::process_stat::stand_in::write_stat;
use crate::testing::{ActingQemu, act_as_qemu};
use crate::vm_args::AGENT_V2_SOCKET;
use guesthouse_guest_exec::frame::encode_hello;
use guesthouse_guest_exec::v2::{AGENT_SOCKET_NAME, CLIENT_STREAM_ID, V2FrameDecoder, decode_open_v2};
use guesthouse_guest_exec::{
    BrokerEvent, BrokerSession, CpResultPayload, ExecError, ExecOpen, ExecResultPayload, Frame, FrameDecoder,
    FrameType, Hello, OpenKind, ResultPayload, encode_frame,
};
use guesthouse_jail::launch::start_time;
use rustix::net::{AddressFamily, SocketAddrUnix, SocketFlags, SocketType, bind, listen, socket_with};
use rustix::process::geteuid;
use serde_json::{Value, json};
use std::io::{BufReader, ErrorKind, Read};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

/// For what has to happen, however busy the PC is.
const PATIENCE: Duration = Duration::from_secs(60);

/// Creates an owned Unix socket at `<run_dir>/agent.sock` with no listener (`ECONNREFUSED`).
fn create_dead_agent_sock(context: &Context) -> PathBuf {
    context.make_run_folder(None).unwrap();
    let sock = context.run_folder(None).join(AGENT_SOCKET_NAME);
    let _ = fs::remove_file(&sock);
    drop(UnixListener::bind(&sock).unwrap());
    assert!(sock.exists(), "dead socket file must stay on disk");
    sock
}

/// A client that never comes fails the test, which would wait for it for ever otherwise.
fn accept_soon(listener: &UnixListener) -> UnixStream {
    listener.set_nonblocking(true).unwrap();
    let until = Instant::now() + PATIENCE;
    loop {
        match listener.accept() {
            Ok((peer, _)) => {
                peer.set_nonblocking(false).unwrap();
                peer.set_read_timeout(Some(PATIENCE)).unwrap();
                return peer;
            }
            Err(error) if error.kind() == ErrorKind::WouldBlock => {
                assert!(Instant::now() < until, "nobody came");
                thread::sleep(Duration::from_millis(1));
            }
            Err(error) => panic!("{error}"),
        }
    }
}

/// Ends with its test, also if that fails.
struct NotedBroker(Child);

impl NotedBroker {
    fn kill(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl Drop for NotedBroker {
    fn drop(&mut self) {
        self.kill();
    }
}

fn read_v1_frame(stream: &mut TcpStream, decoder: &mut FrameDecoder, pending: &mut Vec<u8>) -> Option<Frame> {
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

/// Loopback TCP server speaking `TOKEN frames1\n` -> `OK frames1\n` and v1 `exec`/`cp` frames.
struct TcpV1Guest {
    port: u16,
    stop: Arc<AtomicBool>,
    uploaded: Arc<Mutex<Vec<Vec<u8>>>>,
    handle: Option<thread::JoinHandle<()>>,
}

impl TcpV1Guest {
    fn start(token: &str, download_bytes: &'static [u8]) -> Self {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let expected = format!("{token} frames1\n");
        let stop = Arc::new(AtomicBool::new(false));
        let stopping = stop.clone();
        let uploaded = Arc::new(Mutex::new(Vec::new()));
        let uploads = uploaded.clone();
        let handle = thread::spawn(move || {
            for stream in listener.incoming().map_while(std::result::Result::ok) {
                if stopping.load(Ordering::Acquire) {
                    return;
                }
                serve_tcp_v1_connection(stream, &expected, download_bytes, &uploads);
            }
        });
        Self { port, stop, uploaded, handle: Some(handle) }
    }

    fn uploads(&self) -> Vec<Vec<u8>> {
        self.uploaded.lock().unwrap().clone()
    }
}

impl Drop for TcpV1Guest {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = TcpStream::connect((Ipv4Addr::LOCALHOST, self.port));
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn serve_tcp_v1_connection(
    mut stream: TcpStream,
    expected_upgrade: &str,
    download_bytes: &[u8],
    uploads: &Mutex<Vec<Vec<u8>>>,
) {
    let mut line = Vec::new();
    let mut byte = [0u8; 1];
    while stream.read(&mut byte).ok() == Some(1) {
        line.push(byte[0]);
        if byte[0] == b'\n' {
            break;
        }
    }
    if String::from_utf8_lossy(&line) != expected_upgrade {
        return;
    }
    let mut reply = b"OK frames1\n".to_vec();
    reply.extend_from_slice(&encode_hello(&Hello::new(0x1122_3344_5566_7788, 32)));
    if stream.write_all(&reply).is_err() {
        return;
    }
    let mut session = BrokerSession::new(32);
    let mut decoder = FrameDecoder::new();
    let mut pending = Vec::new();
    let mut put_stream: Option<(u32, Vec<u8>)> = None;
    while let Some(frame) = read_v1_frame(&mut stream, &mut decoder, &mut pending) {
        let Ok(event) = session.receive(frame) else { return };
        match event {
            BrokerEvent::Connected { hello, .. } => {
                let _ = stream.write_all(&encode_hello(&hello.echo(32)));
            }
            BrokerEvent::Open { stream_id, open: OpenKind::Exec(open) } => {
                let out = format!("tcp:{}\n", open.command);
                let _ = session.send_output(stream_id, out.len());
                let _ =
                    stream.write_all(&encode_frame(FrameType::Stdout, stream_id, out.as_bytes()).unwrap());
                session.finish(stream_id);
                let payload = ResultPayload::Exec(ExecResultPayload {
                    exit_code: Some(0),
                    duration_ms: 2,
                    ..Default::default()
                })
                .encode()
                .unwrap();
                let _ = stream.write_all(&encode_frame(FrameType::Result, stream_id, &payload).unwrap());
                return;
            }
            BrokerEvent::Open { stream_id, open: OpenKind::CpGet(_) } => {
                if !download_bytes.is_empty() {
                    let _ = session.send_output(stream_id, download_bytes.len());
                    let _ =
                        stream.write_all(&encode_frame(FrameType::Data, stream_id, download_bytes).unwrap());
                }
                let _ = stream.write_all(&encode_frame(FrameType::Data, stream_id, &[]).unwrap());
                session.finish(stream_id);
                let payload = ResultPayload::Cp(CpResultPayload {
                    files: 1,
                    bytes: download_bytes.len() as u64,
                    ..Default::default()
                })
                .encode()
                .unwrap();
                let _ = stream.write_all(&encode_frame(FrameType::Result, stream_id, &payload).unwrap());
                return;
            }
            BrokerEvent::Open { stream_id, open: OpenKind::CpPut(_) } => {
                put_stream = Some((stream_id, Vec::new()));
            }
            BrokerEvent::Data { stream_id, bytes } => {
                if let Some((sid, buf)) = put_stream.as_mut()
                    && *sid == stream_id
                {
                    if bytes.is_empty() {
                        let data = std::mem::take(buf);
                        let len = data.len() as u64;
                        uploads.lock().unwrap().push(data);
                        session.finish(stream_id);
                        let payload =
                            ResultPayload::Cp(CpResultPayload { files: 1, bytes: len, ..Default::default() })
                                .encode()
                                .unwrap();
                        let _ =
                            stream.write_all(&encode_frame(FrameType::Result, stream_id, &payload).unwrap());
                        return;
                    }
                    buf.extend_from_slice(&bytes);
                }
            }
            BrokerEvent::Credit { .. }
            | BrokerEvent::Dropped
            | BrokerEvent::Cancel { .. }
            | BrokerEvent::Refused { .. } => {}
        }
    }
}

fn setup_windows_with_dead_sock(
    scratch: &Scratch,
    port: u16,
    mcp_folder: Option<&std::path::Path>,
) -> (Context, PathBuf, ActingQemu) {
    let context = scratch_context(scratch);
    let mut win = make(&context, "win", "Win VM", Kind::Windows);
    win.allow_mcp = true;
    win.allow_mcp_exec = true;
    win.allow_mcp_admin = true;
    if let Some(folder) = mcp_folder {
        win.mcp_folders = vec![McpFolder {
            name: "files".into(),
            path: folder.display().to_string(),
            mode: McpFolderMode::ReadWrite,
            hidden: false,
        }];
    }
    win.save(&context).unwrap();
    let _token = make_token(&context, &win).unwrap();
    running(&context, &win, 40);
    let qemu = act_as_qemu(&context, &win, None, &[(GUEST_AGENT_PORT, port)]);
    let sock = create_dead_agent_sock(&context);
    (context, sock, qemu)
}

fn run_mcp_real(context: &Context, machine_name: &str, request: &Value) -> Value {
    let (mut ours, theirs) = UnixStream::pair().unwrap();
    writeln!(ours, "{request}").unwrap();
    let mut out = Vec::new();
    let connect = |machine, cancel| connector_for(context.clone(), machine, cancel);
    serve(context, machine_name, BufReader::new(theirs), &mut out, &Arc::default(), &connect).unwrap();
    serde_json::from_slice(&out).unwrap()
}

#[test]
fn dead_agent_sock_falls_back_for_windows_exec_with_and_without_wait() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let win = make(&context, "win", "Win VM", Kind::Windows);
    let token = make_token(&context, &win).unwrap();
    running(&context, &win, 40);
    let tcp = TcpV1Guest::start(&token, b"");
    let _qemu = act_as_qemu(&context, &win, None, &[(GUEST_AGENT_PORT, tcp.port)]);
    let sock = create_dead_agent_sock(&context);

    for args in [
        &["exec", "win", "--json", "--", "whoami"][..],
        &["exec", "win", "--wait", "5s", "--json", "--", "whoami"][..],
        &["exec", "win", "--desktop", "--json", "--", "whoami"][..],
    ] {
        let mut out = Vec::new();
        let exit = run_with_exit(&context, &strings(args), &mut out).unwrap();
        let parsed: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(exit, 0, "{args:?}: {parsed}");
        assert_eq!(parsed["error"], Value::Null, "{args:?}: {parsed}");
        assert_eq!(parsed["exit_code"], 0, "{args:?}: {parsed}");
        assert_eq!(parsed["stdout"], "tcp:whoami\n", "{args:?}: {parsed}");
    }
    assert!(sock.exists(), "fallback must not delete dead agent.sock");
}

#[test]
fn dead_agent_sock_falls_back_for_windows_cp_both_directions_with_and_without_wait() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let win = make(&context, "win", "Win VM", Kind::Windows);
    let token = make_token(&context, &win).unwrap();
    running(&context, &win, 40);
    let tcp = TcpV1Guest::start(&token, b"from-windows-tcp");
    let _qemu = act_as_qemu(&context, &win, None, &[(GUEST_AGENT_PORT, tcp.port)]);
    let sock = create_dead_agent_sock(&context);

    let src = scratch.write("up.txt", b"to-windows-tcp");
    for (idx, wait) in [false, true].into_iter().enumerate() {
        let dst = scratch.path(&format!("down-{idx}.txt"));
        let get_args: Vec<String> = if wait {
            strings(&["cp", "--wait", "5s", "--json", "win:C:\\remote.txt", dst.to_str().unwrap()])
        } else {
            strings(&["cp", "--json", "win:C:\\remote.txt", dst.to_str().unwrap()])
        };
        let mut out = Vec::new();
        let exit = run_with_exit(&context, &get_args, &mut out).unwrap();
        let parsed: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(exit, 0, "cp get wait={wait}: {parsed}");
        assert_eq!(parsed["error"], Value::Null, "cp get wait={wait}: {parsed}");
        assert_eq!(fs::read(&dst).unwrap(), b"from-windows-tcp");

        let put_args: Vec<String> = if wait {
            strings(&["cp", "--wait", "5s", "--json", src.to_str().unwrap(), "win:C:\\up.txt"])
        } else {
            strings(&["cp", "--json", src.to_str().unwrap(), "win:C:\\up.txt"])
        };
        let mut out = Vec::new();
        let exit = run_with_exit(&context, &put_args, &mut out).unwrap();
        let parsed: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(exit, 0, "cp put wait={wait}: {parsed}");
        assert_eq!(parsed["error"], Value::Null, "cp put wait={wait}: {parsed}");
        assert_eq!(parsed["bytes"], 14);
    }
    assert_eq!(tcp.uploads(), vec![b"to-windows-tcp".to_vec(), b"to-windows-tcp".to_vec()]);
    assert!(sock.exists(), "fallback must not delete dead agent.sock");
}

#[test]
fn dead_agent_sock_mcp_agent_windows_admin_cp_and_unprivileged_refusal_with_and_without_wait() {
    let scratch = Scratch::new();
    let folder = scratch.path("home/files");
    fs::create_dir_all(&folder).unwrap();
    fs::write(folder.join("in.txt"), b"mcp-put-data").unwrap();

    // 1. Admin exec, cp_in, and cp_out fall back over TCP with and without wait_ms.
    {
        let context = scratch_context(&scratch);
        let mut win = make(&context, "win", "Win VM", Kind::Windows);
        (win.allow_mcp, win.allow_mcp_exec, win.allow_mcp_admin) = (true, true, true);
        win.mcp_folders = vec![McpFolder {
            name: "files".into(),
            path: folder.display().to_string(),
            mode: McpFolderMode::ReadWrite,
            hidden: false,
        }];
        win.save(&context).unwrap();
        let token = make_token(&context, &win).unwrap();
        running(&context, &win, 40);
        let tcp = TcpV1Guest::start(&token, b"mcp-get-data");
        let _qemu = act_as_qemu(&context, &win, None, &[(GUEST_AGENT_PORT, tcp.port)]);
        let sock = create_dead_agent_sock(&context);

        for wait_ms in [None, Some(5_000u64)] {
            let mut exec_req = json!({"op": "exec", "command": "whoami", "admin": true});
            if let Some(ms) = wait_ms {
                exec_req["wait_ms"] = json!(ms);
            }
            let ans = run_mcp_real(&context, "win", &exec_req);
            assert_eq!(result(&ans)["error"], Value::Null, "wait={wait_ms:?}: {ans}");
            assert_eq!(result(&ans)["exit_code"], 0, "wait={wait_ms:?}: {ans}");
            assert_eq!(result(&ans)["stdout"], "tcp:whoami\n", "wait={wait_ms:?}: {ans}");

            let mut put_req = json!({
                "op": "cp_in", "folder": "files", "host_path": "in.txt", "guest_path": "C:\\in.txt"
            });
            if let Some(ms) = wait_ms {
                put_req["wait_ms"] = json!(ms);
            }
            let ans = run_mcp_real(&context, "win", &put_req);
            assert_eq!(result(&ans)["error"], Value::Null, "cp_in wait={wait_ms:?}: {ans}");
            assert_eq!(result(&ans)["bytes"], 12);

            let out_name = if wait_ms.is_some() { "out-wait.txt" } else { "out-nowait.txt" };
            let mut get_req = json!({
                "op": "cp_out", "folder": "files", "host_path": out_name, "guest_path": "C:\\out.txt"
            });
            if let Some(ms) = wait_ms {
                get_req["wait_ms"] = json!(ms);
            }
            let ans = run_mcp_real(&context, "win", &get_req);
            assert_eq!(result(&ans)["error"], Value::Null, "cp_out wait={wait_ms:?}: {ans}");
            assert_eq!(fs::read(folder.join(out_name)).unwrap(), b"mcp-get-data");
        }
        assert_eq!(tcp.uploads(), vec![b"mcp-put-data".to_vec(), b"mcp-put-data".to_vec()]);
        assert!(sock.exists());
    }

    // 2. Unprivileged exec on Windows MUST NOT dial TCP: clear refusal without wait, AgentUnreachable(NO_SOCKET) with wait.
    {
        let scratch2 = Scratch::new();
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let (context, sock, _qemu) = setup_windows_with_dead_sock(&scratch2, port, None);

        let no_wait = run_mcp_real(&context, "win", &json!({"op": "exec", "command": "whoami"}));
        assert_eq!(code(&no_wait), "permission_denied", "{no_wait}");
        assert_eq!(no_wait["message"], NO_SOCKET, "{no_wait}");
        assert_eq!(listener.accept().unwrap_err().kind(), ErrorKind::WouldBlock, "TCP must not be dialed");

        let with_wait =
            run_mcp_real(&context, "win", &json!({"op": "exec", "command": "whoami", "wait_ms": 100}));
        assert_eq!(result(&with_wait)["error"], "agent_unreachable", "{with_wait}");
        assert_eq!(result(&with_wait)["message"], NO_SOCKET, "{with_wait}");
        assert_eq!(listener.accept().unwrap_err().kind(), ErrorKind::WouldBlock, "TCP must not be dialed");
        assert!(sock.exists());
    }
}

#[test]
fn dead_agent_sock_falls_back_for_plain_and_linux_with_and_without_wait() {
    // 1. Plain VM without GPU: exec, cp, and mcp-agent fall back to NoAgentConnector (not Connection refused).
    {
        let scratch = Scratch::new();
        let folder = scratch.path("home/files");
        fs::create_dir_all(&folder).unwrap();
        fs::write(folder.join("a.txt"), b"x").unwrap();
        let context = scratch_context(&scratch);
        let mut plain = make(&context, "plain", "Plain VM", Kind::Plain);
        (plain.allow_mcp, plain.allow_mcp_exec, plain.allow_mcp_admin) = (true, true, true);
        plain.mcp_folders = vec![McpFolder {
            name: "files".into(),
            path: folder.display().to_string(),
            mode: McpFolderMode::ReadWrite,
            hidden: false,
        }];
        plain.save(&context).unwrap();
        running(&context, &plain, 40);
        let sock = create_dead_agent_sock(&context);

        for args in [
            &["exec", "plain", "--json", "--", "id"][..],
            &["exec", "plain", "--wait", "5s", "--json", "--", "id"][..],
        ] {
            let mut out = Vec::new();
            let exit = run_with_exit(&context, &strings(args), &mut out).unwrap();
            let parsed: Value = serde_json::from_slice(&out).unwrap();
            assert_eq!(exit, 125, "{args:?}: {parsed}");
            assert_eq!(parsed["error"], "agent_unreachable", "{args:?}: {parsed}");
            assert_eq!(
                parsed["message"], "No guest agent is available for this machine.",
                "{args:?}: {parsed}"
            );
        }

        let dst = scratch.path("plain-out.txt");
        for args in [
            strings(&["cp", "--json", "plain:/f", dst.to_str().unwrap()]),
            strings(&["cp", "--wait", "5s", "--json", "plain:/f", dst.to_str().unwrap()]),
        ] {
            let mut out = Vec::new();
            let exit = run_with_exit(&context, &args, &mut out).unwrap();
            let parsed: Value = serde_json::from_slice(&out).unwrap();
            assert_eq!(exit, 125, "{args:?}: {parsed}");
            assert_eq!(parsed["error"], "agent_unreachable", "{args:?}: {parsed}");
            assert_eq!(
                parsed["message"], "No guest agent is available for this machine.",
                "{args:?}: {parsed}"
            );
        }

        for req in [
            json!({"op": "exec", "command": "id"}),
            json!({"op": "exec", "command": "id", "wait_ms": 5_000}),
            json!({"op": "cp_in", "folder": "files", "host_path": "a.txt", "guest_path": "/b"}),
            json!({"op": "cp_in", "folder": "files", "host_path": "a.txt", "guest_path": "/b", "wait_ms": 5_000}),
        ] {
            let ans = run_mcp_real(&context, "plain", &req);
            assert_eq!(result(&ans)["error"], "agent_unreachable", "{req}: {ans}");
            assert_eq!(
                result(&ans)["message"],
                "No guest agent is available for this machine.",
                "{req}: {ans}"
            );
        }
        assert!(sock.exists());
    }

    // 2. Linux VM: exec, cp, and mcp-agent fall back to SshExecConnector (not Connection refused).
    {
        let scratch = Scratch::new();
        let folder = scratch.path("home/files");
        fs::create_dir_all(&folder).unwrap();
        fs::write(folder.join("a.txt"), b"x").unwrap();
        let context = scratch_context(&scratch);
        let mut lin = make(&context, "lin", "Ubuntu VM", Kind::Linux);
        (lin.allow_mcp, lin.allow_mcp_exec, lin.allow_mcp_admin) = (true, true, true);
        lin.mcp_folders = vec![McpFolder {
            name: "files".into(),
            path: folder.display().to_string(),
            mode: McpFolderMode::ReadWrite,
            hidden: false,
        }];
        lin.save(&context).unwrap();
        running(&context, &lin, 40);
        let sock = create_dead_agent_sock(&context);

        for args in [
            &["exec", "lin", "--json", "--", "id"][..],
            &["exec", "lin", "--wait", "100ms", "--json", "--", "id"][..],
            &["exec", "lin", "--desktop", "--json", "--", "id"][..],
        ] {
            let mut out = Vec::new();
            let exit = run_with_exit(&context, &strings(args), &mut out).unwrap();
            let parsed: Value = serde_json::from_slice(&out).unwrap();
            assert_eq!(exit, 125, "{args:?}: {parsed}");
            assert_eq!(parsed["error"], "agent_unreachable", "{args:?}: {parsed}");
            assert_eq!(parsed["message"], "This machine has no SSH key of its own.", "{args:?}: {parsed}");
        }

        let dst = scratch.path("lin-out.txt");
        for args in [
            strings(&["cp", "--json", "lin:/f", dst.to_str().unwrap()]),
            strings(&["cp", "--wait", "100ms", "--json", "lin:/f", dst.to_str().unwrap()]),
        ] {
            let mut out = Vec::new();
            let exit = run_with_exit(&context, &args, &mut out).unwrap();
            let parsed: Value = serde_json::from_slice(&out).unwrap();
            assert_eq!(exit, 125, "{args:?}: {parsed}");
            assert_eq!(parsed["error"], "agent_unreachable", "{args:?}: {parsed}");
            assert_eq!(parsed["message"], "This machine has no SSH key of its own.", "{args:?}: {parsed}");
        }

        for req in [
            json!({"op": "exec", "command": "id"}),
            json!({"op": "exec", "command": "id", "wait_ms": 100}),
            json!({"op": "exec", "command": "id", "desktop": true}),
            json!({"op": "cp_in", "folder": "files", "host_path": "a.txt", "guest_path": "/b"}),
            json!({"op": "cp_in", "folder": "files", "host_path": "a.txt", "guest_path": "/b", "wait_ms": 100}),
        ] {
            let ans = run_mcp_real(&context, "lin", &req);
            assert_eq!(result(&ans)["error"], "agent_unreachable", "{req}: {ans}");
            assert_eq!(result(&ans)["message"], "This machine has no SSH key of its own.", "{req}: {ans}");
        }
        assert!(sock.exists());
    }
}

/// Spawns a live dummy process whose cmdline matches `guesthouse-agent-broker` for `run_folder`,
/// and records its `(pid, start_time)` in `notes_beside(run_folder)/agent-broker.pid`.
fn spawn_noted_broker(scratch: &Scratch, run_folder: &Path) -> NotedBroker {
    let started = scratch.path("broker-started");
    let _ = fs::remove_file(&started);
    let script = format!("#!/bin/sh\n: > {}\nwhile :; do sleep 0.05; done\n", started.display());
    let program = scratch.program(PROGRAM, &script);
    fs::create_dir_all(run_folder).unwrap();
    fs::create_dir_all(notes_beside(run_folder)).unwrap();
    let guest_sock = run_folder.join(AGENT_V2_SOCKET);
    let client_sock = run_folder.join(CLIENT_SOCKET);
    let mut cmd = Command::new(program);
    cmd.arg("--guest-socket").arg(&guest_sock).arg("--client-socket").arg(&client_sock);
    let broker = NotedBroker(detached(&mut cmd).spawn().unwrap());
    let child = &broker.0;
    while !started.exists() {
        thread::sleep(Duration::from_millis(5));
    }
    let stat = fs::read_to_string(format!("/proc/{}/stat", child.id())).unwrap();
    let note = format!("{} {}", child.id(), start_time(&stat).unwrap());
    fs::write(notes_beside(run_folder).join(PID_FILE), note).unwrap();
    broker
}

/// Serves one v2 exec request on an accepted `agent.sock` connection and replies with `stdout`.
fn serve_one_v2_exec(mut stream: UnixStream, stdout: &[u8]) {
    let mut decoder = V2FrameDecoder::new();
    let mut pending = Vec::new();
    let mut buf = [0u8; 4096];
    let frame = loop {
        let mut left = &pending[..];
        if let Some(frame) = decoder.next_frame(&mut left).unwrap() {
            break frame;
        }
        let n = stream.read(&mut buf).unwrap();
        assert!(n > 0, "expected OPEN frame");
        pending.extend_from_slice(&buf[..n]);
    };
    assert_eq!(frame.kind, FrameType::Open);
    let _ = decode_open_v2(&frame.payload).unwrap();
    stream.write_all(&encode_frame(FrameType::Stdout, CLIENT_STREAM_ID, stdout).unwrap()).unwrap();
    stream
        .write_all(&encode_frame(FrameType::Result, CLIENT_STREAM_ID, br#"{"exit_code":0}"#).unwrap())
        .unwrap();
}

/// Counters and observed fields shared with [`CountingV1Fallback`].
struct FallbackSpy {
    connect_calls: Arc<AtomicUsize>,
    open_calls: Arc<AtomicUsize>,
    desktop_seen: Arc<Mutex<Option<bool>>>,
}

/// Counts calls and optionally speaks v1 `HELLO`/`OPEN` for verifying fallback invariants.
struct CountingV1Fallback {
    connect_calls: Arc<AtomicUsize>,
    open_calls: Arc<AtomicUsize>,
    knows_desktop: bool,
    desktop_seen: Arc<Mutex<Option<bool>>>,
}

impl CountingV1Fallback {
    fn new(knows_desktop: bool) -> (Self, FallbackSpy) {
        let connect_calls = Arc::new(AtomicUsize::new(0));
        let open_calls = Arc::new(AtomicUsize::new(0));
        let desktop_seen = Arc::new(Mutex::new(None));
        (
            Self {
                connect_calls: connect_calls.clone(),
                open_calls: open_calls.clone(),
                knows_desktop,
                desktop_seen: desktop_seen.clone(),
            },
            FallbackSpy { connect_calls, open_calls, desktop_seen },
        )
    }
}

impl GuestConnector for CountingV1Fallback {
    fn connect(&self) -> std::result::Result<Box<dyn GuestStream>, ConnectError> {
        self.connect_calls.fetch_add(1, Ordering::AcqRel);
        let (ours, mut theirs) = UnixStream::pair()?;
        let opens = self.open_calls.clone();
        let desktop_seen = self.desktop_seen.clone();
        thread::spawn(move || {
            let mut decoder = FrameDecoder::new();
            let mut pending = Vec::new();
            let mut buf = [0u8; 4096];
            let mut next_frame = |stream: &mut UnixStream| loop {
                let mut left = &pending[..];
                if let Some(frame) = decoder.next_frame(&mut left).ok()? {
                    pending = left.to_vec();
                    return Some(frame);
                }
                pending = left.to_vec();
                match stream.read(&mut buf) {
                    Ok(0) | Err(_) => return None,
                    Ok(n) => pending.extend_from_slice(&buf[..n]),
                }
            };
            let Some(hello_frame) = next_frame(&mut theirs) else { return };
            let hello = Hello::decode(&hello_frame.payload).unwrap();
            let _ = theirs.write_all(&encode_hello(&hello.echo(32)));
            let Some(open_frame) = next_frame(&mut theirs) else { return };
            opens.fetch_add(1, Ordering::AcqRel);
            if let Ok(OpenKind::Exec(open)) =
                guesthouse_guest_exec::messages::decode_open(&open_frame.payload)
            {
                *desktop_seen.lock().unwrap() = Some(open.desktop);
            }
            let sid = open_frame.stream_id;
            let _ = theirs.write_all(&encode_frame(FrameType::Stdout, sid, b"v1-ok\n").unwrap());
            let payload = ResultPayload::Exec(ExecResultPayload { exit_code: Some(0), ..Default::default() })
                .encode()
                .unwrap();
            let _ = theirs.write_all(&encode_frame(FrameType::Result, sid, &payload).unwrap());
        });
        Ok(Box::new(ours))
    }

    fn knows_desktop(&self) -> bool {
        self.knows_desktop
    }
}

fn plain_open(cmd: &str, desktop: bool) -> ExecOpen {
    ExecOpen {
        command: cmd.into(),
        args: Vec::new(),
        cwd: None,
        env: Vec::new(),
        admin: false,
        unprivileged: false,
        desktop,
        timeout_ms: Some(10_000),
    }
}

#[test]
fn live_broker_startup_and_away_transition_never_fall_back_until_broker_is_dead() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let vm = make(&context, "vm", "VM", Kind::Linux);
    running(&context, &vm, 40);
    let run_folder = context.run_folder(None);
    let sock = create_dead_agent_sock(&context);

    // 1. Live broker noted in agent-broker.pid: ECONNREFUSED during startup (bind->listen) waits
    //    and succeeds over agent.sock without touching the fallback.
    let mut broker = spawn_noted_broker(&scratch, &run_folder);
    let (fallback, spy) = CountingV1Fallback::new(true);
    let swapped = Arc::new(AtomicBool::new(false));
    let server_handle: Arc<Mutex<Option<thread::JoinHandle<()>>>> = Arc::new(Mutex::new(None));
    let hook_sock = sock.clone();
    let hook_swapped = swapped.clone();
    let hook_handle = server_handle.clone();
    let primary =
        AgentSockConnector::new(context.clone(), vm.clone()).with_after_connect_hook(Arc::new(move || {
            if !hook_swapped.swap(true, Ordering::AcqRel) {
                let _ = fs::remove_file(&hook_sock);
                let listener = UnixListener::bind(&hook_sock).unwrap();
                let handle = thread::spawn(move || serve_one_v2_exec(accept_soon(&listener), b"v2-start\n"));
                *hook_handle.lock().unwrap() = Some(handle);
            }
        }));
    let connector = AgentOrFallback::new(primary, Box::new(fallback));
    let res =
        run_exec(&connector, plain_open("id", false), Output::Kept { limit: 1024 }, &ExecOptions::default());
    server_handle.lock().unwrap().take().unwrap().join().unwrap();
    assert_eq!((res.error(), res.exit_code(), res.stdout.as_str()), (None, Some(0), "v2-start\n"), "{res:?}");
    assert_eq!(spy.connect_calls.load(Ordering::Acquire), 0, "live broker must not fall back during startup");

    // 2. Live broker shutting down a session (ECONNREFUSED -> AwayNote -> next session): stays on
    //    agent.sock and preserves AWAY_FILE / AGENT_BACK_WITHIN without falling back.
    let _ = fs::remove_file(&sock);
    drop(UnixListener::bind(&sock).unwrap());
    let (fallback, spy) = CountingV1Fallback::new(true);
    let hook_step = Arc::new(AtomicUsize::new(0));
    let server_handle: Arc<Mutex<Option<thread::JoinHandle<()>>>> = Arc::new(Mutex::new(None));
    let hook_sock = sock.clone();
    let hook_run = run_folder.clone();
    let hook_handle = server_handle.clone();
    let primary =
        AgentSockConnector::new(context.clone(), vm.clone()).with_after_connect_hook(Arc::new(move || {
            if hook_step.fetch_add(1, Ordering::AcqRel) == 0 {
                // Broker leaves AwayNote and unlinks old socket, then next session binds agent.sock.
                AwayNote::beside(&hook_run).leave();
                let _ = fs::remove_file(&hook_sock);
                let listener = UnixListener::bind(&hook_sock).unwrap();
                let handle = thread::spawn(move || serve_one_v2_exec(accept_soon(&listener), b"v2-next\n"));
                *hook_handle.lock().unwrap() = Some(handle);
            }
        }));
    let connector = AgentOrFallback::new(primary, Box::new(fallback));
    let res =
        run_exec(&connector, plain_open("id", false), Output::Kept { limit: 1024 }, &ExecOptions::default());
    server_handle.lock().unwrap().take().unwrap().join().unwrap();
    let _ = fs::remove_file(notes_beside(&run_folder).join("agent-away"));
    assert_eq!((res.error(), res.exit_code(), res.stdout.as_str()), (None, Some(0), "v2-next\n"), "{res:?}");
    assert_eq!(spy.connect_calls.load(Ordering::Acquire), 0, "away transition must not fall back");

    // 3. Kill the noted broker with SIGKILL, leaving a dead agent.sock: now fallback runs immediately.
    broker.kill();
    // 3a. Even without a noted broker PID, an active AwayNote prevents treating a binding socket as dead.
    let _ = fs::remove_file(&sock);
    drop(UnixListener::bind(&sock).unwrap());
    AwayNote::beside(&run_folder).leave();
    let (fallback, spy) = CountingV1Fallback::new(true);
    let swapped = Arc::new(AtomicBool::new(false));
    let server_handle: Arc<Mutex<Option<thread::JoinHandle<()>>>> = Arc::new(Mutex::new(None));
    let hook_sock = sock.clone();
    let hook_swapped = swapped.clone();
    let hook_handle = server_handle.clone();
    let primary =
        AgentSockConnector::new(context.clone(), vm.clone()).with_after_connect_hook(Arc::new(move || {
            if !hook_swapped.swap(true, Ordering::AcqRel) {
                let _ = fs::remove_file(&hook_sock);
                let listener = UnixListener::bind(&hook_sock).unwrap();
                let handle = thread::spawn(move || serve_one_v2_exec(accept_soon(&listener), b"v2-away\n"));
                *hook_handle.lock().unwrap() = Some(handle);
            }
        }));
    let connector = AgentOrFallback::new(primary, Box::new(fallback));
    let res =
        run_exec(&connector, plain_open("id", false), Output::Kept { limit: 1024 }, &ExecOptions::default());
    server_handle.lock().unwrap().take().unwrap().join().unwrap();
    let _ = fs::remove_file(notes_beside(&run_folder).join("agent-away"));
    assert_eq!((res.error(), res.exit_code(), res.stdout.as_str()), (None, Some(0), "v2-away\n"), "{res:?}");
    assert_eq!(spy.connect_calls.load(Ordering::Acquire), 0, "active AwayNote must not fall back");

    // 3b. With dead broker and no AwayNote, dead agent.sock falls back immediately.
    let _ = fs::remove_file(&sock);
    drop(UnixListener::bind(&sock).unwrap());
    let (fallback, spy) = CountingV1Fallback::new(true);
    let connector = AgentOrFallback::new(AgentSockConnector::new(context, vm), Box::new(fallback));
    let res =
        run_exec(&connector, plain_open("id", false), Output::Kept { limit: 1024 }, &ExecOptions::default());
    assert_eq!((res.error(), res.exit_code(), res.stdout.as_str()), (None, Some(0), "v1-ok\n"), "{res:?}");
    assert_eq!(spy.connect_calls.load(Ordering::Acquire), 1, "killed broker must fall back");
    assert!(sock.exists(), "dead socket must remain on disk");
}

#[test]
fn never_falls_back_after_open_on_live_socket_full_backlog_or_vm_change() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let vm = make(&context, "vm", "VM", Kind::Linux);
    running(&context, &vm, 40);
    context.make_run_folder(None).unwrap();
    let sock = context.run_folder(None).join(AGENT_SOCKET_NAME);

    // 1. Live broker accepts and reads OPEN, then drops (EOF -> ConnectionLost): never falls back,
    //    for exec or cp, with or without --wait.
    for wait in [None, Some(Duration::from_secs(5))] {
        let _ = fs::remove_file(&sock);
        let listener = UnixListener::bind(&sock).unwrap();
        let drop_after_open = thread::spawn(move || {
            let mut peer = accept_soon(&listener);
            let mut buf = [0u8; 4096];
            let _ = peer.read(&mut buf);
            drop(peer);
        });
        let (fallback, spy) = CountingV1Fallback::new(true);
        let connector =
            AgentOrFallback::new(AgentSockConnector::new(context.clone(), vm.clone()), Box::new(fallback));
        let opts = ExecOptions { wait, ..ExecOptions::default() };
        let res = run_exec(&connector, plain_open("id", false), Output::Kept { limit: 1024 }, &opts);
        drop_after_open.join().unwrap();
        assert_eq!(res.error(), Some(ExecError::ConnectionLost), "exec wait={wait:?}: {res:?}");
        assert_eq!(spy.connect_calls.load(Ordering::Acquire), 0, "must never fall back after OPEN");

        let _ = fs::remove_file(&sock);
        let listener = UnixListener::bind(&sock).unwrap();
        let drop_after_open = thread::spawn(move || {
            let mut peer = accept_soon(&listener);
            let mut buf = [0u8; 4096];
            let _ = peer.read(&mut buf);
            drop(peer);
        });
        let (fallback, spy) = CountingV1Fallback::new(true);
        let connector =
            AgentOrFallback::new(AgentSockConnector::new(context.clone(), vm.clone()), Box::new(fallback));
        let cp_opts = CpOptions { wait, ..CpOptions::default() };
        let dst = scratch.path("lost.bin");
        let cp_res = run_cp_get(&connector, "/f", dst.to_str().unwrap(), &cp_opts);
        drop_after_open.join().unwrap();
        assert_eq!(cp_res.error, Some(ExecError::ConnectionLost), "cp_get wait={wait:?}: {cp_res:?}");
        assert_eq!(spy.connect_calls.load(Ordering::Acquire), 0, "cp_get must never fall back after OPEN");

        let _ = fs::remove_file(&sock);
        let listener = UnixListener::bind(&sock).unwrap();
        let drop_after_open = thread::spawn(move || {
            let mut peer = accept_soon(&listener);
            let mut buf = [0u8; 4096];
            let _ = peer.read(&mut buf);
            drop(peer);
        });
        let (fallback, spy) = CountingV1Fallback::new(true);
        let connector =
            AgentOrFallback::new(AgentSockConnector::new(context.clone(), vm.clone()), Box::new(fallback));
        let src = scratch.write("put-lost.bin", b"data");
        let cp_res = run_cp_put(&connector, src.to_str().unwrap(), "/f", &cp_opts);
        drop_after_open.join().unwrap();
        assert_eq!(cp_res.error, Some(ExecError::ConnectionLost), "cp_put wait={wait:?}: {cp_res:?}");
        assert_eq!(spy.connect_calls.load(Ordering::Acquire), 0, "cp_put must never fall back after OPEN");
    }

    // 2. Full listen backlog timing out (WouldBlock, not ConnectionRefused): never falls back.
    {
        let _ = fs::remove_file(&sock);
        let fd = socket_with(
            AddressFamily::UNIX,
            SocketType::STREAM,
            SocketFlags::CLOEXEC | SocketFlags::NONBLOCK,
            None,
        )
        .unwrap();
        bind(&fd, &SocketAddrUnix::new(&sock).unwrap()).unwrap();
        listen(&fd, 1).unwrap();
        let _listener = UnixListener::from(fd);
        let mut held = Vec::new();
        for _ in 0..64 {
            match crate::own_socket::connect_as(&sock, crate::own_socket::Full::Refuse, geteuid()) {
                Ok((stream, _)) => held.push(stream),
                Err(error) if error.kind() == ErrorKind::WouldBlock => break,
                Err(error) => panic!("unexpected backlog fill error: {error}"),
            }
        }
        let (fallback, spy) = CountingV1Fallback::new(true);
        let primary = AgentSockConnector::for_socket(sock.clone(), GuestPathStyle::Posix)
            .with_connect_timeout(Duration::from_millis(25));
        let connector = AgentOrFallback::new(primary, Box::new(fallback));
        let err = connector.connect().err().unwrap();
        assert_eq!(err.error, ExecError::AgentUnreachable, "{err:?}");
        assert!(err.message.contains("Timed out"), "{err:?}");
        assert_eq!(spy.connect_calls.load(Ordering::Acquire), 0, "full backlog must not fall back");
        drop(held);
    }

    // 3. VM run changed while agent.sock was dead: returns VmNotRunning, never falls back.
    {
        let _ = fs::remove_file(&sock);
        drop(UnixListener::bind(&sock).unwrap());
        let (fallback, spy) = CountingV1Fallback::new(true);
        let hook_ctx = context.clone();
        let primary = AgentSockConnector::new(context.clone(), vm.clone())
            .with_after_connect_hook(Arc::new(move || write_stat(&hook_ctx, 40, 'S', 999_999)));
        let connector = AgentOrFallback::new(primary, Box::new(fallback));
        let err = connector.connect().err().unwrap();
        assert_eq!(err.error, ExecError::VmNotRunning, "{err:?}");
        assert!(err.message.contains("after it was asked"), "{err:?}");
        assert_eq!(spy.connect_calls.load(Ordering::Acquire), 0, "changed VM run must not fall back");
    }
}

#[test]
fn dead_agent_sock_desktop_follows_fallback_promise() {
    let scratch = Scratch::new();
    let sock = scratch.path("agent.sock");
    drop(UnixListener::bind(&sock).unwrap());

    // 1. Fallback that does not promise --desktop refuses with StartFailed and sends no OPEN.
    let (fallback, spy) = CountingV1Fallback::new(false);
    let connector = AgentOrFallback::new(
        AgentSockConnector::for_socket(sock.clone(), GuestPathStyle::Posix),
        Box::new(fallback),
    );
    let res = run_exec(
        &connector,
        plain_open("konsole", true),
        Output::Kept { limit: 1024 },
        &ExecOptions::default(),
    );
    assert_eq!(res.error(), Some(ExecError::StartFailed), "{res:?}");
    assert_eq!(res.message.as_deref(), Some(NO_DESKTOP), "{res:?}");
    assert_eq!(spy.connect_calls.load(Ordering::Acquire), 1);
    assert_eq!(spy.open_calls.load(Ordering::Acquire), 0, "must not send OPEN when fallback lacks desktop");

    // 2. Fallback that promises --desktop (like SshExecConnector) sends desktop=true and succeeds.
    let (fallback, spy) = CountingV1Fallback::new(true);
    let connector =
        AgentOrFallback::new(AgentSockConnector::for_socket(sock, GuestPathStyle::Posix), Box::new(fallback));
    let res = run_exec(
        &connector,
        plain_open("konsole", true),
        Output::Kept { limit: 1024 },
        &ExecOptions::default(),
    );
    assert_eq!((res.error(), res.exit_code(), res.stdout.as_str()), (None, Some(0), "v1-ok\n"), "{res:?}");
    assert_eq!(spy.connect_calls.load(Ordering::Acquire), 1);
    assert_eq!(spy.open_calls.load(Ordering::Acquire), 1);
    assert_eq!(*spy.desktop_seen.lock().unwrap(), Some(true));
}
