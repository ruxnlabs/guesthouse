// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Host connector for the dedicated macOS `agent-v2.sock` broker socket.
//!
//! Uses `<run_dir>/agent-v2.sock` (or `GUESTHOUSE_AGENT_V2_SOCK` in development/testing) to avoid
//! colliding with the existing Channel-0 JSON-line `<run_dir>/agent.sock`. Strictly refuses
//! symlinks, non-sockets, and sockets owned or served by a different user.

use crate::guest_exec::connect::{ConnectError, GuestConnector, GuestPathStyle, GuestStream};
use crate::launch::MAX_SOCKET_PATH;
use crate::store::{self, Machine};
use crate::{process, vmm};
use guesthouse_guest_exec::ExecError;
use std::fs;
use std::io::{self, ErrorKind};
use std::net::Shutdown;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

/// Socket filename in `<run_dir>` for the macOS v2 broker (distinct from Channel-0 `agent.sock`).
pub const AGENT_V2_SOCKET_NAME: &str = "agent-v2.sock";
/// Optional development/test override pointing directly at a v2 broker socket.
pub const AGENT_V2_SOCKET_ENV: &str = "GUESTHOUSE_AGENT_V2_SOCK";

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const CONNECT_RETRY_SLICE: Duration = Duration::from_millis(10);
/// Darwin returns `ECONNREFUSED` when a Unix socket's listen backlog is momentarily full; retry
/// briefly so client bursts succeed while genuinely stale sockets still fail quickly.
const ECONNREFUSED_RETRY_BUDGET: Duration = Duration::from_millis(500);

struct MachineTarget {
    machines: PathBuf,
    machine: Machine,
}

enum Target {
    Machine(Box<MachineTarget>),
    Socket { path: PathBuf, path_style: GuestPathStyle },
}

/// Returns the effective effective UID of the calling process.
pub(crate) fn current_euid() -> u32 {
    // SAFETY: `geteuid` takes no arguments and cannot fail.
    unsafe { libc::geteuid() }
}

/// Returns the path where `machine`'s v2 broker socket is expected.
pub fn socket_path(machines: &Path, id: &str) -> PathBuf {
    if let Some(override_path) = crate::environment::development(AGENT_V2_SOCKET_ENV)
        && !override_path.is_empty()
    {
        return PathBuf::from(override_path);
    }
    store::run_folder(machines, id).join(AGENT_V2_SOCKET_NAME)
}

/// Result of probing whether a machine's dedicated `agent-v2.sock` broker is usable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentV2Status {
    /// Machine is running and unpaused, and `<run_dir>/agent-v2.sock` does not exist.
    Absent,
    /// Machine is running and unpaused, and `<run_dir>/agent-v2.sock` is a valid owner-matched socket.
    Ready,
    /// Machine is not running.
    NotRunning,
    /// Machine is currently paused.
    Paused,
    /// `<run_dir>/agent-v2.sock` exists (or failed metadata check) but is unsafe or unusable.
    Refused(String),
}

/// Zero-side-effect probe for a machine's v2 broker socket.
pub fn probe(machines: &Path, machine: &Machine) -> AgentV2Status {
    probe_for_uid(machines, machine, current_euid())
}

pub(crate) fn probe_for_uid(machines: &Path, machine: &Machine, expected_uid: u32) -> AgentV2Status {
    let run_dir = store::run_folder(machines, &machine.id);
    if vmm::live_pid(&run_dir).is_none() {
        return AgentV2Status::NotRunning;
    }
    if vmm::control_for_run_dir(&run_dir).is_running().ok().flatten() == Some(false) {
        return AgentV2Status::Paused;
    }
    let path = socket_path(machines, &machine.id);
    match fs::symlink_metadata(&path) {
        Err(error) if error.kind() == ErrorKind::NotFound => AgentV2Status::Absent,
        Err(error) => {
            AgentV2Status::Refused(format!("Could not inspect the guest's v2 agent socket: {error}"))
        }
        Ok(_) => match check_socket_metadata(&path, expected_uid) {
            Ok(()) => AgentV2Status::Ready,
            Err(error) => AgentV2Status::Refused(error.message),
        },
    }
}

/// Connects to a running VM's `<run_dir>/agent-v2.sock` (or explicit socket path) using v2 framing.
pub struct AgentSockConnector {
    target: Target,
    cancel: Arc<AtomicBool>,
    expected_uid: u32,
    connect_timeout: Duration,
}

impl AgentSockConnector {
    pub fn new(machines: PathBuf, machine: Machine) -> Self {
        Self {
            target: Target::Machine(Box::new(MachineTarget { machines, machine })),
            cancel: Arc::new(AtomicBool::new(false)),
            expected_uid: current_euid(),
            connect_timeout: CONNECT_TIMEOUT,
        }
    }

    pub fn for_socket(path: PathBuf, path_style: GuestPathStyle) -> Self {
        Self {
            target: Target::Socket { path, path_style },
            cancel: Arc::new(AtomicBool::new(false)),
            expected_uid: current_euid(),
            connect_timeout: CONNECT_TIMEOUT,
        }
    }

    pub fn with_cancel(mut self, cancel: Arc<AtomicBool>) -> Self {
        self.cancel = cancel;
        self
    }

    #[cfg(test)]
    pub(crate) fn with_expected_uid(mut self, uid: u32) -> Self {
        self.expected_uid = uid;
        self
    }

    fn is_cancelled(&self) -> bool {
        self.cancel.load(Ordering::Acquire)
    }

    fn connect_bounded(&self, path: &Path) -> Result<UnixStream, ConnectError> {
        if path.as_os_str().len() > MAX_SOCKET_PATH {
            return Err(unreachable(format!(
                "Agent v2 socket path exceeds macOS limit ({MAX_SOCKET_PATH} bytes)."
            )));
        }
        let started = Instant::now();
        let deadline = started + self.connect_timeout;
        let refused_deadline = started + ECONNREFUSED_RETRY_BUDGET.min(self.connect_timeout);
        let mut last_error: Option<io::Error> = None;
        loop {
            if self.is_cancelled() {
                return Err(cancelled());
            }
            if let Some(error) = last_error.as_ref()
                && Instant::now() >= deadline
            {
                return Err(unreachable(format!(
                    "Timed out connecting to the guest's v2 agent socket: {error}"
                )));
            }
            // Re-check symlink/owner metadata immediately before each connect attempt; never use
            // `link::connect_long` because it creates temporary symlinks.
            if let Err(error) = check_socket_metadata(path, self.expected_uid) {
                return Err(if self.is_cancelled() { cancelled() } else { error });
            }
            match UnixStream::connect(path) {
                Ok(stream) => {
                    verify_peer_uid(&stream, self.expected_uid).inspect_err(|_| {
                        let _ = stream.shutdown(Shutdown::Both);
                    })?;
                    return Ok(stream);
                }
                Err(error)
                    if matches!(
                        error.kind(),
                        ErrorKind::WouldBlock | ErrorKind::Interrupted | ErrorKind::ConnectionRefused
                    ) =>
                {
                    if self.is_cancelled() {
                        return Err(cancelled());
                    }
                    let cap = if error.kind() == ErrorKind::ConnectionRefused {
                        refused_deadline
                    } else {
                        deadline
                    };
                    let Some(remaining) =
                        cap.checked_duration_since(Instant::now()).filter(|left| !left.is_zero())
                    else {
                        let detail = if error.kind() == ErrorKind::ConnectionRefused {
                            format!("Could not connect to the guest's v2 agent socket: {error}")
                        } else {
                            format!("Timed out connecting to the guest's v2 agent socket: {error}")
                        };
                        return Err(unreachable(detail));
                    };
                    let should_sleep =
                        matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::ConnectionRefused);
                    last_error = Some(error);
                    if should_sleep {
                        thread::sleep(remaining.min(CONNECT_RETRY_SLICE));
                    }
                }
                Err(error) => {
                    if self.is_cancelled() {
                        return Err(cancelled());
                    }
                    return Err(unreachable(format!(
                        "Could not connect to the guest's v2 agent socket: {error}"
                    )));
                }
            }
        }
    }
}

fn check_running(run_dir: &Path, machine_name: &str) -> Result<process::Pid, ConnectError> {
    let Some(pid) = vmm::live_pid(run_dir) else {
        return Err(ConnectError {
            error: ExecError::VmNotRunning,
            message: format!("{machine_name} is not running."),
        });
    };
    if vmm::control_for_run_dir(run_dir).is_running().ok().flatten() == Some(false) {
        return Err(ConnectError {
            error: ExecError::VmNotRunning,
            message: format!("{machine_name} is paused."),
        });
    }
    Ok(pid)
}

impl GuestConnector for AgentSockConnector {
    fn connect(&self) -> Result<Box<dyn GuestStream>, ConnectError> {
        if self.is_cancelled() {
            return Err(cancelled());
        }
        let (path, before) = match &self.target {
            Target::Machine(target) => {
                let run_dir = store::run_folder(&target.machines, &target.machine.id);
                let pid = check_running(&run_dir, &target.machine.name)?;
                let path = socket_path(&target.machines, &target.machine.id);
                (path, Some((target, run_dir, pid)))
            }
            Target::Socket { path, .. } => (path.clone(), None),
        };

        if let Err(error) = check_socket_metadata(&path, self.expected_uid) {
            return Err(if self.is_cancelled() { cancelled() } else { error });
        }
        if self.is_cancelled() {
            return Err(cancelled());
        }

        let result = self.connect_bounded(&path);
        if self.is_cancelled() {
            if let Ok(stream) = result {
                let _ = stream.shutdown(Shutdown::Both);
            }
            return Err(cancelled());
        }
        let stream = result?;

        if let Some((target, run_dir, pid_before)) = before {
            let pid_after = check_running(&run_dir, &target.machine.name).inspect_err(|_| {
                let _ = stream.shutdown(Shutdown::Both);
            })?;
            if self.is_cancelled() {
                let _ = stream.shutdown(Shutdown::Both);
                return Err(cancelled());
            }
            if pid_after != pid_before {
                let _ = stream.shutdown(Shutdown::Both);
                return Err(unreachable("The machine restarted while connecting to its v2 agent socket."));
            }
        }
        Ok(Box::new(stream))
    }

    fn path_style(&self) -> GuestPathStyle {
        match &self.target {
            Target::Machine(target) => {
                if target.machine.kind == crate::launch::WINDOWS {
                    GuestPathStyle::Windows
                } else {
                    GuestPathStyle::Posix
                }
            }
            Target::Socket { path_style, .. } => *path_style,
        }
    }
}

fn check_socket_metadata(path: &Path, expected_uid: u32) -> Result<(), ConnectError> {
    let meta = fs::symlink_metadata(path)
        .map_err(|error| unreachable(format!("Could not reach the guest's v2 agent socket: {error}")))?;
    let kind = meta.file_type();
    if kind.is_symlink() {
        return Err(unreachable("Refusing to use guest v2 agent socket: path is a symbolic link."));
    }
    if !kind.is_socket() {
        return Err(unreachable("Refusing to use guest v2 agent socket: path is not a Unix socket."));
    }
    if meta.uid() != expected_uid {
        return Err(unreachable("Refusing to use guest v2 agent socket: socket belongs to another user."));
    }
    Ok(())
}

fn verify_peer_uid(stream: &UnixStream, expected_uid: u32) -> Result<(), ConnectError> {
    let mut peer_uid: libc::uid_t = 0;
    let mut peer_gid: libc::gid_t = 0;
    // SAFETY: `stream` is a live connected Unix socket and both output pointers are valid locals.
    let rc = unsafe { libc::getpeereid(stream.as_raw_fd(), &raw mut peer_uid, &raw mut peer_gid) };
    if rc != 0 {
        return Err(unreachable(format!(
            "Could not verify v2 agent socket peer identity: {}",
            io::Error::last_os_error()
        )));
    }
    if peer_uid != expected_uid {
        return Err(unreachable("Refusing to use guest v2 agent socket: peer belongs to another user."));
    }
    Ok(())
}

fn unreachable(message: impl Into<String>) -> ConnectError {
    ConnectError { error: ExecError::AgentUnreachable, message: message.into() }
}

fn cancelled() -> ConnectError {
    ConnectError { error: ExecError::Cancelled, message: "Nothing was started.".into() }
}
