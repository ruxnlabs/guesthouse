// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Seatbelt-confined multi-client `agent-v2.sock` broker (`guesthouse-bus-helper agent-broker`).
//!
//! Connects to `guesthouse-vmm`'s `com.ruxn.guesthouse.agent.v2` virtio-serial Unix socket
//! (`<run_dir>/agent-v2g.sock`) and serves the multi-client `<run_dir>/agent-v2.sock` (`0600`,
//! owner-matched) until `SIGTERM`/`SIGINT`, parent/VMM exit, or run-directory removal.

#![cfg(target_os = "macos")]

use super::macos::{ArmedSignalRelay, canonicalize_parent, jail_wanted, next_val};
use guesthouse_agent_broker::{Broker, BrokerConfig};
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

fn run_bridge(guest_socket: &Path, client_socket: &Path, stop: &AtomicBool) {
    while !stop.load(Ordering::Acquire) {
        if parent_gone(guest_socket) {
            break;
        }
        let Ok(conn) = UnixStream::connect(guest_socket) else {
            sleep_stop(stop, CONNECT_RETRY);
            continue;
        };
        let cfg =
            BrokerConfig { handshake_timeout: Some(HANDSHAKE_TIMEOUT), ..BrokerConfig::new(client_socket) };
        let broker = match Broker::start_unix(cfg, conn) {
            Ok(handle) => handle,
            Err(_) => {
                sleep_stop(stop, HANDSHAKE_RETRY);
                continue;
            }
        };
        while broker.is_alive() && !stop.load(Ordering::Acquire) {
            if parent_gone(guest_socket) {
                break;
            }
            thread::sleep(ALIVE_POLL);
        }
        broker.shutdown();
    }
}
