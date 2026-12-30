//! Windows guest-exec transport over the verified TCP agent port (guest port 8765).
//!
//! Each Windows guest already runs Guesthouse's agent on TCP 8765 forwarded from loopback by QEMU
//! or the native VMM's verified `net-helper`. Before writing a single byte of the machine's token,
//! [`GuestEnd::connect`] proves that the accepting loopback socket belongs to this machine's own
//! VMM process. Only then does [`TcpExecConnector`] send `TOKEN frames1\n` and read the reply
//! byte-by-byte (never via `BufReader`, so any binary `HELLO` frame bytes coalesced immediately
//! behind `OK frames1\n` remain untouched in the `TcpStream`).
//!
//! Neither the machine's token nor any raw peer reply text is ever logged or returned in errors.

use crate::context::Context;
use crate::guest_end::GuestEnd;
use crate::guest_exec::connect::{ConnectError, GuestConnector, GuestPathStyle, GuestStream};
use crate::guest_exec::not_running_message;
use crate::guest_exec::promise::{NO_SOCKET, not_promised};
use crate::machine::{Kind, Machine};
use crate::slots;
use crate::tasks::{State, status};
use guesthouse_guest_exec::ExecError;
use std::io::{self, ErrorKind, Read, Write};
#[cfg(test)]
use std::net::SocketAddr;
use std::net::{Shutdown, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const UPGRADE_COMMAND: &str = "frames1";
const UPGRADE_OK: &[u8] = b"OK frames1\n";
const UPGRADE_OK_CRLF: &[u8] = b"OK frames1\r\n";
const MAX_HANDSHAKE_LINE: usize = 256;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const HANDSHAKE_POLL_SLICE: Duration = Duration::from_millis(50);

pub(crate) const UNSUPPORTED_AGENT_MESSAGE: &str =
    "The guest's agent does not support exec yet (update Guesthouse Tools in the guest).";

struct MachineTarget {
    context: Context,
    machine: Machine,
}

enum Target {
    Machine(Box<MachineTarget>),
    #[cfg(test)]
    Direct {
        addr: SocketAddr,
        token: String,
    },
}

/// Connects to a running Windows guest's agent on TCP 8765 and upgrades the socket to wire format v1.
pub struct TcpExecConnector {
    target: Target,
    cancel: Arc<AtomicBool>,
    handshake_timeout: Duration,
}

impl TcpExecConnector {
    pub fn new(context: Context, machine: Machine) -> Self {
        Self {
            target: Target::Machine(Box::new(MachineTarget { context, machine })),
            cancel: Arc::new(AtomicBool::new(false)),
            handshake_timeout: HANDSHAKE_TIMEOUT,
        }
    }

    pub fn with_cancel(mut self, cancel: Arc<AtomicBool>) -> Self {
        self.cancel = cancel;
        self
    }

    /// Connects directly to a loopback address in unit tests to exercise the real `frames1` upgrade
    /// handshake without a VM or QMP monitor.
    #[cfg(test)]
    pub(crate) fn for_address(addr: SocketAddr, token: impl Into<String>, cancel: Arc<AtomicBool>) -> Self {
        Self {
            target: Target::Direct { addr, token: token.into() },
            cancel,
            handshake_timeout: HANDSHAKE_TIMEOUT,
        }
    }

    #[cfg(test)]
    pub(crate) fn with_handshake_timeout(mut self, timeout: Duration) -> Self {
        self.handshake_timeout = timeout;
        self
    }

    fn is_cancelled(&self) -> bool {
        self.cancel.load(Ordering::Acquire)
    }

    fn connect_agent(&self, end: &GuestEnd) -> Result<TcpStream, ConnectError> {
        if self.is_cancelled() {
            return Err(cancelled());
        }
        let result = end.connect(CONNECT_TIMEOUT);
        if self.is_cancelled() {
            if let Ok(stream) = result {
                let _ = stream.shutdown(Shutdown::Both);
            }
            return Err(cancelled());
        }
        result.map_err(|error| unreachable(format!("Could not reach the guest's agent: {error}")))
    }

    fn map_handshake_error(&self, error: HandshakeError) -> ConnectError {
        if self.is_cancelled() {
            return cancelled();
        }
        ConnectError::from(error)
    }

    fn finish_upgrade(
        &self,
        result: Result<TcpGuestStream, HandshakeError>,
    ) -> Result<TcpGuestStream, ConnectError> {
        match result {
            Ok(upgraded) => {
                if self.is_cancelled() {
                    let _ = upgraded.shutdown_both();
                    return Err(cancelled());
                }
                Ok(upgraded)
            }
            Err(error) => Err(self.map_handshake_error(error)),
        }
    }

    pub(crate) fn connect_tcp(&self) -> Result<TcpGuestStream, ConnectError> {
        if self.is_cancelled() {
            return Err(cancelled());
        }
        match &self.target {
            Target::Machine(target) => self.connect_machine(&target.context, &target.machine),
            #[cfg(test)]
            Target::Direct { addr, token } => self.connect_direct(*addr, token),
        }
    }

    /// The slot of the machine, if it runs.
    fn running_slot(&self, context: &Context, machine: &Machine) -> Result<u8, ConnectError> {
        let found = status(context, machine);
        if self.is_cancelled() {
            return Err(cancelled());
        }
        found.slot.filter(|_| found.state == State::Running).ok_or_else(|| ConnectError {
            error: ExecError::VmNotRunning,
            message: not_running_message(&machine.name, found.state),
        })
    }

    fn connect_machine(&self, context: &Context, machine: &Machine) -> Result<TcpGuestStream, ConnectError> {
        let slot_number = self.running_slot(context, machine)?;

        if machine.kind != Kind::Windows {
            return Err(unreachable("No guest agent is available for this machine."));
        }

        let token = read_valid_token(context, machine);
        if self.is_cancelled() {
            return Err(cancelled());
        }
        let Some(token) = token else {
            return Err(unreachable("This machine has no guest agent token."));
        };

        let slot = slots::number(slot_number);
        let end = GuestEnd::agent(context, machine, Some(slot));
        let stream = self.connect_agent(&end)?;

        match upgrade_stream(stream, &token, self.handshake_timeout, &self.cancel) {
            Err(_) if self.is_cancelled() => Err(cancelled()),
            Err(HandshakeError::EmptyClose)
                if crate::token_change::waiting_token(context, machine).is_some() =>
            {
                if self.is_cancelled() {
                    return Err(cancelled());
                }
                let recovered = crate::token_change::recovered_token(context, machine, &end)
                    .filter(|candidate| is_valid_token(candidate));
                if self.is_cancelled() {
                    return Err(cancelled());
                }
                let Some(recovered) = recovered else {
                    return Err(self.map_handshake_error(HandshakeError::EmptyClose));
                };
                let retry_stream = self.connect_agent(&end)?;
                self.finish_upgrade(upgrade_stream(
                    retry_stream,
                    &recovered,
                    self.handshake_timeout,
                    &self.cancel,
                ))
            }
            outcome => self.finish_upgrade(outcome),
        }
    }

    #[cfg(test)]
    fn connect_direct(&self, addr: SocketAddr, token: &str) -> Result<TcpGuestStream, ConnectError> {
        if !is_valid_token(token) {
            return Err(unreachable("This machine has no guest agent token."));
        }
        if self.is_cancelled() {
            return Err(cancelled());
        }
        let result = TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT);
        if self.is_cancelled() {
            if let Ok(stream) = result {
                let _ = stream.shutdown(Shutdown::Both);
            }
            return Err(cancelled());
        }
        let stream =
            result.map_err(|error| unreachable(format!("Could not reach the guest's agent: {error}")))?;
        self.finish_upgrade(upgrade_stream(stream, token, self.handshake_timeout, &self.cancel))
    }
}

impl GuestConnector for TcpExecConnector {
    fn path_style(&self) -> GuestPathStyle {
        GuestPathStyle::Windows
    }

    fn connect(&self) -> Result<Box<dyn GuestStream>, ConnectError> {
        self.connect_tcp().map(|stream| Box::new(stream) as Box<dyn GuestStream>)
    }

    /// Never: the frames of this way don't say what the agent can do, and one from before `unprivileged` would run
    /// the command with all the rights there are.
    fn connect_unprivileged(&self) -> Result<Box<dyn GuestStream>, ConnectError> {
        match &self.target {
            Target::Machine(target) => self.running_slot(&target.context, &target.machine)?,
            #[cfg(test)]
            Target::Direct { .. } => 0,
        };
        Err(not_promised(NO_SOCKET))
    }
}

/// Framed wire-format-v1 stream backed by an upgraded TCP connection to the Windows guest agent.
pub struct TcpGuestStream {
    stream: TcpStream,
}

impl TcpGuestStream {
    fn new(stream: TcpStream) -> Self {
        Self { stream }
    }

    #[cfg(test)]
    pub(crate) fn nodelay(&self) -> io::Result<bool> {
        self.stream.nodelay()
    }

    #[cfg(test)]
    pub(crate) fn read_timeout(&self) -> io::Result<Option<Duration>> {
        self.stream.read_timeout()
    }

    #[cfg(test)]
    pub(crate) fn write_timeout(&self) -> io::Result<Option<Duration>> {
        self.stream.write_timeout()
    }
}

impl Read for TcpGuestStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.stream.read(buf)
    }
}

impl Write for TcpGuestStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.stream.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.stream.flush()
    }
}

impl GuestStream for TcpGuestStream {
    fn set_timeouts(&self, read: Duration, write: Duration) -> io::Result<()> {
        if read.is_zero() || write.is_zero() {
            return Err(io::Error::new(ErrorKind::InvalidInput, "timeout may not be zero"));
        }
        self.stream.set_read_timeout(Some(read))?;
        self.stream.set_write_timeout(Some(write))
    }

    fn shutdown_both(&self) -> io::Result<()> {
        self.stream.shutdown(Shutdown::Both)
    }
}

enum HandshakeError {
    Cancelled,
    EmptyClose,
    Rejected,
    TimedOut,
    Io(io::Error),
}

impl From<HandshakeError> for ConnectError {
    fn from(error: HandshakeError) -> Self {
        match error {
            HandshakeError::Cancelled => cancelled(),
            HandshakeError::EmptyClose | HandshakeError::Rejected => unreachable(UNSUPPORTED_AGENT_MESSAGE),
            HandshakeError::TimedOut => unreachable("Timed out waiting for the guest's agent to answer."),
            HandshakeError::Io(io_error) => {
                unreachable(format!("Could not reach the guest's agent: {io_error}"))
            }
        }
    }
}

fn fail_handshake(stream: &TcpStream, cancel: &AtomicBool, error: HandshakeError) -> HandshakeError {
    let _ = stream.shutdown(Shutdown::Both);
    if cancel.load(Ordering::Acquire) { HandshakeError::Cancelled } else { error }
}

fn upgrade_stream(
    mut stream: TcpStream,
    token: &str,
    timeout: Duration,
    cancel: &AtomicBool,
) -> Result<TcpGuestStream, HandshakeError> {
    if cancel.load(Ordering::Acquire) {
        return Err(fail_handshake(&stream, cancel, HandshakeError::Cancelled));
    }

    let deadline = Instant::now() + timeout;
    let request = format!("{token} {UPGRADE_COMMAND}\n");
    write_upgrade_line(&mut stream, request.as_bytes(), deadline, cancel)?;
    if cancel.load(Ordering::Acquire) {
        return Err(fail_handshake(&stream, cancel, HandshakeError::Cancelled));
    }
    read_upgrade_reply(&mut stream, deadline, cancel)?;

    if cancel.load(Ordering::Acquire) {
        return Err(fail_handshake(&stream, cancel, HandshakeError::Cancelled));
    }

    // Reset handshake timeouts and disable Nagle so small control frames (`HELLO`, `CREDIT`,
    // `CANCEL`) are sent without coalescing delay.
    if let Err(error) = stream.set_read_timeout(None) {
        return Err(fail_handshake(&stream, cancel, HandshakeError::Io(error)));
    }
    if let Err(error) = stream.set_write_timeout(None) {
        return Err(fail_handshake(&stream, cancel, HandshakeError::Io(error)));
    }
    if let Err(error) = stream.set_nodelay(true) {
        return Err(fail_handshake(&stream, cancel, HandshakeError::Io(error)));
    }

    if cancel.load(Ordering::Acquire) {
        return Err(fail_handshake(&stream, cancel, HandshakeError::Cancelled));
    }

    Ok(TcpGuestStream::new(stream))
}

fn write_upgrade_line(
    stream: &mut TcpStream,
    mut left: &[u8],
    deadline: Instant,
    cancel: &AtomicBool,
) -> Result<(), HandshakeError> {
    while !left.is_empty() {
        if cancel.load(Ordering::Acquire) {
            return Err(fail_handshake(stream, cancel, HandshakeError::Cancelled));
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(fail_handshake(stream, cancel, HandshakeError::TimedOut));
        }
        let slice = remaining.min(HANDSHAKE_POLL_SLICE);
        if let Err(error) = stream.set_write_timeout(Some(slice)) {
            return Err(fail_handshake(stream, cancel, HandshakeError::Io(error)));
        }
        match stream.write(left) {
            Ok(0) => {
                return Err(fail_handshake(stream, cancel, HandshakeError::Io(ErrorKind::WriteZero.into())));
            }
            Ok(written) => left = &left[written..],
            Err(error)
                if matches!(
                    error.kind(),
                    ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted
                ) => {}
            Err(error) => {
                return Err(fail_handshake(stream, cancel, HandshakeError::Io(error)));
            }
        }
    }
    Ok(())
}

/// Reads the upgrade response line one byte at a time so no binary `HELLO` frame bytes arriving
/// behind `OK frames1\n` are ever consumed by read-ahead buffering.
fn read_upgrade_reply(
    stream: &mut TcpStream,
    deadline: Instant,
    cancel: &AtomicBool,
) -> Result<(), HandshakeError> {
    let mut line = Vec::with_capacity(UPGRADE_OK_CRLF.len());
    let mut byte = [0u8; 1];
    loop {
        if cancel.load(Ordering::Acquire) {
            return Err(fail_handshake(stream, cancel, HandshakeError::Cancelled));
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(fail_handshake(stream, cancel, HandshakeError::TimedOut));
        }
        let slice = remaining.min(HANDSHAKE_POLL_SLICE);
        if let Err(error) = stream.set_read_timeout(Some(slice)) {
            return Err(fail_handshake(stream, cancel, HandshakeError::Io(error)));
        }
        match stream.read(&mut byte) {
            Ok(0) => {
                let error =
                    if line.is_empty() { HandshakeError::EmptyClose } else { HandshakeError::Rejected };
                return Err(fail_handshake(stream, cancel, error));
            }
            Ok(_) => {
                line.push(byte[0]);
                if byte[0] == b'\n' {
                    break;
                }
                if line.len() >= MAX_HANDSHAKE_LINE {
                    return Err(fail_handshake(stream, cancel, HandshakeError::Rejected));
                }
            }
            Err(error)
                if matches!(
                    error.kind(),
                    ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted
                ) => {}
            Err(error) => {
                return Err(fail_handshake(stream, cancel, HandshakeError::Io(error)));
            }
        }
    }
    if cancel.load(Ordering::Acquire) {
        return Err(fail_handshake(stream, cancel, HandshakeError::Cancelled));
    }
    if line != UPGRADE_OK && line != UPGRADE_OK_CRLF {
        return Err(fail_handshake(stream, cancel, HandshakeError::Rejected));
    }
    Ok(())
}

fn read_valid_token(context: &Context, machine: &Machine) -> Option<String> {
    crate::agent::read_token(context, machine).filter(|token| is_valid_token(token))
}

fn is_valid_token(token: &str) -> bool {
    !token.is_empty() && !token.bytes().any(|byte| byte.is_ascii_whitespace() || byte == 0)
}

fn unreachable(message: impl Into<String>) -> ConnectError {
    ConnectError { error: ExecError::AgentUnreachable, message: message.into() }
}

fn cancelled() -> ConnectError {
    ConnectError { error: ExecError::Cancelled, message: "Nothing was started.".into() }
}
