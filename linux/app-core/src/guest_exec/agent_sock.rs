//! Host connector for the per-VM `agent.sock` v2 broker socket.
//!
//! When a running VM exposes `<run_dir>/agent.sock` owned by the calling user (never a symbolic
//! link or non-socket), `guesthouse-vm exec` and `guesthouse-vm cp` connect directly to the broker
//! and speak wire protocol v2 (`WireMode::V2Broker`) regardless of whether the guest is Windows,
//! Linux, or plain.

use crate::agent_broker::{is_between_agents, is_running as is_broker_running, may_say_something};
use crate::context::Context;
use crate::guest_exec::connect::{ConnectError, GuestConnector, GuestPathStyle, GuestStream, WireMode};
use crate::guest_exec::{ended_since, not_running_message};
use crate::machine::{Kind, Machine};
use crate::one_run::OneRun;
use crate::own_socket::{self, Full};
use crate::process_stat::Seen;
use crate::slots;
use crate::tasks::{State, status_looking};
use guesthouse_guest_exec::ExecError;
use guesthouse_guest_exec::v2::AGENT_SOCKET_NAME;
use rustix::process::{Uid, geteuid};
use std::fs;
use std::io::{self, ErrorKind, Read, Write};
use std::net::Shutdown;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const CONNECT_RETRY_SLICE: Duration = Duration::from_millis(10);
/// How long the socket of a session that is over can still be there with nobody listening, before the broker leaves
/// its note. One that stays longer is of a broker that was killed.
const SOCKET_GONE_WITHIN: Duration = Duration::from_secs(1);

/// Refuses once the machine is another one than was asked for, or was turned off since. A restart of the guest from
/// inside is no such end, and nor is whatever becomes of the guest's agent.
fn check(target: &OneRun, vm: Option<Seen>) -> Result<(), ConnectError> {
    if target.is_still(vm) { Ok(()) } else { Err(ended_since(&target.machine.name)) }
}

enum Target {
    Machine(Box<OneRun>),
    Socket { path: PathBuf, path_style: GuestPathStyle },
}

/// A connection to the broker, beside whose socket is the monitor of the VM.
struct BrokerStream {
    stream: UnixStream,
    run_folder: Option<PathBuf>,
}

impl Read for BrokerStream {
    fn read(&mut self, into: &mut [u8]) -> io::Result<usize> {
        self.stream.read(into)
    }
}

impl Write for BrokerStream {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.stream.write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.stream.flush()
    }
}

impl GuestStream for BrokerStream {
    fn set_timeouts(&self, read: Duration, write: Duration) -> io::Result<()> {
        self.stream.set_timeouts(read, write)
    }

    fn shutdown_both(&self) -> io::Result<()> {
        self.stream.shutdown_both()
    }

    fn has_readable(&self) -> bool {
        self.stream.has_readable()
    }

    fn is_writable(&self) -> bool {
        self.stream.is_writable()
    }

    fn wait_ready(&self, want_read: bool, want_write: bool, timeout: Duration) -> bool {
        self.stream.wait_ready(want_read, want_write, timeout)
    }

    fn is_all_taken(&self) -> bool {
        self.stream.is_all_taken()
    }

    fn guest_runs(&self) -> bool {
        self.run_folder.as_deref().is_none_or(may_say_something)
    }
}

/// Connects to a running VM's `<run_dir>/agent.sock` (or an explicit socket path) using v2 framing.
pub struct AgentSockConnector {
    target: Target,
    cancel: Arc<AtomicBool>,
    /// It knows that the guest had an agent, as it reached the broker or saw its note.
    had_agent: AtomicBool,
    expected_uid: Uid,
    connect_timeout: Duration,
    #[cfg(test)]
    after_status_hook: Option<Arc<dyn Fn() + Send + Sync>>,
    #[cfg(test)]
    after_connect_hook: Option<Arc<dyn Fn() + Send + Sync>>,
    #[cfg(test)]
    before_retry_sleep_hook: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl AgentSockConnector {
    pub fn new(context: Context, machine: Machine) -> Self {
        Self {
            target: Target::Machine(Box::new(OneRun::new(context, machine))),
            cancel: Arc::new(AtomicBool::new(false)),
            had_agent: AtomicBool::new(false),
            expected_uid: geteuid(),
            connect_timeout: CONNECT_TIMEOUT,
            #[cfg(test)]
            after_status_hook: None,
            #[cfg(test)]
            after_connect_hook: None,
            #[cfg(test)]
            before_retry_sleep_hook: None,
        }
    }

    /// Connects directly to an explicit `agent.sock` path (used by tests and direct broker interop).
    /// Still rejects symbolic links, non-sockets, and sockets not owned by the current effective UID.
    pub fn for_socket(path: PathBuf, path_style: GuestPathStyle) -> Self {
        Self {
            target: Target::Socket { path, path_style },
            cancel: Arc::new(AtomicBool::new(false)),
            had_agent: AtomicBool::new(false),
            expected_uid: geteuid(),
            connect_timeout: CONNECT_TIMEOUT,
            #[cfg(test)]
            after_status_hook: None,
            #[cfg(test)]
            after_connect_hook: None,
            #[cfg(test)]
            before_retry_sleep_hook: None,
        }
    }

    pub fn with_cancel(mut self, cancel: Arc<AtomicBool>) -> Self {
        self.cancel = cancel;
        self
    }

    #[cfg(test)]
    pub(crate) fn with_expected_uid(mut self, uid: Uid) -> Self {
        self.expected_uid = uid;
        self
    }

    #[cfg(test)]
    pub(crate) fn with_connect_timeout(mut self, timeout: Duration) -> Self {
        self.connect_timeout = timeout;
        self
    }

    #[cfg(test)]
    pub(crate) fn with_after_status_hook(mut self, hook: Arc<dyn Fn() + Send + Sync>) -> Self {
        self.after_status_hook = Some(hook);
        self
    }

    #[cfg(test)]
    pub(crate) fn with_after_connect_hook(mut self, hook: Arc<dyn Fn() + Send + Sync>) -> Self {
        self.after_connect_hook = Some(hook);
        self
    }

    #[cfg(test)]
    pub(crate) fn with_before_retry_sleep_hook(mut self, hook: Arc<dyn Fn() + Send + Sync>) -> Self {
        self.before_retry_sleep_hook = Some(hook);
        self
    }

    fn is_cancelled(&self) -> bool {
        self.cancel.load(Ordering::Acquire)
    }

    fn connect_bounded(&self, path: &Path) -> Result<UnixStream, (ConnectError, bool)> {
        let deadline = Instant::now() + self.connect_timeout;
        let mut last_error: Option<std::io::Error> = None;
        loop {
            if self.is_cancelled() {
                return Err((cancelled(), false));
            }
            if let Some(error) = last_error.as_ref()
                && Instant::now() >= deadline
            {
                return Err((
                    unreachable(format!("Timed out connecting to the guest's agent socket: {error}")),
                    false,
                ));
            }
            match own_socket::connect_as(path, Full::Refuse, self.expected_uid) {
                Ok((stream, _)) => return Ok(stream),
                Err(error) if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => {
                    if self.is_cancelled() {
                        return Err((cancelled(), false));
                    }
                    let Some(remaining) =
                        deadline.checked_duration_since(Instant::now()).filter(|left| !left.is_zero())
                    else {
                        return Err((
                            unreachable(format!("Timed out connecting to the guest's agent socket: {error}")),
                            false,
                        ));
                    };
                    let should_sleep = error.kind() == ErrorKind::WouldBlock;
                    last_error = Some(error);
                    if should_sleep {
                        #[cfg(test)]
                        if let Some(hook) = &self.before_retry_sleep_hook {
                            hook();
                        }
                        thread::sleep(remaining.min(CONNECT_RETRY_SLICE));
                    }
                }
                Err(error) => {
                    if self.is_cancelled() {
                        return Err((cancelled(), false));
                    }
                    let refused = error.kind() == ErrorKind::ConnectionRefused;
                    return Err((
                        unreachable(format!("Could not connect to the guest's agent socket: {error}")),
                        refused,
                    ));
                }
            }
        }
    }

    /// Refuses unless the machine still runs, and in the run that it was in when it was first asked for.
    fn check_run(&self) -> Result<(), ConnectError> {
        let Target::Machine(target) = &self.target else { return Ok(()) };
        not_running(target).map_or(Ok(()), Err)?;
        check(target, status_looking(&target.context, &target.machine, None, false).qemu)
    }

    fn connect_or_dead(&self) -> Result<Box<dyn GuestStream>, SocketConnectError> {
        if self.is_cancelled() {
            return Err(SocketConnectError::Other(cancelled()));
        }
        let (path, before) = match &self.target {
            Target::Machine(target) => {
                let found = status_looking(&target.context, &target.machine, None, false);
                #[cfg(test)]
                if let Some(hook) = &self.after_status_hook {
                    hook();
                }
                if self.is_cancelled() {
                    return Err(SocketConnectError::Other(cancelled()));
                }
                let Some(slot_number) = found.slot.filter(|_| found.state == State::Running) else {
                    return Err(SocketConnectError::Other(ConnectError {
                        error: ExecError::VmNotRunning,
                        message: not_running_message(&target.machine.name, found.state),
                    }));
                };
                check(target, found.qemu).map_err(SocketConnectError::Other)?;
                (socket_path(&target.context, slot_number), Some((target, slot_number)))
            }
            Target::Socket { path, .. } => (path.clone(), None),
        };

        let why_not = |error| match &before {
            _ if self.is_cancelled() => cancelled(),
            // It may have been turned off since.
            Some((target, _)) => not_running(target).unwrap_or(error),
            None => error,
        };
        check_socket_metadata(&path, self.expected_uid)
            .map_err(|error| SocketConnectError::Other(why_not(error)))?;
        if self.is_cancelled() {
            return Err(SocketConnectError::Other(cancelled()));
        }

        let result = self.connect_bounded(&path);
        #[cfg(test)]
        if let Some(hook) = &self.after_connect_hook {
            hook();
        }
        if self.is_cancelled() {
            if let Ok(stream) = result {
                let _ = stream.shutdown(Shutdown::Both);
            }
            return Err(SocketConnectError::Other(cancelled()));
        }
        let stream = match result {
            Ok(stream) => stream,
            Err((error, refused)) => {
                if let Some((target, slot_number)) = before {
                    let after = status_looking(&target.context, &target.machine, None, false);
                    if self.is_cancelled() {
                        return Err(SocketConnectError::Other(cancelled()));
                    }
                    if after.state != State::Running {
                        return Err(SocketConnectError::Other(ConnectError {
                            error: ExecError::VmNotRunning,
                            message: not_running_message(&target.machine.name, after.state),
                        }));
                    }
                    if let Err(changed) =
                        check(target, after.qemu.filter(|_| after.slot == Some(slot_number)))
                    {
                        return Err(SocketConnectError::Other(changed));
                    }
                }
                let is_dead = refused
                    && !self.had_agent.load(Ordering::Acquire)
                    && check_socket_metadata(&path, self.expected_uid).is_ok()
                    && path.parent().is_none_or(|dir| !is_between_agents(dir) && !is_broker_running(dir));
                return Err(if is_dead {
                    SocketConnectError::DeadSocket(error)
                } else {
                    SocketConnectError::Other(error)
                });
            }
        };

        if let Some((target, slot_number)) = before {
            let after = status_looking(&target.context, &target.machine, None, false);
            if self.is_cancelled() {
                let _ = stream.shutdown(Shutdown::Both);
                return Err(SocketConnectError::Other(cancelled()));
            }
            if after.state != State::Running {
                let _ = stream.shutdown(Shutdown::Both);
                return Err(SocketConnectError::Other(ConnectError {
                    error: ExecError::VmNotRunning,
                    message: not_running_message(&target.machine.name, after.state),
                }));
            }
            if let Err(error) = check(target, after.qemu.filter(|_| after.slot == Some(slot_number))) {
                let _ = stream.shutdown(Shutdown::Both);
                return Err(SocketConnectError::Other(error));
            }
        }
        self.had_agent.store(true, Ordering::Release);
        Ok(Box::new(BrokerStream { stream, run_folder: path.parent().map(Path::to_owned) }))
    }
}

enum SocketConnectError {
    /// An owned Unix socket at `agent.sock` refused the connection with no live broker serving or
    /// awaiting the next session: nobody listened and nothing was sent, so the fallback may be used.
    DeadSocket(ConnectError),
    Other(ConnectError),
}

impl SocketConnectError {
    fn into_connect_error(self) -> ConnectError {
        match self {
            Self::DeadSocket(error) | Self::Other(error) => error,
        }
    }
}

/// Tries [`AgentSockConnector`] first and falls back to `fallback` only when an owned `agent.sock`
/// refuses the connection with no live broker serving it (so nothing was sent).
pub struct AgentOrFallback {
    primary: AgentSockConnector,
    fallback: Box<dyn GuestConnector>,
    use_fallback: AtomicBool,
}

impl AgentOrFallback {
    pub fn new(primary: AgentSockConnector, fallback: Box<dyn GuestConnector>) -> Self {
        Self { primary, fallback, use_fallback: AtomicBool::new(false) }
    }

    fn on_fallback(&self) -> bool {
        self.use_fallback.load(Ordering::Acquire)
    }

    /// The fallback finds the machine by itself, and that takes its time. So whoever answered there may be the
    /// guest of a later run, which nothing was sent to yet. If nobody did, that may be since the run is over.
    fn connect_fallback(
        &self,
        via: impl FnOnce(&dyn GuestConnector) -> Result<Box<dyn GuestStream>, ConnectError>,
    ) -> Result<Box<dyn GuestStream>, ConnectError> {
        let answer = via(self.fallback.as_ref());
        let was_cancelled = answer.as_ref().is_err_and(|error| error.error == ExecError::Cancelled);
        let Err(changed) = self.primary.check_run() else { return answer };
        if let Ok(stream) = &answer {
            let _ = stream.shutdown_both();
        }
        match answer {
            Err(error) if was_cancelled => Err(error),
            _ if self.primary.is_cancelled() => Err(cancelled()),
            _ => Err(changed),
        }
    }

    fn try_primary(
        &self,
        fallback: impl FnOnce(&dyn GuestConnector) -> Result<Box<dyn GuestStream>, ConnectError>,
    ) -> Result<Box<dyn GuestStream>, ConnectError> {
        if self.on_fallback() {
            return self.connect_fallback(fallback);
        }
        match self.primary.connect_or_dead() {
            Ok(stream) => Ok(stream),
            Err(SocketConnectError::DeadSocket(_)) => {
                self.use_fallback.store(true, Ordering::Release);
                self.connect_fallback(fallback)
            }
            Err(SocketConnectError::Other(error)) => Err(error),
        }
    }
}

impl GuestConnector for AgentOrFallback {
    fn connect(&self) -> Result<Box<dyn GuestStream>, ConnectError> {
        self.try_primary(|fallback| fallback.connect())
    }

    fn connect_unprivileged(&self) -> Result<Box<dyn GuestStream>, ConnectError> {
        self.try_primary(|fallback| fallback.connect_unprivileged())
    }

    fn connect_v2(&self, refusal: &'static str) -> Result<Box<dyn GuestStream>, ConnectError> {
        self.try_primary(|fallback| fallback.connect_v2(refusal))
    }

    fn path_style(&self) -> GuestPathStyle {
        if self.on_fallback() { self.fallback.path_style() } else { self.primary.path_style() }
    }

    fn wire_mode(&self) -> WireMode {
        if self.on_fallback() { self.fallback.wire_mode() } else { self.primary.wire_mode() }
    }

    fn knows_desktop(&self) -> bool {
        if self.on_fallback() { self.fallback.knows_desktop() } else { self.primary.knows_desktop() }
    }

    fn before_try(&self) {
        self.use_fallback.store(false, Ordering::Release);
        self.primary.before_try();
        self.fallback.before_try();
    }

    fn may_come(&self, error: ExecError) -> bool {
        if self.on_fallback() { self.fallback.may_come(error) } else { self.primary.may_come(error) }
    }

    fn may_ask_again(&self, since: Duration) -> bool {
        if self.on_fallback() {
            self.fallback.may_ask_again(since)
        } else {
            self.primary.may_ask_again(since)
        }
    }
}

/// Whether `<run_dir>/agent.sock` is the way to the agent of `machine`, which has to run: the socket is there and
/// this user's own, or its broker had a session until a moment ago and waits for the next agent. It only looks.
pub fn leads_to_agent(context: &Context, machine: &Machine) -> bool {
    leads_to_agent_for_uid(context, machine, geteuid())
}

pub(crate) fn leads_to_agent_for_uid(context: &Context, machine: &Machine, expected_uid: Uid) -> bool {
    let Some(socket) = running_socket(context, machine) else { return false };
    let is_there = || check_socket_metadata(&socket, expected_uid).is_ok();
    // The broker leaves its note before its socket goes and takes it back once there is another, so the next
    // session may begin between two looks.
    is_there() || socket.parent().is_some_and(is_between_agents) || is_there()
}

fn running_socket(context: &Context, machine: &Machine) -> Option<PathBuf> {
    let found = status_looking(context, machine, None, false);
    found.slot.filter(|_| found.state == State::Running).map(|slot| socket_path(context, slot))
}

impl GuestConnector for AgentSockConnector {
    fn connect(&self) -> Result<Box<dyn GuestStream>, ConnectError> {
        self.connect_or_dead().map_err(SocketConnectError::into_connect_error)
    }

    fn connect_unprivileged(&self) -> Result<Box<dyn GuestStream>, ConnectError> {
        self.connect()
    }

    fn path_style(&self) -> GuestPathStyle {
        match &self.target {
            Target::Machine(target) => {
                if target.machine.kind == Kind::Windows {
                    GuestPathStyle::Windows
                } else {
                    GuestPathStyle::Posix
                }
            }
            Target::Socket { path_style, .. } => *path_style,
        }
    }

    fn wire_mode(&self) -> WireMode {
        WireMode::V2Broker
    }

    fn may_ask_again(&self, since: Duration) -> bool {
        if self.had_agent.load(Ordering::Acquire) {
            return true;
        }
        let socket = match &self.target {
            Target::Machine(target) => running_socket(&target.context, &target.machine),
            Target::Socket { path, .. } => Some(path.clone()),
        };
        let Some(socket) = socket else { return false };
        // Before the note, which is there by the time that the socket goes.
        let is_closing =
            since < SOCKET_GONE_WITHIN && check_socket_metadata(&socket, self.expected_uid).is_ok();
        let is_awaited = socket.parent().is_some_and(is_between_agents);
        self.had_agent.fetch_or(is_awaited, Ordering::AcqRel);
        is_closing || is_awaited
    }
}

fn not_running(target: &OneRun) -> Option<ConnectError> {
    let found = status_looking(&target.context, &target.machine, None, false);
    let message = not_running_message(&target.machine.name, found.state);
    (found.state != State::Running).then_some(ConnectError { error: ExecError::VmNotRunning, message })
}

fn socket_path(context: &Context, slot_number: u8) -> PathBuf {
    let slot = slots::number(slot_number);
    context.run_folder(Some(slot)).join(AGENT_SOCKET_NAME)
}

fn check_socket_metadata(path: &Path, expected_uid: Uid) -> Result<(), ConnectError> {
    let meta = fs::symlink_metadata(path)
        .map_err(|error| unreachable(format!("Could not reach the guest's agent socket: {error}")))?;
    let kind = meta.file_type();
    if kind.is_symlink() {
        return Err(unreachable("Refusing to use guest agent socket: path is a symbolic link."));
    }
    if !kind.is_socket() {
        return Err(unreachable("Refusing to use guest agent socket: path is not a Unix socket."));
    }
    if meta.uid() != expected_uid.as_raw() {
        return Err(unreachable("Refusing to use guest agent socket: socket belongs to another user."));
    }
    Ok(())
}

fn unreachable(message: impl Into<String>) -> ConnectError {
    ConnectError { error: ExecError::AgentUnreachable, message: message.into() }
}

fn cancelled() -> ConnectError {
    ConnectError { error: ExecError::Cancelled, message: "Nothing was started.".into() }
}
