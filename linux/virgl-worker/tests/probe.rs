// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Real-binary checks for `--probe` on `guesthouse-virgl-worker`.

#![cfg(target_os = "linux")]

#[path = "../../../shared/vmm/src/skipped.rs"]
mod skipped;

use std::io::{Read, Write};
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::process::{Command, Stdio};
use std::time::Duration;

const WORKER: &str = env!("CARGO_BIN_EXE_guesthouse-virgl-worker");

fn sandbox_require_arg() -> &'static str {
    if guesthouse_jail::landlock::abi() > 0 {
        "1"
    } else {
        skipped::skipped("kernel lacks Landlock");
        "0"
    }
}

#[test]
fn probe_succeeds_in_software_mode_without_creating_sockets() {
    let dir = tempfile::tempdir().unwrap();
    // Run with the default sandbox policy (Landlock + seccomp + PR_SET_DUMPABLE=0) when Landlock is present.
    let require = sandbox_require_arg();
    let out = Command::new(WORKER)
        .current_dir(dir.path())
        .args(["--probe", "--mode", "software", "--require-sandbox", require])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "software --probe failed ({}): {}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0, "probe must create no sockets or files");
}

#[test]
fn probe_fails_cleanly_on_unusable_native_render_node() {
    let dir = tempfile::tempdir().unwrap();
    let out = Command::new(WORKER)
        .current_dir(dir.path())
        .args(["--probe", "--mode", "native", "--render-node", "/dev/null"])
        .output()
        .unwrap();
    assert!(!out.status.success(), "native --probe on /dev/null must fail");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("libvirglrenderer") || stderr.contains("renderD"),
        "expected understandable error on stderr, got: {stderr}"
    );
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0, "failed probe must create no sockets");
}

#[test]
fn worker_reports_readiness_on_stdin_after_jail_and_init() {
    let dir = tempfile::tempdir().unwrap();
    let sock = dir.path().join("virgl.sock");
    let require = sandbox_require_arg();
    let (mut read, write) = UnixStream::pair().unwrap();
    read.set_read_timeout(Some(Duration::from_secs(3))).unwrap();

    let mut child = Command::new(WORKER)
        .env("GUESTHOUSE_READY_ON_STDIN", "1")
        .args([
            "--mode",
            "software",
            "--sock",
            sock.to_str().unwrap(),
            "--hostmem-mb",
            "1",
            "--require-sandbox",
            require,
        ])
        .stdin(Stdio::from(OwnedFd::from(write)))
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let mut byte = [0u8; 1];
    let got = read.read_exact(&mut byte);
    let sock_ready = sock.exists();
    let non_dumpable = std::fs::read_dir(format!("/proc/{}/fdinfo", child.id()))
        .is_err_and(|e| e.kind() == std::io::ErrorKind::PermissionDenied);
    let _ = child.kill();
    let out = child.wait_with_output().unwrap();
    assert!(
        got.is_ok() && byte == *b"\n",
        "expected readiness newline on stdin, got {got:?} (byte={byte:?}), stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(sock_ready, "control socket must exist before readiness is signalled");
    assert!(non_dumpable, "worker must already be jailed when readiness is signalled");
}

#[test]
fn worker_fails_readiness_with_error_on_stderr_when_startup_fails() {
    let dir = tempfile::tempdir().unwrap();
    let sock = dir.path().join("virgl.sock");
    let (mut read, write) = UnixStream::pair().unwrap();
    read.set_read_timeout(Some(Duration::from_secs(3))).unwrap();

    let mut child = Command::new(WORKER)
        .env("GUESTHOUSE_READY_ON_STDIN", "1")
        .args([
            "--mode",
            "native",
            "--render-node",
            "/dev/null",
            "--sock",
            sock.to_str().unwrap(),
            "--hostmem-mb",
            "1",
        ])
        .stdin(Stdio::from(OwnedFd::from(write)))
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let mut byte = [0u8; 1];
    let got = read.read_exact(&mut byte);
    let mut stderr = String::new();
    let _ = child.stderr.take().unwrap().read_to_string(&mut stderr);
    let status = child.wait().unwrap();
    assert!(got.is_err(), "failed startup must not report readiness: {got:?}");
    assert!(!status.success());
    assert!(
        stderr.contains("libvirglrenderer") || stderr.contains("renderD"),
        "expected worker reason on stderr, got: {stderr}"
    );
    let _ = read.write(&[]);
}

/// If confinement (`jail::enter`) fails after socket binding, the worker must never signal
/// readiness on stdin and must surface the confinement error on stderr.
#[test]
fn worker_does_not_report_readiness_when_jail_enter_fails() {
    use guesthouse_jail::seccomp::{Action, Filter, Rule, ready};
    use std::os::unix::process::CommandExt;

    let dir = tempfile::tempdir().unwrap();
    let sock = dir.path().join("virgl.sock");
    let (mut read, write) = UnixStream::pair().unwrap();
    read.set_read_timeout(Some(Duration::from_secs(3))).unwrap();

    // Refuse Landlock ruleset creation and seccomp installation with EPERM inside the child so
    // `jail::enter` fails deterministically right after socket binding on any Linux host.
    let filter = Filter {
        rules: vec![
            Rule::always(libc::SYS_landlock_create_ruleset, Action::Fail(libc::EPERM)),
            Rule::always(libc::SYS_seccomp, Action::Fail(libc::EPERM)),
        ],
        otherwise: Action::Allow,
    };
    let mut prepared = ready(&filter).unwrap();

    let mut cmd = Command::new(WORKER);
    cmd.env("GUESTHOUSE_READY_ON_STDIN", "1")
        .args([
            "--mode",
            "software",
            "--sock",
            sock.to_str().unwrap(),
            "--hostmem-mb",
            "1",
            "--require-sandbox",
            "1",
        ])
        .stdin(Stdio::from(OwnedFd::from(write)))
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    // SAFETY: `Ready::install` performs only raw prctl/seccomp syscalls with no heap allocation.
    unsafe {
        cmd.pre_exec(move || prepared.install());
    }
    let mut child = cmd.spawn().unwrap();
    drop(cmd);

    let mut byte = [0u8; 1];
    let got = read.read_exact(&mut byte);
    let mut stderr = String::new();
    let _ = child.stderr.take().unwrap().read_to_string(&mut stderr);
    let status = child.wait().unwrap();

    assert_eq!(
        got.as_ref().err().map(std::io::Error::kind),
        Some(std::io::ErrorKind::UnexpectedEof),
        "worker must close readiness without writing a byte when jail::enter fails (got={got:?}, byte={byte:?}, stderr={stderr})"
    );
    assert!(!status.success(), "worker must fail when jail::enter fails");
    assert!(!stderr.trim().is_empty(), "expected confinement failure reason on stderr");
}
