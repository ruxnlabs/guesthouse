// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Comprehensive tests for macOS `guesthouse-vm` exec/cp strict v2, `--json`, `mcp-folder`, and `mcp-agent`.

use super::*;
use crate::guest_exec::mock_v2::{MockBroker, MockExecReply, MockOutcome};
use crate::guest_exec::{AGENT_V2_SOCKET_NAME, AgentSockConnector, GuestConnector};
use crate::store::{self, McpFolder, McpFolderMode};
use guesthouse_guest_exec::result::MCP_STREAM_LIMIT;
use guesthouse_guest_exec::{ExecError, OpenKind};
use serde_json::{Value, json};
use std::io::Read;
use std::os::unix::fs::symlink;
use std::os::unix::net::UnixListener;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::mpsc::{self, Receiver};
use std::time::Duration;

fn argv(words: &[&str]) -> Vec<String> {
    words.iter().map(|w| (*w).to_owned()).collect()
}

pub(super) fn call_cli(machines: &Path, words: &[&str]) -> (u8, String, String) {
    let mut out = Vec::new();
    let mut err = Vec::new();
    let code = run_cli_with_io(machines, &argv(words), &mut out, &mut err, false);
    (code, String::from_utf8(out).unwrap(), String::from_utf8(err).unwrap())
}

pub(super) fn make_vm(
    dir: &Path,
    id: &str,
    kind: &str,
    extra: Value,
) -> (std::path::PathBuf, std::path::PathBuf) {
    let machines = dir.join("Support/Machines");
    let vm = machines.join(id);
    fs::create_dir_all(&vm).unwrap();
    fs::write(vm.join("disk.img"), vec![0u8; 4096]).unwrap();
    fs::write(vm.join("code.fd"), b"code").unwrap();
    fs::write(vm.join("vars.fd"), b"vars").unwrap();
    let mut settings = json!({
        "name": id,
        "kind": kind,
        "cores": 2,
        "memory_mb": 2048,
        "disk": "disk.img",
        "firmware_code": "code.fd",
        "firmware_vars": "vars.fd"
    });
    if let (Some(dst), Some(src)) = (settings.as_object_mut(), extra.as_object()) {
        for (k, v) in src {
            dst.insert(k.clone(), v.clone());
        }
    }
    fs::write(vm.join(store::MACHINE_FILE), settings.to_string()).unwrap();
    let run_dir = store::run_folder(&machines, id);
    fs::create_dir_all(&run_dir).unwrap();
    (machines, run_dir)
}

pub(super) fn mark_running(run_dir: &Path) {
    let me = crate::process::identify(std::process::id() as i32).unwrap();
    crate::process::write_file(&run_dir.join(crate::agent::PID_FILE), &me).unwrap();
}

fn single_json(text: &str) -> Value {
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 1, "expected exactly one JSON line, got: {text:?}");
    serde_json::from_str(lines[0]).expect("valid JSON line")
}

#[test]
fn exec_parse_durations_and_redacts_env_values() {
    assert_eq!(exec::parse_duration_ms("500ms"), Ok(500));
    assert_eq!(exec::parse_duration_ms("30s"), Ok(30_000));
    assert_eq!(exec::parse_duration_ms("2m"), Ok(120_000));
    assert_eq!(exec::parse_duration_ms("1m30s"), Ok(90_000));
    assert_eq!(exec::parse_duration_ms("1h"), Ok(3_600_000));
    assert_eq!(exec::parse_duration_ms("15"), Ok(15_000));
    for bad in ["", "0", "0s", "0ms", "-5s", "abc", "999999999999999999999s"] {
        assert!(exec::parse_duration_ms(bad).is_err(), "{bad} should fail");
    }

    let secret = "super-secret-value-xyz";
    let err = exec::parse(&argv(&["vm", "--env", &format!("TOKEN={secret}"), "--", "echo"]))
        .err()
        .map(|e| e.to_string());
    assert!(err.is_none());

    let bad_env = exec::parse(&argv(&["vm", &format!("--env=TOKEN={secret}"), "--", "echo"])).unwrap_err();
    assert!(!bad_env.to_string().contains(secret), "secret leaked: {bad_env}");

    let bad_timeout =
        exec::parse(&argv(&["vm", "--timeout", &format!("bad={secret}"), "--", "echo"])).unwrap_err();
    assert!(!bad_timeout.to_string().contains(secret), "secret leaked: {bad_timeout}");

    let missing_sep = exec::parse(&argv(&["vm", "echo"])).unwrap_err();
    assert!(matches!(missing_sep, Problem::Usage(_)));
}

#[test]
fn exec_cli_strict_v2_schema_and_exit_codes() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let (machines, run_dir) = make_vm(dir.path(), "dev", "linux", json!({}));

    // Stopped VM -> exit 125 and locked JSON schema (no timed_out key, error single source of truth).
    let (code, out, _) = call_cli(&machines, &["exec", "dev", "--json", "--", "id"]);
    assert_eq!(code, 125);
    let stopped = single_json(&out);
    assert_eq!(stopped["error"], "vm_not_running");
    assert!(stopped["exit_code"].is_null());
    assert!(stopped.get("timed_out").is_none());

    // Running VM with ONLY legacy agent.sock (no agent-v2.sock) must STILL fail with 125 (strict v2).
    mark_running(&run_dir);
    let legacy_sock = crate::guest_channel::socket_path(&machines, "dev");
    let _legacy_listener = UnixListener::bind(&legacy_sock).unwrap();
    let (code, out, _) = call_cli(&machines, &["exec", "dev", "--json", "--", "id"]);
    assert_eq!(code, 125);
    let unreachable = single_json(&out);
    assert_eq!(unreachable["error"], "agent_unreachable");
    assert!(unreachable["exit_code"].is_null());
    assert!(unreachable.get("timed_out").is_none());

    // Start mock v2 broker on agent-v2.sock and exercise 0, 42, 0xC0000005->123, timeout->124, cancel->130.
    let v2_sock = run_dir.join(AGENT_V2_SOCKET_NAME);
    let broker = MockBroker::start(&v2_sock, 6, |open| match open {
        OpenKind::Exec(req) if req.command == "ok" => MockOutcome::Exec(MockExecReply::Script {
            stdout: b"hello\n".to_vec(),
            stderr: b"warn\n".to_vec(),
            exit_code: Some(0),
            error: None,
            message: None,
            duration_ms: 12,
            delay: Duration::ZERO,
        }),
        OpenKind::Exec(req) if req.command == "exit42" => MockOutcome::Exec(MockExecReply::Script {
            stdout: b"".to_vec(),
            stderr: b"".to_vec(),
            exit_code: Some(42),
            error: None,
            message: None,
            duration_ms: 5,
            delay: Duration::ZERO,
        }),
        OpenKind::Exec(req) if req.command == "ntstatus" => MockOutcome::Exec(MockExecReply::Script {
            stdout: b"".to_vec(),
            stderr: b"".to_vec(),
            exit_code: Some(0xC000_0005),
            error: None,
            message: None,
            duration_ms: 5,
            delay: Duration::ZERO,
        }),
        OpenKind::Exec(req) if req.command == "timeout" => MockOutcome::Exec(MockExecReply::Script {
            stdout: b"partial".to_vec(),
            stderr: b"".to_vec(),
            exit_code: None,
            error: Some(ExecError::Timeout),
            message: Some("timed out".into()),
            duration_ms: 500,
            delay: Duration::ZERO,
        }),
        OpenKind::Exec(req) if req.command == "cancel" => MockOutcome::Exec(MockExecReply::Script {
            stdout: b"".to_vec(),
            stderr: b"".to_vec(),
            exit_code: None,
            error: Some(ExecError::Cancelled),
            message: Some("cancelled".into()),
            duration_ms: 30,
            delay: Duration::ZERO,
        }),
        _ => MockOutcome::Exec(MockExecReply::Script {
            stdout: b"live-out".to_vec(),
            stderr: b"live-err".to_vec(),
            exit_code: Some(0),
            error: None,
            message: None,
            duration_ms: 3,
            delay: Duration::ZERO,
        }),
    });

    let (code, out, _) = call_cli(
        &machines,
        &[
            "exec",
            "dev",
            "--timeout",
            "1m30s",
            "--cwd",
            "/work",
            "--env",
            "FOO=bar",
            "--env",
            "BAZ=1",
            "--admin",
            "--json",
            "--",
            "ok",
            "arg1",
        ],
    );
    assert_eq!(code, 0);
    let ok = single_json(&out);
    assert_eq!(ok["stdout"], "hello\n");
    assert_eq!(ok["stderr"], "warn\n");
    assert_eq!(ok["exit_code"], 0);
    assert!(ok.get("error").is_none_or(Value::is_null));
    assert!(ok.get("timed_out").is_none());

    let (code, out, _) = call_cli(&machines, &["exec", "dev", "--json", "--", "exit42"]);
    assert_eq!(code, 42);
    assert_eq!(single_json(&out)["exit_code"], 42);

    let (code, out, _) = call_cli(&machines, &["exec", "dev", "--json", "--", "ntstatus"]);
    assert_eq!(code, 123);
    assert_eq!(single_json(&out)["exit_code"], 0xC000_0005i64);

    let (code, out, _) = call_cli(&machines, &["exec", "dev", "--json", "--", "timeout"]);
    assert_eq!(code, 124);
    let to = single_json(&out);
    assert_eq!(to["error"], "timeout");
    assert!(to["exit_code"].is_null());
    assert!(to.get("timed_out").is_none());

    let (code, out, _) = call_cli(&machines, &["exec", "dev", "--json", "--", "cancel"]);
    assert_eq!(code, 130);
    let cx = single_json(&out);
    assert_eq!(cx["error"], "cancelled");
    assert!(cx["exit_code"].is_null());

    // Non-JSON captured output routes stdout to out and stderr to err.
    let (code, out, err) = call_cli(&machines, &["exec", "dev", "--", "live"]);
    assert_eq!(code, 0);
    assert_eq!(out, "live-out");
    assert_eq!(err, "live-err");

    // Usage error -> exit 2.
    let (code, _, _) = call_cli(&machines, &["exec", "dev", "no-separator"]);
    assert_eq!(code, 2);

    let recorded = broker.recorded.clone();
    broker.join();
    match &recorded.lock().unwrap()[0] {
        OpenKind::Exec(req) => {
            assert_eq!(req.command, "ok");
            assert_eq!(req.args, vec!["arg1"]);
            assert_eq!(req.cwd.as_deref(), Some("/work"));
            assert_eq!(req.env, vec![("BAZ".into(), "1".into()), ("FOO".into(), "bar".into())]);
            assert!(req.admin);
            assert_eq!(req.timeout_ms, Some(90_000));
        }
        other => panic!("expected Exec, got {other:?}"),
    }
}

#[test]
fn cp_cli_single_file_rejections_and_json_contract() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let (machines, run_dir) = make_vm(dir.path(), "box1", "linux", json!({}));
    mark_running(&run_dir);
    let v2_sock = run_dir.join(AGENT_V2_SOCKET_NAME);
    let payload = b"single-file-copy-bytes".to_vec();
    let payload_dl = payload.clone();
    let broker = MockBroker::start(&v2_sock, 2, move |open| match open {
        OpenKind::CpPut(_) => MockOutcome::CpPut { error: None, message: None, report_bytes: None },
        OpenKind::CpGet(_) => MockOutcome::CpGet {
            bytes: payload_dl.clone(),
            error: None,
            message: None,
            delay: Duration::ZERO,
        },
        OpenKind::Exec(_) => panic!("unexpected exec"),
    });

    let src = dir.path().join("in.txt");
    fs::write(&src, &payload).unwrap();
    let dst = dir.path().join("out.txt");
    let link = dir.path().join("link.txt");
    symlink(&src, &link).unwrap();

    // Recursive flags require a folder (regular file rejected with 125) and take no value (exit 2).
    for flag in ["-r", "-R", "--recursive"] {
        let (code, _, _) = call_cli(&machines, &["cp", flag, src.to_str().unwrap(), "box1:/tmp/a"]);
        assert_eq!(code, 125, "{flag} on a regular file should return 125");
    }
    assert_eq!(call_cli(&machines, &["cp", "--recursive=1", src.to_str().unwrap(), "box1:/tmp/a"]).0, 2);

    // Upload succeeds with JSON payload.
    let (code, out, _) = call_cli(&machines, &["cp", src.to_str().unwrap(), "box1:/tmp/a", "--json"]);
    assert_eq!(code, 0);
    let put = single_json(&out);
    assert_eq!(put["files"], 1);
    assert_eq!(put["bytes"], payload.len() as u64);
    assert!(put.get("error").is_none_or(Value::is_null));

    // Symlink upload rejected without touching broker.
    let (code, out, _) = call_cli(&machines, &["cp", link.to_str().unwrap(), "box1:/tmp/a", "--json"]);
    assert_eq!(code, 125);
    let bad_put = single_json(&out);
    assert_eq!(bad_put["error"], "start_failed");
    assert_eq!(bad_put["skipped"], json!([link.display().to_string()]));

    // Download succeeds.
    let (code, out, _) = call_cli(&machines, &["cp", "box1:/tmp/a", dst.to_str().unwrap(), "--json"]);
    assert_eq!(code, 0);
    assert_eq!(single_json(&out)["bytes"], payload.len() as u64);
    assert_eq!(fs::read(&dst).unwrap(), payload);

    let uploads = broker.received_uploads.clone();
    broker.join();
    assert_eq!(uploads.lock().unwrap().as_slice(), &[("/tmp/a".to_owned(), payload)]);
}

#[test]
fn json_output_across_commands_confirmations_and_exceptions() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let (machines, _) = make_vm(dir.path(), "alpha", "linux", json!({}));
    let shared_dir = dir.path().join("allowed");
    fs::create_dir_all(&shared_dir).unwrap();
    let shared_real = fs::canonicalize(&shared_dir).unwrap();

    // Exception commands reject --json with exit 2.
    for cmd in [
        vec!["help", "--json"],
        vec!["command", "alpha", "--json"],
        vec!["log", "alpha", "--json"],
        vec!["ssh", "alpha", "--json"],
        vec!["shell", "alpha", "--json"],
        vec!["screen", "alpha", "--json"],
        vec!["mcp-screen", "alpha", "--json"],
        vec!["mcp-agent", "alpha", "--json"],
    ] {
        let (code, _, _) = call_cli(&machines, &cmd);
        assert_eq!(code, 2, "{cmd:?} must reject --json");
    }

    // Configure MCP settings & folder.
    let (code, out, _) = call_cli(&machines, &["set", "alpha", "allow-mcp", "on", "--json"]);
    assert_eq!(code, 0);
    assert_eq!(single_json(&out)["setting"], "allow-mcp");
    assert_eq!(call_cli(&machines, &["set", "alpha", "allow-mcp-exec", "on", "--json"]).0, 0);
    assert_eq!(call_cli(&machines, &["set", "alpha", "allow-mcp-admin", "on", "--json"]).0, 0);
    assert_eq!(call_cli(&machines, &["set", "alpha", "mcp-cp-max-mib", "128", "--json"]).0, 0);
    assert_eq!(call_cli(&machines, &["set", "alpha", "mcp-cp-max-mib", "0"]).0, 2);
    assert_eq!(call_cli(&machines, &["set", "alpha", "mcp-cp-max-mib", "513"]).0, 2);

    let (code, out, _) = call_cli(
        &machines,
        &["mcp-folder", "alpha", "add", "work", shared_dir.to_str().unwrap(), "read-write", "--json"],
    );
    assert_eq!(code, 0);
    assert_eq!(single_json(&out)["path"], shared_real.display().to_string());

    // list --json includes paused & MCP flags and NEVER leaks host paths in mcp_folders.
    let (code, out, _) = call_cli(&machines, &["list", "--json"]);
    assert_eq!(code, 0);
    let list = single_json(&out);
    assert_eq!(list[0]["paused"], false);
    assert_eq!(list[0]["allow_mcp"], true);
    assert_eq!(list[0]["allow_mcp_exec"], true);
    assert_eq!(list[0]["allow_mcp_admin"], true);
    assert_eq!(list[0]["mcp_cp_max_mib"], 128);
    assert_eq!(list[0]["mcp_folders"], json!([{ "name": "work", "mode": "read_write", "hidden": false }]));
    assert!(!out.contains(&shared_real.display().to_string()), "list --json leaked host path: {out}");

    // Warning goes to stderr when --json is active (disk-flush none).
    let (code, out, err) = call_cli(&machines, &["set", "alpha", "disk-flush", "none", "--json"]);
    assert_eq!(code, 0);
    assert_eq!(single_json(&out)["value"], "none");
    assert!(err.contains("Warning:"), "expected warning on stderr, got: {err:?}");

    // status --json and show --json.
    let (code, out, _) = call_cli(&machines, &["status", "alpha", "--json"]);
    assert_eq!(code, 0);
    assert_eq!(single_json(&out)["paused"], false);
    let (code, out, _) = call_cli(&machines, &["show", "alpha", "--json"]);
    assert_eq!(code, 0);
    let shown = single_json(&out);
    assert_eq!(shown["allow_mcp_admin"], true);
    assert_eq!(shown["mcp_cp_max_mib"], 128);

    // mcp-cp-max-mib default restores 64.
    assert_eq!(call_cli(&machines, &["set", "alpha", "mcp-cp-max-mib", "default", "--json"]).0, 0);
    let (code, out, _) = call_cli(&machines, &["show", "alpha", "--json"]);
    assert_eq!(code, 0);
    assert_eq!(single_json(&out)["mcp_cp_max_mib"], 64);

    // confirmation_required JSON (exit 1) for remove, go-back, delete-snapshot, and custom recipe new.
    let (code, out, _) = call_cli(&machines, &["remove", "alpha", "--json"]);
    assert_eq!(code, 1);
    assert_eq!(single_json(&out)["error"], "confirmation_required");

    assert_eq!(call_cli(&machines, &["take-snapshot", "alpha", "snap1", "--json"]).0, 0);

    let (code, out, _) = call_cli(&machines, &["go-back", "alpha", "snap1", "--json"]);
    assert_eq!(code, 1);
    assert_eq!(single_json(&out)["error"], "confirmation_required");

    let (code, out, _) = call_cli(&machines, &["delete-snapshot", "alpha", "snap1", "--json"]);
    assert_eq!(code, 1);
    assert_eq!(single_json(&out)["error"], "confirmation_required");

    let yours = crate::recipes::yours_folder(&machines);
    fs::create_dir_all(&yours).unwrap();
    fs::write(
        yours.join("mine.toml"),
        "name = \"Mine\"\ndescription = \"Custom\"\nguest = \"ubuntu\"\n[steps]\npackages = [\"git\"]\n",
    )
    .unwrap();
    let vm_dir = machines.join("alpha");
    let (code, out, err) = call_cli(
        &machines,
        &[
            "new",
            "Beta",
            "--disk-image",
            vm_dir.join("disk.img").to_str().unwrap(),
            "--code",
            vm_dir.join("code.fd").to_str().unwrap(),
            "--vars",
            vm_dir.join("vars.fd").to_str().unwrap(),
            "--set-up-for",
            "mine",
            "--json",
        ],
    );
    assert_eq!(code, 1);
    assert_eq!(single_json(&out)["error"], "confirmation_required");
    assert!(err.contains("Mine"), "expected recipe preview on stderr: {err:?}");
}

#[test]
fn mcp_folder_rejects_symlinks_and_overlapping_host_paths() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let (machines, _) = make_vm(dir.path(), "box1", "linux", json!({}));
    let real_dir = dir.path().join("real");
    fs::create_dir_all(&real_dir).unwrap();
    let link_dir = dir.path().join("link");
    symlink(&real_dir, &link_dir).unwrap();

    // Symlink root rejected.
    let (code, _, err) =
        call_cli(&machines, &["mcp-folder", "box1", "add", "bad", link_dir.to_str().unwrap(), "read"]);
    assert_eq!(code, 1);
    assert!(err.contains("symbolic link"), "{err}");

    // Relative / .. / dot / bad name rejected.
    for path in ["rel/path", "/tmp/../tmp", "/tmp/./foo"] {
        assert_eq!(call_cli(&machines, &["mcp-folder", "box1", "add", "bad", path, "read"]).0, 1);
    }
    assert_eq!(
        call_cli(&machines, &["mcp-folder", "box1", "add", "-bad", real_dir.to_str().unwrap(), "read"]).0,
        1
    );

    // Overlap with Support, Machines, Run, and disk folder rejected.
    let support = dir.path().join("Support");
    let run_root = support.join("Run");
    fs::create_dir_all(&run_root).unwrap();
    for forbidden in [support.as_path(), machines.as_path(), run_root.as_path()] {
        let (code, _, _) =
            call_cli(&machines, &["mcp-folder", "box1", "add", "bad", forbidden.to_str().unwrap(), "read"]);
        assert_eq!(code, 1, "forbidden path accepted: {}", forbidden.display());
    }

    // Add + duplicate rejection + remove.
    assert_eq!(
        call_cli(&machines, &["mcp-folder", "box1", "add", "data", real_dir.to_str().unwrap(), "read"]).0,
        0
    );
    assert_eq!(
        call_cli(&machines, &["mcp-folder", "box1", "add", "data", real_dir.to_str().unwrap(), "write"]).0,
        1
    );
    assert_eq!(call_cli(&machines, &["mcp-folder", "box1", "remove", "data"]).0, 0);
    let (code, out, _) = call_cli(&machines, &["mcp-folder", "box1", "list", "--json"]);
    assert_eq!(code, 0);
    assert_eq!(single_json(&out), json!([]));
}

struct PipeReader {
    rx: Receiver<Vec<u8>>,
    buf: Vec<u8>,
    pos: usize,
}

impl Read for PipeReader {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if self.pos < self.buf.len() {
            let n = out.len().min(self.buf.len() - self.pos);
            out[..n].copy_from_slice(&self.buf[self.pos..self.pos + n]);
            self.pos += n;
            return Ok(n);
        }
        match self.rx.recv() {
            Ok(chunk) if chunk.is_empty() => Ok(0),
            Ok(chunk) => {
                self.buf = chunk;
                self.pos = 0;
                self.read(out)
            }
            Err(_) => Ok(0),
        }
    }
}

pub(super) fn run_agent_once(
    machines: &Path,
    vm: &str,
    request_line: &str,
    v2_sock: std::path::PathBuf,
) -> (u8, Value) {
    let mut out = Vec::new();
    let cancel = Arc::new(AtomicBool::new(false));
    let connect = move |machine: store::Machine, cancel: Arc<AtomicBool>| -> Box<dyn GuestConnector> {
        let style = if machine.kind == crate::launch::WINDOWS {
            crate::guest_exec::GuestPathStyle::Windows
        } else {
            crate::guest_exec::GuestPathStyle::Posix
        };
        Box::new(AgentSockConnector::for_socket(v2_sock.clone(), style).with_cancel(cancel))
    };
    let (tx, rx) = mpsc::channel::<Vec<u8>>();
    tx.send(format!("{request_line}\n").into_bytes()).unwrap();
    let input = io::BufReader::new(PipeReader { rx, buf: Vec::new(), pos: 0 });
    let res = mcp_agent::serve(machines, vm, input, &mut out, &cancel, &connect);
    drop(tx);
    assert!(res.is_ok(), "serve returned error: {res:?}");
    (0, single_json(&String::from_utf8(out).unwrap()))
}

#[test]
fn mcp_agent_gates_caps_confinement_and_stdin_eof_cancel() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let folder = dir.path().join("shared");
    let sub = folder.join("sub");
    fs::create_dir_all(&sub).unwrap();
    let folder_real = fs::canonicalize(&folder).unwrap();
    let secret_file = folder.join("hello.txt");
    fs::write(&secret_file, b"hello").unwrap();
    let sub_link = folder.join("linkdir");
    symlink(&sub, &sub_link).unwrap();
    let leaf_link = folder.join("leaf-link.txt");
    symlink(&secret_file, &leaf_link).unwrap();
    let fifo = folder.join("pipe");
    let c_fifo = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
    // SAFETY: valid NUL-terminated path and mode 0o600.
    assert_eq!(unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) }, 0);

    let (machines, run_dir) = make_vm(dir.path(), "agentvm", "linux", json!({}));
    let v2_sock = run_dir.join(AGENT_V2_SOCKET_NAME);
    let broker = MockBroker::start(&v2_sock, 4, |open| match open {
        OpenKind::Exec(req) if req.command == "big" => MockOutcome::Exec(MockExecReply::Script {
            stdout: vec![b'X'; MCP_STREAM_LIMIT + 512],
            stderr: b"".to_vec(),
            exit_code: Some(0),
            error: None,
            message: None,
            duration_ms: 10,
            delay: Duration::ZERO,
        }),
        OpenKind::Exec(req) if req.command == "hang" => MockOutcome::Exec(MockExecReply::WaitForCancel {
            chunk: b"started".to_vec(),
            max_wait: Duration::from_secs(5),
        }),
        OpenKind::CpGet(_) => MockOutcome::CpGet {
            bytes: vec![b'Z'; (1024 * 1024) + 10],
            error: None,
            message: None,
            delay: Duration::ZERO,
        },
        _ => MockOutcome::Exec(MockExecReply::Script {
            stdout: b"ok".to_vec(),
            stderr: b"".to_vec(),
            exit_code: Some(0),
            error: None,
            message: None,
            duration_ms: 1,
            delay: Duration::ZERO,
        }),
    });

    // Gate 1: allow_mcp off.
    let (code, resp) =
        run_agent_once(&machines, "agentvm", r#"{"op":"exec","command":"ok"}"#, v2_sock.clone());
    assert_eq!(code, 0);
    assert_eq!(resp["ok"], false);
    assert_eq!(resp["code"], "permission_denied");

    // Gate 2: allow_mcp on, allow_mcp_exec off.
    store::set_allow_mcp(&machines, "agentvm", true).unwrap();
    let (_, resp) = run_agent_once(&machines, "agentvm", r#"{"op":"exec","command":"ok"}"#, v2_sock.clone());
    assert_eq!(resp["ok"], false);
    assert_eq!(resp["code"], "permission_denied");

    // Gate 3: allow_mcp_exec on, admin off -> admin denied, non-admin succeeds with 32 KiB cap.
    store::set_allow_mcp_exec(&machines, "agentvm", true).unwrap();
    let (_, resp) =
        run_agent_once(&machines, "agentvm", r#"{"op":"exec","command":"ok","admin":true}"#, v2_sock.clone());
    assert_eq!(resp["code"], "permission_denied");

    let (_, resp) = run_agent_once(&machines, "agentvm", r#"{"op":"exec","command":"big"}"#, v2_sock.clone());
    assert_eq!(resp["ok"], true);
    assert_eq!(resp["result"]["truncated"], true, "resp={resp}");
    assert_eq!(resp["result"]["stdout"].as_str().unwrap().len(), MCP_STREAM_LIMIT);
    assert!(resp["result"].get("message").is_none());

    // Folder gates & path confinement (no host paths leaked in error messages).
    store::set_mcp_folders(
        &machines,
        "agentvm",
        &[McpFolder {
            name: "ro".into(),
            path: folder_real.display().to_string(),
            mode: McpFolderMode::Read,
            hidden: false,
        }],
    )
    .unwrap();
    store::set_mcp_cp_max_mib(&machines, "agentvm", Some(1)).unwrap();

    // cp_out into read-only folder denied.
    let (_, resp) = run_agent_once(
        &machines,
        "agentvm",
        r#"{"op":"cp_out","folder":"ro","host_path":"a.txt","guest_path":"/tmp/a"}"#,
        v2_sock.clone(),
    );
    assert_eq!(resp["code"], "permission_denied");

    // Upgrade folder to read-write and test traversal, symlink, FIFO, and streaming size cap.
    store::set_mcp_folders(
        &machines,
        "agentvm",
        &[McpFolder {
            name: "ro".into(),
            path: folder_real.display().to_string(),
            mode: McpFolderMode::ReadWrite,
            hidden: false,
        }],
    )
    .unwrap();
    let long_path = "a".repeat(4097);
    for (bad, expect_code) in [
        ("../escape".to_owned(), "permission_denied"),
        ("/etc/passwd".to_owned(), "permission_denied"),
        ("C:foo".to_owned(), "permission_denied"),
        ("a\\b".to_owned(), "invalid_argument"),
        ("a/./b".to_owned(), "invalid_argument"),
        (long_path, "invalid_argument"),
        ("linkdir/x".to_owned(), "permission_denied"),
        ("leaf-link.txt".to_owned(), "permission_denied"),
        ("pipe".to_owned(), "invalid_argument"),
    ] {
        let ask = json!({ "op": "cp_in", "folder": "ro", "host_path": bad, "guest_path": "/tmp/g" });
        let (_, resp) = run_agent_once(&machines, "agentvm", &ask.to_string(), v2_sock.clone());
        assert_eq!(resp["ok"], false, "{bad} unexpectedly ok: {resp}");
        assert_eq!(resp["code"], expect_code, "{bad}: {resp}");
        assert!(
            !resp["message"].as_str().unwrap().contains(&folder_real.display().to_string()),
            "host path leaked in {resp}"
        );
    }

    // cp_out exceeding 1 MiB streaming cap returns size_limit_exceeded and leaves no file.
    let (_, resp) = run_agent_once(
        &machines,
        "agentvm",
        r#"{"op":"cp_out","folder":"ro","host_path":"huge.bin","guest_path":"/tmp/huge"}"#,
        v2_sock.clone(),
    );
    assert_eq!(resp["ok"], false);
    assert_eq!(resp["code"], "size_limit_exceeded");
    assert!(!folder_real.join("huge.bin").exists());

    // cp_in exceeding 1 MiB is refused upfront without connecting to the mock broker.
    fs::write(folder_real.join("too-big-in.bin"), vec![b'B'; (1024 * 1024) + 1]).unwrap();
    let (_, resp) = run_agent_once(
        &machines,
        "agentvm",
        r#"{"op":"cp_in","folder":"ro","host_path":"too-big-in.bin","guest_path":"/tmp/in"}"#,
        v2_sock.clone(),
    );
    assert_eq!(resp["ok"], false);
    assert_eq!(resp["code"], "size_limit_exceeded");

    // Bad mcp-agent CLI arguments exit with code 2.
    assert_eq!(call_cli(&machines, &["mcp-agent"]).0, 2);
    assert_eq!(call_cli(&machines, &["mcp-agent", "a", "b"]).0, 2);

    // Normal exec succeeds and stdin-EOF cancels running hang command.
    let (tx, rx) = mpsc::channel::<Vec<u8>>();
    tx.send(b"{\"op\":\"exec\",\"command\":\"hang\"}\n".to_vec()).unwrap();
    let cancel = Arc::new(AtomicBool::new(false));
    let cancel_for_connect = cancel.clone();
    let v2_hang = v2_sock.clone();
    let machines_hang = machines.clone();
    let handle = std::thread::spawn(move || {
        let mut out = Vec::new();
        let connect = move |_: store::Machine, cancel: Arc<AtomicBool>| -> Box<dyn GuestConnector> {
            Box::new(
                AgentSockConnector::for_socket(v2_hang.clone(), crate::guest_exec::GuestPathStyle::Posix)
                    .with_cancel(cancel),
            )
        };
        let input = io::BufReader::new(PipeReader { rx, buf: Vec::new(), pos: 0 });
        mcp_agent::serve(&machines_hang, "agentvm", input, &mut out, &cancel_for_connect, &connect).unwrap();
        single_json(&String::from_utf8(out).unwrap())
    });
    std::thread::sleep(Duration::from_millis(120));
    drop(tx); // trigger stdin EOF while "hang" is waiting
    let hang_resp = handle.join().unwrap();
    assert_eq!(hang_resp["ok"], true);
    assert_eq!(hang_resp["result"]["error"], "cancelled");

    // Admin exec succeeds once allow_mcp_admin is on.
    store::set_allow_mcp_admin(&machines, "agentvm", true).unwrap();
    let (_, resp) =
        run_agent_once(&machines, "agentvm", r#"{"op":"exec","command":"ok","admin":true}"#, v2_sock);
    assert_eq!(resp["ok"], true);
    assert_eq!(resp["result"]["stdout"], "ok");

    broker.join();
}

#[test]
fn mcp_folder_and_agent_hardening_regression_tests() {
    use std::os::unix::net::UnixListener as SockListener;

    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let (machines, run_dir) = make_vm(dir.path(), "hard", "linux", json!({}));
    let v2_sock = run_dir.join(AGENT_V2_SOCKET_NAME);
    store::set_allow_mcp(&machines, "hard", true).unwrap();
    store::set_allow_mcp_exec(&machines, "hard", true).unwrap();

    let real_parent = dir.path().join("parent");
    let real_folder = real_parent.join("out");
    let decoy_parent = dir.path().join("decoy");
    let decoy_folder = decoy_parent.join("out");
    fs::create_dir_all(&real_folder).unwrap();
    fs::create_dir_all(&decoy_folder).unwrap();
    let real_parent_canon = fs::canonicalize(&real_parent).unwrap();
    let real_folder_canon = fs::canonicalize(&real_folder).unwrap();

    // Trailing slash on symlink MUST be rejected (Darwin XNU O_NOFOLLOW bypass).
    let link_folder = dir.path().join("link");
    symlink(&real_folder, &link_folder).unwrap();
    let link_with_slash = format!("{}/", link_folder.display());
    assert_eq!(call_cli(&machines, &["mcp-folder", "hard", "add", "bad", &link_with_slash, "read"]).0, 1);

    // Trailing slash on real directory is accepted and canonicalized.
    let real_with_slash = format!("{}/", real_folder.display());
    assert_eq!(
        call_cli(&machines, &["mcp-folder", "hard", "add", "ok", &real_with_slash, "read_write"]).0,
        0
    );

    // macOS system volume roots and firmlink parents refused.
    for forbidden in ["/", "/System", "/System/Volumes", "/System/Volumes/Data"] {
        assert_eq!(
            call_cli(&machines, &["mcp-folder", "hard", "add", "sys", forbidden, "read"]).0,
            1,
            "{forbidden} must be rejected"
        );
    }

    // Name bounds: 64 chars ok, 65 chars / dot / colon rejected.
    let n64 = "a".repeat(64);
    let n65 = "a".repeat(65);
    assert_eq!(
        call_cli(&machines, &["mcp-folder", "hard", "add", &n64, real_folder.to_str().unwrap(), "read"]).0,
        0
    );
    for bad_name in [n65.as_str(), "", "a.b", "a:b"] {
        assert_eq!(
            call_cli(
                &machines,
                &["mcp-folder", "hard", "add", bad_name, real_folder.to_str().unwrap(), "read"]
            )
            .0,
            1,
            "{bad_name:?} should be rejected"
        );
    }

    // Unix domain socket in cp_in and cp_out returns invalid_argument (not error) on macOS.
    let sock_file = real_folder_canon.join("sock");
    let _sock_guard = SockListener::bind(&sock_file).unwrap();
    for op in ["cp_in", "cp_out"] {
        let ask = json!({ "op": op, "folder": "ok", "host_path": "sock", "guest_path": "/tmp/x" });
        let (_, resp) = run_agent_once(&machines, "hard", &ask.to_string(), v2_sock.clone());
        assert_eq!(resp["ok"], false, "{op}: {resp}");
        assert_eq!(resp["code"], "invalid_argument", "{op}: {resp}");
    }

    // Missing parent dir does not get created; file-as-parent rejected.
    fs::write(real_folder_canon.join("file.txt"), b"x").unwrap();
    for (op, rel, want) in [
        ("cp_out", "missing_dir/new.txt", "not_found"),
        ("cp_out", "file.txt/child.txt", "not_found"),
        ("cp_in", "missing.txt", "not_found"),
    ] {
        let ask = json!({ "op": op, "folder": "ok", "host_path": rel, "guest_path": "/tmp/x" });
        let (_, resp) = run_agent_once(&machines, "hard", &ask.to_string(), v2_sock.clone());
        assert_eq!(resp["code"], want, "{op} {rel}: {resp}");
    }
    assert!(!real_folder_canon.join("missing_dir").exists());

    // Parent directory swapped to a symlink after add MUST be refused by open_root (Opus M3).
    let moved_parent = dir.path().join("parent-moved");
    fs::rename(&real_parent_canon, &moved_parent).unwrap();
    symlink(&decoy_parent, &real_parent_canon).unwrap();
    fs::write(decoy_folder.join("secret.txt"), b"decoy").unwrap();
    let ask = json!({ "op": "cp_in", "folder": "ok", "host_path": "secret.txt", "guest_path": "/tmp/s" });
    let (_, resp) = run_agent_once(&machines, "hard", &ask.to_string(), v2_sock.clone());
    assert_eq!(resp["ok"], false);
    assert_eq!(resp["code"], "permission_denied", "parent symlink swap bypassed: {resp}");
}

#[test]
fn cli_args_startup_debug_bounded_stderr_and_sanitization_parity() {
    use std::os::fd::{FromRawFd, OwnedFd};

    // ssh allows remote command flags like --json after the remote command word; rejects before.
    assert!(args::parse(&argv(&["ssh", "vm", "gh", "pr", "list", "--json", "number"])).is_ok());
    assert!(args::parse(&argv(&["ssh", "vm", "--json"])).is_err());
    assert!(args::parse(&argv(&["ssh", "--json", "vm"])).is_err());
    assert!(args::parse(&argv(&["ssh", "vm", "--user", "--json"])).is_err());
    assert!(args::parse(&argv(&["help", "--", "--json"])).is_err());

    // Valued flags reject --json=1 and sibling flags.
    assert!(args::parse(&argv(&["duplicate", "vm", "--name", "--json=1"])).is_err());
    assert!(args::parse(&argv(&["duplicate", "vm", "--name", "--throwaway"])).is_err());
    assert!(args::parse(&argv(&["new", "Tiny", "--iso", "--cores", "2"])).is_err());
    assert!(args::parse(&argv(&["disk", "vm", "add", "10", "--folder", "--label", "x"])).is_err());

    // ExecRequest Debug redacts env values.
    let secret = "top-secret-token-999";
    let req = exec::parse(&argv(&["vm", "--env", &format!("API_KEY={secret}"), "--", "true"])).unwrap();
    let dbg = format!("{req:?}");
    assert!(!dbg.contains(secret), "ExecRequest Debug leaked secret: {dbg}");
    assert!(dbg.contains("<redacted>"));

    // Problem::Failed sanitizes ANSI/control bytes; Problem::Usage has no double trailing newline.
    let failed_text = Problem::Failed("bad \x1b[31mred\x1b[0m\nline".into()).to_string();
    assert!(!failed_text.contains('\x1b'), "ANSI leaked: {failed_text:?}");
    let usage_text = Problem::Usage("oops".into()).to_string();
    assert!(!usage_text.ends_with('\n'), "Usage Display should not include trailing newline");

    // report_missing_machines_folder across all framing modes.
    for (words, want_code, check_json) in [
        (vec!["exec", "vm", "--json", "--", "id"], 125u8, true),
        (vec!["cp", "/a", "vm:/b", "--json"], 125u8, true),
        (vec!["cp", "/a", "vm:/b"], 125u8, false),
        (vec!["mcp-agent", "vm"], 0u8, true),
        (vec!["list", "--json"], 1u8, true),
        (vec!["list"], 1u8, false),
    ] {
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = report_missing_machines_folder(&argv(&words), &mut out, &mut err);
        assert_eq!(code, want_code, "{words:?}");
        if check_json {
            let v = single_json(&String::from_utf8(out).unwrap());
            assert!(v.is_object(), "{words:?}: {v}");
        }
    }

    // BoundedFdWriter times out on a full unread pipe and restores blocking mode (clears O_NONBLOCK).
    let mut fds = [0i32; 2];
    // SAFETY: `fds` is a valid 2-element array for `pipe`.
    assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
    // SAFETY: both descriptors are newly created unique fds.
    let (_read_end, write_end) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
    let mut writer = exec::BoundedFdWriter::new(write_end, Duration::from_millis(80));
    let chunk = vec![b'P'; 64 * 1024];
    let mut timed_out = false;
    for _ in 0..32 {
        if let Err(err) = writer.write(&chunk) {
            assert_eq!(err.kind(), io::ErrorKind::TimedOut);
            timed_out = true;
            break;
        }
    }
    assert!(timed_out, "expected BoundedFdWriter to time out on full pipe");
}

#[test]
fn mcp_agent_validation_bounds_and_escape_budget() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let (machines, run_dir) = make_vm(dir.path(), "valvm", "linux", json!({}));
    let v2_sock = run_dir.join(AGENT_V2_SOCKET_NAME);
    store::set_allow_mcp(&machines, "valvm", true).unwrap();
    store::set_allow_mcp_exec(&machines, "valvm", true).unwrap();

    // Empty stdin EOF -> invalid_argument.
    let (mut out, cancel) = (Vec::new(), Arc::new(AtomicBool::new(false)));
    let v2_c = v2_sock.clone();
    let connect = move |_: store::Machine, cancel: Arc<AtomicBool>| -> Box<dyn GuestConnector> {
        Box::new(
            AgentSockConnector::for_socket(v2_c.clone(), crate::guest_exec::GuestPathStyle::Posix)
                .with_cancel(cancel),
        )
    };
    mcp_agent::serve(&machines, "valvm", io::BufReader::new(io::empty()), &mut out, &cancel, &connect)
        .unwrap();
    assert_eq!(single_json(&String::from_utf8(out).unwrap())["code"], "invalid_argument");

    // Pre-request cancel -> cancelled.
    let (mut out, cancel) = (Vec::new(), Arc::new(AtomicBool::new(true)));
    let (_tx, rx) = mpsc::channel::<Vec<u8>>();
    mcp_agent::serve(
        &machines,
        "valvm",
        io::BufReader::new(PipeReader { rx, buf: Vec::new(), pos: 0 }),
        &mut out,
        &cancel,
        &connect,
    )
    .unwrap();
    assert_eq!(single_json(&String::from_utf8(out).unwrap())["code"], "cancelled");

    // Malformed JSON, unknown field, invalid timeout_ms, and secret non-leakage.
    let secret = "never-leak-this-secret";
    for bad in [
        "not json".to_owned(),
        "[]".to_owned(),
        json!({"op":"exec","command":"ok","extra":secret}).to_string(),
        json!({"op":"exec","command":"ok","timeout_ms":0}).to_string(),
        json!({"op":"exec","command":"ok","timeout_ms":600_001}).to_string(),
        json!({"op":"exec","command":"ok","timeout_ms":-5}).to_string(),
        json!({"op":"exec","command":"ok","env":{"BAD=KEY":secret}}).to_string(),
    ] {
        let (_, resp) = run_agent_once(&machines, "valvm", &bad, v2_sock.clone());
        assert_eq!(resp["ok"], false, "{bad}");
        assert_eq!(resp["code"], "invalid_argument", "{bad}: {resp}");
        assert!(!resp.to_string().contains(secret), "secret leaked in {resp}");
    }

    // 256 KiB + 1 request line rejected with invalid_argument.
    let too_long = format!("{{\"op\":\"exec\",\"command\":\"{}\"}}", "a".repeat(256 * 1024));
    let (_, resp) = run_agent_once(&machines, "valvm", &too_long, v2_sock.clone());
    assert_eq!(resp["code"], "invalid_argument");

    // Unknown machine returns not_found without leaking other VM names.
    let (_, resp) = run_agent_once(&machines, "nope", r#"{"op":"exec","command":"ok"}"#, v2_sock.clone());
    assert_eq!(resp["code"], "not_found");
    assert!(!resp["message"].as_str().unwrap().contains("valvm"));

    // Worst-case JSON-escaped 32 KiB stdout+stderr stays well within 512 KiB.
    let broker = MockBroker::start(&v2_sock, 1, |_| {
        MockOutcome::Exec(MockExecReply::Script {
            stdout: vec![0x01; MCP_STREAM_LIMIT],
            stderr: vec![0x02; MCP_STREAM_LIMIT],
            exit_code: Some(0),
            error: None,
            message: None,
            duration_ms: 1,
            delay: Duration::ZERO,
        })
    });
    let (_, resp) = run_agent_once(&machines, "valvm", r#"{"op":"exec","command":"esc"}"#, v2_sock);
    assert_eq!(resp["ok"], true);
    let wire_len = guesthouse_basics::json_text::compact(&resp).len();
    assert!(wire_len < 512 * 1024, "escaped MCP response too large: {wire_len}");
    broker.join();
}
