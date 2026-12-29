// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Seatbelt-confined multi-client `agent-v2.sock` broker (`guesthouse-bus-helper agent-broker`).
//!
//! Connects to `guesthouse-vmm`'s `com.ruxn.guesthouse.agent.v2` virtio-serial Unix socket
//! (`<run_dir>/agent-v2g.sock`) and serves the multi-client `<run_dir>/agent-v2.sock` (`0600`,
//! owner-matched) until `SIGTERM`/`SIGINT`, parent/VMM exit, or run-directory removal.

#![cfg(target_os = "macos")]

use super::macos::{ArmedSignalRelay, canonicalize_parent, jail_wanted, next_val};
use guesthouse_agent_broker::{Broker, BrokerConfig};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

const CONNECT_RETRY: Duration = Duration::from_millis(150);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(1);
const HANDSHAKE_RETRY: Duration = Duration::from_millis(400);
const ALIVE_POLL: Duration = Duration::from_millis(50);
/// Maximum byte length of a Unix socket path in Darwin's 104-byte `sockaddr_un.sun_path`
/// (excluding the trailing NUL byte).
const MAX_UNIX_SOCKET_PATH_LEN: usize = 103;

fn reject_symlink_leaf(flag: &str, path: &Path) -> Result<(), String> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            Err(format!("agent-broker: {flag} '{}' must not be a symbolic link", path.display()))
        }
        Ok(_) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(format!("agent-broker: inspect {flag} '{}': {err}", path.display())),
    }
}

fn validate_socket_path(flag: &str, path: &Path) -> Result<(), String> {
    let bytes = path.as_os_str().as_bytes();
    if bytes.is_empty() {
        return Err(format!("agent-broker: {flag} must not be empty"));
    }
    if bytes.contains(&0) {
        return Err(format!("agent-broker: {flag} contains a NUL byte"));
    }
    if bytes.len() > MAX_UNIX_SOCKET_PATH_LEN {
        return Err(format!(
            "agent-broker: resolved {flag} '{}' is {} bytes, exceeding macOS {MAX_UNIX_SOCKET_PATH_LEN}-byte sun_path limit",
            path.display(),
            bytes.len()
        ));
    }
    Ok(())
}

pub(crate) fn run(initial_ppid: libc::pid_t, args: &[String]) -> Result<(), String> {
    let mut guest_socket = PathBuf::new();
    let mut client_socket = PathBuf::new();
    let mut vmm_pid_file: Option<PathBuf> = None;

    let mut it = args.iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--guest-socket" => guest_socket = PathBuf::from(next_val("--guest-socket", &mut it)?),
            "--client-socket" => client_socket = PathBuf::from(next_val("--client-socket", &mut it)?),
            "--vmm-pid-file" => vmm_pid_file = Some(PathBuf::from(next_val("--vmm-pid-file", &mut it)?)),
            other => return Err(format!("agent-broker: unknown flag '{other}'")),
        }
    }
    if guest_socket.as_os_str().is_empty() || client_socket.as_os_str().is_empty() {
        return Err("agent-broker requires --guest-socket <path> --client-socket <path>".to_owned());
    }

    let guest_socket = canonicalize_parent(guest_socket);
    let client_socket = canonicalize_parent(client_socket);
    let vmm_pid_file = vmm_pid_file.map(canonicalize_parent);

    reject_symlink_leaf("--guest-socket", &guest_socket)?;
    reject_symlink_leaf("--client-socket", &client_socket)?;
    if let Some(pid_file) = vmm_pid_file.as_deref() {
        reject_symlink_leaf("--vmm-pid-file", pid_file)?;
    }

    validate_socket_path("--guest-socket", &guest_socket)?;
    validate_socket_path("--client-socket", &client_socket)?;
    if guest_socket == client_socket {
        return Err("agent-broker: --guest-socket and --client-socket must differ".to_owned());
    }

    let armed_sig = ArmedSignalRelay::arm()?;
    if jail_wanted() {
        let plan = guesthouse_jail::macos::plans::agent_broker(
            &guest_socket,
            &client_socket,
            vmm_pid_file.as_deref(),
        )
        .map_err(|e| format!("build agent_broker Seatbelt plan: {e}"))?;
        guesthouse_jail::macos::apply(&plan).map_err(|e| format!("apply agent_broker Seatbelt plan: {e}"))?;
    }

    let stop = Arc::new(AtomicBool::new(false));
    let stop_sig = Arc::clone(&stop);
    let _sig = armed_sig.start_with_vmm_pid_file(initial_ppid, vmm_pid_file, move || {
        stop_sig.store(true, Ordering::SeqCst)
    })?;

    run_bridge(&guest_socket, &client_socket, &stop);
    Ok(())
}

fn sleep_stop(stop: &AtomicBool, total: Duration) {
    let mut waited = Duration::ZERO;
    while waited < total && !stop.load(Ordering::Acquire) {
        let step = ALIVE_POLL.min(total - waited);
        thread::sleep(step);
        waited += step;
    }
}

fn parent_gone(path: &Path) -> bool {
    matches!(path.parent(), Some(dir) if !dir.as_os_str().is_empty() && !dir.exists())
}

fn is_transient_start_error(err: &std::io::Error) -> bool {
    use std::io::ErrorKind;
    if matches!(
        err.kind(),
        ErrorKind::TimedOut
            | ErrorKind::WouldBlock
            | ErrorKind::UnexpectedEof
            | ErrorKind::ConnectionReset
            | ErrorKind::BrokenPipe
    ) {
        return true;
    }
    if err.kind() == ErrorKind::InvalidData {
        let msg = err.to_string();
        if msg == "unexpected eof" {
            return true;
        }
        if let Some(io_msg) = msg.strip_prefix("io error: ") {
            let lower = io_msg.to_ascii_lowercase();
            return lower.contains("timed out")
                || lower.contains("temporarily unavailable")
                || lower.contains("would block")
                || lower.contains("connection reset")
                || lower.contains("broken pipe")
                || lower.contains("unexpected end of file")
                || lower.contains("failed to fill whole buffer");
        }
    }
    false
}

fn report_start_error(err: &std::io::Error, last_err: &mut Option<String>) -> Option<String> {
    if is_transient_start_error(err) {
        return None;
    }
    let text = err.to_string();
    if last_err.as_deref() == Some(text.as_str()) {
        return None;
    }
    *last_err = Some(text.clone());
    Some(text)
}

fn run_bridge(guest_socket: &Path, client_socket: &Path, stop: &AtomicBool) {
    let mut last_err: Option<String> = None;
    while !stop.load(Ordering::Acquire) {
        if parent_gone(guest_socket) || parent_gone(client_socket) {
            break;
        }
        let Ok(conn) = UnixStream::connect(guest_socket) else {
            sleep_stop(stop, CONNECT_RETRY);
            continue;
        };
        let cfg = BrokerConfig { hello_wait: HANDSHAKE_TIMEOUT, ..BrokerConfig::new(client_socket) };
        let broker = match Broker::start_unix(cfg, conn) {
            Ok(handle) => {
                last_err = None;
                handle
            }
            Err(err) => {
                if let Some(msg) = report_start_error(&err, &mut last_err) {
                    eprintln!("agent-broker: {msg}");
                }
                sleep_stop(stop, HANDSHAKE_RETRY);
                continue;
            }
        };
        while broker.is_alive() && !stop.load(Ordering::Acquire) {
            if parent_gone(guest_socket) || parent_gone(client_socket) {
                break;
            }
            thread::sleep(ALIVE_POLL);
        }
        broker.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn max_unix_socket_path_len_matches_darwin_sun_path() {
        // SAFETY: `sockaddr_un` is a plain C struct safe to zero-initialize.
        let sun: libc::sockaddr_un = unsafe { std::mem::zeroed() };
        assert_eq!(MAX_UNIX_SOCKET_PATH_LEN + 1, std::mem::size_of_val(&sun.sun_path));
    }

    #[test]
    fn run_rejects_resolved_socket_paths_over_sun_path_limit_and_duplicate_paths() {
        let dir = PathBuf::from(format!("/tmp/gh-ab-len-{:072x}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        let long_guest = dir.join("agent-v2g.sock");
        let short_client = PathBuf::from(format!("/tmp/gh-ab-short-{}.sock", std::process::id()));
        assert!(
            (96..=103).contains(&long_guest.as_os_str().len()),
            "raw path {} should fit in 103 bytes before /private expansion",
            long_guest.display()
        );
        let err = run(
            1,
            &[
                "--guest-socket".to_owned(),
                long_guest.display().to_string(),
                "--client-socket".to_owned(),
                short_client.display().to_string(),
            ],
        )
        .expect_err("canonicalized /private/tmp path > 103 bytes must fail before Seatbelt");
        assert!(err.contains("sun_path"), "unexpected error: {err}");

        let err2 = run(
            1,
            &[
                "--guest-socket".to_owned(),
                short_client.display().to_string(),
                "--client-socket".to_owned(),
                short_client.display().to_string(),
            ],
        )
        .expect_err("identical guest and client sockets must be rejected");
        assert!(err2.contains("must differ"), "unexpected error: {err2}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn run_rejects_symlink_leaves_before_seatbelt() {
        let dir = PathBuf::from(format!("/tmp/gh-ab-sym-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        let target = dir.join("target");
        std::fs::write(&target, "keep").expect("write target");
        let link = dir.join("link");
        std::os::unix::fs::symlink(&target, &link).expect("symlink");
        let plain_a = dir.join("a.sock");
        let plain_b = dir.join("b.sock");

        let cases = [
            (
                "--guest-socket",
                vec![
                    "--guest-socket".to_owned(),
                    link.display().to_string(),
                    "--client-socket".to_owned(),
                    plain_b.display().to_string(),
                ],
            ),
            (
                "--client-socket",
                vec![
                    "--guest-socket".to_owned(),
                    plain_a.display().to_string(),
                    "--client-socket".to_owned(),
                    link.display().to_string(),
                ],
            ),
            (
                "--vmm-pid-file",
                vec![
                    "--guest-socket".to_owned(),
                    plain_a.display().to_string(),
                    "--client-socket".to_owned(),
                    plain_b.display().to_string(),
                    "--vmm-pid-file".to_owned(),
                    link.display().to_string(),
                ],
            ),
        ];
        for (flag, argv) in cases {
            let err = run(1, &argv).expect_err("symlink leaf must be refused");
            assert!(err.contains(flag) && err.contains("symbolic link"), "{flag}: {err}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn start_error_reporting_suppresses_transient_waits_and_deduplicates_permanent_errors() {
        let mut last_err = None;
        let (broker_end, _silent_guest) = UnixStream::pair().expect("UnixStream::pair");
        let cfg = BrokerConfig {
            handshake_timeout: Some(Duration::from_millis(50)),
            ..BrokerConfig::new("/tmp/gh-ab-unused.sock")
        };
        let timeout_err = match Broker::start_unix(cfg, broker_end) {
            Ok(_) => panic!("silent guest must time out handshake"),
            Err(err) => err,
        };
        assert_eq!(report_start_error(&timeout_err, &mut last_err), None);
        assert_eq!(last_err, None);

        let eof = std::io::Error::new(std::io::ErrorKind::InvalidData, "unexpected eof");
        assert_eq!(report_start_error(&eof, &mut last_err), None);

        let symlink_err = std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "refusing to overwrite non-socket or symlink",
        );
        assert_eq!(
            report_start_error(&symlink_err, &mut last_err).as_deref(),
            Some("refusing to overwrite non-socket or symlink")
        );
        assert_eq!(report_start_error(&symlink_err, &mut last_err), None);

        let proto_err =
            std::io::Error::new(std::io::ErrorKind::InvalidData, "unsupported guest protocol version 99");
        assert_eq!(
            report_start_error(&proto_err, &mut last_err).as_deref(),
            Some("unsupported guest protocol version 99")
        );

        last_err = None;
        assert_eq!(
            report_start_error(&symlink_err, &mut last_err).as_deref(),
            Some("refusing to overwrite non-socket or symlink")
        );
    }
}
