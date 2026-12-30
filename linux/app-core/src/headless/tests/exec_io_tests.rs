use super::exec_tests::{ScriptedGuestConnector, fast_options, parse_exec, strings};
use super::*;
use crate::guest_exec::SshExecConnector;
use crate::headless::exec::{BoundedFdWriter, ExecMode, SignalRelay, execute};
use crate::testing::act_as_qemu;
use guesthouse_guest_exec::{ExecError, ExecResultPayload, FrameType};
use rustix::fs::{OFlags, fcntl_getfl, fcntl_setfl};
use rustix::io::fcntl_dupfd_cloexec;
use rustix::process::{Pid, Signal, kill_process_group};
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::{self, PipeReader, PipeWriter, Read};
use std::net::{Ipv4Addr, TcpListener};
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command as ProcessCommand, Stdio};
use std::sync::atomic::Ordering;
use std::thread;
use std::time::{Duration, Instant};

fn filled_blocking_pipe() -> (PipeReader, PipeWriter) {
    let (reader, writer) = io::pipe().unwrap();
    let original = fcntl_getfl(&writer).unwrap();
    fcntl_setfl(&writer, original | OFlags::NONBLOCK).unwrap();
    let chunk = [b'x'; 4096];
    let mut filled = 0usize;
    loop {
        match rustix::io::write(&writer, &chunk) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(rustix::io::Errno::AGAIN) => break,
            Err(err) => panic!("unexpected pipe fill error: {err}"),
        }
    }
    assert!(filled > 0, "pipe should accept bytes before filling");
    fcntl_setfl(&writer, original).unwrap();
    assert!(!fcntl_getfl(&writer).unwrap().contains(OFlags::NONBLOCK));
    (reader, writer)
}

#[test]
fn exec_blocked_stderr_pipe_finishes_promptly_on_error_and_exit_code_notice() {
    // 1. Live stderr fills and blocks, guest is cancelled, and final error diagnostic drops
    //    promptly within the bounded budget instead of hanging forever.
    {
        let (pipe_reader, pipe_writer) = filled_blocking_pipe();
        let live_stderr = File::from(fcntl_dupfd_cloexec(&pipe_writer, 0).unwrap());
        let mut diag =
            BoundedFdWriter::new(fcntl_dupfd_cloexec(&pipe_writer, 0).unwrap(), Duration::from_millis(150));
        let connector = ScriptedGuestConnector {
            stdout_chunks: Vec::new(),
            stderr_chunks: vec![vec![b'!'; 4096]],
            result: ExecResultPayload {
                error: Some(ExecError::Cancelled),
                message: Some("cancelled while stderr blocked".into()),
                duration_ms: 20,
                killed_children: true,
                ..Default::default()
            },
            wait_for_cancel: true,
        };
        let options = fast_options();
        let cancel = options.cancel.clone();
        let trigger = thread::spawn(move || {
            thread::sleep(Duration::from_millis(40));
            cancel.store(true, Ordering::Release);
        });

        let args = strings(&["exec", "ubuntu", "--", "noisy"]);
        let req = parse_exec(&args);
        let started = Instant::now();
        let code = execute(
            &connector,
            &req,
            ExecMode::Live {
                stdout: Box::new(io::sink()),
                stderr: Box::new(live_stderr),
                diagnostics: &mut diag,
            },
            &options,
        )
        .unwrap();
        let elapsed = started.elapsed();
        trigger.join().unwrap();

        assert_eq!(code, 130);
        assert!(elapsed < Duration::from_secs(2), "blocked stderr hung for {elapsed:?}");
        assert!(
            !fcntl_getfl(&pipe_writer).unwrap().contains(OFlags::NONBLOCK),
            "O_NONBLOCK must be restored on the stderr file description"
        );
        // Drop reader after `execute` returns so any abandoned `LiveOutput` writer thread exits.
        drop(pipe_reader);
    }

    // 2. Real exit code notice (256 -> 123) on a full, unread stderr pipe finishes promptly.
    {
        let (_pipe_reader, pipe_writer) = filled_blocking_pipe();
        let mut diag =
            BoundedFdWriter::new(fcntl_dupfd_cloexec(&pipe_writer, 0).unwrap(), Duration::from_millis(150));
        let connector = ScriptedGuestConnector::exiting(256);
        let args = strings(&["exec", "ubuntu", "--", "prog"]);
        let req = parse_exec(&args);
        let started = Instant::now();
        let code = execute(
            &connector,
            &req,
            ExecMode::Live {
                stdout: Box::new(io::sink()),
                stderr: Box::new(io::sink()),
                diagnostics: &mut diag,
            },
            &fast_options(),
        )
        .unwrap();
        let elapsed = started.elapsed();
        assert_eq!(code, 123);
        assert!(elapsed < Duration::from_secs(2), "exit-code notice hung for {elapsed:?}");
        assert!(
            !fcntl_getfl(&pipe_writer).unwrap().contains(OFlags::NONBLOCK),
            "O_NONBLOCK must be restored after bounded write timeout"
        );
    }

    // 3. Unblocked stderr pipe still receives the exact diagnostic line and keeps flags intact.
    {
        let (mut pipe_reader, pipe_writer) = io::pipe().unwrap();
        let mut diag =
            BoundedFdWriter::new(fcntl_dupfd_cloexec(&pipe_writer, 0).unwrap(), Duration::from_millis(200));
        let connector = ScriptedGuestConnector::exiting(256);
        let args = strings(&["exec", "ubuntu", "--", "prog"]);
        let req = parse_exec(&args);
        let code = execute(
            &connector,
            &req,
            ExecMode::Live {
                stdout: Box::new(io::sink()),
                stderr: Box::new(io::sink()),
                diagnostics: &mut diag,
            },
            &fast_options(),
        )
        .unwrap();
        assert_eq!(code, 123);
        assert!(!fcntl_getfl(&pipe_writer).unwrap().contains(OFlags::NONBLOCK));
        drop(diag);
        drop(pipe_writer);
        let mut text = String::new();
        pipe_reader.read_to_string(&mut text).unwrap();
        assert_eq!(text, "guesthouse-vm: guest exited with code 256\n");
    }
}

#[test]
fn exec_live_prints_sanitized_message_on_success_via_bounded_stderr() {
    // 1. Exit 0 with a non-empty `result.message` (e.g. `HeldOpen`) emits a sanitized line via
    //    the bounded stderr writer and keeps exit code 0.
    {
        let (mut pipe_reader, pipe_writer) = io::pipe().unwrap();
        let mut diag =
            BoundedFdWriter::new(fcntl_dupfd_cloexec(&pipe_writer, 0).unwrap(), Duration::from_millis(200));
        let connector = ScriptedGuestConnector {
            stdout_chunks: Vec::new(),
            stderr_chunks: Vec::new(),
            result: ExecResultPayload {
                exit_code: Some(0),
                message: Some("the end of the output may be missing \x1b[31m(held open)".into()),
                duration_ms: 4,
                ..Default::default()
            },
            wait_for_cancel: false,
        };
        let args = strings(&["exec", "ubuntu", "--", "prog"]);
        let req = parse_exec(&args);
        let code = execute(
            &connector,
            &req,
            ExecMode::Live {
                stdout: Box::new(io::sink()),
                stderr: Box::new(io::sink()),
                diagnostics: &mut diag,
            },
            &fast_options(),
        )
        .unwrap();
        assert_eq!(code, 0);
        assert!(!fcntl_getfl(&pipe_writer).unwrap().contains(OFlags::NONBLOCK));
        drop(diag);
        drop(pipe_writer);
        let mut text = String::new();
        pipe_reader.read_to_string(&mut text).unwrap();
        assert_eq!(text, "guesthouse-vm: the end of the output may be missing <1b>[31m(held open)\n");
    }

    // 2. Hidden exit code (256 -> 123) with a `result.message` emits both lines.
    {
        let (mut pipe_reader, pipe_writer) = io::pipe().unwrap();
        let mut diag =
            BoundedFdWriter::new(fcntl_dupfd_cloexec(&pipe_writer, 0).unwrap(), Duration::from_millis(200));
        let connector = ScriptedGuestConnector {
            stdout_chunks: Vec::new(),
            stderr_chunks: Vec::new(),
            result: ExecResultPayload {
                exit_code: Some(256),
                message: Some("the end of the output may be missing".into()),
                duration_ms: 4,
                ..Default::default()
            },
            wait_for_cancel: false,
        };
        let args = strings(&["exec", "ubuntu", "--", "prog"]);
        let req = parse_exec(&args);
        let code = execute(
            &connector,
            &req,
            ExecMode::Live {
                stdout: Box::new(io::sink()),
                stderr: Box::new(io::sink()),
                diagnostics: &mut diag,
            },
            &fast_options(),
        )
        .unwrap();
        assert_eq!(code, 123);
        drop(diag);
        drop(pipe_writer);
        let mut text = String::new();
        pipe_reader.read_to_string(&mut text).unwrap();
        assert_eq!(
            text,
            "guesthouse-vm: guest exited with code 256\nguesthouse-vm: the end of the output may be missing\n"
        );
    }

    // 3. Full unread stderr pipe with exit 0 + `result.message` finishes promptly and restores flags.
    {
        let (_pipe_reader, pipe_writer) = filled_blocking_pipe();
        let mut diag =
            BoundedFdWriter::new(fcntl_dupfd_cloexec(&pipe_writer, 0).unwrap(), Duration::from_millis(150));
        let connector = ScriptedGuestConnector {
            stdout_chunks: Vec::new(),
            stderr_chunks: Vec::new(),
            result: ExecResultPayload {
                exit_code: Some(0),
                message: Some("the end of the output may be missing".into()),
                duration_ms: 4,
                ..Default::default()
            },
            wait_for_cancel: false,
        };
        let args = strings(&["exec", "ubuntu", "--", "prog"]);
        let req = parse_exec(&args);
        let started = Instant::now();
        let code = execute(
            &connector,
            &req,
            ExecMode::Live {
                stdout: Box::new(io::sink()),
                stderr: Box::new(io::sink()),
                diagnostics: &mut diag,
            },
            &fast_options(),
        )
        .unwrap();
        assert_eq!(code, 0);
        assert!(started.elapsed() < Duration::from_secs(2));
        assert!(!fcntl_getfl(&pipe_writer).unwrap().contains(OFlags::NONBLOCK));
    }
}

const SIGINT_HELPER_ENV: &str = "GUESTHOUSE_EXEC_SIGINT_HELPER";
const SIGINT_PHASE_ENV: &str = "GUESTHOUSE_EXEC_SIGINT_PHASE";
const SIGINT_READY_ENV: &str = "GUESTHOUSE_EXEC_SIGINT_READY";
const SIGINT_CANCEL_ENV: &str = "GUESTHOUSE_EXEC_SIGINT_CANCEL";
const SIGINT_RESULT_ENV: &str = "GUESTHOUSE_EXEC_SIGINT_RESULT";

/// Subprocess helper run in its own process group by the process-group SIGINT tests below.
#[test]
#[ignore = "a part of another test"]
fn sigint_process_group_helper() {
    if std::env::var_os(SIGINT_HELPER_ENV).is_none() {
        return;
    }
    let phase = std::env::var(SIGINT_PHASE_ENV).unwrap_or_else(|_| "running".into());
    let ready_file = PathBuf::from(std::env::var_os(SIGINT_READY_ENV).unwrap());
    let cancel_file = PathBuf::from(std::env::var_os(SIGINT_CANCEL_ENV).unwrap());
    let result_file = PathBuf::from(std::env::var_os(SIGINT_RESULT_ENV).unwrap());

    // Mirror `guesthouse-vm exec` signal setup.
    guesthouse_relay::signal::watch_for_end().unwrap();

    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let machine = make(&context, "ubuntu", "Ubuntu", Kind::Linux);
    let (key, _) = machine.ssh_files(&context);
    fs::create_dir_all(key.parent().unwrap()).unwrap();
    fs::write(&key, "fake-private-key").unwrap();
    running(&context, &machine, 40);

    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let _qemu = act_as_qemu(&context, &machine, None, &[(22, port)]);
    let agent = scratch.write("host-bin/guesthouse-exec-agent", b"fake-agent-sigint-test");
    let expected_sha: String =
        Sha256::digest(b"fake-agent-sigint-test").iter().map(|byte| format!("{byte:02x}")).collect();

    // Fake `ssh` with default SIGINT disposition: if it shared the foreground process group with
    // this helper, SIGINT would kill it immediately (exit 125 / agent_unreachable or
    // connection_lost) instead of cancelling cleanly (exit 130 / cancelled).
    let fake_ssh_script = format!(
        r#"#!/usr/bin/env python3
import json, os, signal, struct, sys, time

signal.signal(signal.SIGINT, signal.SIG_DFL)
cmd = sys.argv[-1]
phase = {phase:?}

is_check = "sha256sum" in cmd and "mktemp" not in cmd
is_upload = "mktemp" in cmd

if is_check:
    if phase == "check":
        with open({ready:?}, "w") as f:
            f.write(f"{{os.getpid()}} {{os.getpgrp()}}\n")
        time.sleep(30)
        sys.exit(255)
    if phase == "upload":
        sys.exit(1)
    sys.stdout.write("{sha}  /usr/local/lib/guesthouse/exec-agent\n")
    sys.exit(0)

if is_upload:
    if phase == "upload":
        with open({ready:?}, "w") as f:
            f.write(f"{{os.getpid()}} {{os.getpgrp()}}\n")
        time.sleep(30)
        sys.exit(255)
    sys.exit(1)

inp = sys.stdin.buffer
out = sys.stdout.buffer

def read_exact(n):
    buf = b""
    while len(buf) < n:
        chunk = inp.read(n - len(buf))
        if not chunk:
            return None
        buf += chunk
    return buf

def read_frame():
    hdr = read_exact(9)
    if hdr is None:
        return None
    length, ftype, sid = struct.unpack("<IBI", hdr)
    payload = read_exact(length)
    if payload is None:
        return None
    return ftype, sid, payload

def send_frame(ftype, sid, payload):
    out.write(struct.pack("<IBI", len(payload), ftype, sid) + payload)
    out.flush()

frame = read_frame()
assert frame is not None and frame[0] == {hello_type}
send_frame({hello_type}, 0, frame[2][0:17] + struct.pack("<I", 32))

frame = read_frame()
assert frame is not None and frame[0] == {open_type}
sid = frame[1]

with open({ready:?}, "w") as f:
    f.write(f"{{os.getpid()}} {{os.getpgrp()}}\n")

cancel = read_frame()
if cancel is None or cancel[0] != {cancel_type}:
    sys.exit(1)

with open({cancel:?}, "w") as f:
    f.write("cancelled\n")

res = json.dumps({{
    "kind": "exec",
    "error": "cancelled",
    "message": "cancelled in guest",
    "duration_ms": 15,
    "killed_children": True,
}}).encode()
send_frame({result_type}, sid, res)
sys.exit(0)
"#,
        phase = phase,
        sha = expected_sha,
        hello_type = FrameType::Hello as u8,
        open_type = FrameType::Open as u8,
        cancel_type = FrameType::Cancel as u8,
        result_type = FrameType::Result as u8,
        ready = ready_file.to_str().unwrap(),
        cancel = cancel_file.to_str().unwrap(),
    );
    let fake_ssh = scratch.program("sigint-fake-ssh", &fake_ssh_script);
    let options = fast_options();
    let _relay = SignalRelay::start(options.cancel.clone());
    let connector = SshExecConnector::new(context, machine)
        .with_cancel(options.cancel.clone())
        .with_ssh_program(fake_ssh)
        .with_agent_binary(agent);

    let args = strings(&["exec", "ubuntu", "--json", "--", "sleep", "60"]);
    let req = parse_exec(&args);
    let mut out = Vec::new();
    let code = execute(&connector, &req, ExecMode::Json { out: &mut out, limit: 1024 }, &options).unwrap();
    let record = serde_json::json!({
        "code": code,
        "json": String::from_utf8(out).unwrap(),
    });
    fs::write(&result_file, record.to_string()).unwrap();
    drop(listener);
}

fn run_sigint_phase(phase: &str) -> (serde_json::Value, Option<String>) {
    let scratch = Scratch::new();
    let ready_file = scratch.path("ready");
    let cancel_file = scratch.path("cancel");
    let result_file = scratch.path("result.json");

    let mut helper = ProcessCommand::new(std::env::current_exe().unwrap())
        .args([
            "--ignored",
            "--exact",
            "headless::tests::exec_io_tests::sigint_process_group_helper",
            "--nocapture",
        ])
        .env(SIGINT_HELPER_ENV, "1")
        .env(SIGINT_PHASE_ENV, phase)
        .env(SIGINT_READY_ENV, &ready_file)
        .env(SIGINT_CANCEL_ENV, &cancel_file)
        .env(SIGINT_RESULT_ENV, &result_file)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .spawn()
        .unwrap();

    let helper_pid = helper.id();
    let deadline = Instant::now() + Duration::from_secs(5);
    let (ssh_pid, ssh_pgid) = loop {
        if let Ok(text) = fs::read_to_string(&ready_file) {
            let parts: Vec<&str> = text.split_whitespace().collect();
            if parts.len() == 2
                && let (Ok(pid), Ok(pgid)) = (parts[0].parse::<u32>(), parts[1].parse::<u32>())
            {
                break (pid, pgid);
            }
        }
        if let Some(status) = helper.try_wait().unwrap() {
            let output = helper.wait_with_output().unwrap();
            panic!(
                "helper ({phase}) exited before ssh became ready ({status}): stdout={}, stderr={}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
        assert!(Instant::now() < deadline, "timed out waiting for fake ssh ({phase})");
        thread::sleep(Duration::from_millis(10));
    };

    assert_eq!(ssh_pgid, ssh_pid, "ssh child ({phase}) must lead its own process group");
    assert_ne!(ssh_pgid, helper_pid, "ssh child ({phase}) must not share guesthouse-vm's process group");

    // Send a real terminal-style SIGINT to the helper's entire process group.
    let helper_pgid = Pid::from_raw(i32::try_from(helper_pid).unwrap()).unwrap();
    kill_process_group(helper_pgid, Signal::INT).unwrap();

    let wait_deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if helper.try_wait().unwrap().is_some() {
            break;
        }
        if Instant::now() >= wait_deadline {
            let _ = kill_process_group(helper_pgid, Signal::KILL);
            let _ = helper.wait();
            panic!("helper ({phase}) did not exit promptly after process-group SIGINT");
        }
        thread::sleep(Duration::from_millis(10));
    }

    let output = helper.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "helper ({phase}) failed ({}): stdout={}, stderr={}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    let record: serde_json::Value = serde_json::from_slice(&fs::read(&result_file).unwrap()).unwrap();
    (record, fs::read_to_string(&cancel_file).ok())
}

#[test]
fn exec_sigint_to_process_group_cancels_cleanly_with_exit_130() {
    let (record, cancel_note) = run_sigint_phase("running");
    assert_eq!(record["code"], 130, "SIGINT must exit 130 (cancelled), not 125: {record}");
    let exec_json: serde_json::Value = serde_json::from_str(record["json"].as_str().unwrap().trim()).unwrap();
    assert_eq!(exec_json["error"], "cancelled", "{exec_json}");
    assert_eq!(exec_json["exit_code"], serde_json::Value::Null);
    assert_eq!(exec_json["killed_children"], true);
    assert_eq!(cancel_note.as_deref().map(str::trim), Some("cancelled"));
}

#[test]
fn exec_sigint_during_ssh_check_and_upload_cancels_with_exit_130() {
    for phase in ["check", "upload"] {
        let (record, cancel_note) = run_sigint_phase(phase);
        assert_eq!(
            record["code"], 130,
            "SIGINT during SSH {phase} must exit 130 (cancelled), not 125: {record}"
        );
        let exec_json: serde_json::Value =
            serde_json::from_str(record["json"].as_str().unwrap().trim()).unwrap();
        assert_eq!(exec_json["error"], "cancelled", "phase {phase}: {exec_json}");
        assert_eq!(exec_json["exit_code"], serde_json::Value::Null);
        assert!(cancel_note.is_none(), "phase {phase} should never reach agent launch");
    }
}

fn spawn_one_shot_v2_broker(socket_path: &std::path::Path) -> thread::JoinHandle<()> {
    use guesthouse_guest_exec::v2::{CLIENT_STREAM_ID, OpenRequestV2, V2FrameDecoder};
    use guesthouse_guest_exec::{FrameType, encode_frame};
    use std::io::Write;
    use std::os::unix::net::UnixListener;

    let listener = UnixListener::bind(socket_path).unwrap();
    thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut decoder = V2FrameDecoder::new();
        let mut pending = Vec::new();
        let mut read_next = |stream: &mut std::os::unix::net::UnixStream| {
            loop {
                let mut left = &pending[..];
                if let Some(frame) = decoder.next_frame(&mut left).unwrap() {
                    pending = left.to_vec();
                    return frame;
                }
                pending = left.to_vec();
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).unwrap();
                assert!(n > 0, "unexpected client EOF");
                pending.extend_from_slice(&buf[..n]);
            }
        };
        let open = read_next(&mut stream);
        assert_eq!(open.kind, FrameType::Open, "v2 broker expects OPEN without HELLO");
        assert_eq!(open.stream_id, CLIENT_STREAM_ID);
        let req: OpenRequestV2 = serde_json::from_slice(&open.payload).unwrap();
        match req {
            OpenRequestV2::Exec { argv, .. } => {
                let line = format!("v2:{}\n", argv.join(" "));
                let _ = stream
                    .write_all(&encode_frame(FrameType::Stdout, CLIENT_STREAM_ID, line.as_bytes()).unwrap());
                let res = br#"{"exit_code":0,"error":null,"duration_ms":3,"stdout":"","stderr":"","truncated":false}"#;
                let _ = stream.write_all(&encode_frame(FrameType::Result, CLIENT_STREAM_ID, res).unwrap());
            }
            OpenRequestV2::CpOut { .. } => {
                let _ =
                    stream.write_all(&encode_frame(FrameType::Data, CLIENT_STREAM_ID, b"v2-file").unwrap());
                let _ = stream.write_all(&encode_frame(FrameType::Data, CLIENT_STREAM_ID, &[]).unwrap());
                let res = br#"{"bytes":7,"error":null}"#;
                let _ = stream.write_all(&encode_frame(FrameType::Result, CLIENT_STREAM_ID, res).unwrap());
            }
            OpenRequestV2::CpIn { .. } => {
                let mut total = 0u64;
                loop {
                    let frame = read_next(&mut stream);
                    assert_eq!(frame.kind, FrameType::Data);
                    if frame.payload.is_empty() {
                        break;
                    }
                    total += frame.payload.len() as u64;
                }
                let res = format!(r#"{{"bytes":{total},"error":null}}"#);
                let _ = stream
                    .write_all(&encode_frame(FrameType::Result, CLIENT_STREAM_ID, res.as_bytes()).unwrap());
            }
        }
    })
}

#[test]
fn headless_connector_for_prefers_ready_agent_sock_and_falls_back_otherwise() {
    use crate::guest_exec::WireMode;
    use crate::headless::exec::connector_for;
    use crate::slots;
    use guesthouse_guest_exec::v2::AGENT_SOCKET_NAME;
    use std::os::unix::fs::symlink;
    use std::os::unix::net::UnixListener;
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;

    // 1. Running Windows, Linux, and Plain VMs all prefer a valid `<run_dir>/agent.sock` (v2).
    for (id, kind) in [("win-v2", Kind::Windows), ("linux-v2", Kind::Linux), ("plain-v2", Kind::Plain)] {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let machine = make(&context, id, id, kind);
        running(&context, &machine, 40);
        context.make_run_folder(None).unwrap();
        let sock = context.run_folder(None).join(AGENT_SOCKET_NAME);
        let broker = spawn_one_shot_v2_broker(&sock);

        let selected = connector_for(context.clone(), machine.clone(), Arc::new(AtomicBool::new(false)));
        assert_eq!(selected.wire_mode(), WireMode::V2Broker, "{id} should pick agent.sock v2");

        let mut out = Vec::new();
        let code =
            run_with_exit(&context, &strings(&["exec", id, "--json", "--", "echo", "hi"]), &mut out).unwrap();
        broker.join().unwrap();
        assert_eq!(code, 0, "{id}");
        let parsed: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(parsed["exit_code"], 0);
        assert_eq!(parsed["stdout"], "v2:echo hi\n");

        // Also confirm `cp` routes over `agent.sock` v2 for the same machine.
        let _ = fs::remove_file(&sock);
        let cp_broker = spawn_one_shot_v2_broker(&sock);
        let dst = scratch.path(&format!("{id}-out.txt"));
        let mut cp_out = Vec::new();
        let cp_code = run_with_exit(
            &context,
            &strings(&["cp", "--json", &format!("{id}:/remote.txt"), dst.to_str().unwrap()]),
            &mut cp_out,
        )
        .unwrap();
        cp_broker.join().unwrap();
        assert_eq!(cp_code, 0, "{id} cp");
        assert_eq!(fs::read(&dst).unwrap(), b"v2-file");
    }

    // 2. Non-zero slot (slot 2): routes to `<run-2>/agent.sock` cleanly.
    {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let machine = make(&context, "slot2-vm", "Slot2", Kind::Plain);
        let slot2 = slots::number(2);
        context.make_run_folder(Some(slot2)).unwrap();
        let qemu = context.paths.qemu.display().to_string();
        let monitor = format!("unix:{}/qmp.sock,server=on", context.run_folder(Some(slot2)).display());
        let disk = format!("file={},format=qcow2", machine.disk);
        fake_process(&context, 52, &[&qemu, "-qmp", &monitor, &disk], &[], "");
        let sock2 = context.run_folder(Some(slot2)).join(AGENT_SOCKET_NAME);
        let broker = spawn_one_shot_v2_broker(&sock2);

        let selected = connector_for(context.clone(), machine, Arc::new(AtomicBool::new(false)));
        assert_eq!(selected.wire_mode(), WireMode::V2Broker);
        let mut out = Vec::new();
        let code =
            run_with_exit(&context, &strings(&["exec", "slot2-vm", "--json", "--", "id"]), &mut out).unwrap();
        broker.join().unwrap();
        assert_eq!(code, 0);
        let parsed: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(parsed["stdout"], "v2:id\n");
    }

    // 3. Fallback when agent.sock is missing, a regular file, a symlink, or VM is stopped.
    for kind in [Kind::Windows, Kind::Linux, Kind::Plain] {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let machine = make(&context, "fb", "Fallback", kind);
        context.make_run_folder(None).unwrap();
        let sock = context.run_folder(None).join(AGENT_SOCKET_NAME);

        // Stopped VM with real socket -> falls back to V1Direct.
        let listener = UnixListener::bind(&sock).unwrap();
        listener.set_nonblocking(true).unwrap();
        let stopped_conn = connector_for(context.clone(), machine.clone(), Arc::new(AtomicBool::new(false)));
        assert_eq!(stopped_conn.wire_mode(), WireMode::V1Direct, "stopped {kind:?} must fall back");
        drop(listener);
        let _ = fs::remove_file(&sock);

        running(&context, &machine, 40);

        // Missing socket -> V1Direct fallback.
        let missing_conn = connector_for(context.clone(), machine.clone(), Arc::new(AtomicBool::new(false)));
        assert_eq!(missing_conn.wire_mode(), WireMode::V1Direct, "missing sock {kind:?}");

        // Missing between two of the guest's agents -> `agent.sock` v2, where the next one is waited for.
        crate::agent_broker::AwayNote::beside(&context.run_folder(None)).leave();
        let between = connector_for(context.clone(), machine.clone(), Arc::new(AtomicBool::new(false)));
        assert_eq!(between.wire_mode(), WireMode::V2Broker, "between two agents {kind:?}");
        crate::agent_broker::stop(&context.run_folder(None));

        // Regular file -> V1Direct fallback.
        fs::write(&sock, b"regular").unwrap();
        let file_conn = connector_for(context.clone(), machine.clone(), Arc::new(AtomicBool::new(false)));
        assert_eq!(file_conn.wire_mode(), WireMode::V1Direct, "regular file {kind:?}");
        let _ = fs::remove_file(&sock);

        // Symlink to a real listening socket -> V1Direct fallback, target listener never dialed.
        let elsewhere = scratch.path("elsewhere.sock");
        let elsewhere_listener = UnixListener::bind(&elsewhere).unwrap();
        elsewhere_listener.set_nonblocking(true).unwrap();
        symlink(&elsewhere, &sock).unwrap();
        let link_conn = connector_for(context.clone(), machine.clone(), Arc::new(AtomicBool::new(false)));
        assert_eq!(link_conn.wire_mode(), WireMode::V1Direct, "symlink {kind:?}");
        assert_eq!(elsewhere_listener.accept().unwrap_err().kind(), io::ErrorKind::WouldBlock);
    }
}

#[test]
fn exec_env_without_value_reads_from_host_environment() {
    use crate::guest_exec::connect::{ConnectError, GuestConnector, GuestStream};
    use crate::headless::exec::execute_with_env;
    use guesthouse_guest_exec::frame::encode_hello;
    use guesthouse_guest_exec::{FrameDecoder, FrameType, Hello, OpenKind, ResultPayload, encode_frame};
    use std::collections::BTreeMap;
    use std::env::VarError;
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;
    use std::os::unix::net::UnixStream;
    use std::sync::{Arc, Mutex};

    struct NeverConnect;
    impl GuestConnector for NeverConnect {
        fn connect(&self) -> std::result::Result<Box<dyn GuestStream>, ConnectError> {
            panic!("connector must not be called when --env lookup fails");
        }
    }

    struct CaptureEnvConnector(Arc<Mutex<Vec<(String, String)>>>);
    impl GuestConnector for CaptureEnvConnector {
        fn connect(&self) -> std::result::Result<Box<dyn GuestStream>, ConnectError> {
            let (client_end, mut guest_end) = UnixStream::pair()?;
            let seen = Arc::clone(&self.0);
            thread::spawn(move || {
                let mut decoder = FrameDecoder::new();
                let mut pending = Vec::new();
                let mut next = |stream: &mut UnixStream| loop {
                    let mut left = &pending[..];
                    if let Some(frame) = decoder.next_frame(&mut left).unwrap() {
                        pending = left.to_vec();
                        return frame;
                    }
                    pending = left.to_vec();
                    let mut chunk = [0u8; 4096];
                    let n = stream.read(&mut chunk).unwrap();
                    assert!(n > 0);
                    pending.extend_from_slice(&chunk[..n]);
                };
                let hello = Hello::decode(&next(&mut guest_end).payload).unwrap();
                guest_end.write_all(&encode_hello(&hello.echo(32))).unwrap();
                let open_frame = next(&mut guest_end);
                let OpenKind::Exec(open) =
                    guesthouse_guest_exec::messages::decode_open(&open_frame.payload).unwrap()
                else {
                    panic!("expected Exec open");
                };
                *seen.lock().unwrap() = open.env;
                let payload = ResultPayload::Exec(ExecResultPayload {
                    exit_code: Some(0),
                    duration_ms: 1,
                    ..Default::default()
                })
                .encode()
                .unwrap();
                guest_end
                    .write_all(&encode_frame(FrameType::Result, open_frame.stream_id, &payload).unwrap())
                    .unwrap();
            });
            Ok(Box::new(client_end))
        }
    }

    let env_map = BTreeMap::from([
        ("API_TOKEN", Ok("hunter2".to_owned())),
        ("EMPTY_HOST", Ok(String::new())),
        ("BAD_UTF8", Err(VarError::NotUnicode(OsString::from_vec(b"sec\xffret".to_vec())))),
    ]);
    let lookup = |key: &str| env_map.get(key).cloned().unwrap_or(Err(VarError::NotPresent));

    // 1. --env K reads from the host environment and preserves ordering alongside --env K=V.
    let captured = Arc::new(Mutex::new(Vec::new()));
    let args = strings(&[
        "exec",
        "ubuntu",
        "--json",
        "--env",
        "API_TOKEN=initial",
        "--env",
        "API_TOKEN",
        "--env",
        "EMPTY_HOST",
        "--env",
        "PLAIN=1",
        "--",
        "env",
    ]);
    let req = parse_exec(&args);
    let mut out = Vec::new();
    let code = execute_with_env(
        &CaptureEnvConnector(Arc::clone(&captured)),
        &req,
        ExecMode::Json { out: &mut out, limit: 1024 },
        &fast_options(),
        lookup,
    )
    .unwrap();
    assert_eq!(code, 0);
    assert_eq!(
        *captured.lock().unwrap(),
        vec![
            ("API_TOKEN".into(), "initial".into()),
            ("API_TOKEN".into(), "hunter2".into()),
            ("EMPTY_HOST".into(), String::new()),
            ("PLAIN".into(), "1".into()),
        ]
    );

    // 2. Missing variable fails before connecting, in both --json and live modes.
    let missing_json_args = strings(&["exec", "ubuntu", "--json", "--env", "MISSING_KEY", "--", "true"]);
    let mut out = Vec::new();
    let code = execute_with_env(
        &NeverConnect,
        &parse_exec(&missing_json_args),
        ExecMode::Json { out: &mut out, limit: 1024 },
        &fast_options(),
        lookup,
    )
    .unwrap();
    assert_eq!(code, 125);
    let parsed: serde_json::Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(parsed["error"], "start_failed");
    assert_eq!(parsed["exit_code"], serde_json::Value::Null);
    assert_eq!(parsed["message"], "--env MISSING_KEY: not set in the environment.");

    let missing_live_args = strings(&["exec", "ubuntu", "--env", "MISSING_KEY", "--", "true"]);
    let mut diag = Vec::new();
    let code = execute_with_env(
        &NeverConnect,
        &parse_exec(&missing_live_args),
        ExecMode::Live { stdout: Box::new(io::sink()), stderr: Box::new(io::sink()), diagnostics: &mut diag },
        &fast_options(),
        lookup,
    )
    .unwrap();
    assert_eq!(code, 125);
    let diag_text = String::from_utf8(diag).unwrap();
    assert!(diag_text.contains("MISSING_KEY") && diag_text.contains("not set"), "{diag_text:?}");

    // 3. Non-UTF-8 value fails without leaking raw secret bytes.
    let bad_utf8_args = strings(&["exec", "ubuntu", "--json", "--env", "BAD_UTF8", "--", "true"]);
    let mut out = Vec::new();
    let code = execute_with_env(
        &NeverConnect,
        &parse_exec(&bad_utf8_args),
        ExecMode::Json { out: &mut out, limit: 1024 },
        &fast_options(),
        lookup,
    )
    .unwrap();
    assert_eq!(code, 125);
    let text = String::from_utf8(out).unwrap();
    assert!(!text.contains("sec") && !text.contains("ret"), "non-UTF-8 secret leaked: {text}");
    let parsed: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(parsed["error"], "start_failed");
    assert_eq!(parsed["message"], "--env BAD_UTF8: value is not valid UTF-8.");

    // 4. Real process environment path via `to_open()` (PATH is set; a unique name is unset).
    let set_args = strings(&["exec", "ubuntu", "--env", "PATH", "--", "env"]);
    let open = parse_exec(&set_args).to_open().unwrap();
    assert_eq!(open.env, vec![("PATH".to_owned(), std::env::var("PATH").unwrap())]);

    let unset_args = strings(&["exec", "ubuntu", "--env", "GUESTHOUSE_TEST_UNSET_ENV_KEY_9F3A", "--", "env"]);
    let err = parse_exec(&unset_args).to_open().unwrap_err();
    assert!(err.contains("GUESTHOUSE_TEST_UNSET_ENV_KEY_9F3A") && err.contains("not set"), "{err}");
    assert!(USAGE.contains("--env K|K=V"));
}
