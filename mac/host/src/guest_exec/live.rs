// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Writes a command's output on while it runs, without ever holding up the client for good.

use std::io::{self, ErrorKind, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const ASK_AGAIN: Duration = Duration::from_millis(5);

pub type LiveWriter = Box<dyn Write + Send>;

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
        Ok(Self { pieces, written, thread, cancel, left_behind: false })
    }

    pub fn write(
        &mut self,
        is_stderr: bool,
        bytes: Vec<u8>,
        until: Option<Instant>,
        look: Duration,
    ) -> Result<(), NotWritten> {
        let gone = || NotWritten::Failed(ErrorKind::BrokenPipe.into());
        self.pieces.send(Piece { is_stderr, bytes, until }).map_err(|_| gone())?;
        loop {
            match self.written.recv_timeout(look) {
                Ok(said) => return said,
                Err(RecvTimeoutError::Disconnected) => return Err(gone()),
                Err(RecvTimeoutError::Timeout) => {
                    if let Some(stopped) = stopped(&self.cancel, until) {
                        self.left_behind = true;
                        return Err(stopped);
                    }
                }
            }
        }
    }

    pub fn close(self) {
        drop(self.pieces);
        if !self.left_behind {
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
