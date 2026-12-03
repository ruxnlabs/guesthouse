//! The guest's agent on the machine's own serial port, once the guest has opened it, and on QEMU's
//! network until then: a guest set up by an earlier version runs the new agent from its next boot, and
//! needs virtio-win's serial driver first, which `actions::serial_driver` puts in at a start.
//!
//! The port carries a line at a time each way, each with an ID the host picks at random:
//! - `hello ID`: the host asks whether the agent is there, and the agent says the same line back.
//!   The host puts an empty line before it, which ends anything an earlier host left half sent.
//! - `ask ID TOKEN SCRIPT`: the request, as the network carries it, with the script in Base64.
//! - `answer ID TEXT`: what the script said, in Base64. `refused ID` for a token that isn't the
//!   machine's, which the network answers by closing, and so the same as no answer.
//!
//! A line the agent had to cut short, as when its host went midway, ends with `!` before the next
//! line, and as that isn't Base64 an answer cut short is no answer.
//!
//! QEMU keeps what the host writes until the guest reads it, even when the agent that would have
//! read it has gone with a restart of Windows. So the agent runs a request only when it has said
//! hello to its ID since it opened the port, and one written before a restart is never run after
//! it. An answer the host gave up waiting for goes to nobody, or to a later conversation, which
//! tells it by its ID and drops it.
//!
//! QEMU takes one connection to the port at a time, and the agent runs one request at a time, so
//! whichever of the app's processes talks on it holds a lock in the run folder while it does. The
//! socket is in the run folder, which only this user can open, and the token only goes once the
//! process listening on it is known to be the machine's own QEMU, as on the network.

use crate::agent::{GuestAgent, MOST_ANSWER, TcpAgent};
use crate::guest_end::GuestEnd;
use crate::monitor::{Command, connect_at_once};
use crate::network::GUEST_AGENT_PORT;
use crate::random::random_hex;
use crate::text::{base64_decode, base64_encode};
use crate::vm_args::{AGENT_CHARDEV, AGENT_SOCKET};
use guesthouse_basics::capped_line::read_capped_line;
use rustix::fs::{FlockOperation, flock};
use serde_json::Value;
use std::fs::{File, OpenOptions};
use std::io::{self, BufReader, ErrorKind, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

/// Beside the port's socket: held by whichever of the app's processes is talking on the port.
const LOCK_FILE: &str = "agent.lock";
const LOOK_AGAIN: Duration = Duration::from_millis(10);
const ID_BYTES: usize = 8;
const HELLO: &str = "hello";
const ASK: &str = "ask";
const ANSWER: &str = "answer";
const REFUSED: &str = "refused";
/// The agent's longest line: the most of an answer the host takes, in Base64, after its words.
const LONGEST_LINE: usize = MOST_ANSWER.div_ceil(3) * 4 + 64;
const PRIVATE: u32 = 0o600;

/// The agent on its port where the guest has it open, and on QEMU's network where it hasn't.
pub struct PortAgent;

impl GuestAgent for PortAgent {
    fn ask(&self, end: &GuestEnd, token: &str, script: &str, seconds: u64) -> String {
        let Some(qemu) = port_open(end) else { return TcpAgent.ask(end, token, script, seconds) };
        let by = Instant::now() + Duration::from_secs(seconds);
        talk(end, qemu, token, script, by).unwrap_or_default()
    }
}

/// The pid of the slot's QEMU when it runs this machine and the guest's agent holds the port. A
/// QEMU started before the port was added has no such device, and says so the same way. The port is
/// the agent's alone, so only the way to the agent's own network port is taken there.
fn port_open(end: &GuestEnd) -> Option<u32> {
    if end.guest_port != GUEST_AGENT_PORT {
        return None;
    }
    let (pid, answer) = end.ask_qemu(&Command::bare("query-chardev")).ok()?;
    held_by_guest(&answer).then_some(pid)
}

/// Whether QEMU's list of character devices says the guest has the agent's port open.
fn held_by_guest(answer: &Value) -> bool {
    let devices = answer["return"].as_array().map(Vec::as_slice).unwrap_or_default();
    devices.iter().any(|device| device["label"] == AGENT_CHARDEV && device["frontend-open"] == true)
}

fn talk(end: &GuestEnd, qemu: u32, token: &str, script: &str, by: Instant) -> io::Result<String> {
    let _lock = take_lock(end.run_folder(), by)?;
    let stream = connect_at_once(&end.run_folder().join(AGENT_SOCKET))?;
    let listener = rustix::net::sockopt::socket_peercred(&stream)?.pid;
    if listener.as_raw_nonzero().get().unsigned_abs() != qemu {
        return Err(io::Error::new(ErrorKind::ConnectionRefused, "the port is not the machine's QEMU's"));
    }
    let id = random_hex::<ID_BYTES>();
    let mut writer = Patient { stream: &stream, by };
    let mut reader = BufReader::new(Patient { stream: &stream, by });
    // A host that went midway can leave half a line the agent hasn't yet seen it go with, as its
    // read only ends with nothing once a later look finds nobody there. The newline ends that line
    // here, so this hello isn't read as the rest of it, and the agent passes over an empty one.
    writeln!(writer, "\n{HELLO} {id}")?;
    if next_for(&mut reader, &id)?.0 != HELLO {
        return Err(io::Error::new(ErrorKind::InvalidData, "the agent did not say hello"));
    }
    writeln!(writer, "{ASK} {id} {token} {}", base64_encode(script.as_bytes()))?;
    let (word, text) = next_for(&mut reader, &id)?;
    match word.as_str() {
        ANSWER => {}
        REFUSED => return Ok(String::new()),
        _ => return Err(io::Error::new(ErrorKind::InvalidData, "the agent's line has no answer")),
    }
    let mut answer = base64_decode(&text).unwrap_or_default();
    answer.truncate(MOST_ANSWER);
    Ok(String::from_utf8_lossy(&answer).into_owned())
}

/// The next line for this conversation, as its word and what follows the ID. Lines for an earlier
/// conversation are dropped.
fn next_for(reader: &mut impl io::BufRead, id: &str) -> io::Result<(String, String)> {
    loop {
        let Some(line) = read_capped_line(reader, LONGEST_LINE)? else {
            return Err(io::Error::new(ErrorKind::UnexpectedEof, "the port closed"));
        };
        let mut words = line.trim_end_matches('\r').splitn(3, ' ');
        let (word, said_id, rest) = (words.next(), words.next(), words.next().unwrap_or_default());
        if let (Some(word), Some(said_id)) = (word, said_id)
            && said_id == id
        {
            return Ok((word.to_owned(), rest.to_owned()));
        }
    }
}

/// The port's lock, once no other process of the app holds it, or a timeout once `by` has passed.
fn take_lock(folder: &Path, by: Instant) -> io::Result<File> {
    let file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(PRIVATE)
        .open(folder.join(LOCK_FILE))?;
    loop {
        match flock(&file, FlockOperation::NonBlockingLockExclusive) {
            Ok(()) => return Ok(file),
            Err(error) if error == rustix::io::Errno::WOULDBLOCK => {}
            Err(error) => return Err(error.into()),
        }
        if Instant::now() >= by {
            return Err(io::Error::new(ErrorKind::TimedOut, "another process is talking on the port"));
        }
        thread::sleep(LOOK_AGAIN);
    }
}

/// The socket, with each read and write given what is left of the time, so an answer that keeps
/// trickling ends as one that stops does.
struct Patient<'a> {
    stream: &'a UnixStream,
    by: Instant,
}

impl Patient<'_> {
    fn left(&self) -> io::Result<Option<Duration>> {
        let left = self.by.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(io::Error::new(ErrorKind::TimedOut, "the agent took too long"));
        }
        Ok(Some(left))
    }
}

impl Read for Patient<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.stream.set_read_timeout(self.left()?)?;
        (&mut &*self.stream).read(buffer)
    }
}

impl Write for Patient<'_> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.stream.set_write_timeout(self.left()?)?;
        (&mut &*self.stream).write(data)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests;
