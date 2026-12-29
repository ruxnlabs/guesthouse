// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
use super::agent_sock::{
    AGENT_V2_SOCKET_NAME, AgentSockConnector, AgentV2Status, current_euid, probe_for_uid,
};
use super::connect::{GuestConnector, GuestPathStyle};
use super::copy::{CpOptions, run_cp_get, run_cp_put};
use super::copy_fs::AnchoredDir;
use super::copy_mcp::{CopyLimits, LimitedCopy, run_cp_get_anchored, run_cp_put_opened};
use super::mock_v2::{MockBroker, MockExecReply, MockOutcome, dummy_exec};
use super::v2_client::{ExecOptions, Output, Timing, run_exec};
use crate::{process, store};
use guesthouse_guest_exec::result::{MCP_STREAM_LIMIT, map_cli_exit_code};
use guesthouse_guest_exec::{ExecError, OpenKind};
use std::fs;
use std::os::unix::fs::symlink;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

fn seed_running_vm(machines: &std::path::Path, id: &str, kind: &str) -> store::Machine {
    let vm_dir = machines.join(id);
    let run_dir = store::run_folder(machines, id);
    fs::create_dir_all(&vm_dir).unwrap();
    fs::create_dir_all(&run_dir).unwrap();
    fs::write(
        vm_dir.join(store::MACHINE_FILE),
        serde_json::json!({
            "name": id, "kind": kind, "cores": 2, "memory_mb": 2048, "disk": "disk.img"
        })
        .to_string(),
    )
    .unwrap();
    let me = process::identify(std::process::id() as i32).unwrap();
    process::write_file(&run_dir.join(crate::agent::PID_FILE), &me).unwrap();
    store::find(machines, id).unwrap()
}

#[test]
fn agent_v2_connector_validates_running_state_symlink_type_and_uid() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let machines = dir.path().join("Machines");
    let vm = seed_running_vm(&machines, "dev", "linux");
    let run_dir = store::run_folder(&machines, "dev");
    let sock = run_dir.join(AGENT_V2_SOCKET_NAME);

    // Missing socket -> Absent / AgentUnreachable.
    assert_eq!(probe_for_uid(&machines, &vm, current_euid()), AgentV2Status::Absent);
    let conn = AgentSockConnector::new(machines.clone(), store::find(&machines, "dev").unwrap());
    let err = match conn.connect() {
        Err(err) => err,
        Ok(_) => panic!("expected AgentUnreachable when socket is missing"),
    };
    assert_eq!(err.error, ExecError::AgentUnreachable);

    // Regular file instead of socket -> refused.
    fs::write(&sock, b"not-a-socket").unwrap();
    assert!(matches!(probe_for_uid(&machines, &vm, current_euid()), AgentV2Status::Refused(_)));
    let err = match conn.connect() {
        Err(err) => err,
        Ok(_) => panic!("expected non-socket refusal"),
    };
    assert_eq!(err.error, ExecError::AgentUnreachable);
    assert!(err.message.contains("not a Unix socket"));
    fs::remove_file(&sock).unwrap();

    // Symlink to real socket -> refused.
    let target = dir.path().join("real.sock");
    let _listener = std::os::unix::net::UnixListener::bind(&target).unwrap();
    symlink(&target, &sock).unwrap();
    assert!(matches!(probe_for_uid(&machines, &vm, current_euid()), AgentV2Status::Refused(_)));
    let err = match conn.connect() {
        Err(err) => err,
        Ok(_) => panic!("expected symlink refusal"),
    };
    assert_eq!(err.error, ExecError::AgentUnreachable);
    assert!(err.message.contains("symbolic link"));
    fs::remove_file(&sock).unwrap();

    // Real socket with mismatched expected UID -> refused.
    let _real = std::os::unix::net::UnixListener::bind(&sock).unwrap();
    let wrong_uid = current_euid().wrapping_add(1);
    assert!(matches!(probe_for_uid(&machines, &vm, wrong_uid), AgentV2Status::Refused(_)));
    let conn_wrong = AgentSockConnector::new(machines.clone(), store::find(&machines, "dev").unwrap())
        .with_expected_uid(wrong_uid);
    let err = match conn_wrong.connect() {
        Err(err) => err,
        Ok(_) => panic!("expected wrong-uid refusal"),
    };
    assert_eq!(err.error, ExecError::AgentUnreachable);
    assert!(err.message.contains("another user"));

    // Matching UID succeeds.
    assert_eq!(probe_for_uid(&machines, &vm, current_euid()), AgentV2Status::Ready);
    assert!(conn.connect().is_ok());

    // Stopped VM -> VmNotRunning.
    fs::remove_file(run_dir.join(crate::agent::PID_FILE)).unwrap();
    let err = match conn.connect() {
        Err(err) => err,
        Ok(_) => panic!("expected VmNotRunning when stopped"),
    };
    assert_eq!(err.error, ExecError::VmNotRunning);
}

#[test]
fn v2_exec_streams_output_preserves_large_exit_code_and_truncates_at_limit() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let sock = dir.path().join(AGENT_V2_SOCKET_NAME);
    let big_stdout = vec![b'A'; MCP_STREAM_LIMIT + 1024];
    let broker = MockBroker::start(&sock, 2, move |open| match open {
        OpenKind::Exec(req) if req.command == "big" => MockOutcome::Exec(MockExecReply::Script {
            stdout: big_stdout.clone(),
            stderr: b"err".to_vec(),
            exit_code: Some(0xC000_0005),
            error: None,
            message: None,
            duration_ms: 42,
            delay: Duration::ZERO,
        }),
        _ => MockOutcome::Exec(MockExecReply::Script {
            stdout: b"hi".to_vec(),
            stderr: b"".to_vec(),
            exit_code: Some(7),
            error: None,
            message: None,
            duration_ms: 5,
            delay: Duration::ZERO,
        }),
    });

    let conn = AgentSockConnector::for_socket(sock, GuestPathStyle::Windows);
    let mut big_req = dummy_exec("big");
    big_req.admin = true;
    let res = run_exec(&conn, big_req, Output::Kept { limit: MCP_STREAM_LIMIT }, &ExecOptions::default());
    assert_eq!(res.error(), None);
    assert_eq!(res.exit_code(), Some(0xC000_0005));
    assert!(res.truncated);
    assert_eq!(res.stdout.len(), MCP_STREAM_LIMIT);
    assert_eq!(res.stderr, "err");
    assert_eq!(map_cli_exit_code(&res), (123, Some(0xC000_0005)));

    let res2 = run_exec(&conn, dummy_exec("small"), Output::Kept { limit: 1024 }, &ExecOptions::default());
    assert_eq!(res2.exit_code(), Some(7));
    assert_eq!(res2.stdout, "hi");
    assert_eq!(map_cli_exit_code(&res2), (7, None));

    let recorded = broker.recorded.clone();
    broker.join();
    let seen = broker_recorded(&res2, &recorded);
    assert_eq!(seen, 2);
}

fn broker_recorded<T>(_x: &T, rec: &std::sync::Mutex<Vec<OpenKind>>) -> usize {
    rec.lock().unwrap().len()
}

#[test]
fn v2_exec_cancel_sends_cancel_and_reports_cancelled() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let sock = dir.path().join(AGENT_V2_SOCKET_NAME);
    let broker = MockBroker::start(&sock, 1, |_| {
        MockOutcome::Exec(MockExecReply::WaitForCancel {
            chunk: b"started".to_vec(),
            max_wait: Duration::from_secs(3),
        })
    });

    let cancel = Arc::new(AtomicBool::new(false));
    let cancel_bg = cancel.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(80));
        cancel_bg.store(true, Ordering::Release);
    });

    let conn = AgentSockConnector::for_socket(sock, GuestPathStyle::Posix);
    let opts = ExecOptions {
        cancel,
        timing: Timing {
            late: Duration::from_secs(1),
            after_cancel: Duration::from_secs(2),
            look: Duration::from_millis(15),
            write: Duration::from_secs(2),
        },
    };
    let res = run_exec(&conn, dummy_exec("sleep"), Output::Kept { limit: 1024 }, &opts);
    assert_eq!(res.error(), Some(ExecError::Cancelled));
    assert_eq!(res.exit_code(), None);
    assert_eq!(map_cli_exit_code(&res).0, 130);
    broker.join();
}

#[test]
fn v2_cp_round_trip_refuses_symlinks_and_enforces_mcp_size_limit() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let sock = dir.path().join(AGENT_V2_SOCKET_NAME);
    let payload = b"hello macos v2 copy payload!".to_vec();
    let payload_dl = payload.clone();
    let broker = MockBroker::start(&sock, 3, move |open| match open {
        OpenKind::CpPut(_) => MockOutcome::CpPut { error: None, message: None, report_bytes: None },
        OpenKind::CpGet(_) => MockOutcome::CpGet {
            bytes: payload_dl.clone(),
            error: None,
            message: None,
            delay: Duration::ZERO,
        },
        OpenKind::Exec(_) => panic!("unexpected exec"),
    });

    let conn = AgentSockConnector::for_socket(sock, GuestPathStyle::Posix);
    let src = dir.path().join("upload.txt");
    fs::write(&src, &payload).unwrap();
    let put_res = run_cp_put(&conn, src.to_str().unwrap(), "/tmp/dest.txt", &CpOptions::default());
    assert_eq!(put_res.error, None);
    assert_eq!(put_res.files, 1);
    assert_eq!(put_res.bytes, payload.len() as u64);

    // Symlink source is refused and recorded in `skipped`.
    let link = dir.path().join("link.txt");
    symlink(&src, &link).unwrap();
    let refused = run_cp_put(&conn, link.to_str().unwrap(), "/tmp/dest.txt", &CpOptions::default());
    assert_eq!(refused.error, Some(ExecError::StartFailed));
    assert_eq!(refused.skipped, vec![link.display().to_string()]);

    // Download into regular file succeeds.
    let dst = dir.path().join("downloaded.txt");
    let get_res = run_cp_get(&conn, "/tmp/dest.txt", dst.to_str().unwrap(), &CpOptions::default());
    assert_eq!(get_res.error, None);
    assert_eq!(fs::read(&dst).unwrap(), payload);

    // Symlink target is refused without touching target.
    let dst_link = dir.path().join("dst-link.txt");
    symlink(&src, &dst_link).unwrap();
    let dst_refused = run_cp_get(&conn, "/tmp/dest.txt", dst_link.to_str().unwrap(), &CpOptions::default());
    assert_eq!(dst_refused.error, Some(ExecError::StartFailed));

    // Anchored MCP download exceeding max_bytes leaves no final or temp file.
    let anchor = AnchoredDir::open_nofollow(dir.path()).unwrap();
    let capped = run_cp_get_anchored(
        &conn,
        "/tmp/dest.txt",
        anchor,
        "too-big.txt",
        CopyLimits { max_bytes: 8, timeout: Duration::from_secs(5) },
        &CpOptions::default(),
    );
    assert!(matches!(capped, LimitedCopy::TooLarge(_)), "got {capped:?}");
    assert!(!dir.path().join("too-big.txt").exists());
    let leftovers: Vec<_> = fs::read_dir(dir.path())
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().starts_with(".gh-cp-"))
        .collect();
    assert!(leftovers.is_empty(), "temp files leaked: {leftovers:?}");

    let received_uploads = broker.received_uploads.clone();
    broker.join();
    let uploads = received_uploads.lock().unwrap();
    assert_eq!(uploads.len(), 1);
    assert_eq!(uploads[0], ("/tmp/dest.txt".to_owned(), payload));

    // Anchored MCP upload exceeding max_bytes refuses before connecting.
    let opened = super::copy_fs::open_local_source(src.to_str().unwrap()).unwrap();
    let too_big_put = run_cp_put_opened(
        &conn,
        opened,
        "/tmp/nope.txt",
        CopyLimits { max_bytes: 4, timeout: Duration::from_secs(5) },
        &CpOptions::default(),
    );
    assert!(matches!(too_big_put, LimitedCopy::TooLarge(_)));
}

#[test]
fn open_nofollow_rejects_trailing_slash_symlink_and_allows_search_only_dropbox() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let real_dir = dir.path().join("real");
    fs::create_dir_all(&real_dir).unwrap();
    let link_dir = dir.path().join("link");
    symlink(&real_dir, &link_dir).unwrap();
    let with_slash = PathBuf::from(format!("{}/", link_dir.display()));
    assert!(AnchoredDir::open_nofollow(&with_slash).is_err(), "link/ must be refused");

    // Trailing slash on a real directory is accepted.
    let real_with_slash = PathBuf::from(format!("{}/", real_dir.display()));
    assert!(AnchoredDir::open_nofollow(&real_with_slash).is_ok());

    // Search-only drop-box (0o300) opens via Darwin O_SEARCH and allows creating files beneath it.
    let dropbox = dir.path().join("dropbox");
    fs::create_dir_all(&dropbox).unwrap();
    fs::set_permissions(&dropbox, fs::Permissions::from_mode(0o300)).unwrap();
    let opened = AnchoredDir::open_nofollow(&dropbox);
    let _ = fs::set_permissions(&dropbox, fs::Permissions::from_mode(0o700));
    assert!(opened.is_ok(), "O_SEARCH should open 0o300 dropbox: {:?}", opened.err());
}

#[test]
fn agent_sock_path_limit_omits_host_path_and_retries_econnrefused() {
    use std::os::unix::net::UnixListener;

    let long_path = PathBuf::from(format!("/tmp/{}/agent-v2.sock", "x".repeat(120)));
    let conn = AgentSockConnector::for_socket(long_path.clone(), GuestPathStyle::Posix);
    let err = conn.connect().err().expect("long path must fail");
    assert_eq!(err.error, ExecError::AgentUnreachable);
    assert!(!err.message.contains("xxxx"), "socket path leaked: {}", err.message);

    // Dead socket file fails within the bounded ECONNREFUSED retry window.
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let sock = dir.path().join(AGENT_V2_SOCKET_NAME);
    let listener = UnixListener::bind(&sock).unwrap();
    drop(listener);
    assert!(sock.exists());
    let start = std::time::Instant::now();
    let conn = AgentSockConnector::for_socket(sock.clone(), GuestPathStyle::Posix);
    let err = conn.connect().err().expect("dead socket must fail");
    assert_eq!(err.error, ExecError::AgentUnreachable);
    assert!(start.elapsed() < Duration::from_secs(2), "retry exceeded bound: {:?}", start.elapsed());
}

#[test]
fn dead_agent_v2_socket_with_exited_broker_pid_is_absent_and_fails_fast() {
    use super::agent_sock::AGENT_BROKER_PID_FILE;
    use std::os::unix::net::UnixListener;

    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let machines = dir.path().join("Machines");
    let vm = seed_running_vm(&machines, "deadbroker", "linux");
    let run_dir = store::run_folder(&machines, "deadbroker");
    let sock = run_dir.join(AGENT_V2_SOCKET_NAME);

    // Leave a stale socket on disk alongside a PID file naming an already-exited broker process.
    let listener = UnixListener::bind(&sock).unwrap();
    drop(listener);
    let mut dead_child = std::process::Command::new("/usr/bin/true").spawn().unwrap();
    let dead_pid = process::Pid { pid: dead_child.id() as i32, started: "1.000000".into() };
    let _ = dead_child.wait();
    process::write_file(&run_dir.join(AGENT_BROKER_PID_FILE), &dead_pid).unwrap();

    // Probe treats a dead agent-v2.sock as absent (as good as none).
    assert_eq!(probe_for_uid(&machines, &vm, current_euid()), AgentV2Status::Absent);

    // Connector fails fast without burning the 500ms backlog retry window.
    let start = std::time::Instant::now();
    let conn = AgentSockConnector::new(machines.clone(), store::find(&machines, "deadbroker").unwrap());
    let err = conn.connect().err().expect("dead broker socket must refuse");
    assert_eq!(err.error, ExecError::AgentUnreachable);
    assert!(err.message.contains("agent-broker is not running"), "unexpected msg: {}", err.message);
    assert!(start.elapsed() < Duration::from_millis(250), "did not fail fast: {:?}", start.elapsed());
}

#[test]
fn connector_refuses_restarted_vm_run_and_reports_stopped_vm_on_missing_socket() {
    use std::os::unix::net::UnixListener;

    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let machines = dir.path().join("Machines");
    let _vm = seed_running_vm(&machines, "restartvm", "linux");
    let run_dir = store::run_folder(&machines, "restartvm");
    let sock = run_dir.join(AGENT_V2_SOCKET_NAME);
    let _listener = UnixListener::bind(&sock).unwrap();

    // First connect pins the connector to run 1 (our own PID).
    let conn = AgentSockConnector::new(machines.clone(), store::find(&machines, "restartvm").unwrap());
    assert!(conn.connect().is_ok());

    // Simulate the VM restarting under a different live child PID (run 2).
    let mut run2 = std::process::Command::new("/bin/sleep").arg("10").spawn().unwrap();
    let pid2 = process::identify(run2.id() as i32).unwrap();
    process::write_file(&run_dir.join(crate::agent::PID_FILE), &pid2).unwrap();

    let err = conn.connect().err().expect("connector must never cross into a later VM run");
    let _ = run2.kill();
    let _ = run2.wait();
    assert_eq!(err.error, ExecError::AgentUnreachable);
    assert!(err.message.contains("restarted"), "unexpected msg: {}", err.message);

    // A fresh connector whose VM stops while socket is missing reports VmNotRunning.
    fs::remove_file(&sock).unwrap();
    fs::remove_file(run_dir.join(crate::agent::PID_FILE)).unwrap();
    let conn2 = AgentSockConnector::new(machines.clone(), store::find(&machines, "restartvm").unwrap());
    let err = conn2.connect().err().expect("stopped VM must report VmNotRunning");
    assert_eq!(err.error, ExecError::VmNotRunning);
}
