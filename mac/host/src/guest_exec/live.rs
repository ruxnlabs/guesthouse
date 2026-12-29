// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Writes a command's output on while it runs, without ever holding up the client for good.

use guesthouse_guest_exec::BoundedStream;
use std::io::{self, ErrorKind, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, TryRecvError, channel};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const ASK_AGAIN: Duration = Duration::from_millis(5);

pub type LiveWriter = Box<dyn Write + Send>;

pub(crate) enum Sink {
    Live(LiveOutput),
    Kept { stdout: BoundedStream, stderr: BoundedStream },
}

impl Sink {
    pub(crate) fn live(stdout: LiveWriter, stderr: LiveWriter, cancel: Arc<AtomicBool>) -> io::Result<Self> {
        Ok(Self::Live(LiveOutput::start(stdout, stderr, cancel)?))
    }

    pub(crate) fn kept(limit: usize) -> Self {
        Self::Kept { stdout: BoundedStream::new(limit), stderr: BoundedStream::new(limit) }
    }

    pub(crate) fn write(
        &mut self,
        is_stderr: bool,
        bytes: Vec<u8>,
        until: Option<Instant>,
        look: Duration,
    ) -> Result<(), NotWritten> {
        match self {
            Self::Live(output) => output.write(is_stderr, bytes, until, look),
            Self::Kept { stdout, stderr } => {
                (if is_stderr { stderr } else { stdout }).push(&bytes);
                Ok(())
            }
        }
    }

    pub(crate) fn start_write(
        &mut self,
        is_stderr: bool,
        bytes: Vec<u8>,
        until: Option<Instant>,
    ) -> Result<(), NotWritten> {
        match self {
            Self::Live(output) => output.start_write(is_stderr, bytes, until),
            Self::Kept { stdout, stderr } => {
                (if is_stderr { stderr } else { stdout }).push(&bytes);
                Ok(())
            }
        }
    }

    pub(crate) fn is_writing(&self) -> bool {
        match self {
            Self::Live(output) => output.is_writing(),
            Self::Kept { .. } => false,
        }
    }

    pub(crate) fn poll_written(&mut self) -> Option<Result<(), NotWritten>> {
        match self {
            Self::Live(output) => output.poll_written(),
            Self::Kept { .. } => None,
        }
    }

    pub(crate) fn flush_pending(&mut self, until: Option<Instant>, look: Duration) -> Result<(), NotWritten> {
        match self {
            Self::Live(output) => output.flush_pending(until, look),
            Self::Kept { .. } => Ok(()),
        }
    }
}

#[derive(Debug)]
pub enum NotWritten {
    Cancelled,
    TimeUp,
    Failed(io::Error),
}

struct Piece {
    is_stderr: bool,
    bytes: Vec<u8>,
    until: Option<Instant>,
}

pub struct LiveOutput {
    pieces: Sender<Piece>,
    written: Receiver<Result<(), NotWritten>>,
    thread: JoinHandle<()>,
    cancel: Arc<AtomicBool>,
    in_flight: bool,
    in_flight_until: Option<Instant>,
    left_behind: bool,
}

impl LiveOutput {
    pub fn start(
        mut stdout: LiveWriter,
        mut stderr: LiveWriter,
        cancel: Arc<AtomicBool>,
    ) -> io::Result<Self> {
        let (pieces, to_write) = channel::<Piece>();
        let (said, written) = channel();
        let thread = {
            let cancel = cancel.clone();
            thread::Builder::new().name("exec-output".into()).spawn(move || {
                for Piece { is_stderr, bytes, until } in to_write {
                    let writer = if is_stderr { &mut stderr } else { &mut stdout };
                    if said.send(write_piece(&mut **writer, &bytes, &cancel, until)).is_err() {
                        return;
                    }
                }
            })?
        };
        Ok(Self {
            pieces,
            written,
            thread,
            cancel,
            in_flight: false,
            in_flight_until: None,
            left_behind: false,
        })
    }

    /// Starts writing one piece without waiting for the writer thread, so callers streaming stdin
    /// can keep pumping input while stdout/stderr writes are backpressured. At most one piece is
    /// in flight at a time.
    pub fn start_write(
        &mut self,
        is_stderr: bool,
        bytes: Vec<u8>,
        until: Option<Instant>,
    ) -> Result<(), NotWritten> {
        debug_assert!(!self.in_flight, "at most one live output piece may be in flight");
        let gone = || NotWritten::Failed(ErrorKind::BrokenPipe.into());
        self.pieces.send(Piece { is_stderr, bytes, until }).map_err(|_| gone())?;
        self.in_flight = true;
        self.in_flight_until = until;
        Ok(())
    }

    pub fn is_writing(&self) -> bool {
        self.in_flight
    }

    pub fn poll_written(&mut self) -> Option<Result<(), NotWritten>> {
        if !self.in_flight {
            return None;
        }
        match self.written.try_recv() {
            Ok(said) => {
                self.in_flight = false;
                self.in_flight_until = None;
                Some(said)
            }
            Err(TryRecvError::Disconnected) => {
                self.in_flight = false;
                self.in_flight_until = None;
                Some(Err(NotWritten::Failed(ErrorKind::BrokenPipe.into())))
            }
            Err(TryRecvError::Empty) => {
                if let Some(stopped) = stopped(&self.cancel, self.in_flight_until) {
                    self.in_flight = false;
                    self.in_flight_until = None;
                    self.left_behind = true;
                    return Some(Err(stopped));
                }
                None
            }
        }
    }

    pub fn flush_pending(&mut self, until: Option<Instant>, look: Duration) -> Result<(), NotWritten> {
        let gone = || NotWritten::Failed(ErrorKind::BrokenPipe.into());
        while self.in_flight {
            match self.written.recv_timeout(look) {
                Ok(said) => {
                    self.in_flight = false;
                    self.in_flight_until = None;
                    return said;
                }
                Err(RecvTimeoutError::Disconnected) => {
                    self.in_flight = false;
                    self.in_flight_until = None;
                    return Err(gone());
                }
                Err(RecvTimeoutError::Timeout) => {
                    if let Some(stopped) = stopped(&self.cancel, until) {
                        self.in_flight = false;
                        self.in_flight_until = None;
                        self.left_behind = true;
                        return Err(stopped);
                    }
                }
            }
        }
        Ok(())
    }

    pub fn write(
        &mut self,
        is_stderr: bool,
        bytes: Vec<u8>,
        until: Option<Instant>,
        look: Duration,
    ) -> Result<(), NotWritten> {
        self.flush_pending(until, look)?;
        self.start_write(is_stderr, bytes, until)?;
        self.flush_pending(until, look)
    }

    /// Lets go of both writers without hanging if an in-flight write is still blocked on exit.
    pub fn close(self) {
        drop(self.pieces);
        if !self.left_behind && !self.in_flight {
            let _ = self.thread.join();
        }
    }
}

fn stopped(cancel: &AtomicBool, until: Option<Instant>) -> Option<NotWritten> {
    if cancel.load(Ordering::Relaxed) {
        return Some(NotWritten::Cancelled);
    }
    until.is_some_and(|until| Instant::now() >= until).then_some(NotWritten::TimeUp)
}

fn write_piece(
    writer: &mut dyn Write,
    bytes: &[u8],
    cancel: &AtomicBool,
    until: Option<Instant>,
) -> Result<(), NotWritten> {
    let mut left = bytes;
    while !left.is_empty() {
        match writer.write(left) {
            Ok(0) => return Err(NotWritten::Failed(ErrorKind::WriteZero.into())),
            Ok(written) => left = &left[written..],
            Err(error) => wait_to_try_again(error)?,
        }
        if !left.is_empty()
            && let Some(stopped) = stopped(cancel, until)
        {
            return Err(stopped);
        }
    }
    while let Err(error) = writer.flush() {
        wait_to_try_again(error)?;
        if let Some(stopped) = stopped(cancel, until) {
            return Err(stopped);
        }
    }
    Ok(())
}

fn wait_to_try_again(error: io::Error) -> Result<(), NotWritten> {
    match error.kind() {
        ErrorKind::Interrupted => Ok(()),
        ErrorKind::WouldBlock => {
            thread::sleep(ASK_AGAIN);
            Ok(())
        }
        _ => Err(NotWritten::Failed(error)),
    }
}
