//! Running a command in the signed-in user's desktop session for the host, which `guesthouse-vm exec`
//! asks for, and copying a file or a folder in or out for `guesthouse-vm cp`.
//!
//! The host asks on the agent's port, where [`door`](crate::agent) turns the connection into one of
//! frames, wire format v1 of `guesthouse-guest-exec`. Its broker asks on a serial port, in version 2. This
//! end is the one that serves streams, by the same rules as the Linux agent. Each command goes through two
//! processes:
//!
//! ```text
//! host == TCP or serial == agent (SYSTEM, session 0) == private pipe == exec-worker (the user) == pipes == program
//! ```
//!
//! The worker is there because the ends of a program's pipes and the program have to be in one session,
//! and because what belongs to the user, as the search for a program, is done with the user's rights.
//!
//! A copy goes the same way, but its worker opens the file itself, so it is the user's rights that count
//! and never SYSTEM's.
//!
//! - [`link`] and [`control`] are what a connection's threads share, and [`mod@self`] is its two loops, on
//!   whatever is a [`Transport`]. [`wire`] is the two versions of the protocol.
//! - [`listen`] serves one host after another on the serial port, which is [`serial`].
//! - [`run`] is the agent's side of one command, with [`token`], who it runs as, and [`pipe`], the
//!   private pipe.
//! - [`worker`] is the other side, with [`flow`], what it passes on and when, and [`child`], the program.
//! - [`command`] works out what to start, and [`frames`] reads the private pipe.
//! - [`copy_run`] is the agent's side of one copy, [`copy`] what its worker makes of the path and of what
//!   the agent says, and [`place`] how that opens the file without following a link. [`handover`] gives the
//!   agent the file's folder, and [`settle`] is the copy's end, and that nothing is left of it there.
//! - [`dir_copy`] is what is more to a copy of a whole folder, whose files come one after another in a `tar`
//!   stream, with [`listing`], what is in a folder, and [`place_dir`], how Windows opens and changes that.
//! - [`job`] holds a command's processes together, and ends them, and [`start`] starts a worker in one.
//! - [`lens`] watches a command that the host wants to know more of than its output. What it has to open for
//!   that, it has a worker of its own do.
//!
//! What an OPEN holds can be a secret, so none of it is ever in a log or on the worker's command line.

use control::lock;
use guesthouse_guest_exec::{DEFAULT_MAX_STREAMS, MAX_PAYLOAD_LEN, OpenKind};
use link::{Link, Ticket};
use std::io::{self, ErrorKind, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use wire::{Decoder, Protocol};

#[cfg(windows)]
mod child;
mod command;
mod control;
mod copy;
#[cfg(windows)]
mod copy_run;
mod dir_copy;
mod flow;
mod frames;
#[cfg(windows)]
mod handover;
#[cfg(windows)]
mod job;
#[cfg_attr(not(windows), allow(dead_code))]
pub mod lens;
mod link;
#[cfg_attr(not(windows), allow(dead_code))]
mod listen;
#[cfg(all(test, unix))]
mod listen_broker_tests;
mod listing;
#[cfg(windows)]
mod pipe;
#[cfg(windows)]
mod place;
#[cfg(windows)]
mod place_dir;
#[cfg(windows)]
mod run;
#[cfg(windows)]
mod serial;
mod settle;
#[cfg(windows)]
mod start;
#[cfg(test)]
pub(crate) mod test_host;
#[cfg(test)]
mod test_host_v2;
#[cfg(test)]
mod tests;
#[cfg(windows)]
mod token;
#[cfg(test)]
mod v2_tests;
mod wire;
#[cfg(windows)]
pub mod worker;

#[cfg_attr(not(windows), allow(unused_imports))]
pub use listen::Served;
#[cfg(windows)]
pub use serial::spawn_serial_listener;

/// What carries the bytes of a connection. One thread reads it while another writes.
trait Transport: Send + Sync + 'static {
    /// Nothing is the end of what the host says. An [unexpected end](ErrorKind::UnexpectedEof) is that the
    /// host is gone and another may come in its place.
    fn read(&self, piece: &mut [u8]) -> io::Result<usize>;

    /// How much of it went out.
    fn write(&self, bytes: &[u8]) -> io::Result<usize>;

    /// Ends the calls of both threads, now and from now on.
    fn shutdown(&self);
}

impl Transport for TcpStream {
    fn read(&self, piece: &mut [u8]) -> io::Result<usize> {
        Read::read(&mut &*self, piece)
    }

    fn write(&self, bytes: &[u8]) -> io::Result<usize> {
        Write::write(&mut &*self, bytes)
    }

    fn shutdown(&self) {
        let _ = TcpStream::shutdown(self, Shutdown::Both);
    }
}

/// Serves the host on a connection it asked to have frames on, until that is over. No command of the
/// connection runs any more then, unless Windows couldn't end one. While the agent `leaves`, nothing new is begun.
pub fn serve_stream(stream: TcpStream, leaves: impl Fn() -> bool + Send + Sync + 'static) {
    let run = move |ticket: Ticket, open| if leaves() { ticket.refuse() } else { run_command(ticket, open) };
    // What ended it is for nobody: the host has its own side of it, and the agent has no log.
    let _ = serve(stream, Protocol::V1, DEFAULT_MAX_STREAMS, run);
}

#[cfg(windows)]
fn run_command(ticket: Ticket, open: OpenKind) {
    run::serve(ticket, open);
}

#[cfg(not(windows))]
fn run_command(ticket: Ticket, _open: OpenKind) {
    use guesthouse_guest_exec::ExecError;
    let result = ticket.failed(ExecError::StartFailed, "this runs in a Windows guest");
    ticket.finish(&result);
}

/// Ends the connection when its thread is over, even by a panic, so no command goes on without a host.
/// The first reason for an end counts, so after one that was given this changes nothing.
struct EndWithThread(Arc<Link>);

impl Drop for EndWithThread {
    fn drop(&mut self) {
        self.0.end(Err(io::Error::other("a thread of the agent failed")));
    }
}

/// Serves until the host closes its end or the connection fails, and closes it. `run` is called on a
/// thread of its own for each command and copy, and ends the ticket it is given.
///
/// The closing ends the calls of the two threads here, so neither is waited for.
fn serve(
    stream: impl Transport,
    protocol: Protocol,
    max_streams: u32,
    run: impl Fn(Ticket, OpenKind) + Send + Sync + 'static,
) -> io::Result<()> {
    let (stream, link) = (Arc::new(stream), Link::new(protocol, max_streams));
    let served = start_threads(&stream, Vec::new(), &link, Arc::new(run));
    if served.is_ok() {
        link.wait_for_end();
    }
    let ended = link.wind_up();
    stream.shutdown();
    if !link.wait_for_rest() {
        return Err(io::Error::other("a command's processes can't be ended"));
    }
    served.map(drop).and(ended)
}

/// Starts the thread that writes and the one that reads, for a connection of which `begun` was read already.
fn start_threads<T, F>(
    stream: &Arc<T>,
    begun: Vec<u8>,
    link: &Arc<Link>,
    run: Arc<F>,
) -> io::Result<[JoinHandle<()>; 2]>
where
    T: Transport,
    F: Fn(Ticket, OpenKind) + Send + Sync + 'static,
{
    let (reading, writing) = (EndWithThread(link.clone()), EndWithThread(link.clone()));
    let (input, output) = (stream.clone(), stream.clone());
    let writer = thread::Builder::new().name("exec writer".to_owned()).spawn(move || {
        let link = &writing.0;
        if let Err(error) = write_frames(link, &*output) {
            link.end(Err(error));
        }
    })?;
    let reader = thread::Builder::new().name("exec reader".to_owned()).spawn(move || {
        let link = &reading.0;
        let read = read_frames(link, &begun, &*input, &run);
        if read.as_ref().is_err_and(|error| error.kind() == ErrorKind::UnexpectedEof) {
            // A frame that is being written would go to the next host, once that is there.
            input.shutdown();
        }
        link.end(read);
    })?;
    Ok([writer, reader])
}

fn write_frames(link: &Link, output: &impl Transport) -> io::Result<()> {
    while let Some(frame) = link.next_to_write() {
        let mut left = &frame[..];
        while !left.is_empty() {
            match output.write(left) {
                Ok(0) => return Err(ErrorKind::WriteZero.into()),
                Ok(written) => left = &left[written..],
                Err(error) if error.kind() == ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            }
        }
    }
    Ok(())
}

/// Returns without an error once the host closed its end.
fn read_frames<F>(link: &Arc<Link>, begun: &[u8], input: &impl Transport, run: &Arc<F>) -> io::Result<()>
where
    F: Fn(Ticket, OpenKind) + Send + Sync + 'static,
{
    let (mut decoder, mut piece) = (link.protocol().decoder(), vec![0; MAX_PAYLOAD_LEN]);
    take_frames(link, &mut decoder, begun, run)?;
    loop {
        match input.read(&mut piece) {
            Ok(0) => return Ok(()),
            Ok(read) => take_frames(link, &mut decoder, &piece[..read], run)?,
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
}

/// An error means that nothing further can be read.
fn take_frames<F>(link: &Arc<Link>, decoder: &mut Decoder, mut left: &[u8], run: &Arc<F>) -> io::Result<()>
where
    F: Fn(Ticket, OpenKind) + Send + Sync + 'static,
{
    loop {
        let broken = match decoder.next_frame(&mut left) {
            Ok(None) => return Ok(()),
            Err(error) => error.to_string(),
            Ok(Some(frame)) => match link.receive(frame) {
                Ok(None) => continue,
                Ok(Some((ticket, open))) => {
                    start(run.clone(), ticket, open);
                    continue;
                }
                Err(error) => error.to_string(),
            },
        };
        if !link.protocol().can_start_over() {
            return Err(io::Error::new(ErrorKind::InvalidData, broken));
        }
        link.start_over();
        decoder.find_hello();
    }
}

fn start<F>(run: Arc<F>, ticket: Ticket, open: OpenKind)
where
    F: Fn(Ticket, OpenKind) + Send + Sync + 'static,
{
    let thread = thread::Builder::new().name(format!("exec {}", ticket.stream_id()));
    // Without a thread the ticket is dropped here, which answers the host.
    let _ = thread.spawn(move || run(ticket, open));
}

/// What one thread hands to another, once.
struct Handed<T>(Mutex<Option<T>>);

impl<T> Handed<T> {
    fn new() -> Self {
        Self(Mutex::new(None))
    }

    /// The first one counts.
    fn give(&self, what: T) {
        lock(&self.0).get_or_insert(what);
    }

    fn take(&self) -> Option<T> {
        lock(&self.0).take()
    }
}
