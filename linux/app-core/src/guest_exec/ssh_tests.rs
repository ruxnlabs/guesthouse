use super::ssh::{
    CHECK_AGENT_COMMAND, EXEC_AGENT_ENV, INSTALL_AGENT_COMMAND, LAUNCH_AGENT_COMMAND, SshExecConnector,
    SshStream, find_agent_binary,
};
use super::*;
use crate::context::Context;
use crate::guest_exec::tests::{command, quick};
use crate::machine::{Kind, Machine};
use crate::processes::stand_in::fake_process;
use crate::slots;
use crate::testing::{ActingQemu, Scratch, UnheardPort, act_as_qemu, scratch_context};
use guesthouse_guest_exec::{ExecError, ExecOpen, map_cli_exit_code};
use rustix::process::getpgrp;
use sha2::{Digest, Sha256};
use std::fs;
use std::io::{ErrorKind, Read, Write};
use std::net::{Ipv4Addr, TcpListener};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

fn make_machine(context: &Context, id: &str, kind: Kind) -> Machine {
    let machine = Machine { kind, ..Machine::new(id, id, &format!("/d/{id}.qcow2"), "/v") };
    fs::create_dir_all(machine.folder(context)).unwrap();
    machine.save(context).unwrap();
    machine
}

fn mark_running(context: &Context, machine: &Machine, pid: u32, slot: Option<u8>) {
    let slot_obj = slot.map(slots::number);
    let qemu = context.paths.qemu.display().to_string();
    let monitor = format!("unix:{}/qmp.sock,server=on", context.run_folder(slot_obj).display());
    let disk = format!("file={},format=qcow2", machine.disk);
    fake_process(context, pid, &[&qemu, "-qmp", &monitor, &disk], &[], "");
}

fn running_linux_with_ssh(
    scratch: &Scratch,
    context: &Context,
    id: &str,
) -> (Machine, ActingQemu, TcpListener, u16, PathBuf) {
    let machine = make_machine(context, id, Kind::Linux);
    let (key, _) = machine.ssh_files(context);
    fs::create_dir_all(key.parent().unwrap()).unwrap();
    fs::write(&key, "fake-private-key").unwrap();
    mark_running(context, &machine, 40, None);
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let host_port = listener.local_addr().unwrap().port();
    let qemu = act_as_qemu(context, &machine, None, &[(22, host_port)]);
    let agent = scratch.write("host-bin/guesthouse-exec-agent", b"fake-agent-elf-v1");
    (machine, qemu, listener, host_port, agent)
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().map(|byte| format!("{byte:02x}")).collect()
}

struct SharedBuf(Arc<Mutex<Vec<u8>>>);

impl Write for SharedBuf {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[test]
fn stopped_machine_reports_vm_not_running() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let machine = make_machine(&context, "ubuntu", Kind::Linux);
    let connector = SshExecConnector::new(context, machine);
    let error = connector.connect().err().expect("stopped VM must fail");
    assert_eq!(error.error, ExecError::VmNotRunning);
    assert!(error.message.contains("not running"), "{error:?}");
}

#[test]
fn plain_and_windows_machines_report_no_guest_agent() {
    for kind in [Kind::Plain, Kind::Windows] {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let machine = make_machine(&context, "box", kind);
        mark_running(&context, &machine, 40, None);
        let connector = SshExecConnector::new(context, machine);
        let error = connector.connect().err().expect("non-Linux VM must fail");
        assert_eq!(error.error, ExecError::AgentUnreachable);
        assert_eq!(error.message, "No guest agent is available for this machine.");
    }
}

#[test]
fn missing_ssh_key_or_unverified_forward_reports_agent_unreachable() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let machine = make_machine(&context, "ubuntu", Kind::Linux);
    mark_running(&context, &machine, 40, None);

    // No SSH key file yet.
    let err = SshExecConnector::new(context.clone(), machine.clone()).connect().err().unwrap();
    assert_eq!(err.error, ExecError::AgentUnreachable);
    assert!(err.message.contains("no SSH key"), "{err:?}");

    // With SSH key, but no QMP monitor answering.
    let (key, _) = machine.ssh_files(&context);
    fs::create_dir_all(key.parent().unwrap()).unwrap();
    fs::write(&key, "fake-key").unwrap();
    let err = SshExecConnector::new(context.clone(), machine.clone()).connect().err().unwrap();
    assert_eq!(err.error, ExecError::AgentUnreachable);
    assert!(err.message.contains("SSH port"), "{err:?}");

    // With QMP monitor answering, but no guest port 22 forward.
    let _qemu = act_as_qemu(&context, &machine, None, &[(8765, 41234)]);
    let err = SshExecConnector::new(context, machine).connect().err().unwrap();
    assert_eq!(err.error, ExecError::AgentUnreachable);
    assert!(err.message.contains("no forwarded SSH port"), "{err:?}");
}

#[test]
fn agent_binary_discovery_honors_explicit_env_and_sibling_order() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let explicit = scratch.write("explicit/guesthouse-exec-agent", b"a");
    let env_bin = scratch.write("env/guesthouse-exec-agent", b"b");
    let sibling_exe = scratch.write("target/debug/deps/test-bin", b"");
    let target_bin = scratch.write("target/debug/guesthouse-exec-agent", b"c");

    // Explicit wins over everything.
    assert_eq!(
        find_agent_binary(Some(&explicit), Some(&env_bin), &context, Some(&sibling_exe)).unwrap(),
        explicit
    );
    // Bad explicit fails instead of silently falling back.
    let missing = scratch.path("nope");
    assert_eq!(
        find_agent_binary(Some(&missing), Some(&env_bin), &context, Some(&sibling_exe)).unwrap_err().error,
        ExecError::AgentUnreachable
    );
    // Env override wins over search dirs; invalid env fails clearly.
    assert_eq!(find_agent_binary(None, Some(&env_bin), &context, Some(&sibling_exe)).unwrap(), env_bin);
    let env_err = find_agent_binary(None, Some(&missing), &context, Some(&sibling_exe)).unwrap_err();
    assert!(env_err.message.contains(EXEC_AGENT_ENV), "{env_err:?}");
    // Falls back to Cargo target dir beside `deps/`.
    assert_eq!(find_agent_binary(None, None, &context, Some(&sibling_exe)).unwrap(), target_bin);
    // Program binaries dir wins over current_exe sibling.
    let bundled = context.paths.binaries.join("guesthouse-exec-agent");
    fs::create_dir_all(bundled.parent().unwrap()).unwrap();
    fs::write(&bundled, b"d").unwrap();
    assert_eq!(find_agent_binary(None, None, &context, Some(&sibling_exe)).unwrap(), bundled);
}

/// Fake `ssh` Python script that handles executable+`sha256sum`, verified `mktemp/install`, and the
/// framed v1 launch.
fn write_fake_ssh_responder(
    scratch: &Scratch,
    state_dir: &Path,
    stdout_hex: &str,
    stderr_noise: &str,
    launch_fail_stderr: Option<&str>,
) -> PathBuf {
    let script = format!(
        r#"#!/usr/bin/env python3
import hashlib, json, os, struct, sys

state = {state_dir:?}
os.makedirs(state, exist_ok=True)
cmd = sys.argv[-1]
with open(os.path.join(state, "invocations.log"), "a") as log:
    log.write(json.dumps(sys.argv[1:]) + "\n")

agent_copy = os.path.join(state, "guest-exec-agent")

if cmd == {check_cmd:?}:
    if not (os.path.isfile(agent_copy) and os.access(agent_copy, os.X_OK)):
        sys.exit(1)
    h = hashlib.sha256(open(agent_copy, "rb").read()).hexdigest()
    sys.stdout.write(f"{{h}}  /usr/local/lib/guesthouse/exec-agent\n")
    sys.exit(0)

if cmd == {install_cmd:?}:
    raw = sys.stdin.buffer.read()
    expected_bytes, sep, data = raw.partition(b"\n")
    if not sep:
        sys.stderr.write("missing expected sha256 header\n")
        sys.exit(1)
    expected = expected_bytes.decode("ascii", errors="replace").strip()
    h = hashlib.sha256(data).hexdigest()
    if not expected or h != expected:
        sys.stderr.write(f"checksum mismatch: got {{h}}\n")
        sys.exit(1)
    tmp = agent_copy + ".tmp"
    with open(tmp, "wb") as f:
        f.write(data)
    os.chmod(tmp, 0o755)
    os.replace(tmp, agent_copy)
    sys.stdout.write(f"{{h}}\n")
    sys.exit(0)

if cmd == {launch_cmd:?}:
    fail_mode = {fail_mode}
    if fail_mode is not None:
        sys.stderr.write(fail_mode + "\n")
        sys.stderr.flush()
        sys.exit(255)

    # Emit loud diagnostics on stderr to prove stderr never corrupts binary framed stdout.
    sys.stderr.write({stderr_noise:?})
    sys.stderr.flush()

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
    assert frame is not None and frame[0] == 1, f"expected HELLO, got {{frame}}"
    # Echo HELLO with max_streams = 32
    version = frame[2][0:1]
    magic = frame[2][1:9]
    session_id = frame[2][9:17]
    send_frame(1, 0, version + magic + session_id + struct.pack("<I", 32))

    # Read OPEN
    frame = read_frame()
    assert frame is not None and frame[0] == 2, f"expected OPEN, got {{frame}}"
    sid = frame[1]
    raw_bytes = bytes.fromhex({stdout_hex:?})
    send_frame(3, sid, raw_bytes)
    sys.stderr.write("trailing ssh stderr diagnostics\n" * 400)
    sys.stderr.flush()
    res = json.dumps({{"kind": "exec", "exit_code": 0, "duration_ms": 7, "killed_children": False}}).encode()
    send_frame(7, sid, res)
    sys.exit(0)

sys.stderr.write(f"unexpected remote command: {{cmd}}\n")
sys.exit(255)
"#,
        state_dir = state_dir.to_str().unwrap(),
        check_cmd = CHECK_AGENT_COMMAND,
        install_cmd = INSTALL_AGENT_COMMAND,
        launch_cmd = LAUNCH_AGENT_COMMAND,
        fail_mode = match launch_fail_stderr {
            Some(text) => format!("{text:?}"),
            None => "None".to_owned(),
        },
        stderr_noise = stderr_noise,
        stdout_hex = stdout_hex,
    );
    scratch.program("fake-ssh", &script)
}

#[test]
fn agent_sync_and_framed_binary_stdout_isolate_ssh_stderr() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let (machine, _qemu, _listener, host_port, agent) = running_linux_with_ssh(&scratch, &context, "ubuntu");
    let state = scratch.path("ssh-state");

    // Every single byte 0x00..=0xFF plus invalid UTF-8 and terminal escapes.
    let mut payload: Vec<u8> = (0u8..=255).collect();
    payload.extend_from_slice(&[0xFF, 0xFE, 0x1B, b'[', b'3', b'1', b'm', 0x00]);
    let payload_hex: String = payload.iter().map(|b| format!("{b:02x}")).collect();
    let fake_ssh = write_fake_ssh_responder(
        &scratch,
        &state,
        &payload_hex,
        "Warning: noisy ssh banner on stderr\n",
        None,
    );

    let connector =
        SshExecConnector::new(context, machine).with_ssh_program(fake_ssh).with_agent_binary(agent.clone());

    // First run: guest agent is missing, so check -> upload -> launch (3 SSH invocations).
    let stdout = Arc::new(Mutex::new(Vec::new()));
    let stderr = Arc::new(Mutex::new(Vec::new()));
    let result = run_exec(
        &connector,
        command("dump-bytes", &[]),
        Output::Live {
            stdout: Box::new(SharedBuf(stdout.clone())),
            stderr: Box::new(SharedBuf(stderr.clone())),
        },
        &quick(),
    );
    assert_eq!(result.exit_code(), Some(0), "{result:?}");
    assert_eq!(result.error(), None);
    assert_eq!(*stdout.lock().unwrap(), payload, "binary stdout must pass byte-for-byte unchanged");
    assert!(stderr.lock().unwrap().is_empty(), "SSH stderr must never leak into guest stderr");

    let uploaded = fs::read(state.join("guest-exec-agent")).unwrap();
    assert_eq!(sha256_hex(&uploaded), sha256_hex(&fs::read(&agent).unwrap()));

    let port_str = host_port.to_string();
    let invocations: Vec<Vec<String>> = fs::read_to_string(state.join("invocations.log"))
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(invocations.len(), 3, "check + install + launch: {invocations:?}");
    for args in &invocations {
        for flag in [
            "-F",
            "/dev/null",
            "IdentitiesOnly=yes",
            "IdentityAgent=none",
            "BatchMode=yes",
            "RequestTTY=no",
            "ControlPath=none",
            "LogLevel=ERROR",
            port_str.as_str(),
            "root@127.0.0.1",
        ] {
            assert!(args.iter().any(|word| word == flag), "missing {flag} in {args:?}");
        }
    }
    assert_eq!(invocations[2].last().map(String::as_str), Some(LAUNCH_AGENT_COMMAND));

    // Second run: SHA-256 already matches and binary is executable, so upload is skipped (3 + 2 = 5).
    let stdout2 = Arc::new(Mutex::new(Vec::new()));
    let result2 = run_exec(
        &connector,
        command("dump-bytes", &[]),
        Output::Live { stdout: Box::new(SharedBuf(stdout2.clone())), stderr: Box::new(std::io::sink()) },
        &quick(),
    );
    assert_eq!(result2.exit_code(), Some(0), "{result2:?}");
    assert_eq!(*stdout2.lock().unwrap(), payload);

    let total_invocations = fs::read_to_string(state.join("invocations.log")).unwrap().lines().count();
    assert_eq!(total_invocations, 5, "second run must skip upload (3 + 2 = 5)");
}

#[test]
fn agent_check_requires_executable_bit_and_install_verifies_checksum_before_rename() {
    let scratch = Scratch::new();
    let remote_dir = scratch.path("remote-lib");
    let remote_bin = remote_dir.join("exec-agent");
    let rewrite = |cmd: &str| cmd.replace("/usr/local/lib/guesthouse", remote_dir.to_str().unwrap());
    let check_script = rewrite(CHECK_AGENT_COMMAND);
    let install_script = rewrite(INSTALL_AGENT_COMMAND);

    let good_bytes = b"good-agent-binary-\x00\xff\n-payload";
    let good_sha = sha256_hex(good_bytes);

    // 1. Existing binary with matching SHA-256 but mode 0644 (non-executable) fails CHECK.
    fs::create_dir_all(&remote_dir).unwrap();
    fs::write(&remote_bin, good_bytes).unwrap();
    fs::set_permissions(&remote_bin, fs::Permissions::from_mode(0o644)).unwrap();
    let check_non_exec = Command::new("/bin/sh").args(["-c", &check_script]).output().unwrap();
    assert!(!check_non_exec.status.success(), "non-executable agent must not pass check");

    // 2. INSTALL with matching SHA-256 replaces binary atomically with mode 0755, and CHECK passes.
    let mut good_input = Vec::new();
    good_input.extend_from_slice(good_sha.as_bytes());
    good_input.push(b'\n');
    good_input.extend_from_slice(good_bytes);
    let mut child = Command::new("/bin/sh")
        .args(["-c", &install_script])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(&good_input).unwrap();
    let install_ok = child.wait_with_output().unwrap();
    assert!(install_ok.status.success(), "install failed: {:?}", install_ok);
    assert_eq!(String::from_utf8_lossy(&install_ok.stdout).trim(), good_sha);
    assert_eq!(fs::read(&remote_bin).unwrap(), good_bytes);
    assert_eq!(fs::metadata(&remote_bin).unwrap().permissions().mode() & 0o111, 0o111);

    let check_ok = Command::new("/bin/sh").args(["-c", &check_script]).output().unwrap();
    assert!(check_ok.status.success(), "executable matching agent should pass check: {:?}", check_ok);
    assert!(String::from_utf8_lossy(&check_ok.stdout).starts_with(&good_sha));

    // 3. INSTALL with mismatched SHA-256 fails BEFORE mv, deletes temp file, and preserves existing binary.
    let mut bad_input = Vec::new();
    bad_input.extend_from_slice(good_sha.as_bytes());
    bad_input.push(b'\n');
    bad_input.extend_from_slice(b"corrupted-agent-payload");
    let mut bad_child = Command::new("/bin/sh")
        .args(["-c", &install_script])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    bad_child.stdin.take().unwrap().write_all(&bad_input).unwrap();
    let install_bad = bad_child.wait_with_output().unwrap();
    assert!(!install_bad.status.success(), "mismatched upload must fail");
    assert_eq!(fs::read(&remote_bin).unwrap(), good_bytes, "existing binary must remain untouched");
    let entries: Vec<String> = fs::read_dir(&remote_dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(entries, vec!["exec-agent".to_owned()], "temp file must be deleted on mismatch: {entries:?}");

    // 4. End-to-end connector re-uploads when remote binary matches SHA-256 but lacks +x.
    let context = scratch_context(&scratch);
    let (machine, _qemu, _listener, _port, agent) = running_linux_with_ssh(&scratch, &context, "ubuntu");
    let state = scratch.path("ssh-nonexec");
    fs::create_dir_all(&state).unwrap();
    let guest_copy = state.join("guest-exec-agent");
    fs::write(&guest_copy, fs::read(&agent).unwrap()).unwrap();
    fs::set_permissions(&guest_copy, fs::Permissions::from_mode(0o644)).unwrap();

    let fake_ssh = write_fake_ssh_responder(&scratch, &state, "6f6b", "", None);
    let connector =
        SshExecConnector::new(context, machine).with_ssh_program(fake_ssh).with_agent_binary(agent);
    let result = run_exec(&connector, command("echo", &["ok"]), Output::Kept { limit: 1024 }, &quick());
    assert_eq!(result.exit_code(), Some(0), "{result:?}");
    assert_eq!(result.stdout, "ok");
    assert_eq!(fs::metadata(&guest_copy).unwrap().permissions().mode() & 0o111, 0o111);
    let count = fs::read_to_string(state.join("invocations.log")).unwrap().lines().count();
    assert_eq!(count, 3, "non-executable binary must trigger check + re-install + launch");

    // The agent is the one from this PC by now, so a command that must not have admin rights goes there too.
    // The same goes for one of the desktop session.
    for (unprivileged, desktop) in [(true, false), (false, true)] {
        let open = ExecOpen { unprivileged, desktop, ..command("echo", &["ok"]) };
        let result = run_exec(&connector, open, Output::Kept { limit: 1024 }, &quick());
        assert_eq!((result.exit_code(), result.stdout.as_str()), (Some(0), "ok"), "{result:?}");
    }
}

#[test]
fn ssh_connector_refuses_unverified_or_hijacked_port_before_launching_ssh() {
    // Case 1: QEMU reports an SSH forward port that nothing listens on.
    {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let machine = make_machine(&context, "ubuntu", Kind::Linux);
        let (key, _) = machine.ssh_files(&context);
        fs::create_dir_all(key.parent().unwrap()).unwrap();
        fs::write(&key, "fake-key").unwrap();
        mark_running(&context, &machine, 40, None);
        let unheard = UnheardPort::take();
        let _qemu = act_as_qemu(&context, &machine, None, &[(22, unheard.port)]);
        let agent = scratch.write("host-bin/guesthouse-exec-agent", b"fake-agent");
        let marker = scratch.path("ssh-should-not-run");
        let fake_ssh =
            scratch.program("guard-ssh", &format!("#!/bin/sh\ntouch '{}'\nexit 0\n", marker.display()));
        let connector =
            SshExecConnector::new(context, machine).with_ssh_program(fake_ssh).with_agent_binary(agent);
        let err = connector.connect().err().expect("unheard port must be rejected");
        assert_eq!(err.error, ExecError::AgentUnreachable);
        assert!(err.message.contains("Could not verify this machine's SSH port"), "{err:?}");
        assert!(!marker.exists(), "ssh must never be launched for an unverified port");
    }

    // Case 2: Another process (not QEMU) listens on the reported SSH forward port.
    {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let machine = make_machine(&context, "ubuntu", Kind::Linux);
        let (key, _) = machine.ssh_files(&context);
        fs::create_dir_all(key.parent().unwrap()).unwrap();
        fs::write(&key, "fake-key").unwrap();
        mark_running(&context, &machine, 40, None);

        let port_file = scratch.path("foreign.port");
        let mut foreign = Command::new("python3")
            .args([
                "-c",
                "import socket, sys, time\n\
                 s = socket.socket()\n\
                 s.bind(('127.0.0.1', 0))\n\
                 s.listen(1)\n\
                 open(sys.argv[1], 'w').write(str(s.getsockname()[1]))\n\
                 time.sleep(30)\n",
            ])
            .arg(&port_file)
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

        let _qemu = act_as_qemu(&context, &machine, None, &[(22, foreign_port)]);
        let agent = scratch.write("host-bin/guesthouse-exec-agent", b"fake-agent");
        let marker = scratch.path("ssh-hijack-should-not-run");
        let fake_ssh =
            scratch.program("guard-ssh2", &format!("#!/bin/sh\ntouch '{}'\nexit 0\n", marker.display()));
        let connector =
            SshExecConnector::new(context, machine).with_ssh_program(fake_ssh).with_agent_binary(agent);
        let err = connector.connect().err().expect("foreign listener port must be rejected");
        let _ = foreign.kill();
        let _ = foreign.wait();
        assert_eq!(err.error, ExecError::AgentUnreachable);
        assert!(err.message.contains("Could not verify this machine's SSH port"), "{err:?}");
        assert!(!marker.exists(), "ssh must never be launched against a foreign listener");
    }
}

#[test]
fn early_ssh_failure_before_hello_returns_agent_unreachable_with_stderr_context() {
    // Case 1: SSH fails during agent check (exit 255).
    {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let (machine, _qemu, _listener, port, agent) = running_linux_with_ssh(&scratch, &context, "ubuntu");
        let fake_ssh = scratch.program(
            "fail-check-ssh",
            &format!("#!/bin/sh\necho 'ssh: connect to host 127.0.0.1 port {port}: Connection refused' >&2\nexit 255\n"),
        );
        let connector =
            SshExecConnector::new(context, machine).with_ssh_program(fake_ssh).with_agent_binary(agent);
        let result = run_exec(&connector, command("echo", &["hi"]), Output::Kept { limit: 1024 }, &quick());
        assert_eq!(result.error(), Some(ExecError::AgentUnreachable), "{result:?}");
        assert!(
            result.message.as_deref().unwrap_or("").contains("Connection refused"),
            "missing stderr context: {result:?}"
        );
    }

    // Case 2: Agent check succeeds, then launch SSH exits 255 with stderr before sending HELLO.
    {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let (machine, _qemu, _listener, _port, agent) = running_linux_with_ssh(&scratch, &context, "ubuntu");
        let state = scratch.path("ssh-state-fail");
        let fake_ssh = write_fake_ssh_responder(
            &scratch,
            &state,
            "",
            "",
            Some("systemd-run: Failed to connect to bus: No such file or directory"),
        );
        let connector =
            SshExecConnector::new(context, machine).with_ssh_program(fake_ssh).with_agent_binary(agent);
        let result = run_exec(&connector, command("echo", &["hi"]), Output::Kept { limit: 1024 }, &quick());
        assert_eq!(result.error(), Some(ExecError::AgentUnreachable), "{result:?}");
        assert!(
            result.message.as_deref().unwrap_or("").contains("Failed to connect to bus"),
            "missing launch stderr context: {result:?}"
        );
    }
}

fn spawn_sleeping_ssh_stream(scratch: &Scratch, tag: &str) -> (SshStream, u32) {
    let pid_file = scratch.path(&format!("{tag}.pid"));
    let script = format!("#!/bin/sh\necho $$ > '{}'\nexec sleep 30\n", pid_file.display());
    let program = scratch.program(&format!("sleep-ssh-{tag}"), &script);
    let child = std::process::Command::new(&program)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let stream = SshStream::new(child).unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    let pid = loop {
        if let Ok(text) = fs::read_to_string(&pid_file)
            && let Ok(pid) = text.trim().parse::<u32>()
        {
            break pid;
        }
        assert!(Instant::now() < deadline, "sleeping fake ssh did not write pid");
        thread::sleep(Duration::from_millis(10));
    };
    assert!(Path::new(&format!("/proc/{pid}")).exists(), "child {pid} should be alive");
    (stream, pid)
}

#[test]
fn shutdown_both_and_drop_terminate_and_reap_child_with_zero_zombies() {
    let scratch = Scratch::new();

    // Subtest 1: explicit shutdown_both terminates and reaps the child cleanly.
    let (stream, pid) = spawn_sleeping_ssh_stream(&scratch, "shutdown");
    let started = Instant::now();
    stream.shutdown_both().unwrap();
    assert!(started.elapsed() < Duration::from_secs(2), "shutdown took {:?}", started.elapsed());
    assert!(
        !Path::new(&format!("/proc/{pid}")).exists(),
        "child {pid} remained as zombie after shutdown_both"
    );
    drop(stream);

    // Subtest 2: Drop alone (without shutdown_both) terminates and reaps the child cleanly.
    let (stream, pid) = spawn_sleeping_ssh_stream(&scratch, "drop");
    let started = Instant::now();
    drop(stream);
    assert!(started.elapsed() < Duration::from_secs(2), "drop took {:?}", started.elapsed());
    assert!(!Path::new(&format!("/proc/{pid}")).exists(), "child {pid} remained as zombie after drop");
}

#[test]
fn ssh_stream_enforces_timeouts_and_rejects_zero_timeout() {
    let scratch = Scratch::new();
    let (mut stream, _pid) = spawn_sleeping_ssh_stream(&scratch, "timeout");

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
    let mut buf = [0u8; 64];
    let error = stream.read(&mut buf).unwrap_err();
    assert!(
        matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut),
        "expected timeout error, got {error:?}"
    );
    assert!(started.elapsed() >= Duration::from_millis(25), "returned too early: {:?}", started.elapsed());
    assert!(started.elapsed() < Duration::from_secs(2), "returned too late: {:?}", started.elapsed());
}

fn wait_for_pid_pgid(ready_file: &Path) -> (u32, u32) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Ok(text) = fs::read_to_string(ready_file) {
            let parts: Vec<&str> = text.split_whitespace().collect();
            if parts.len() == 2
                && let (Ok(pid), Ok(pgid)) = (parts[0].parse::<u32>(), parts[1].parse::<u32>())
            {
                return (pid, pgid);
            }
        }
        assert!(Instant::now() < deadline, "timed out waiting for {}", ready_file.display());
        thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn cancelling_during_ssh_check_or_upload_returns_cancelled_130_and_kills_process_group() {
    let own_pgid = getpgrp().as_raw_nonzero().get() as u32;

    // 1. Cancellation during the SSH agent check phase.
    {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let (machine, _qemu, _listener, _port, agent) = running_linux_with_ssh(&scratch, &context, "ubuntu");
        let ready = scratch.path("check.ready");
        let upload_ran = scratch.path("upload.ran");
        let script = format!(
            r#"#!/usr/bin/env python3
import os, sys, time
cmd = sys.argv[-1]
if cmd == {check_cmd:?}:
    with open({ready:?}, "w") as f:
        f.write(f"{{os.getpid()}} {{os.getpgrp()}}\n")
    time.sleep(30)
    sys.exit(1)
open({upload_ran:?}, "w").write("ran\n")
sys.exit(1)
"#,
            check_cmd = CHECK_AGENT_COMMAND,
            ready = ready.to_str().unwrap(),
            upload_ran = upload_ran.to_str().unwrap(),
        );
        let fake_ssh = scratch.program("slow-check-ssh", &script);
        let options = quick();
        let cancel = options.cancel.clone();
        let connector = SshExecConnector::new(context, machine)
            .with_cancel(cancel.clone())
            .with_ssh_program(fake_ssh)
            .with_agent_binary(agent);

        let worker = thread::spawn(move || {
            run_exec(&connector, command("echo", &["hi"]), Output::Kept { limit: 1024 }, &options)
        });
        let (ssh_pid, ssh_pgid) = wait_for_pid_pgid(&ready);
        assert_eq!(ssh_pgid, ssh_pid, "check ssh must lead its own process group");
        assert_ne!(ssh_pgid, own_pgid, "check ssh must not share the caller's process group");

        let started = Instant::now();
        cancel.store(true, Ordering::Release);
        let result = worker.join().unwrap();
        assert!(started.elapsed() < Duration::from_secs(2), "cancel took {:?}", started.elapsed());
        assert_eq!(result.error(), Some(ExecError::Cancelled), "{result:?}");
        assert_eq!(map_cli_exit_code(&result), (130, None));
        assert!(!Path::new(&format!("/proc/{ssh_pid}")).exists(), "check ssh {ssh_pid} left behind");
        assert!(!upload_ran.exists(), "upload must never run after check cancellation");
    }

    // 2. Cancellation during the SSH agent upload phase (with payload > pipe buffer, stdin unread).
    {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let (machine, _qemu, _listener, _port, _) = running_linux_with_ssh(&scratch, &context, "ubuntu");
        let large_agent = scratch.write("host-bin/large-exec-agent", vec![b'A'; 256 * 1024]);
        let ready = scratch.path("upload.ready");
        let launch_ran = scratch.path("launch.ran");
        let script = format!(
            r#"#!/usr/bin/env python3
import os, sys, time
cmd = sys.argv[-1]
if cmd == {check_cmd:?}:
    sys.exit(1)
if cmd == {install_cmd:?}:
    with open({ready:?}, "w") as f:
        f.write(f"{{os.getpid()}} {{os.getpgrp()}}\n")
    time.sleep(30)
    sys.exit(1)
open({launch_ran:?}, "w").write("ran\n")
sys.exit(1)
"#,
            check_cmd = CHECK_AGENT_COMMAND,
            install_cmd = INSTALL_AGENT_COMMAND,
            ready = ready.to_str().unwrap(),
            launch_ran = launch_ran.to_str().unwrap(),
        );
        let fake_ssh = scratch.program("slow-upload-ssh", &script);
        let options = quick();
        let cancel = options.cancel.clone();
        let connector = SshExecConnector::new(context, machine)
            .with_cancel(cancel.clone())
            .with_ssh_program(fake_ssh)
            .with_agent_binary(large_agent);

        let worker = thread::spawn(move || {
            run_exec(&connector, command("echo", &["hi"]), Output::Kept { limit: 1024 }, &options)
        });
        let (ssh_pid, ssh_pgid) = wait_for_pid_pgid(&ready);
        assert_eq!(ssh_pgid, ssh_pid, "upload ssh must lead its own process group");
        assert_ne!(ssh_pgid, own_pgid, "upload ssh must not share the caller's process group");

        let started = Instant::now();
        cancel.store(true, Ordering::Release);
        let result = worker.join().unwrap();
        assert!(started.elapsed() < Duration::from_secs(2), "cancel took {:?}", started.elapsed());
        assert_eq!(result.error(), Some(ExecError::Cancelled), "{result:?}");
        assert_eq!(map_cli_exit_code(&result), (130, None));
        assert!(!Path::new(&format!("/proc/{ssh_pid}")).exists(), "upload ssh {ssh_pid} left behind");
        assert!(!launch_ran.exists(), "launch must never run after upload cancellation");
    }
}

#[test]
fn ssh_connector_re_verifies_port_before_upload() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let (machine, _qemu, _listener, _port, agent) = running_linux_with_ssh(&scratch, &context, "ubuntu");
    let monitor = context.run_folder(None).join(crate::monitor::MAIN_SOCKET);
    let upload_ran = scratch.path("upload-should-not-run");
    let script = format!(
        r#"#!/usr/bin/env python3
import os, sys
cmd = sys.argv[-1]
if cmd == {check_cmd:?}:
    os.unlink({monitor:?})
    sys.exit(1)
open({upload_ran:?}, "w").write("ran\n")
sys.exit(0)
"#,
        check_cmd = CHECK_AGENT_COMMAND,
        monitor = monitor.to_str().unwrap(),
        upload_ran = upload_ran.to_str().unwrap(),
    );
    let fake_ssh = scratch.program("drop-monitor-on-check", &script);
    let connector =
        SshExecConnector::new(context, machine).with_ssh_program(fake_ssh).with_agent_binary(agent);
    let err = connector.connect().err().expect("missing monitor before upload must fail");
    assert_eq!(err.error, ExecError::AgentUnreachable);
    assert!(err.message.contains("Could not verify this machine's SSH port"), "{err:?}");
    assert!(!upload_ran.exists(), "upload ssh must not run when port verification fails after check");
}
