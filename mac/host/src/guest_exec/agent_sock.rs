// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Host connector for the dedicated macOS `agent-v2.sock` broker socket.
//!
//! Uses `<run_dir>/agent-v2.sock` (or `GUESTHOUSE_AGENT_V2_SOCK` in development/testing) to avoid
//! colliding with the existing Channel-0 JSON-line `<run_dir>/agent.sock`. Strictly refuses
//! symlinks, non-sockets, and sockets owned or served by a different user. Also enforces the
//! dead-socket and restart rules: a stale socket left by a dead broker is treated as absent/dead,
//! and a connector pinned to one VM run never crosses over to a later run after a restart.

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
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

/// Socket filename in `<run_dir>` for the macOS v2 broker (distinct from Channel-0 `agent.sock`).
pub const AGENT_V2_SOCKET_NAME: &str = "agent-v2.sock";
/// PID file written by `bus_helpers` for the managed Seatbelt `agent-broker` helper.
pub(crate) const AGENT_BROKER_PID_FILE: &str = "agent-broker.pid";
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

/// Returns the effective UID of the calling process.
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

/// Returns `true` when `run_dir/agent-broker.pid` exists and names a live process.
pub(crate) fn is_broker_running(run_dir: &Path) -> bool {
    process::read_file(&run_dir.join(AGENT_BROKER_PID_FILE)).is_some_and(|pid| process::is_running(&pid))
}

/// Returns `true` when `run_dir/agent-broker.pid` exists on disk but the noted broker process is no
/// longer running (meaning any leftover `agent-v2.sock` is stale/dead).
pub(crate) fn is_broker_dead(run_dir: &Path) -> bool {
    let pid_file = run_dir.join(AGENT_BROKER_PID_FILE);
    fs::symlink_metadata(&pid_file).is_ok() && !is_broker_running(run_dir)
}

/// Result of probing whether a machine's dedicated `agent-v2.sock` broker is usable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentV2Status {
    /// Machine is running and unpaused, and `<run_dir>/agent-v2.sock` is absent (or left behind by
    /// a dead broker).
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
            Ok(()) if is_broker_dead(&run_dir) => AgentV2Status::Absent,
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
    /// First observed VMM process identity for this connector; later retries never cross into a
    /// restarted VM run.
    run_pid: Mutex<Option<process::Pid>>,
}

impl AgentSockConnector {
    pub fn new(machines: PathBuf, machine: Machine) -> Self {
        Self {
            target: Target::Machine(Box::new(MachineTarget { machines, machine })),
            cancel: Arc::new(AtomicBool::new(false)),
            expected_uid: current_euid(),
            connect_timeout: CONNECT_TIMEOUT,
            run_pid: Mutex::new(None),
        }
    }

    pub fn for_socket(path: PathBuf, path_style: GuestPathStyle) -> Self {
        Self {
            target: Target::Socket { path, path_style },
            cancel: Arc::new(AtomicBool::new(false)),
            expected_uid: current_euid(),
            connect_timeout: CONNECT_TIMEOUT,
            run_pid: Mutex::new(None),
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

    /// Checks that the machine is still running in the very same VM run first seen by this connector.
    fn check_same_run(&self, run_dir: &Path, machine_name: &str) -> Result<process::Pid, ConnectError> {
        let pid = check_running(run_dir, machine_name)?;
        let mut recorded = self.run_pid.lock().unwrap_or_else(|e| e.into_inner());
        match recorded.as_ref() {
            Some(first) if *first != pid => {
                Err(unreachable("The machine restarted while connecting to its v2 agent socket."))
            }
            Some(_) => Ok(pid),
            None => {
                *recorded = Some(pid.clone());
                Ok(pid)
            }
        }
    }

    fn connect_bounded(&self, path: &Path, run_dir: Option<&Path>) -> Result<UnixStream, ConnectError> {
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
                    tune_socket_buffers(&stream);
                    return Ok(stream);
                }
                Err(error) if error.kind() == ErrorKind::ConnectionRefused => {
                    if self.is_cancelled() {
                        return Err(cancelled());
                    }
                    if run_dir.is_some_and(is_broker_dead) {
                        return Err(unreachable(
                            "The guest's v2 agent socket is not accepting connections (agent-broker is not running).",
                        ));
                    }
                    let Some(remaining) = refused_deadline
                        .checked_duration_since(Instant::now())
                        .filter(|left| !left.is_zero())
                    else {
                        return Err(unreachable(format!(
                            "Could not connect to the guest's v2 agent socket: {error}"
                        )));
                    };
                    last_error = Some(error);
                    thread::sleep(remaining.min(CONNECT_RETRY_SLICE));
                }
                Err(error) if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => {
                    if self.is_cancelled() {
                        return Err(cancelled());
                    }
                    let Some(remaining) =
                        deadline.checked_duration_since(Instant::now()).filter(|left| !left.is_zero())
                    else {
                        return Err(unreachable(format!(
                            "Timed out connecting to the guest's v2 agent socket: {error}"
                        )));
                    };
                    let should_sleep = error.kind() == ErrorKind::WouldBlock;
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
                self.check_same_run(&run_dir, &target.machine.name)?;
                let path = socket_path(&target.machines, &target.machine.id);
                (path, Some((target, run_dir)))
            }
            Target::Socket { path, .. } => (path.clone(), None),
        };

        let refine_error = |error: ConnectError| -> ConnectError {
            if self.is_cancelled() {
                return cancelled();
            }
            if let Some((target, run_dir)) = &before
                && let Err(run_err) = self.check_same_run(run_dir, &target.machine.name)
            {
                return run_err;
            }
            error
        };

        if let Err(error) = check_socket_metadata(&path, self.expected_uid) {
            return Err(refine_error(error));
        }
        if self.is_cancelled() {
            return Err(cancelled());
        }

        let run_dir_ref = before.as_ref().map(|(_, dir)| dir.as_path());
        let result = self.connect_bounded(&path, run_dir_ref);
        if self.is_cancelled() {
            if let Ok(stream) = result {
                let _ = stream.shutdown(Shutdown::Both);
            }
            return Err(cancelled());
        }
        let stream = match result {
            Ok(stream) => stream,
            Err(error) => return Err(refine_error(error)),
        };

        if let Some((target, run_dir)) = before {
            if let Err(error) = self.check_same_run(&run_dir, &target.machine.name) {
                let _ = stream.shutdown(Shutdown::Both);
                return Err(error);
            }
            if self.is_cancelled() {
                let _ = stream.shutdown(Shutdown::Both);
                return Err(cancelled());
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

fn tune_socket_buffers(stream: &UnixStream) {
    let size: libc::c_int = 256 * 1024;
    // SAFETY: `stream` owns a valid Unix socket descriptor and `size` is a valid `c_int`.
    unsafe {
        let _ = libc::setsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_SNDBUF,
            (&raw const size).cast(),
            size_of::<libc::c_int>() as libc::socklen_t,
        );
        let _ = libc::setsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_RCVBUF,
            (&raw const size).cast(),
            size_of::<libc::c_int>() as libc::socklen_t,
        );
    }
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
