// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Tests for `mcp-agent` `stdin_base64`, recursive folder `cp`, `mcp-folder --hidden`, and CLI `cp -r`.

use super::*;
use crate::guest_exec::mock_v2::{MockBroker, MockExecReply, MockOutcome};
use crate::guest_exec::promise::{NO_CP_DIR_MESSAGE, NO_STDIN_MESSAGE};
use crate::guest_exec::{AGENT_V2_SOCKET_NAME, AgentSockConnector, GuestConnector};
use crate::store::{self, McpFolder, McpFolderMode};
use guesthouse_guest_exec::frame::CONNECTION_STREAM;
use guesthouse_guest_exec::pax::{PaxLimits, PaxWriter};
use guesthouse_guest_exec::v2::{
    CLIENT_STREAM_ID, DEFAULT_INITIAL_WINDOW, DEFAULT_MAX_STREAMS, HelloV2, OpenRequestV2, V2FrameDecoder,
    encode_cp_result_v2,
};
use guesthouse_guest_exec::{CpFailureKind, CpResultPayload, ExecError, FrameType, OpenKind, encode_frame};
use serde_json::{Value, json};
use std::io::{Read, Write};
use std::os::unix::fs::symlink;
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::mpsc::{self, Receiver};

fn argv(words: &[&str]) -> Vec<String> {
    words.iter().map(|w| (*w).to_owned()).collect()
}

fn call_cli(machines: &Path, words: &[&str]) -> (u8, String, String) {
    let mut out = Vec::new();
    let mut err = Vec::new();
    let code = run_cli_with_io(machines, &argv(words), &mut out, &mut err, false);
    (code, String::from_utf8(out).unwrap(), String::from_utf8(err).unwrap())
}

fn make_vm(dir: &Path, id: &str, kind: &str, extra: Value) -> (PathBuf, PathBuf) {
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

fn mark_running(run_dir: &Path) {
    let me = crate::process::identify(std::process::id() as i32).unwrap();
    crate::process::write_file(&run_dir.join(crate::agent::PID_FILE), &me).unwrap();
}

fn single_json(text: &str) -> Value {
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 1, "expected 1 JSON line, got: {text:?}");
    serde_json::from_str(lines[0]).expect("valid JSON line")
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

fn run_agent_once(machines: &Path, vm: &str, request_line: &str, v2_sock: PathBuf) -> Value {
    let mut out = Vec::new();
    let cancel = Arc::new(AtomicBool::new(false));
    let connect = move |machine: Machine, c: Arc<AtomicBool>| -> Box<dyn GuestConnector> {
        let style = if machine.kind == crate::launch::WINDOWS {
            crate::guest_exec::GuestPathStyle::Windows
        } else {
            crate::guest_exec::GuestPathStyle::Posix
        };
        Box::new(AgentSockConnector::for_socket(v2_sock.clone(), style).with_cancel(c))
    };
    let (tx, rx) = mpsc::channel::<Vec<u8>>();
    tx.send(format!("{request_line}\n").into_bytes()).unwrap();
    let input = io::BufReader::new(PipeReader { rx, buf: Vec::new(), pos: 0 });
    mcp_agent::serve(machines, vm, input, &mut out, &cancel, &connect).unwrap();
    drop(tx);
    single_json(&String::from_utf8(out).unwrap())
}

fn encode_b64(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0];
        let b1 = if chunk.len() > 1 { chunk[1] } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] } else { 0 };
        out.push(TABLE[(b0 >> 2) as usize] as char);
        out.push(TABLE[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[(((b1 & 0x0f) << 2) | (b2 >> 6)) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 { TABLE[(b2 & 0x3f) as usize] as char } else { '=' });
    }
    out
}

#[test]
fn mcp_folder_hidden_cli_and_json_contract() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let (machines, _) = make_vm(dir.path(), "hidvm", "linux", json!({ "allow_mcp": true }));
    let work = dir.path().join("workspace");
    fs::create_dir_all(&work).unwrap();
    let work_real = work.canonicalize().unwrap();

    // Default folder: hidden == false
    let (code, out, err) = call_cli(
        &machines,
        &["mcp-folder", "hidvm", "add", "plain", &work_real.display().to_string(), "read", "--json"],
    );
    assert_eq!(code, 0, "err={err}");
    let added = single_json(&out);
    assert_eq!(added["name"], "plain");
    assert_eq!(added["hidden"], false);

    // Hidden folder: hidden == true
    let (code, out, err) = call_cli(
        &machines,
        &[
            "mcp-folder",
            "hidvm",
            "add",
            "dotfiles",
            &work_real.display().to_string(),
            "read-write",
            "--hidden",
            "--json",
        ],
    );
    assert_eq!(code, 0, "err={err}");
    let added_h = single_json(&out);
    assert_eq!(added_h["name"], "dotfiles");
    assert_eq!(added_h["hidden"], true);

    // list --json exposes hidden, NEVER exposes path
    let (code, out, _) = call_cli(&machines, &["list", "--json"]);
    assert_eq!(code, 0);
    let list = single_json(&out);
    let folders = list[0]["mcp_folders"].as_array().unwrap();
    assert_eq!(folders.len(), 2);
    assert_eq!(folders[0]["hidden"], false);
    assert!(folders[0].get("path").is_none());
    assert_eq!(folders[1]["hidden"], true);
    assert!(folders[1].get("path").is_none());

    // show --json exposes hidden and path
    let (code, out, _) = call_cli(&machines, &["show", "hidvm", "--json"]);
    assert_eq!(code, 0);
    let shown = single_json(&out);
    assert_eq!(shown["mcp_folders"][0]["hidden"], false);
    assert_eq!(shown["mcp_folders"][1]["hidden"], true);
}

#[test]
fn mcp_agent_exec_stdin_base64_validation_echo_and_older_guest() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let (machines, run_dir) =
        make_vm(dir.path(), "stvm", "linux", json!({ "allow_mcp": true, "allow_mcp_exec": true }));
    mark_running(&run_dir);
    let v2_sock = run_dir.join(AGENT_V2_SOCKET_NAME);

    // 1. Invalid base64, non-string, and > 131_072 bytes rejected before connecting.
    let secret_payload = "TOP_SECRET_DO_NOT_ECHO_12345";
    for bad_req in [
        json!({ "op": "exec", "command": "cat", "stdin_base64": format!("!!!{secret_payload}") }),
        json!({ "op": "exec", "command": "cat", "stdin_base64": 12345 }),
        json!({ "op": "exec", "command": "cat", "stdin_base64": "YWJj\n" }),
    ] {
        let resp = run_agent_once(&machines, "stvm", &bad_req.to_string(), v2_sock.clone());
        assert_eq!(resp["ok"], false, "resp={resp}");
        assert_eq!(resp["code"], "invalid_argument");
        assert_eq!(resp["message"], "stdin_base64 has to be valid base64 text.");
        assert!(!resp.to_string().contains(secret_payload));
    }

    let oversize = encode_b64(&vec![b'A'; 131_073]);
    let resp = run_agent_once(
        &machines,
        "stvm",
        &json!({ "op": "exec", "command": "cat", "stdin_base64": oversize }).to_string(),
        v2_sock.clone(),
    );
    assert_eq!(resp["ok"], false);
    assert_eq!(resp["code"], "size_limit_exceeded");
    assert_eq!(resp["message"], "stdin_base64 is too large: at most 131072 bytes are allowed.");

    // 2. Valid stdin_base64 (text + empty "") echoed through mock broker.
    let broker = MockBroker::start(&v2_sock, 2, |_| {
        MockOutcome::Exec(MockExecReply::EchoStdin { exit_code: 0, stderr: Vec::new() })
    });
    let resp = run_agent_once(
        &machines,
        "stvm",
        &json!({ "op": "exec", "command": "cat", "stdin_base64": encode_b64(b"hello stdin\n") }).to_string(),
        v2_sock.clone(),
    );
    assert_eq!(resp["ok"], true, "resp={resp}");
    assert_eq!(resp["result"]["stdout"], "hello stdin\n");
    assert_eq!(resp["result"]["exit_code"], 0);

    let empty_resp = run_agent_once(
        &machines,
        "stvm",
        &json!({ "op": "exec", "command": "cat", "stdin_base64": "" }).to_string(),
        v2_sock.clone(),
    );
    assert_eq!(empty_resp["ok"], true, "empty_resp={empty_resp}");
    assert_eq!(empty_resp["result"]["stdout"], "");
    assert_eq!(empty_resp["result"]["exit_code"], 0);
    let recorded = broker.recorded_v2.clone();
    broker.join();
    {
        let recorded = recorded.lock().unwrap();
        assert_eq!(recorded.len(), 2);
        for open in recorded.iter() {
            assert!(matches!(open, OpenRequestV2::Exec { stdin: true, .. }));
        }
    }

    // 3. Older guest without exec_stdin fails cleanly without sending OPEN.
    let old_hello = HelloV2 {
        version: 2,
        features: vec!["exec".into(), "cp_in".into(), "cp_out".into()],
        max_streams: DEFAULT_MAX_STREAMS,
        initial_window: DEFAULT_INITIAL_WINDOW,
        session: None,
    };
    let old_broker = MockBroker::start_with_hello(&v2_sock, 1, old_hello, |_| {
        MockOutcome::Exec(MockExecReply::EchoStdin { exit_code: 0, stderr: Vec::new() })
    });
    let old_recorded = old_broker.recorded.clone();
    let old_resp = run_agent_once(
        &machines,
        "stvm",
        &json!({ "op": "exec", "command": "cat", "stdin_base64": encode_b64(b"abc") }).to_string(),
        v2_sock,
    );
    old_broker.join();
    assert_eq!(old_resp["ok"], true, "old_resp={old_resp}");
    assert_eq!(old_resp["result"]["error"], "start_failed");
    assert_eq!(old_resp["result"]["message"], NO_STDIN_MESSAGE);
    assert!(old_recorded.lock().unwrap().is_empty(), "OPEN must not be sent to older guest");
}

#[test]
fn mcp_agent_recursive_cp_contract_dot_hidden_symlinks_overwrite_and_old_guest() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let (machines, run_dir) = make_vm(dir.path(), "cpvm", "linux", json!({ "allow_mcp": true }));
    mark_running(&run_dir);
    let v2_sock = run_dir.join(AGENT_V2_SOCKET_NAME);

    let root = dir.path().join("shared");
    fs::create_dir_all(root.join("proj/sub")).unwrap();
    fs::write(root.join("proj/a.txt"), b"alpha").unwrap();
    fs::write(root.join("proj/sub/b.txt"), b"beta").unwrap();
    fs::create_dir_all(root.join("with_hidden")).unwrap();
    fs::write(root.join("with_hidden/.secret"), b"shh").unwrap();
    fs::create_dir_all(root.join("with_link")).unwrap();
    symlink("/etc/hosts", root.join("with_link/badlink")).unwrap();
    fs::create_dir_all(root.join("existing_dir")).unwrap();
    let root_real = root.canonicalize().unwrap();

    store::set_mcp_folders(
        &machines,
        "cpvm",
        &[
            McpFolder {
                name: "nohid".into(),
                path: root_real.display().to_string(),
                mode: McpFolderMode::ReadWrite,
                hidden: false,
            },
            McpFolder {
                name: "yeshid".into(),
                path: root_real.display().to_string(),
                mode: McpFolderMode::ReadWrite,
                hidden: true,
            },
        ],
    )
    .unwrap();

    // host_path: "." rejected for cp_out, recursive:false, and cp_in with trailing slash guest_path
    for req in [
        json!({ "op": "cp_out", "folder": "nohid", "host_path": ".", "guest_path": "/tmp/src", "recursive": true }),
        json!({ "op": "cp_in", "folder": "nohid", "host_path": ".", "guest_path": "/tmp/dst", "recursive": false }),
        json!({ "op": "cp_in", "folder": "nohid", "host_path": ".", "guest_path": "/tmp/dst/", "recursive": true }),
        json!({ "op": "cp_in", "folder": "nohid", "host_path": ".", "guest_path": "C:\\dst\\", "recursive": true }),
    ] {
        let resp = run_agent_once(&machines, "cpvm", &req.to_string(), v2_sock.clone());
        assert_eq!(resp["ok"], false, "req={req} resp={resp}");
        assert_eq!(resp["code"], "invalid_argument", "req={req} resp={resp}");
    }

    // Hidden path denied when folder.hidden == false (both direct and inside directory tree)
    let hid_direct = run_agent_once(
        &machines,
        "cpvm",
        &json!({ "op": "cp_in", "folder": "nohid", "host_path": "with_hidden/.secret", "guest_path": "/tmp/x" })
            .to_string(),
        v2_sock.clone(),
    );
    assert_eq!(hid_direct["ok"], false);
    assert_eq!(hid_direct["code"], "permission_denied");

    // Existing destination on recursive cp_out rejected with invalid_argument
    let exist_resp = run_agent_once(
        &machines,
        "cpvm",
        &json!({ "op": "cp_out", "folder": "nohid", "host_path": "existing_dir", "guest_path": "/tmp/g", "recursive": true })
            .to_string(),
        v2_sock.clone(),
    );
    assert_eq!(exist_resp["ok"], false);
    assert_eq!(exist_resp["code"], "invalid_argument");

    // Recursive cp_in of proj -> succeeds with files=2, bytes=9
    let broker = MockBroker::start(&v2_sock, 4, |open| match open {
        OpenKind::CpPut(put) if put.path == "/tmp/dst_proj" => MockOutcome::CpDirPut {
            files: 2,
            reported_bytes: Some(9),
            error: None,
            message: None,
            skipped: vec![],
        },
        OpenKind::CpPut(_) => MockOutcome::CpDirPut {
            files: 0,
            reported_bytes: Some(0),
            error: None,
            message: None,
            skipped: vec![],
        },
        OpenKind::CpGet(_) => {
            let mut w = PaxWriter::new(Vec::new(), PaxLimits::default());
            w.write_dir("nested", 0o755).unwrap();
            w.begin_file("nested/hello.txt", 5, 0o644).unwrap();
            w.write_file_chunk(b"world").unwrap();
            w.end_file().unwrap();
            let (tar_bytes, stats) = w.finish().unwrap();
            MockOutcome::CpDirGet {
                bytes: tar_bytes,
                files: stats.files,
                reported_bytes: stats.bytes,
                error: None,
                message: None,
                skipped: vec![],
            }
        }
        _ => unreachable!(),
    });

    // 1) cp_in proj
    let ok_in = run_agent_once(
        &machines,
        "cpvm",
        &json!({ "op": "cp_in", "folder": "nohid", "host_path": "proj", "guest_path": "/tmp/dst_proj", "recursive": true })
            .to_string(),
        v2_sock.clone(),
    );
    assert_eq!(ok_in["ok"], true, "ok_in={ok_in}");
    assert_eq!(ok_in["result"]["files"], 2);
    assert_eq!(ok_in["result"]["bytes"], 9);

    // 2) cp_in with_hidden on nohid -> permission_denied
    let hid_tree = run_agent_once(
        &machines,
        "cpvm",
        &json!({ "op": "cp_in", "folder": "nohid", "host_path": "with_hidden", "guest_path": "/tmp/h", "recursive": true })
            .to_string(),
        v2_sock.clone(),
    );
    assert_eq!(hid_tree["ok"], false, "hid_tree={hid_tree}");
    assert_eq!(hid_tree["code"], "permission_denied");

    // 3) cp_in with_link -> permission_denied
    let link_tree = run_agent_once(
        &machines,
        "cpvm",
        &json!({ "op": "cp_in", "folder": "nohid", "host_path": "with_link", "guest_path": "/tmp/l", "recursive": true })
            .to_string(),
        v2_sock.clone(),
    );
    assert_eq!(link_tree["ok"], false, "link_tree={link_tree}");
    assert_eq!(link_tree["code"], "permission_denied");

    // 4) cp_out recursive -> unpacks nested/hello.txt
    let ok_out = run_agent_once(
        &machines,
        "cpvm",
        &json!({ "op": "cp_out", "folder": "nohid", "host_path": "unpacked", "guest_path": "/tmp/src", "recursive": true })
            .to_string(),
        v2_sock.clone(),
    );
    assert_eq!(ok_out["ok"], true, "ok_out={ok_out}");
    assert_eq!(ok_out["result"]["files"], 1);
    assert_eq!(ok_out["result"]["bytes"], 5);
    assert_eq!(fs::read(root_real.join("unpacked/nested/hello.txt")).unwrap(), b"world");
    broker.join();

    // 5) cp_in host_path: "." with recursive: true on an empty/clean folder root
    let clean_root = dir.path().join("clean_root");
    fs::create_dir_all(&clean_root).unwrap();
    fs::write(clean_root.join("top.txt"), b"ok").unwrap();
    let clean_real = clean_root.canonicalize().unwrap();
    store::set_mcp_folders(
        &machines,
        "cpvm",
        &[McpFolder {
            name: "clean".into(),
            path: clean_real.display().to_string(),
            mode: McpFolderMode::Read,
            hidden: false,
        }],
    )
    .unwrap();
    let dot_broker = MockBroker::start(&v2_sock, 1, |_| MockOutcome::CpDirPut {
        files: 1,
        reported_bytes: Some(2),
        error: None,
        message: None,
        skipped: vec![],
    });
    let dot_in = run_agent_once(
        &machines,
        "cpvm",
        &json!({ "op": "cp_in", "folder": "clean", "host_path": ".", "guest_path": "/tmp/whole", "recursive": true })
            .to_string(),
        v2_sock.clone(),
    );
    dot_broker.join();
    assert_eq!(dot_in["ok"], true, "dot_in={dot_in}");
    assert_eq!(dot_in["result"]["files"], 1);
    assert_eq!(dot_in["result"]["bytes"], 2);

    // Non-concrete destination names for host_path: "." must all fail with invalid_argument before connecting.
    for bad_dst in [
        "",
        "/",
        "\\",
        "/tmp/",
        "C:\\dst\\",
        ".",
        "..",
        "/tmp/.",
        "/tmp/..",
        "C:\\dst\\.",
        "C:\\dst\\..",
        "C:",
    ] {
        let resp = run_agent_once(
            &machines,
            "cpvm",
            &json!({ "op": "cp_in", "folder": "clean", "host_path": ".", "guest_path": bad_dst, "recursive": true })
                .to_string(),
            v2_sock.clone(),
        );
        assert_eq!(resp["ok"], false, "bad_dst={bad_dst} resp={resp}");
        assert_eq!(resp["code"], "invalid_argument", "bad_dst={bad_dst} resp={resp}");
    }

    // 6) Older guest without cp_dir -> ok:true with start_failed & NO_CP_DIR_MESSAGE, zero OPEN sent
    let old_hello = HelloV2 {
        version: 2,
        features: vec!["exec".into(), "cp_in".into(), "cp_out".into()],
        max_streams: DEFAULT_MAX_STREAMS,
        initial_window: DEFAULT_INITIAL_WINDOW,
        session: None,
    };
    let old_broker = MockBroker::start_with_hello(&v2_sock, 1, old_hello, |_| unreachable!());
    let old_recorded = old_broker.recorded.clone();
    let old_resp = run_agent_once(
        &machines,
        "cpvm",
        &json!({ "op": "cp_in", "folder": "clean", "host_path": ".", "guest_path": "/tmp/whole", "recursive": true })
            .to_string(),
        v2_sock,
    );
    old_broker.join();
    assert_eq!(old_resp["ok"], true, "old_resp={old_resp}");
    assert_eq!(old_resp["result"]["error"], "start_failed");
    assert_eq!(old_resp["result"]["message"], NO_CP_DIR_MESSAGE);
    assert!(old_recorded.lock().unwrap().is_empty());
}

#[test]
fn cli_cp_recursive_flag_parsing_and_empty_dir_round_trip() {
    for flag in ["-r", "-R", "--recursive"] {
        let parsed = cp::parse(&argv(&[flag, "vm:/tmp/a", "/tmp/b", "--json"])).unwrap();
        assert!(parsed.recursive, "{flag}");
        assert!(parsed.json);
    }
    let bad = cp::parse(&argv(&["--recursive=yes", "vm:/tmp/a", "/tmp/b"])).unwrap_err();
    assert!(bad.to_string().contains("--recursive takes no value."));

    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let (machines, run_dir) = make_vm(dir.path(), "dirvm", "linux", json!({}));
    mark_running(&run_dir);
    let v2_sock = run_dir.join(AGENT_V2_SOCKET_NAME);

    let empty_tar = PaxWriter::new(Vec::new(), PaxLimits::default()).finish().unwrap().0;
    let broker = MockBroker::start(&v2_sock, 1, move |_| MockOutcome::CpDirGet {
        bytes: empty_tar.clone(),
        files: 0,
        reported_bytes: 0,
        error: None,
        message: None,
        skipped: vec![],
    });
    let dst = dir.path().join("empty_out");
    let (code, out, err) =
        call_cli(&machines, &["cp", "-r", "dirvm:/tmp/empty", &dst.display().to_string(), "--json"]);
    broker.join();
    assert_eq!(code, 0, "out={out} err={err}");
    let json = single_json(&out);
    assert_eq!(json["files"], 0);
    assert_eq!(json["bytes"], 0);
    assert!(json["error"].is_null());
    assert!(dst.is_dir());
}

#[test]
fn mcp_agent_preserves_guest_failure_kind_codes_for_recursive_cp() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let (machines, run_dir) = make_vm(dir.path(), "fkvm", "linux", json!({ "allow_mcp": true }));
    mark_running(&run_dir);
    let v2_sock = run_dir.join(AGENT_V2_SOCKET_NAME);

    let root = dir.path().join("shared");
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(root.join("src/a.txt"), b"x").unwrap();
    let root_real = root.canonicalize().unwrap();
    store::set_mcp_folders(
        &machines,
        "fkvm",
        &[McpFolder {
            name: "work".into(),
            path: root_real.display().to_string(),
            mode: McpFolderMode::ReadWrite,
            hidden: false,
        }],
    )
    .unwrap();

    type Case =
        (&'static str, &'static str, &'static str, Option<CpFailureKind>, &'static str, Option<&'static str>);
    let cases: [Case; 5] = [
        (
            "cp_out",
            "o1",
            "/guest/big",
            Some(CpFailureKind::EntryLimit),
            "too many entries",
            Some("size_limit_exceeded"),
        ),
        (
            "cp_out",
            "o2",
            "/guest/huge",
            Some(CpFailureKind::ByteLimit),
            "too many bytes",
            Some("size_limit_exceeded"),
        ),
        (
            "cp_out",
            "o3",
            "/guest/link",
            Some(CpFailureKind::PolicyDenied),
            "/secret/symlink",
            Some("permission_denied"),
        ),
        (
            "cp_in",
            "src",
            "/guest/link",
            Some(CpFailureKind::PolicyDenied),
            "/secret/dst",
            Some("permission_denied"),
        ),
        ("cp_out", "o4", "/guest/missing", None, "source missing", None),
    ];

    let _ = fs::remove_file(&v2_sock);
    let listener = UnixListener::bind(&v2_sock).unwrap();
    let server = std::thread::spawn(move || {
        let hello = HelloV2::new(DEFAULT_MAX_STREAMS, DEFAULT_INITIAL_WINDOW).encode().unwrap();
        for (_, _, _, kind, msg, _) in cases {
            let (mut stream, _) = listener.accept().unwrap();
            let mut decoder = V2FrameDecoder::new();
            let mut buf = [0u8; 4096];
            let mut saw_open = false;
            while !saw_open {
                let n = stream.read(&mut buf).unwrap();
                let mut left = &buf[..n];
                while let Some(frame) = decoder.next_frame(&mut left).unwrap() {
                    if frame.kind == FrameType::Hello {
                        let raw = encode_frame(FrameType::Hello, CONNECTION_STREAM, &hello).unwrap();
                        stream.write_all(&raw).unwrap();
                    } else if frame.kind == FrameType::Open {
                        saw_open = true;
                        break;
                    }
                }
            }
            let payload = encode_cp_result_v2(&CpResultPayload {
                error: Some(ExecError::StartFailed),
                failure_kind: kind,
                message: Some(msg.into()),
                ..Default::default()
            })
            .unwrap();
            let raw = encode_frame(FrameType::Result, CLIENT_STREAM_ID, &payload).unwrap();
            stream.write_all(&raw).unwrap();
            let _ = stream.flush();
        }
    });

    for (op, host, guest, _, _, expected_code) in cases {
        let resp = run_agent_once(
            &machines,
            "fkvm",
            &json!({ "op": op, "folder": "work", "host_path": host, "guest_path": guest, "recursive": true })
                .to_string(),
            v2_sock.clone(),
        );
        if let Some(code) = expected_code {
            assert_eq!(resp["ok"], false, "op={op} host={host} resp={resp}");
            assert_eq!(resp["code"], code, "op={op} host={host} resp={resp}");
            if code == "permission_denied" {
                assert!(!resp["message"].as_str().unwrap().contains('/'), "leaked guest path: {resp}");
            }
        } else {
            assert_eq!(resp["ok"], true, "resp={resp}");
            assert_eq!(resp["result"]["error"], "start_failed");
        }
    }
    server.join().unwrap();
}

#[test]
fn guest_policy_denied_preserves_skipped_on_cli_and_old_broker_eof_advises_restart() {
    use crate::guest_exec::{CpOptions, GuestPathStyle, run_cp_dir_get};

    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let (machines, run_dir) = make_vm(dir.path(), "gpvm", "linux", json!({ "allow_mcp": true }));
    mark_running(&run_dir);
    let root = dir.path().join("shared");
    fs::create_dir_all(&root).unwrap();
    let root_real = root.canonicalize().unwrap();
    store::add_mcp_folder(
        &machines,
        "gpvm",
        &McpFolder {
            name: "work".into(),
            path: root_real.display().to_string(),
            mode: McpFolderMode::ReadWrite,
            hidden: false,
        },
    )
    .unwrap();
    let v2_sock = run_dir.join(AGENT_V2_SOCKET_NAME);
    let listener = UnixListener::bind(&v2_sock).unwrap();

    let server = std::thread::spawn(move || {
        let hello = HelloV2::new(DEFAULT_MAX_STREAMS, DEFAULT_INITIAL_WINDOW).encode().unwrap();
        // Connections 1 & 2 (CLI + MCP): guest reports PolicyDenied with a skipped nested symlink.
        for _ in 0..2 {
            let (mut stream, _) = listener.accept().unwrap();
            let mut decoder = V2FrameDecoder::new();
            let mut buf = [0u8; 4096];
            let mut saw_open = false;
            while !saw_open {
                let n = stream.read(&mut buf).unwrap();
                let mut left = &buf[..n];
                while let Some(frame) = decoder.next_frame(&mut left).unwrap() {
                    if frame.kind == FrameType::Hello {
                        let raw = encode_frame(FrameType::Hello, CONNECTION_STREAM, &hello).unwrap();
                        stream.write_all(&raw).unwrap();
                    } else if frame.kind == FrameType::Open {
                        saw_open = true;
                        break;
                    }
                }
            }
            let payload = encode_cp_result_v2(&CpResultPayload {
                error: Some(ExecError::StartFailed),
                failure_kind: Some(CpFailureKind::PolicyDenied),
                message: Some("symlink /secret/guest/path".into()),
                skipped: vec!["sub/guest-link".into()],
                ..Default::default()
            })
            .unwrap();
            let raw = encode_frame(FrameType::Result, CLIENT_STREAM_ID, &payload).unwrap();
            stream.write_all(&raw).unwrap();
            let _ = stream.flush();
        }
        // Connection 3: legacy broker hangs up cleanly on client HELLO.
        let (mut stream, _) = listener.accept().unwrap();
        let mut buf = [0u8; 4096];
        let _ = stream.read(&mut buf);
        drop(stream);
    });

    // 1. CLI `cp -r` preserves guest `skipped` paths and original guest diagnostic message.
    let cli_dst = dir.path().join("cli_out");
    let conn = AgentSockConnector::for_socket(v2_sock.clone(), GuestPathStyle::Posix);
    let cli_res = run_cp_dir_get(&conn, "/guest/dir", cli_dst.to_str().unwrap(), &CpOptions::default());
    assert_eq!(cli_res.error, Some(ExecError::StartFailed));
    assert_eq!(cli_res.skipped, vec!["sub/guest-link"]);
    assert_eq!(cli_res.message.as_deref(), Some("symlink /secret/guest/path"));

    // 2. MCP `cp_out` returns `permission_denied` with generic message (never leaks guest path).
    let mcp_resp = run_agent_once(
        &machines,
        "gpvm",
        &json!({ "op": "cp_out", "folder": "work", "host_path": "mcp_out", "guest_path": "/guest/dir", "recursive": true })
            .to_string(),
        v2_sock.clone(),
    );
    assert_eq!(mcp_resp["ok"], false, "{mcp_resp}");
    assert_eq!(mcp_resp["code"], "permission_denied");
    assert!(!mcp_resp["message"].as_str().unwrap().contains("guest-link"), "{mcp_resp}");

    // 3. Legacy broker clean EOF on `cp -r` advises shutting the machine down and starting it again.
    let old_dst = dir.path().join("old_out");
    let old_res = run_cp_dir_get(&conn, "/guest/dir", old_dst.to_str().unwrap(), &CpOptions::default());
    assert_eq!(old_res.error, Some(ExecError::StartFailed));
    assert_eq!(
        old_res.message.as_deref(),
        Some(
            "This machine was started by an older Guesthouse, which doesn't support folder copy yet, so shut the machine down and start it again."
        )
    );
    server.join().unwrap();
}
