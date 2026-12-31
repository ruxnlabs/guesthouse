//! The agent: how the host does anything at all in a Windows guest. The service keeps it running as
//! SYSTEM, the host sends it PowerShell text over TCP, and it runs that and sends back what it wrote.
//!
//! A connection has one request: `TOKEN BASE64` and a line end, the script in Base64 of its UTF-8. The
//! answer is the output as plain UTF-8, and the close ends it. A refusal is a close with nothing said.
//! `TOKEN frames1` in its place makes the connection one for the host's commands ([`crate::exec`]).
//!
//! - [`door`] has the connections: who is answered, and how long and how much anyone may send;
//! - [`shell`] has the one PowerShell that runs the scripts, one after the other;
//! - [`turn`] says when this agent has to give way to another;
//! - [`leave`] is how the service has it end;
//! - [`windows`] puts them together in a guest.
//!
//! What is sent here can hold keys and passwords, so no message and no log has the token, a script or
//! an output.

use guesthouse_basics::text::base64_encode;
use std::fs;
use std::net::{IpAddr, Ipv4Addr};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime};

mod door;
mod hvsock;
#[cfg(windows)]
pub mod leave;
#[cfg(test)]
mod leaving_tests;
mod sealed;
mod shell;
#[cfg(test)]
mod tests;
mod turn;
#[cfg(windows)]
pub mod windows;

/// How often the agent looks whether its program is another.
const LOOK: Duration = Duration::from_secs(1);

/// What the command line asks for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Options {
    /// End once the program's file is another, for the service to start that one.
    restart_on_change: bool,
    /// Serve on a machine that isn't one of Guesthouse's VMs too, for the tests.
    any_machine: bool,
    token_file: PathBuf,
    port: u16,
    listen_address: IpAddr,
    /// The one address that is answered: the host's, on QEMU's private network.
    host_address: IpAddr,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            restart_on_change: false,
            any_machine: false,
            token_file: r"C:\ProgramData\Guesthouse\token.txt".into(),
            port: 8765,
            listen_address: Ipv4Addr::UNSPECIFIED.into(),
            host_address: Ipv4Addr::new(10, 0, 2, 2).into(),
        }
    }
}

impl Options {
    /// Reads the words after `agent`.
    pub fn parse(words: &[String]) -> Result<Self, String> {
        let mut options = Self::default();
        let mut words = words.iter();
        while let Some(word) = words.next() {
            let mut value = || words.next().ok_or(format!("{word} needs a value"));
            match word.as_str() {
                "--restart-on-change" => options.restart_on_change = true,
                "--any-machine" => options.any_machine = true,
                "--token-file" => options.token_file = value()?.into(),
                "--port" => {
                    options.port = value()?.parse().map_err(|_| format!("{word} needs a port's number"))?;
                }
                "--listen-address" => options.listen_address = address(word, value()?)?,
                "--host-address" => options.host_address = address(word, value()?)?,
                _ => return Err(format!("the agent has no option {word}")),
            }
        }
        Ok(options)
    }
}

/// What the command line asks for in serial-only v2 mode (`agent-v2`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SerialOptions {
    /// Serve on a machine that isn't one of Guesthouse's VMs too, for the tests.
    pub any_machine: bool,
}

impl SerialOptions {
    /// Reads the words after `agent-v2`.
    pub fn parse(words: &[String]) -> Result<Self, String> {
        let mut options = Self::default();
        for word in words {
            match word.as_str() {
                "--any-machine" => options.any_machine = true,
                _ => return Err(format!("the agent has no option {word}")),
            }
        }
        Ok(options)
    }
}

/// Default timeout for `wait-agent-v2` (exceeds the 8 s controller discovery budget in `agent-v2`).
pub const DEFAULT_WAIT_AGENT_V2_SECS: u64 = 12;
/// Maximum allowed timeout for `wait-agent-v2` in seconds (1 hour) to avoid `Instant` overflow.
pub const MAX_WAIT_AGENT_V2_SECS: u64 = 3600;

/// What the command line asks for in `wait-agent-v2`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WaitOptions {
    pub timeout: Duration,
}

impl Default for WaitOptions {
    fn default() -> Self {
        Self { timeout: Duration::from_secs(DEFAULT_WAIT_AGENT_V2_SECS) }
    }
}

impl WaitOptions {
    /// Reads the words after `wait-agent-v2`.
    pub fn parse(words: &[String]) -> Result<Self, String> {
        let mut options = Self::default();
        let mut words = words.iter();
        while let Some(word) = words.next() {
            match word.as_str() {
                "--timeout" => {
                    let value = words.next().ok_or_else(|| format!("{word} needs a value"))?;
                    let secs: u64 = value
                        .parse()
                        .map_err(|_| format!("{word} needs a non-negative number of seconds"))?;
                    if secs > MAX_WAIT_AGENT_V2_SECS {
                        return Err(format!("{word} must be at most {MAX_WAIT_AGENT_V2_SECS} seconds"));
                    }
                    options.timeout = Duration::from_secs(secs);
                }
                _ => return Err(format!("wait-agent-v2 has no option {word}")),
            }
        }
        Ok(options)
    }
}

fn address(word: &str, value: &str) -> Result<IpAddr, String> {
    value.parse().map_err(|_| format!("{word} needs an IP address"))
}

/// The token a request has to have. The host changes it by a script that writes the file, and asks with
/// the new one right after, so the file is read again for each request.
struct Token {
    file: PathBuf,
    /// The last one read. It stays in force while the file has none, so that a write cut short locks
    /// nobody out.
    last: Mutex<String>,
}

impl Token {
    /// `None` when the file has no token now: an agent that could answer nobody is not to start.
    fn read(file: &Path) -> Option<Self> {
        Some(Self { file: file.to_owned(), last: Mutex::new(token_in(file)?) })
    }

    /// The one in force now, which is never empty.
    fn now(&self) -> String {
        let mut last = self.last.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(token) = token_in(&self.file) {
            *last = token;
        }
        last.clone()
    }
}

/// The text of a token's file without a UTF-8 mark or blanks around it, unless nothing is left.
fn token_in(file: &Path) -> Option<String> {
    let text = String::from_utf8(fs::read(file).ok()?).ok()?;
    let token = text.trim_matches(|letter: char| letter.is_whitespace() || letter == '\u{feff}');
    (!token.is_empty()).then(|| token.to_owned())
}

/// Text as PowerShell's `-EncodedCommand` takes it: Base64 of its UTF-16, the low byte first.
pub fn encoded_command(text: &str) -> String {
    let bytes: Vec<u8> = text.encode_utf16().flat_map(u16::to_le_bytes).collect();
    base64_encode(&bytes)
}

/// When a file was changed and its length, or `None` for no file.
type Stamp = Option<(SystemTime, u64)>;

fn stamp(file: &Path) -> Stamp {
    let about = fs::metadata(file).ok()?;
    Some((about.modified().ok()?, about.len()))
}

/// The files that make the agent give way once one of them is another: the one it runs from, and
/// Guesthouse's program in the same folder. They are two when the service has its own copy do the
/// agent's work, as the program is missing or broken.
struct Watched {
    files: [(PathBuf, Stamp); 2],
    next_look: Instant,
    is_other: bool,
}

impl Watched {
    /// As they are now.
    fn new(own: &Path) -> Self {
        let files = [own.to_owned(), own.with_file_name(crate::PROGRAM)];
        Self {
            files: files.map(|file| (file.clone(), stamp(&file))),
            next_look: Instant::now(),
            is_other: false,
        }
    }

    /// Whether one is another than at the start, or gone, or there now. Looks once in a [`LOOK`].
    fn has_changed(&mut self) -> bool {
        if Instant::now() >= self.next_look {
            self.next_look = Instant::now() + LOOK;
            self.is_other = self.files.iter().any(|(file, before)| stamp(file) != *before);
        }
        self.is_other
    }
}

/// Whether a device's instance ID is that of a virtio-serial controller, in either of the forms QEMU
/// gives it: 1003 is the transitional device and 1043 the modern one.
pub fn is_serial_controller(id: &str) -> bool {
    [r"PCI\VEN_1AF4&DEV_1003&", r"PCI\VEN_1AF4&DEV_1043&"]
        .iter()
        .any(|form| id.get(..form.len()).is_some_and(|start| start.eq_ignore_ascii_case(form)))
}

/// First phase of orderly `agent-v2` shutdown: disables new Lens captures immediately (before any
/// potentially contended [`Served::leave`](crate::exec::Served::leave) call), performs the bounded
/// parting-word handover when requested, and raises `stop` so the serial listener exits.
pub(crate) fn stop_serial_serving(
    served: &crate::exec::Served,
    stop: &std::sync::atomic::AtomicBool,
    leave_first: bool,
    quiet_within: Duration,
    last_word: Duration,
) {
    crate::exec::lens::set_disabled(true);
    if leave_first {
        served.leave(quiet_within, last_word);
    }
    stop.store(true, std::sync::atomic::Ordering::SeqCst);
}

/// Releases the single-instance ownership guard (`Global\GuesthouseAgentV2`) only when every
/// Lens capture has finished draining (`drained == true`).
///
/// When draining timed out (`drained == false`), a detached capture thread may still be paused
/// inside ETW session setup or teardown (for example after passing the shutdown check and right
/// before `ControlTraceW(STOP)` by session name). Dropping the guard early would let a successor
/// agent acquire it and start new ETW sessions while that thread is still alive. Retaining the
/// guard handle via [`std::mem::forget`] keeps it open until process exit, where Windows
/// `ExitProcess` terminates all remaining threads first and only then atomically closes the
/// process's kernel handles.
pub(crate) fn release_instance_guard_if_drained<G>(guard: G, drained: bool) {
    if drained {
        drop(guard);
    } else {
        std::mem::forget(guard);
    }
}
