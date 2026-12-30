//! Sealed `gh-agent-2` client path on the Linux host, gated by `GUESTHOUSE_AGENT_V2` and the
//! per-Windows `agent-v2` note file.
//!
//! Without the switch and without `agent-v2`, requests stay byte-for-byte on the legacy line
//! format. When `GUESTHOUSE_AGENT_V2=1` is set on a machine without `agent-v2`, the host tries
//! `gh-agent-2` first and falls back to a fresh legacy connection only if the peer closes or resets
//! immediately after line 1 without sending a single byte. Once `agent-v2` is present, only
//! `gh-agent-2` is used unless `GUESTHOUSE_AGENT_V2=0` explicitly opts back out.

use crate::context::Context;
use crate::guest_end::GuestEnd;
use crate::machine::Machine;
use crate::own_socket::{self, Full};
use crate::random::random_hex;
use guesthouse_agent_link_core::{
    Answer, Error as LinkError, HostSession, MAX_SCRIPT_BYTES, NONCE_BYTES, ReadHelloError,
    format_host_hello, read_guest_hello, token_fits,
};
use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, ErrorKind, Read, Write};
use std::net::TcpStream;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

/// Environment switch enabling `gh-agent-2` (`1`) or forcing legacy (`0`).
pub const SWITCH_ENV: &str = "GUESTHOUSE_AGENT_V2";
/// Empty marker file beside `guest.token` noting that this guest takes sealed requests.
pub const MARK_FILE: &str = "agent-v2";
/// Native VMM Hyper-V socket name for the agent inside the slot's run folder.
pub(crate) const HV_AGENT_SOCKET: &str = "hv-agent.sock";

const CONNECT_SECONDS: u64 = 5;
const PROBE_SECONDS: u64 = 4;
const HV_HELLO_SECONDS: u64 = 2;
const HV_COOLDOWN: Duration = Duration::from_secs(10);
const PRIVATE: u32 = 0o600;

/// Leading message when a VM starts without its guest agent answering.
pub(crate) const AGENT_NEVER_ANSWERED: &str = "The VM did not start: the agent never answered.";

/// Protocol choice carried by [`GuestEnd`] for the agent port.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentMode {
    /// Legacy single-line protocol only, unchanged byte for byte.
    Legacy,
    /// Try `gh-agent-2` first; fall back to legacy only on an empty close after line 1.
    SealedWithFallback,
    /// `gh-agent-2` only; never fall back to legacy.
    SealedOnly,
}

/// Path of the machine's `agent-v2` note beside `guest.token`.
pub fn mark_file(context: &Context, machine: &Machine) -> PathBuf {
    machine.windows_folder(context).join(MARK_FILE)
}

/// Whether `GUESTHOUSE_AGENT_V2` is explicitly set to `"1"`.
pub(crate) fn switch_is_on() -> bool {
    std::env::var(SWITCH_ENV).as_deref() == Ok("1")
}

/// Writes the empty `agent-v2` note in `folder` with mode `0600` without following links, and
/// syncs both the file and its folder to disk.
pub(crate) fn write_mark_in(folder: &Path) -> io::Result<()> {
    let path = folder.join(MARK_FILE);
    let flags = rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::CLOEXEC;
    let file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(PRIVATE)
        .custom_flags(flags.bits() as i32)
        .open(&path)?;
    file.set_permissions(fs::Permissions::from_mode(PRIVATE))?;
    file.sync_all()?;
    File::open(folder)?.sync_all()
}

/// Writes the machine's `agent-v2` note beside `guest.token`.
pub(crate) fn write_mark(context: &Context, machine: &Machine) -> io::Result<()> {
    let folder = machine.windows_folder(context);
    fs::create_dir_all(&folder)?;
    write_mark_in(&folder)
}

/// Removes the machine's `agent-v2` note if present.
pub(crate) fn remove_mark(context: &Context, machine: &Machine) {
    let _ = fs::remove_file(mark_file(context, machine));
}

/// Decides which protocol mode to use from the switch value and whether `agent-v2` exists.
pub fn decide_mode(switch: Option<&str>, has_mark: bool) -> AgentMode {
    match (switch, has_mark) {
        (Some("0"), _) => AgentMode::Legacy,
        (_, true) => AgentMode::SealedOnly,
        (Some("1"), false) => AgentMode::SealedWithFallback,
        (_, false) => AgentMode::Legacy,
    }
}

/// Reads `GUESTHOUSE_AGENT_V2` and the machine's `agent-v2` note to choose the agent mode.
pub fn mode_for(context: &Context, machine: &Machine) -> AgentMode {
    let switch = std::env::var(SWITCH_ENV).ok();
    decide_mode(switch.as_deref(), mark_file(context, machine).exists())
}

/// Runs `script` on the guest's agent according to `end.agent_mode()`.
pub(crate) fn ask(end: &GuestEnd, token: &str, script: &str, seconds: u64) -> String {
    match end.agent_mode() {
        AgentMode::Legacy => crate::agent::talk(end, token, script, seconds).unwrap_or_default(),
        AgentMode::SealedWithFallback => match ask_sealed(end, token, script, seconds) {
            SealedOutcome::Answered(text) => text,
            SealedOutcome::EmptyCloseAfterHello => {
                crate::agent::talk(end, token, script, seconds).unwrap_or_default()
            }
            SealedOutcome::Failed => String::new(),
        },
        AgentMode::SealedOnly => {
            if end.try_hvsock() {
                match ask_hvsock(end, token, script, seconds) {
                    HvOutcome::Answered(text) => return text,
                    HvOutcome::Stop => return String::new(),
                    HvOutcome::TryTcp => {}
                }
            }
            match ask_sealed(end, token, script, seconds) {
                SealedOutcome::Answered(text) => text,
                SealedOutcome::EmptyCloseAfterHello | SealedOutcome::Failed => String::new(),
            }
        }
    }
}

/// Process-local cooldown per `hv-agent.sock` path so repeated calls after a transport failure
/// before `run` skip directly to TCP for [`HV_COOLDOWN`] instead of consuming VMBus offers.
fn hv_cooldowns() -> &'static Mutex<HashMap<PathBuf, Instant>> {
    static MAP: OnceLock<Mutex<HashMap<PathBuf, Instant>>> = OnceLock::new();
    MAP.get_or_init(|| Mutex::new(HashMap::new()))
}

fn hv_in_cooldown(socket: &Path, now: Instant) -> bool {
    let map = hv_cooldowns().lock().unwrap_or_else(PoisonError::into_inner);
    map.get(socket).is_some_and(|&until| now < until)
}

fn note_hv_cooldown(socket: &Path, now: Instant) {
    let mut map = hv_cooldowns().lock().unwrap_or_else(PoisonError::into_inner);
    map.retain(|_, until| *until > now);
    map.insert(socket.to_path_buf(), now + HV_COOLDOWN);
}

fn clear_hv_cooldown(socket: &Path) {
    let mut map = hv_cooldowns().lock().unwrap_or_else(PoisonError::into_inner);
    map.remove(socket);
}

enum HvOutcome {
    Answered(String),
    /// Failed before `run` started: try sealed TCP (which verifies the guest proof itself).
    TryTcp,
    /// Invalid input or failure after `run` started: never fall back to TCP.
    Stop,
}

fn ask_hvsock(end: &GuestEnd, token: &str, script: &str, seconds: u64) -> HvOutcome {
    if !token_fits(token.as_bytes()) || script.len() > MAX_SCRIPT_BYTES {
        return HvOutcome::Stop;
    }
    let socket = end.run_folder().join(HV_AGENT_SOCKET);
    if !own_socket::is_there(&socket) || hv_in_cooldown(&socket, Instant::now()) {
        return HvOutcome::TryTcp;
    }
    let Ok((stream, peer_pid)) = own_socket::connect(&socket, Full::Refuse) else {
        note_hv_cooldown(&socket, Instant::now());
        return HvOutcome::TryTcp;
    };
    if end.vm_pid().ok() != Some(peer_pid) {
        note_hv_cooldown(&socket, Instant::now());
        return HvOutcome::TryTcp;
    }

    let started = Instant::now();
    let send_until = started + Duration::from_secs(seconds.max(1));
    let hello_until = (started + Duration::from_secs(HV_HELLO_SECONDS)).min(send_until);

    let host_nonce = random_hex::<NONCE_BYTES>();
    let Ok(hello) = format_host_hello(&host_nonce) else {
        return HvOutcome::Stop;
    };
    let mut timed_hello = Timed { stream: &stream, until: hello_until };
    if timed_hello.write_all(hello.as_bytes()).is_err() || timed_hello.flush().is_err() {
        note_hv_cooldown(&socket, Instant::now());
        return HvOutcome::TryTcp;
    }

    let guest_line = match read_guest_hello(&mut timed_hello) {
        Ok(line) => line,
        Err(ReadHelloError::EmptyClose) | Err(ReadHelloError::Other(LinkError::Io(_))) => {
            note_hv_cooldown(&socket, Instant::now());
            return HvOutcome::TryTcp;
        }
        Err(ReadHelloError::Other(_)) => {
            end.write_log(&format!(
                "{}: Hyper-V agent socket sent an unexpected opening line; trying sealed TCP",
                end.machine_id()
            ));
            note_hv_cooldown(&socket, Instant::now());
            return HvOutcome::TryTcp;
        }
    };

    let Ok(session) = HostSession::verify(token.as_bytes(), &host_nonce, &guest_line) else {
        end.write_log(&format!(
            "{}: Hyper-V agent socket did not verify; trying sealed TCP",
            end.machine_id()
        ));
        note_hv_cooldown(&socket, Instant::now());
        return HvOutcome::TryTcp;
    };
    clear_hv_cooldown(&socket);

    // Once `run` starts, never fall back to TCP so a script runs at most once, and keep both
    // directions open until the full answer arrives.
    let mut timed_send = Timed { stream: &stream, until: send_until };
    let Ok(opener) = session.send_run(&mut timed_send, script.as_bytes()) else {
        return HvOutcome::Stop;
    };
    let answer_until = Instant::now() + Duration::from_secs(seconds);
    let mut timed_answer = Timed { stream: &stream, until: answer_until };
    match opener.open_answer(&mut timed_answer) {
        Ok(Answer::Said(bytes)) => HvOutcome::Answered(String::from_utf8_lossy(&bytes).into_owned()),
        Ok(Answer::Failed) | Err(_) => HvOutcome::Stop,
    }
}

enum SealedOutcome {
    Answered(String),
    /// Connected, wrote line 1, then saw EOF or `ECONNRESET` before a single byte arrived.
    EmptyCloseAfterHello,
    /// Any other failure; never falls back so a script cannot run twice and no token goes out.
    Failed,
}

fn ask_sealed(end: &GuestEnd, token: &str, script: &str, seconds: u64) -> SealedOutcome {
    if !token_fits(token.as_bytes()) || script.len() > MAX_SCRIPT_BYTES {
        return SealedOutcome::Failed;
    }
    let Ok(stream) = end.connect(Duration::from_secs(CONNECT_SECONDS)) else {
        return SealedOutcome::Failed;
    };
    let _ = stream.set_nodelay(true);

    let send_until = Instant::now() + Duration::from_secs(seconds.max(1));
    let mut timed_send = Timed { stream: &stream, until: send_until };

    let host_nonce = random_hex::<NONCE_BYTES>();
    let Ok(hello) = format_host_hello(&host_nonce) else {
        return SealedOutcome::Failed;
    };
    if timed_send.write_all(hello.as_bytes()).is_err() || timed_send.flush().is_err() {
        return SealedOutcome::Failed;
    }

    let guest_line = match read_guest_hello(&mut timed_send) {
        Ok(line) => line,
        Err(ReadHelloError::EmptyClose) => return SealedOutcome::EmptyCloseAfterHello,
        Err(ReadHelloError::Other(_)) => return SealedOutcome::Failed,
    };

    let Ok(session) = HostSession::verify(token.as_bytes(), &host_nonce, &guest_line) else {
        return SealedOutcome::Failed;
    };
    let Ok(opener) = session.send_run(&mut timed_send, script.as_bytes()) else {
        return SealedOutcome::Failed;
    };

    let answer_until = Instant::now() + Duration::from_secs(seconds);
    let mut timed_answer = Timed { stream: &stream, until: answer_until };
    match opener.open_answer(&mut timed_answer) {
        Ok(Answer::Said(bytes)) => SealedOutcome::Answered(String::from_utf8_lossy(&bytes).into_owned()),
        Ok(Answer::Failed) | Err(_) => SealedOutcome::Failed,
    }
}

/// Result of a single line-1 probe after a marked machine's agent stayed silent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Probe {
    /// The peer closed or reset after line 1 without sending a single byte.
    EmptyClose,
    /// Something answered on the agent's port without a matching token proof.
    BadProof,
    /// Could not connect, timed out, or the proof matched.
    Silent,
}

/// Sends only line 1 (`gh-agent-2 H\n`), reads line 2, and checks whether the peer closed
/// silently or answered without one of `tokens`. Never sends a `run` frame.
pub(crate) fn probe_marked(end: &GuestEnd, tokens: &[&str]) -> Probe {
    let valid: Vec<&str> = tokens.iter().copied().filter(|t| token_fits(t.as_bytes())).collect();
    if valid.is_empty() {
        return Probe::Silent;
    }
    let Ok(stream) = end.connect(Duration::from_secs(CONNECT_SECONDS)) else {
        return Probe::Silent;
    };
    let _ = stream.set_nodelay(true);
    let until = Instant::now() + Duration::from_secs(PROBE_SECONDS);
    let mut timed = Timed { stream: &stream, until };
    let host_nonce = random_hex::<NONCE_BYTES>();
    let Ok(hello) = format_host_hello(&host_nonce) else {
        return Probe::Silent;
    };
    if timed.write_all(hello.as_bytes()).is_err() || timed.flush().is_err() {
        return Probe::Silent;
    }
    match read_guest_hello(&mut timed) {
        Ok(line) => {
            if valid.iter().any(|t| HostSession::verify(t.as_bytes(), &host_nonce, &line).is_ok()) {
                Probe::Silent
            } else {
                Probe::BadProof
            }
        }
        Err(ReadHelloError::EmptyClose) => Probe::EmptyClose,
        Err(ReadHelloError::Other(
            guesthouse_agent_link_core::Error::BadLine | guesthouse_agent_link_core::Error::UnexpectedEof,
        )) => Probe::BadProof,
        Err(ReadHelloError::Other(_)) => Probe::Silent,
    }
}

/// Builds the failure message when waiting for the guest agent times out. On a machine whose
/// `agent-v2` note is active, probes line 1 once while keeping `"the agent never answered"` at the
/// front.
pub(crate) fn silent_agent_message(context: &Context, machine: &Machine) -> String {
    if mode_for(context, machine) != AgentMode::SealedOnly {
        return AGENT_NEVER_ANSWERED.to_owned();
    }
    let Some(current) = crate::agent::read_token(context, machine) else {
        return AGENT_NEVER_ANSWERED.to_owned();
    };
    let waiting = crate::token_change::waiting_token(context, machine);
    let mut tokens = vec![current.as_str()];
    if let Some(next) = waiting.as_deref() {
        tokens.push(next);
    }
    let end = GuestEnd::agent_sealed(context, machine, None);
    match probe_marked(&end, &tokens) {
        Probe::EmptyClose => format!(
            "{AGENT_NEVER_ANSWERED} If this Windows or its tools were put back or installed by an older \
             Guesthouse or outside of it, its tools may be older than this machine's note says. Only if \
             you did that, move {} away and start it again.",
            mark_file(context, machine).display()
        ),
        Probe::BadProof => format!(
            "{AGENT_NEVER_ANSWERED} Something answered on the agent's port without the machine's token."
        ),
        Probe::Silent => AGENT_NEVER_ANSWERED.to_owned(),
    }
}

/// Socket stream supporting per-call read/write timeouts over a shared reference.
trait TimeoutStream {
    fn set_read_timeout(&self, dur: Option<Duration>) -> io::Result<()>;
    fn set_write_timeout(&self, dur: Option<Duration>) -> io::Result<()>;
    fn read_once(&self, buf: &mut [u8]) -> io::Result<usize>;
    fn write_once(&self, buf: &[u8]) -> io::Result<usize>;
}

impl TimeoutStream for TcpStream {
    fn set_read_timeout(&self, dur: Option<Duration>) -> io::Result<()> {
        TcpStream::set_read_timeout(self, dur)
    }

    fn set_write_timeout(&self, dur: Option<Duration>) -> io::Result<()> {
        TcpStream::set_write_timeout(self, dur)
    }

    fn read_once(&self, buf: &mut [u8]) -> io::Result<usize> {
        let mut stream = self;
        stream.read(buf)
    }

    fn write_once(&self, buf: &[u8]) -> io::Result<usize> {
        let mut stream = self;
        stream.write(buf)
    }
}

impl TimeoutStream for UnixStream {
    fn set_read_timeout(&self, dur: Option<Duration>) -> io::Result<()> {
        UnixStream::set_read_timeout(self, dur)
    }

    fn set_write_timeout(&self, dur: Option<Duration>) -> io::Result<()> {
        UnixStream::set_write_timeout(self, dur)
    }

    fn read_once(&self, buf: &mut [u8]) -> io::Result<usize> {
        let mut stream = self;
        stream.read(buf)
    }

    fn write_once(&self, buf: &[u8]) -> io::Result<usize> {
        let mut stream = self;
        stream.write(buf)
    }
}

/// Bounds all reads and writes in one phase by a single wall-clock deadline.
struct Timed<'a, S: TimeoutStream> {
    stream: &'a S,
    until: Instant,
}

impl<S: TimeoutStream> Timed<'_, S> {
    fn left(&self) -> io::Result<Duration> {
        let left = self.until.saturating_duration_since(Instant::now());
        if left.is_zero() { Err(ErrorKind::TimedOut.into()) } else { Ok(left) }
    }
}

impl<S: TimeoutStream> Read for Timed<'_, S> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            self.stream.set_read_timeout(Some(self.left()?))?;
            match self.stream.read_once(buf) {
                Err(error) if error.kind() == ErrorKind::Interrupted => {}
                other => return other,
            }
        }
    }
}

impl<S: TimeoutStream> Write for Timed<'_, S> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        loop {
            self.stream.set_write_timeout(Some(self.left()?))?;
            match self.stream.write_once(buf) {
                Err(error) if error.kind() == ErrorKind::Interrupted => {}
                other => return other,
            }
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
#[path = "agent_link_tests.rs"]
mod tests;
