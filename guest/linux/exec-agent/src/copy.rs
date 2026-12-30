//! The agent's side of one copy: it starts the process that opens the file, passes the bytes on both
//! ways, and only answers once that process is gone.
//!
//! The agent runs as root and the file is the user's business, so the agent never opens it. The copy's
//! process ([`copy_worker`]) runs as the guest's user from its first instruction on, in a cgroup of its
//! own like a command, and all it has of the agent is a socket.
//!
//! - Nothing piles up here, however big the file is. Of one that is read, the next piece is only taken
//!   from the socket once the last is on its way to the host. Of one that is written, no more is here than
//!   the host has credit for, and it gets new credit once a piece is written.
//! - A copy into the guest that has to end is told so by the end of its socket, as its process then
//!   removes the unfinished file. If it doesn't in time, it is killed.
//! - Such a copy's process gives the agent a descriptor of the file's folder, and only makes a file there
//!   once the agent has it. The agent does nothing with it but keep it and pass it on.
//! - Whenever such a copy didn't put its file in its place, another process of the same user makes sure
//!   that the unfinished one is gone, once the kernel says that the copy's own process is. It gets that
//!   descriptor and not the path, which can lead to another folder by then. Without one there is no file.
//! - There is no RESULT as long as either of them may still run. If one can't be ended, the connection is
//!   over without a RESULT, and the stream keeps its place.

use crate::account::Account;
use crate::cgroup::Group;
use crate::child::{Child, State};
use crate::copy_worker::{self, STREAM};
use crate::exec::Runner;
use crate::link::{Control, Input, Ticket};
use crate::sys::{self, For};
use guesthouse_guest_exec::{
    CpResultPayload, CreditPayload, CreditReturn, ExecError, FrameDecoder, FrameType, MAX_PAYLOAD_LEN,
    OpenKind, ResultPayload, encode_frame, encode_open,
};
use std::fmt::Write as _;
use std::fs::File;
use std::io::{self, ErrorKind, Read, Write};
use std::net::Shutdown;
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// How long a copy into the guest has to clean up by itself. The host waits 3 seconds after its CANCEL.
const GOODBYE_FOR: Duration = Duration::from_millis(1500);
/// How long another process has to do it instead.
const CLEAR_FOR: Duration = Duration::from_secs(1);

const CANCELLED: &str = "the copy was cancelled";
const NO_WORD: &str = "the copy's process ended without a word";
const LEFT_BEHIND: &str = "its unfinished file, whose name starts with .gh-cp-, may still be there";

/// Sees one copy through, on a thread of its own.
pub fn serve(runner: &Runner, group: Result<Group, String>, ticket: Ticket, open: &OpenKind) {
    let mut copy = match group.and_then(|group| Copy::start(runner, &ticket, group, open)) {
        Ok(copy) => copy,
        Err(why) => return ticket.finish(&ResultPayload::Cp(failure(ExecError::StartFailed, why))),
    };
    let result = match copy.see_through() {
        Ok(result) => result,
        Err(Stuck) => {
            ticket.abandon_stuck();
            copy.end_for_good();
            // Nobody hears this one. It only gives the place back.
            failure(ExecError::ConnectionLost, NO_WORD)
        }
    };
    // Its cgroup goes with it, before the RESULT.
    drop(copy);
    ticket.finish(&ResultPayload::Cp(result));
}

fn failure(error: ExecError, why: impl Into<String>) -> CpResultPayload {
    CpResultPayload { error: Some(error), message: Some(why.into()), ..Default::default() }
}

/// A name that nobody can have made a file or a link by before.
fn temporary_name() -> io::Result<String> {
    let mut random = [0; 16];
    File::open("/dev/urandom")?.read_exact(&mut random)?;
    let mut name = ".gh-cp-".to_owned();
    for byte in random {
        let _ = write!(name, "{byte:02x}");
    }
    Ok(name + ".tmp")
}

/// The words that start this program as a copy's process. In a test this program is the test, and the
/// words name the one that plays it.
fn words(what: &str) -> Vec<&str> {
    #[cfg(test)]
    let first = ["--exact", "copy::tests::plays_a_worker"];
    #[cfg(not(test))]
    let first: [&str; 0] = [];
    first.into_iter().chain([copy_worker::WORD, what]).collect()
}

/// A copy's process, and this end of its socket.
struct Worker {
    child: Child,
    control: Arc<Control>,
    socket: UnixStream,
    decoder: FrameDecoder,
    /// Of the file that it is to write, once it has it open.
    folder: Option<OwnedFd>,
}

/// What a read of the socket came to.
enum Heard {
    Something,
    Nothing,
    /// The process is gone, or doesn't keep to the rules, so nothing it says counts any more.
    End,
}

impl Worker {
    fn start(
        what: &str,
        temporary: &str,
        account: &Account,
        group: &Group,
        control: Arc<Control>,
    ) -> Result<Self, String> {
        let failed = |error: io::Error| format!("the copy can't be started: {error}");
        let (socket, end) = UnixStream::pair().map_err(failed)?;
        socket.set_nonblocking(true).map_err(failed)?;
        let secret = (copy_worker::TEMPORARY, temporary);
        let child = Child::start_own(&words(what), secret, account, group, control.clone(), end.into())?;
        Ok(Self { child, control, socket, decoder: FrameDecoder::at_frame_start(), folder: None })
    }

    /// Reads once, and hands on each frame that is whole. `take` says whether it has a place here.
    fn read(&mut self, piece: &mut [u8], mut take: impl FnMut(FrameType, &[u8]) -> bool) -> Heard {
        let mut left = match sys::receive(self.socket.as_fd(), piece) {
            Ok((0, _)) => return Heard::End,
            Ok((read, None)) => &piece[..read],
            // There is one folder, and it isn't opened for anything.
            Ok((read, Some(folder))) if self.folder.is_none() && sys::is_only_a_place(folder.as_fd()) => {
                self.folder = Some(folder);
                &piece[..read]
            }
            Ok((_, Some(_))) => return Heard::End,
            Err(error) if error.kind() == ErrorKind::Interrupted => return Heard::Something,
            Err(error) if error.kind() == ErrorKind::WouldBlock => return Heard::Nothing,
            Err(_) => return Heard::End,
        };
        loop {
            match self.decoder.next_frame(&mut left) {
                Ok(None) => return Heard::Something,
                Ok(Some(frame)) if take(frame.kind, &frame.payload) => {}
                Ok(Some(_)) | Err(_) => return Heard::End,
            }
        }
    }
}

fn read_result(payload: &[u8]) -> Option<CpResultPayload> {
    match ResultPayload::decode(payload) {
        Ok(ResultPayload::Cp(result)) => Some(result),
        _ => None,
    }
}

/// Why the passing on is over.
enum End {
    /// The copy's process said how it went, and all of the file that it sent is on its way.
    Said(CpResultPayload),
    Stopped(ExecError),
    /// It is gone without a word, or its time is up.
    Gone,
}

/// Some of the copy's processes can't be ended, so nobody can say what becomes of the file.
struct Stuck;

struct Copy<'a> {
    ticket: &'a Ticket,
    /// Dropped with the rest at the end, which is always before the RESULT.
    group: Group,
    account: Account,
    /// The copy's process, and after it the one that cleans up.
    worker: Worker,
    /// The unfinished file's name. A copy out of the guest has none.
    temporary: Option<String>,
    /// And its folder, for another process, if this one doesn't clean up. As long as it isn't here, there is
    /// no file either.
    folder: Option<OwnedFd>,
    /// What of the frames for the process is still to be written.
    outbox: Vec<u8>,
    written: usize,
    /// What of the file is still to be sent to the host.
    inbox: Vec<u8>,
    sent: usize,
    back: CreditReturn,
    said: Option<CpResultPayload>,
    piece: Vec<u8>,
}

impl<'a> Copy<'a> {
    fn start(runner: &Runner, ticket: &'a Ticket, group: Group, open: &OpenKind) -> Result<Self, String> {
        let account = runner.account(false)?;
        let name = temporary_name().map_err(|error| format!("the copy can't be started: {error}"))?;
        let temporary = matches!(open, OpenKind::CpPut(_)).then_some(name);
        let open = encode_open(open).map_err(|error| error.to_string())?;
        let open = encode_frame(FrameType::Open, STREAM, &open).map_err(|error| error.to_string())?;
        let name = temporary.as_deref().unwrap_or_default();
        let worker = Worker::start(copy_worker::COPY, name, &account, &group, ticket.control().clone())?;
        Ok(Self {
            ticket,
            group,
            account,
            worker,
            outbox: open,
            temporary,
            folder: None,
            written: 0,
            inbox: Vec::new(),
            sent: 0,
            back: CreditReturn::with_window(ticket.window()),
            said: None,
            piece: vec![0; MAX_PAYLOAD_LEN],
        })
    }

    /// How the copy ended, once nothing of it runs any more and its unfinished file is looked after.
    fn see_through(&mut self) -> Result<CpResultPayload, Stuck> {
        let mut end = self.pass_on(None);
        let mut stopped = None;
        if let End::Stopped(error) = end {
            stopped = Some(error);
            if self.temporary.is_some() {
                let _ = self.worker.socket.shutdown(Shutdown::Write);
                end = self.pass_on(Some(Instant::now() + GOODBYE_FOR));
            } else {
                // It has nothing to clean up, and is killed below.
                let _ = self.worker.socket.shutdown(Shutdown::Both);
            }
        }
        self.settle(end, stopped)
    }

    fn settle(&mut self, end: End, stopped: Option<ExecError>) -> Result<CpResultPayload, Stuck> {
        self.end_all()?;
        let has_run = self.worker.child.first_process().is_some();
        let mut result = match (end, stopped) {
            // If it was cancelled only once the file was in its place, the file is there all the same.
            (End::Said(result), stopped) if stopped.is_none() || result.error.is_none() => result,
            (_, Some(error)) => failure(error, CANCELLED),
            (_, None) => match self.worker.child.state() {
                State::Failed(error, why) if !has_run => failure(error, why),
                _ => failure(ExecError::ConnectionLost, NO_WORD),
            },
        };
        if result.error.is_some()
            && !self.clear()?
            && let Some(message) = &mut result.message
        {
            message.push_str(", and ");
            message.push_str(LEFT_BEHIND);
        }
        Ok(result)
    }

    /// Kills what is left of the copy's processes. It only goes well once the kernel says that none is.
    fn end_all(&self) -> Result<(), Stuck> {
        let starting = || self.worker.child.is_alive();
        let is_over = self.group.end_all(starting) || self.group.end_all_for_good(starting);
        if is_over { Ok(()) } else { Err(Stuck) }
    }

    /// The same for as long as it takes, and the cleaning up after it, for a copy nobody hears of any more.
    fn end_for_good(&mut self) {
        while self.end_all().is_err() {}
        if self.clear().is_err() {
            while self.end_all().is_err() {}
        }
    }

    /// Passes everything on until the copy is over or has to be. With `until` it is over already, and only
    /// the process's last word is waited for.
    fn pass_on(&mut self, until: Option<Instant>) -> End {
        let control = self.ticket.control().clone();
        loop {
            // Before the look at what changed, so a change right after it ends the wait below.
            control.wake.clear();
            if until.is_none() {
                if let Some(stop) = control.stopped() {
                    return End::Stopped(stop.error());
                }
                self.send();
                self.write(&control);
            } else if until.is_some_and(|until| Instant::now() >= until) {
                return End::Gone;
            }
            let is_all_sent = self.sent == self.inbox.len();
            if is_all_sent {
                if let Some(result) = self.said.take() {
                    return End::Said(result);
                }
                match self.read() {
                    Heard::Something => continue,
                    Heard::Nothing => {}
                    Heard::End => return End::Gone,
                }
            }
            let mut watched = vec![(control.wake.as_fd(), For::Reading)];
            let writes = until.is_none() && self.written < self.outbox.len();
            match (is_all_sent, writes) {
                (true, true) => watched.push((self.worker.socket.as_fd(), For::Either)),
                (true, false) => watched.push((self.worker.socket.as_fd(), For::Reading)),
                (false, true) => watched.push((self.worker.socket.as_fd(), For::Writing)),
                // Not even its end is of interest before the host has read on.
                (false, false) => {}
            }
            sys::wait_for(&watched, until);
        }
    }

    /// Sends as much of the file to the host as there is room for.
    fn send(&mut self) {
        while self.sent < self.inbox.len() {
            let left = &self.inbox[self.sent..];
            let room = self.ticket.room().min(left.len());
            if room == 0 {
                return;
            }
            self.ticket.send(FrameType::Data, &left[..room]);
            self.sent += room;
        }
    }

    /// Writes what came from the host to the process, as far as that takes it now.
    fn write(&mut self, control: &Control) {
        loop {
            if self.written == self.outbox.len() {
                if self.temporary.is_some() && self.folder.is_none() {
                    // What comes of the file waits until there can be one.
                    return;
                }
                let Input { bytes, is_whole } = control.take_input();
                self.outbox.clear();
                self.written = 0;
                for piece in bytes.chunks(MAX_PAYLOAD_LEN) {
                    self.outbox.extend(data(piece));
                }
                if is_whole {
                    self.outbox.extend(data(&[]));
                }
                if self.outbox.is_empty() {
                    return;
                }
            }
            match self.worker.socket.write(&self.outbox[self.written..]) {
                Ok(written) => self.written += written,
                Err(error) if error.kind() == ErrorKind::Interrupted => {}
                Err(error) if error.kind() == ErrorKind::WouldBlock => return,
                // It is gone, or will be. Its last word may still be there to read.
                Err(_) => self.written = self.outbox.len(),
            }
        }
    }

    fn read(&mut self) -> Heard {
        let Self { worker, piece, inbox, sent, back, said, ticket, temporary, folder, outbox, .. } = self;
        inbox.clear();
        *sent = 0;
        let (is_put, mut has_folder) = (temporary.is_some(), folder.is_some());
        let heard = worker.read(piece, |kind, payload| match kind {
            _ if said.is_some() => false,
            FrameType::Open if is_put && !has_folder && payload.is_empty() => {
                has_folder = true;
                true
            }
            FrameType::Data if !is_put && !payload.is_empty() => {
                inbox.extend_from_slice(payload);
                true
            }
            FrameType::Credit if is_put => {
                let Ok(CreditPayload(bytes)) = CreditPayload::decode(payload) else { return false };
                if let Some(bytes) = back.dealt_with(bytes as usize) {
                    ticket.grant(bytes);
                }
                true
            }
            FrameType::Result => {
                *said = read_result(payload);
                said.is_some()
            }
            _ => false,
        });
        if has_folder && folder.is_none() {
            *folder = worker.folder.take();
            if folder.is_none() {
                // It said that it gives one, and didn't.
                return Heard::End;
            }
            // Only now that it is here, as this is what the process waits for to make its file.
            outbox.extend(empty_open());
        }
        heard
    }

    /// Has another process of the same user remove the unfinished file, if there can be one, and says whether
    /// it is certain that there is none. The copy's own process has to be gone, and this one is when it comes
    /// back.
    fn clear(&mut self) -> Result<bool, Stuck> {
        let (Some(temporary), Some(folder)) = (&self.temporary, &self.folder) else { return Ok(true) };
        let Ok(control) = Control::new().map(Arc::new) else { return Ok(false) };
        let worker = Worker::start(copy_worker::CLEAR, temporary, &self.account, &self.group, control);
        let Ok(worker) = worker else { return Ok(false) };
        self.worker = worker;
        let worker = &mut self.worker;
        // An empty socket has room for so little.
        let asks = empty_open();
        let sent = sys::send_with(worker.socket.as_fd(), &asks, folder.as_fd());
        let is_asked = sent.is_ok_and(|sent| sent == asks.len());
        let (until, mut said, mut piece) = (Instant::now() + CLEAR_FOR, None, [0; 4096]);
        while is_asked && said.is_none() && Instant::now() < until {
            let heard = worker.read(&mut piece, |kind, payload| {
                said = read_result(payload).filter(|_| kind == FrameType::Result);
                said.is_some()
            });
            match heard {
                Heard::Something => {}
                Heard::Nothing => {
                    worker.control.wake.clear();
                    sys::wait(&[worker.control.wake.as_fd(), worker.socket.as_fd()], Some(until));
                }
                Heard::End => break,
            }
        }
        self.end_all().map(|()| said.is_some_and(|said: CpResultPayload| said.error.is_none()))
    }
}

/// What goes with a folder, and what is said once one is here.
fn empty_open() -> Vec<u8> {
    encode_frame(FrameType::Open, STREAM, &[]).expect("it has nothing in it")
}

fn data(piece: &[u8]) -> Vec<u8> {
    encode_frame(FrameType::Data, STREAM, piece).expect("it is no more than a frame's")
}

#[cfg(test)]
#[path = "copy_tests.rs"]
mod tests;
