//! Reads the host's frames and writes the agent's, over anything that takes and gives bytes.
//!
//! One thread reads, one writes, and each command and copy has one of its own. The one that reads only
//! waits for commands when their session is over, and then for their end.

use crate::link::{Link, Ticket};
use crate::sys::Asked;
use crate::wire::{Decoder, Protocol};
use guesthouse_guest_exec::{MAX_PAYLOAD_LEN, OpenKind};
use std::io::{self, ErrorKind, Read, Write};
use std::os::fd::AsFd;
use std::sync::Arc;
use std::thread::{self, JoinHandle};

/// Ends the connection when its thread is over, even by a panic, so no command goes on without a host.
/// The first reason for an end counts, so after one that was given this changes nothing.
struct EndWithThread(Arc<Link>);

impl Drop for EndWithThread {
    fn drop(&mut self) {
        self.0.end(Err(io::Error::other("a thread of the agent failed")));
    }
}

/// Serves the host until its end is closed or fails, and returns once no command runs any more. If the
/// processes of one can't be ended, it closes the connection by itself, goes on trying for a while, and
/// returns an error, at the latest when it gives up on that.
///
/// `run` is called on a thread of its own for each command and copy, and ends the ticket it is given. If the
/// connection fails in one direction only, the thread of the other one can be left behind in a call that
/// doesn't come back, so the program should end after this.
pub fn serve(
    input: impl Read + AsFd + Send + 'static,
    output: impl Write + AsFd + Send + 'static,
    protocol: Protocol,
    max_streams: u32,
    run: impl Fn(Ticket, OpenKind) + Send + Sync + 'static,
) -> io::Result<()> {
    let link = Link::new(protocol, max_streams)?;
    start_threads(&link, Vec::new(), input, output, None, Arc::new(run))?;
    link.wait_for_end();
    link.close()
}

/// How the serving on a connection came to its end.
pub struct Served {
    pub why: io::Result<()>,
    /// The host started a session.
    pub was_connected: bool,
    /// No command or copy is left, so the host can be served anew.
    pub is_idle: bool,
    pub link: Arc<Link>,
}

/// The same for a connection that another can follow in this program, and of which `begun` was read already.
/// Nobody reads or writes on it any more when this comes back, unless something is left of a command. For
/// that, neither a read nor a write may wait. It is over too when the agent is `asked` to stop, or to give way
/// and nothing runs.
pub fn serve_until<F>(
    begun: Vec<u8>,
    input: impl Read + AsFd + Send + 'static,
    output: impl Write + AsFd + Send + 'static,
    protocol: Protocol,
    max_streams: u32,
    asked: &Asked,
    run: &Arc<F>,
) -> io::Result<Served>
where
    F: Fn(Ticket, OpenKind) + Send + Sync + 'static,
{
    let link = Link::new(protocol, max_streams)?;
    let threads = start_threads(&link, begun, input, output, Some(asked.clone()), run.clone());
    // One that wasn't started ended the connection.
    link.wait_for_end();
    let why = link.close();
    let served = Served { why, was_connected: link.was_connected(), is_idle: link.is_idle(), link };
    if served.is_idle {
        for thread in threads? {
            // One that failed said so to the link.
            let _ = thread.join();
        }
    }
    Ok(served)
}

fn start_threads<F>(
    link: &Arc<Link>,
    begun: Vec<u8>,
    input: impl Read + AsFd + Send + 'static,
    output: impl Write + AsFd + Send + 'static,
    asked: Option<Asked>,
    run: Arc<F>,
) -> io::Result<[JoinHandle<()>; 2]>
where
    F: Fn(Ticket, OpenKind) + Send + Sync + 'static,
{
    let (reading, writing) = (EndWithThread(link.clone()), EndWithThread(link.clone()));
    let reader = thread::Builder::new().name("host reader".to_owned());
    let writer = thread::Builder::new().name("host writer".to_owned());
    let writer = writer.spawn(move || {
        let link = &writing.0;
        if let Err(error) = write_frames(link, output) {
            link.end(Err(error));
        }
    })?;
    let reader = reader.spawn(move || {
        let link = &reading.0;
        link.end(read_frames(link, &begun, input, asked.as_ref(), &run));
    })?;
    Ok([reader, writer])
}

fn write_frames(link: &Link, mut output: impl Write + AsFd) -> io::Result<()> {
    while let Some(frame) = link.next_to_write() {
        let mut left = &frame[..];
        while !left.is_empty() {
            match output.write(left) {
                Ok(0) => return Err(ErrorKind::WriteZero.into()),
                Ok(written) => left = &left[written..],
                Err(error) if error.kind() == ErrorKind::Interrupted => {}
                Err(error) if error.kind() == ErrorKind::WouldBlock => {
                    if !link.wait_for_output(output.as_fd())? {
                        return Ok(());
                    }
                }
                Err(error) => return Err(error),
            }
        }
        output.flush()?;
    }
    Ok(())
}

/// Returns without an error once the host closed its end, or this end is closing.
fn read_frames<F>(
    link: &Arc<Link>,
    begun: &[u8],
    mut input: impl Read + AsFd,
    asked: Option<&Asked>,
    run: &Arc<F>,
) -> io::Result<()>
where
    F: Fn(Ticket, OpenKind) + Send + Sync + 'static,
{
    let (mut decoder, mut piece) = (link.protocol().decoder(), vec![0; MAX_PAYLOAD_LEN]);
    take_frames(link, &mut decoder, begun, run)?;
    while link.wait_for_input(input.as_fd(), asked) {
        match input.read(&mut piece) {
            Ok(0) => return Ok(()),
            Ok(read) => take_frames(link, &mut decoder, &piece[..read], run)?,
            Err(error) if matches!(error.kind(), ErrorKind::Interrupted | ErrorKind::WouldBlock) => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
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
        crate::log(format_args!("the session with the host is over: {broken}"));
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
    if let Err(error) = thread.spawn(move || run(ticket, open)) {
        crate::log(format_args!("a command got no thread: {error}"));
    }
}

#[cfg(test)]
#[path = "serve_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "serve_v2_tests.rs"]
mod v2_tests;
