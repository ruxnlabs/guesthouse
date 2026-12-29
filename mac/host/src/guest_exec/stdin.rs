// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Binary `stdin` streaming source for `guesthouse-vm exec --stdin` and `mcp-agent`.

use guesthouse_guest_exec::MAX_PAYLOAD_LEN;
use std::fmt;
use std::io::{self, ErrorKind, Read};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, TryRecvError, sync_channel};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

/// Bounded number of 64 KiB stdin chunks buffered between the host reader thread and protocol loop.
pub(crate) const STDIN_CHANNEL_CHUNKS: usize = 4;
/// Maximum bytes read per stdin chunk (matches one v2 wire `DATA` frame payload).
pub(crate) const STDIN_CHUNK_LEN: usize = MAX_PAYLOAD_LEN;

/// Optional standard input stream for one guest command execution.
#[derive(Default)]
pub enum StdinSource {
    /// No standard input (`stdin: false` on wire; immediate EOF in guest).
    #[default]
    None,
    /// Fixed in-memory standard input bytes (`stdin: true` on wire; empty slice still sends 0-byte EOF).
    Bytes(Vec<u8>),
    /// Arbitrary blocking reader (e.g., duplicated host stdin fd) streamed concurrently.
    Reader(Box<dyn Read + Send>),
}

impl StdinSource {
    pub fn is_enabled(&self) -> bool {
        !matches!(self, Self::None)
    }
}

impl fmt::Debug for StdinSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::None => f.write_str("StdinSource::None"),
            Self::Bytes(bytes) => write!(f, "StdinSource::Bytes(<{} bytes>)", bytes.len()),
            Self::Reader(_) => f.write_str("StdinSource::Reader(<reader>)"),
        }
    }
}

/// Non-blocking / bounded poll outcome from [`AsyncStdinReader`].
pub(crate) enum StdinPoll {
    Data(Vec<u8>),
    Eof,
    Err(io::Error),
    Pending,
}

impl fmt::Debug for StdinPoll {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Data(bytes) => write!(f, "StdinPoll::Data(<{} bytes>)", bytes.len()),
            Self::Eof => f.write_str("StdinPoll::Eof"),
            Self::Err(err) => f.debug_tuple("StdinPoll::Err").field(err).finish(),
            Self::Pending => f.write_str("StdinPoll::Pending"),
        }
    }
}

enum StdinChunk {
    Data(Vec<u8>),
    Eof,
    Err(io::Error),
}

enum ReaderState {
    Bytes {
        data: Vec<u8>,
        pos: usize,
        eof_sent: bool,
    },
    Channel {
        rx: Option<Receiver<StdinChunk>>,
        stop: Arc<AtomicBool>,
        read_error: Arc<Mutex<Option<String>>>,
        handle: Option<JoinHandle<()>>,
        finished: bool,
    },
}

/// Bounded stdin reader that never lets a blocking host pipe stall the v2 exec protocol loop.
pub(crate) struct AsyncStdinReader {
    state: ReaderState,
}

impl fmt::Debug for AsyncStdinReader {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.state {
            ReaderState::Bytes { data, pos, eof_sent } => f
                .debug_struct("AsyncStdinReader::Bytes")
                .field("remaining", &data.len().saturating_sub(*pos))
                .field("eof_sent", eof_sent)
                .finish(),
            ReaderState::Channel { rx, finished, .. } => f
                .debug_struct("AsyncStdinReader::Channel")
                .field("open", &rx.is_some())
                .field("finished", finished)
                .finish(),
        }
    }
}

impl AsyncStdinReader {
    /// Starts reading from `source`. Returns `Ok(None)` for [`StdinSource::None`].
    pub(crate) fn start(source: StdinSource) -> io::Result<Option<Self>> {
        match source {
            StdinSource::None => Ok(None),
            StdinSource::Bytes(data) => {
                Ok(Some(Self { state: ReaderState::Bytes { data, pos: 0, eof_sent: false } }))
            }
            StdinSource::Reader(reader) => {
                let (tx, rx) = sync_channel::<StdinChunk>(STDIN_CHANNEL_CHUNKS);
                let stop = Arc::new(AtomicBool::new(false));
                let read_error = Arc::new(Mutex::new(None));
                let worker_stop = stop.clone();
                let worker_err = read_error.clone();
                let handle = thread::Builder::new()
                    .name("exec-stdin-read".into())
                    .spawn(move || reader_worker_loop(reader, tx, worker_stop, worker_err))?;
                Ok(Some(Self {
                    state: ReaderState::Channel {
                        rx: Some(rx),
                        stop,
                        read_error,
                        handle: Some(handle),
                        finished: false,
                    },
                }))
            }
        }
    }

    /// Polls the next stdin chunk, waiting at most `wait` for a background reader.
    pub(crate) fn poll_chunk(&mut self, wait: Duration) -> StdinPoll {
        match &mut self.state {
            ReaderState::Bytes { data, pos, eof_sent } => {
                if *pos < data.len() {
                    let chunk = if *pos == 0 && data.len() <= STDIN_CHUNK_LEN {
                        std::mem::take(data)
                    } else {
                        let end = (*pos + STDIN_CHUNK_LEN).min(data.len());
                        let chunk = data[*pos..end].to_vec();
                        *pos = end;
                        chunk
                    };
                    return StdinPoll::Data(chunk);
                }
                if !*eof_sent {
                    *eof_sent = true;
                    data.clear();
                    *pos = 0;
                }
                StdinPoll::Eof
            }
            ReaderState::Channel { rx, finished, .. } => {
                if *finished {
                    return StdinPoll::Eof;
                }
                let Some(receiver) = rx.as_ref() else {
                    return StdinPoll::Pending;
                };
                let chunk = match receiver.try_recv() {
                    Ok(chunk) => chunk,
                    Err(TryRecvError::Empty) => {
                        if wait.is_zero() {
                            return StdinPoll::Pending;
                        }
                        match receiver.recv_timeout(wait) {
                            Ok(chunk) => chunk,
                            Err(RecvTimeoutError::Timeout) => return StdinPoll::Pending,
                            Err(RecvTimeoutError::Disconnected) => {
                                *finished = true;
                                return StdinPoll::Err(io::Error::other("stdin reader ended unexpectedly"));
                            }
                        }
                    }
                    Err(TryRecvError::Disconnected) => {
                        *finished = true;
                        return StdinPoll::Err(io::Error::other("stdin reader ended unexpectedly"));
                    }
                };
                match chunk {
                    StdinChunk::Data(bytes) => StdinPoll::Data(bytes),
                    StdinChunk::Eof => {
                        *finished = true;
                        StdinPoll::Eof
                    }
                    StdinChunk::Err(error) => {
                        *finished = true;
                        StdinPoll::Err(error)
                    }
                }
            }
        }
    }

    /// Returns any local reader error out-of-band even when the bounded chunk channel is full.
    pub(crate) fn take_error(&self) -> Option<String> {
        match &self.state {
            ReaderState::Bytes { .. } => None,
            ReaderState::Channel { read_error, .. } => {
                read_error.lock().unwrap_or_else(|e| e.into_inner()).take()
            }
        }
    }

    /// Stops reading and drops the channel receiver, detaching any blocked reader thread without hanging.
    pub(crate) fn abandon(&mut self) {
        match &mut self.state {
            ReaderState::Bytes { data, pos, eof_sent } => {
                data.clear();
                *pos = 0;
                *eof_sent = true;
            }
            ReaderState::Channel { rx, stop, handle, finished, .. } => {
                stop.store(true, Ordering::Release);
                rx.take();
                if let Some(join_handle) = handle.take()
                    && *finished
                {
                    let _ = join_handle.join();
                }
            }
        }
    }
}

impl Drop for AsyncStdinReader {
    fn drop(&mut self) {
        self.abandon();
    }
}

/// Outgoing stdin framing state owned by `v2_client` while streaming binary stdin to the broker.
pub(crate) struct StdinState {
    pub(crate) reader: AsyncStdinReader,
    pub(crate) pending: Vec<u8>,
    pub(crate) pending_pos: usize,
    pub(crate) out_buf: Vec<u8>,
    pub(crate) out_pos: usize,
    pub(crate) reader_eof: bool,
    pub(crate) eof_queued: bool,
    pub(crate) eof_sent: bool,
    pub(crate) write_closed: bool,
}

impl StdinState {
    pub(crate) fn new(reader: AsyncStdinReader) -> Self {
        Self {
            reader,
            pending: Vec::new(),
            pending_pos: 0,
            out_buf: Vec::new(),
            out_pos: 0,
            reader_eof: false,
            eof_queued: false,
            eof_sent: false,
            write_closed: false,
        }
    }

    pub(crate) fn take_error(&self) -> Option<String> {
        self.reader.take_error()
    }

    pub(crate) fn abandon(&mut self) -> bool {
        let mid_frame = self.out_pos > 0 && self.out_pos < self.out_buf.len();
        self.reader.abandon();
        self.pending.clear();
        self.pending_pos = 0;
        self.out_buf.clear();
        self.out_pos = 0;
        self.eof_queued = false;
        self.write_closed = true;
        mid_frame
    }
}

fn reader_worker_loop(
    mut reader: Box<dyn Read + Send>,
    tx: SyncSender<StdinChunk>,
    stop: Arc<AtomicBool>,
    read_error: Arc<Mutex<Option<String>>>,
) {
    let mut scratch = vec![0u8; STDIN_CHUNK_LEN];
    while !stop.load(Ordering::Acquire) {
        match read_chunk(&mut *reader, &mut scratch, &stop) {
            Ok(0) => {
                if !stop.load(Ordering::Acquire) {
                    let _ = tx.send(StdinChunk::Eof);
                }
                return;
            }
            Ok(len) => {
                if stop.load(Ordering::Acquire) {
                    return;
                }
                if tx.send(StdinChunk::Data(scratch[..len].to_vec())).is_err() {
                    return;
                }
            }
            Err(error) => {
                if !stop.load(Ordering::Acquire) {
                    let msg = error.to_string();
                    *read_error.lock().unwrap_or_else(|e| e.into_inner()) = Some(msg);
                    let _ = tx.send(StdinChunk::Err(error));
                }
                return;
            }
        }
    }
}

fn read_chunk(reader: &mut dyn Read, buf: &mut [u8], stop: &AtomicBool) -> io::Result<usize> {
    loop {
        if stop.load(Ordering::Acquire) {
            return Ok(0);
        }
        match reader.read(buf) {
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            Err(error) if error.kind() == ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(5));
            }
            other => return other,
        }
    }
}

#[cfg(test)]
#[path = "stdin_tests.rs"]
mod tests;
