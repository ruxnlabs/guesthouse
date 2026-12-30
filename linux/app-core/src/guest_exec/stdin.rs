//! Streaming standard input for `exec` over `agent.sock` v2.
//!
//! Live host streams (pipes, sockets, terminals, regular files) are read on a dedicated background
//! thread with a fixed 4 × 64 KiB buffer pool (`O(1)` memory) so a blocked host reader never stalls
//! guest `STDOUT`/`STDERR`, timeouts, or `Ctrl+C`. Reading starts lazily only after `OPEN` has been
//! accepted by the broker, and a bounded 1 MiB replay prefix lets retryable pre-start failures
//! (such as `--wait` on `no_desktop_session` or an agent handover) replay without dropping input.

use guesthouse_guest_exec::MAX_PAYLOAD_LEN;
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::fs::{OFlags, fcntl_getfl, fcntl_setfl};
use rustix::io::Errno;
use std::fmt;
use std::fs::File;
use std::io::{self, ErrorKind, PipeWriter, Read};
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::fs::FileTypeExt;
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, TryRecvError, sync_channel};
use std::sync::{Arc, Mutex, MutexGuard, TryLockError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// Number of reusable 64 KiB read buffers (`4 * 64 KiB = 256 KiB` total).
const BUFFER_POOL_COUNT: usize = 4;
/// Maximum prefix retained to replay stdin across retryable pre-start failures (`--wait` /
/// `no_desktop_session` / agent handover). Exceeds the 256 KiB initial wire window plus broker and
/// Unix socket buffers; once a stream passes this size, the prefix is freed immediately so large
/// transfers stay `O(1)` in memory.
pub(crate) const REPLAY_LIMIT: usize = 1024 * 1024;
/// Brief grace to join a generic `Read` thread that cannot be woken by `poll`.
const JOIN_GRACE: Duration = Duration::from_millis(10);
/// Bounded grace to join an interruptible `Fd` reader thread (wakes immediately via `stop_rx`,
/// while still never hanging forever if an uninterruptible kernel/FUSE read is stuck).
const FD_JOIN_GRACE: Duration = Duration::from_millis(100);
/// Brief pause on `stop_rx` when a tty/pipe reports `POLLIN` but non-blocking `read()` returns
/// `EAGAIN` (for example `VMIN > 1` or a competing reader).
const EAGAIN_RETRY_PAUSE: Duration = Duration::from_millis(2);

/// Brief pause on `stop_rx` when waiting to acquire [`NONBLOCK_READ_LOCK`].
const LOCK_RETRY_PAUSE: Duration = Duration::from_millis(1);

/// Serializes temporary `O_NONBLOCK` toggles around non-blocking `read()` syscalls on pipes,
/// sockets, and terminals so two in-process readers sharing the same open file description never
/// restore blocking mode while the other is inside `read()`. Regular files and block devices
/// bypass this lock because Linux ignores `O_NONBLOCK` on them.
static NONBLOCK_READ_LOCK: Mutex<()> = Mutex::new(());

fn stop_requested(stop_rx: &impl AsFd) -> bool {
    let mut fds = [PollFd::new(stop_rx, PollFlags::IN)];
    let zero = Timespec { tv_sec: 0, tv_nsec: 0 };
    loop {
        match poll(&mut fds, Some(&zero)) {
            Ok(n) => return n > 0 && !fds[0].revents().is_empty(),
            Err(Errno::INTR) => continue,
            Err(_) => return false,
        }
    }
}

fn wait_on_stop(stop_rx: &impl AsFd, pause: Duration) -> bool {
    let mut fds = [PollFd::new(stop_rx, PollFlags::IN)];
    let ts = Timespec {
        tv_sec: pause.as_secs().try_into().unwrap_or(0),
        tv_nsec: i64::from(pause.subsec_nanos()),
    };
    matches!(poll(&mut fds, Some(&ts)), Ok(n) if n > 0 && !fds[0].revents().is_empty())
}

/// Temporarily sets `O_NONBLOCK` around a single `read()` syscall and restores the original status
/// flags on drop so shared terminals/pipes are never left non-blocking.
struct NonBlockingReadGuard<'a, F: AsFd> {
    _lock: MutexGuard<'static, ()>,
    fd: &'a F,
    previous: OFlags,
}

enum GuardOutcome<'a, F: AsFd> {
    Entered(NonBlockingReadGuard<'a, F>),
    Stopped,
    Err(io::Error),
}

impl<'a, F: AsFd> NonBlockingReadGuard<'a, F> {
    fn enter_interruptible(fd: &'a F, stop_rx: &impl AsFd) -> GuardOutcome<'a, F> {
        let lock = loop {
            if stop_requested(stop_rx) {
                return GuardOutcome::Stopped;
            }
            match NONBLOCK_READ_LOCK.try_lock() {
                Ok(guard) => break guard,
                Err(TryLockError::Poisoned(poisoned)) => break poisoned.into_inner(),
                Err(TryLockError::WouldBlock) => {
                    if wait_on_stop(stop_rx, LOCK_RETRY_PAUSE) {
                        return GuardOutcome::Stopped;
                    }
                }
            }
        };
        if stop_requested(stop_rx) {
            return GuardOutcome::Stopped;
        }
        let previous = match fcntl_getfl(fd) {
            Ok(flags) => flags,
            Err(errno) => return GuardOutcome::Err(io::Error::from(errno)),
        };
        if !previous.contains(OFlags::NONBLOCK)
            && let Err(errno) = fcntl_setfl(fd, previous | OFlags::NONBLOCK)
        {
            return GuardOutcome::Err(io::Error::from(errno));
        }
        GuardOutcome::Entered(Self { _lock: lock, fd, previous })
    }
}

impl<F: AsFd> Drop for NonBlockingReadGuard<'_, F> {
    fn drop(&mut self) {
        if !self.previous.contains(OFlags::NONBLOCK) {
            let _ = fcntl_setfl(self.fd, self.previous);
        }
    }
}

/// Input supplied to [`super::run_exec_with_stdin`].
pub enum StdinSource {
    /// Default: no stdin is sent (`stdin: false`, guest receives immediate EOF).
    None,
    /// Fixed in-memory bytes (used by `mcp-agent` and tests); always rewindable with no threads.
    Bytes(Arc<[u8]>),
    /// OS file descriptor (used by `guesthouse-vm exec --stdin`); polled with an internal wakeup
    /// pipe so dropping [`StdinPump`] stops and joins the reader thread deterministically without
    /// leaking the descriptor or consuming further bytes.
    Fd(OwnedFd),
    /// Generic live byte stream (used by library callers and tests).
    Stream(Box<dyn Read + Send>),
}

/// Result of polling [`StdinPump::poll_chunk`].
pub(crate) enum StdinPoll {
    Data(Vec<u8>),
    Eof,
    Pending,
    Err(io::Error),
}

impl fmt::Debug for StdinPoll {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Data(bytes) => f.debug_tuple("Data").field(&format_args!("{} bytes", bytes.len())).finish(),
            Self::Eof => f.write_str("Eof"),
            Self::Pending => f.write_str("Pending"),
            Self::Err(error) => f.debug_tuple("Err").field(error).finish(),
        }
    }
}

enum WorkerMsg {
    Data(Vec<u8>, usize),
    Eof,
    Err(io::Error),
}

enum LiveSource {
    Fd(OwnedFd),
    Stream(Box<dyn Read + Send>),
}

struct StreamWorker {
    data_rx: Option<Receiver<WorkerMsg>>,
    recycle_tx: Option<SyncSender<Vec<u8>>>,
    /// Closing this write end wakes a `poll`-based `Fd` reader immediately on shutdown.
    stop_tx: Option<PipeWriter>,
    /// Terminal read error published out-of-band (preserving `ErrorKind` and message) so callers
    /// notice it even while outgoing `DATA` is backpressured and `data_rx` is not being drained.
    error: Arc<Mutex<Option<(ErrorKind, String)>>>,
    interruptible: bool,
    done: bool,
    thread: Option<JoinHandle<()>>,
}

impl StreamWorker {
    fn spawn(source: LiveSource) -> io::Result<Self> {
        let (data_tx, data_rx) = sync_channel::<WorkerMsg>(BUFFER_POOL_COUNT);
        let (recycle_tx, recycle_rx) = sync_channel::<Vec<u8>>(BUFFER_POOL_COUNT);
        for _ in 0..BUFFER_POOL_COUNT {
            let _ = recycle_tx.send(vec![0u8; MAX_PAYLOAD_LEN]);
        }
        let error = Arc::new(Mutex::new(None));
        let worker_error = error.clone();
        match source {
            LiveSource::Fd(fd) => {
                let (stop_rx, stop_tx) = io::pipe()?;
                let thread = thread::Builder::new().name("exec-stdin".into()).spawn(move || {
                    let file = File::from(fd);
                    // Regular files and block devices ignore O_NONBLOCK on Linux and must never
                    // hold `NONBLOCK_READ_LOCK` (e.g. if a FUSE/NFS read stalls in the kernel).
                    let use_nonblock = file.metadata().is_ok_and(|meta| {
                        let ty = meta.file_type();
                        !ty.is_file() && !ty.is_block_device()
                    });
                    loop {
                        let Ok(mut buf) = recycle_rx.recv() else { return };
                        let read = loop {
                            let mut fds =
                                [PollFd::new(&file, PollFlags::IN), PollFd::new(&stop_rx, PollFlags::IN)];
                            match poll(&mut fds, None) {
                                Ok(_) => {
                                    if !fds[1].revents().is_empty() {
                                        return;
                                    }
                                    if fds[0].revents().is_empty() {
                                        continue;
                                    }
                                }
                                Err(Errno::INTR) => continue,
                                Err(errno) => break Err(io::Error::from(errno)),
                            }
                            let attempt = if use_nonblock {
                                match NonBlockingReadGuard::enter_interruptible(&file, &stop_rx) {
                                    GuardOutcome::Entered(_guard) => {
                                        rustix::io::read(&file, &mut buf).map_err(io::Error::from)
                                    }
                                    GuardOutcome::Stopped => return,
                                    GuardOutcome::Err(err) => Err(err),
                                }
                            } else {
                                if stop_requested(&stop_rx) {
                                    return;
                                }
                                rustix::io::read(&file, &mut buf).map_err(io::Error::from)
                            };
                            match attempt {
                                Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                                Err(err) if use_nonblock && err.kind() == ErrorKind::WouldBlock => {
                                    // Competing reader drained the pipe or tty has VMIN > 1: wait
                                    // briefly on `stop_rx` so shutdown stays immediate without spinning.
                                    if wait_on_stop(&stop_rx, EAGAIN_RETRY_PAUSE) {
                                        return;
                                    }
                                }
                                other => break other,
                            }
                        };
                        match read {
                            Ok(0) => {
                                let _ = data_tx.send(WorkerMsg::Eof);
                                return;
                            }
                            Ok(n) => {
                                if data_tx.send(WorkerMsg::Data(buf, n)).is_err() {
                                    return;
                                }
                            }
                            Err(err) => {
                                *worker_error.lock().unwrap_or_else(|e| e.into_inner()) =
                                    Some((err.kind(), err.to_string()));
                                let _ = data_tx.try_send(WorkerMsg::Err(err));
                                return;
                            }
                        }
                    }
                })?;
                Ok(Self {
                    data_rx: Some(data_rx),
                    recycle_tx: Some(recycle_tx),
                    stop_tx: Some(stop_tx),
                    error,
                    interruptible: true,
                    done: false,
                    thread: Some(thread),
                })
            }
            LiveSource::Stream(mut reader) => {
                let thread = thread::Builder::new().name("exec-stdin".into()).spawn(move || {
                    loop {
                        let Ok(mut buf) = recycle_rx.recv() else { return };
                        let read = loop {
                            match reader.read(&mut buf) {
                                Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                                other => break other,
                            }
                        };
                        match read {
                            Ok(0) => {
                                let _ = data_tx.send(WorkerMsg::Eof);
                                return;
                            }
                            Ok(n) => {
                                if data_tx.send(WorkerMsg::Data(buf, n)).is_err() {
                                    return;
                                }
                            }
                            Err(err) => {
                                *worker_error.lock().unwrap_or_else(|e| e.into_inner()) =
                                    Some((err.kind(), err.to_string()));
                                let _ = data_tx.try_send(WorkerMsg::Err(err));
                                return;
                            }
                        }
                    }
                })?;
                Ok(Self {
                    data_rx: Some(data_rx),
                    recycle_tx: Some(recycle_tx),
                    stop_tx: None,
                    error,
                    interruptible: false,
                    done: false,
                    thread: Some(thread),
                })
            }
        }
    }

    fn take_error(&mut self) -> Option<io::Error> {
        let (kind, msg) = self.error.lock().unwrap_or_else(|e| e.into_inner()).take()?;
        self.done = true;
        Some(io::Error::new(kind, msg))
    }

    fn shutdown(&mut self) {
        self.stop_tx = None;
        self.data_rx = None;
        self.recycle_tx = None;
        let Some(handle) = self.thread.take() else { return };
        // Always bound the join (even when `done` is already set) so a worker stuck closing a slow
        // descriptor or inside an uninterruptible kernel/FUSE read can never hang shutdown.
        let grace = if self.interruptible { FD_JOIN_GRACE } else { JOIN_GRACE };
        let deadline = Instant::now() + grace;
        while !handle.is_finished() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(1));
        }
        if handle.is_finished() {
            let _ = handle.join();
        }
    }
}

impl Drop for StreamWorker {
    fn drop(&mut self) {
        self.shutdown();
    }
}

enum PumpInner {
    None,
    Bytes {
        bytes: Arc<[u8]>,
        cursor: usize,
    },
    Stream {
        source: Option<LiveSource>,
        worker: Option<StreamWorker>,
        replay: Vec<u8>,
        replay_pos: usize,
        replay_eof: bool,
        replay_valid: bool,
        handed_out: bool,
        replay_limit: usize,
    },
}

/// Pulls bounded chunks from a [`StdinSource`] across one or more connection attempts.
pub(crate) struct StdinPump {
    inner: PumpInner,
}

impl StdinPump {
    pub(crate) fn new(source: StdinSource) -> Self {
        Self::with_replay_limit(source, REPLAY_LIMIT)
    }

    pub(crate) fn with_replay_limit(source: StdinSource, replay_limit: usize) -> Self {
        let inner = match source {
            StdinSource::None => PumpInner::None,
            StdinSource::Bytes(bytes) => PumpInner::Bytes { bytes, cursor: 0 },
            StdinSource::Fd(fd) => PumpInner::Stream {
                source: Some(LiveSource::Fd(fd)),
                worker: None,
                replay: Vec::new(),
                replay_pos: 0,
                replay_eof: false,
                replay_valid: true,
                handed_out: false,
                replay_limit,
            },
            StdinSource::Stream(reader) => PumpInner::Stream {
                source: Some(LiveSource::Stream(reader)),
                worker: None,
                replay: Vec::new(),
                replay_pos: 0,
                replay_eof: false,
                replay_valid: true,
                handed_out: false,
                replay_limit,
            },
        };
        Self { inner }
    }

    pub(crate) fn is_enabled(&self) -> bool {
        !matches!(self.inner, PumpInner::None)
    }

    /// Out-of-band check for a terminal local stdin read error so backpressured callers abort
    /// promptly without waiting for `data_rx` to drain.
    pub(crate) fn take_error(&mut self) -> Option<io::Error> {
        let PumpInner::Stream { worker: Some(active), replay_valid, .. } = &mut self.inner else {
            return None;
        };
        let err = active.take_error();
        if err.is_some() {
            *replay_valid = false;
        }
        err
    }

    /// Whether input can still be replayed from byte 0 if a retryable pre-start failure occurs.
    pub(crate) fn can_rewind(&self) -> bool {
        match &self.inner {
            PumpInner::None | PumpInner::Bytes { .. } => true,
            PumpInner::Stream { handed_out, replay_valid, .. } => !*handed_out || *replay_valid,
        }
    }

    /// Rewinds to the start of input for a retryable pre-start failure. Returns `false` if a
    /// non-seekable stream has already passed the replay limit and cannot be replayed without
    /// silently dropping bytes.
    pub(crate) fn rewind_for_retry(&mut self) -> bool {
        match &mut self.inner {
            PumpInner::None => true,
            PumpInner::Bytes { cursor, .. } => {
                *cursor = 0;
                true
            }
            PumpInner::Stream { handed_out, replay_valid, replay_pos, .. } => {
                if !*handed_out {
                    true
                } else if *replay_valid {
                    *replay_pos = 0;
                    true
                } else {
                    false
                }
            }
        }
    }

    /// Returns the next chunk of at most `MAX_PAYLOAD_LEN` bytes, waiting up to `wait` for a live
    /// reader. Lazily spawns the background reader thread on the first live read.
    pub(crate) fn poll_chunk(&mut self, wait: Duration) -> StdinPoll {
        match &mut self.inner {
            PumpInner::None => StdinPoll::Eof,
            PumpInner::Bytes { bytes, cursor } => {
                if *cursor >= bytes.len() {
                    return StdinPoll::Eof;
                }
                let end = (*cursor + MAX_PAYLOAD_LEN).min(bytes.len());
                let chunk = bytes[*cursor..end].to_vec();
                *cursor = end;
                StdinPoll::Data(chunk)
            }
            PumpInner::Stream {
                source,
                worker,
                replay,
                replay_pos,
                replay_eof,
                replay_valid,
                handed_out,
                replay_limit,
            } => {
                if *replay_valid && *replay_pos < replay.len() {
                    let end = (*replay_pos + MAX_PAYLOAD_LEN).min(replay.len());
                    let chunk = replay[*replay_pos..end].to_vec();
                    *replay_pos = end;
                    *handed_out = true;
                    return StdinPoll::Data(chunk);
                }
                if *replay_valid && *replay_eof {
                    *handed_out = true;
                    return StdinPoll::Eof;
                }
                if worker.is_none() {
                    let Some(reader) = source.take() else {
                        return StdinPoll::Eof;
                    };
                    match StreamWorker::spawn(reader) {
                        Ok(spawned) => *worker = Some(spawned),
                        Err(error) => {
                            *replay_valid = false;
                            return StdinPoll::Err(error);
                        }
                    }
                }
                let Some(active) = worker.as_mut() else {
                    return StdinPoll::Eof;
                };
                if let Some(err) = active.take_error() {
                    *replay_valid = false;
                    return StdinPoll::Err(err);
                }
                if active.done {
                    return StdinPoll::Eof;
                }
                let Some(rx) = active.data_rx.as_ref() else {
                    return StdinPoll::Eof;
                };
                let received = if wait.is_zero() {
                    match rx.try_recv() {
                        Ok(msg) => Ok(msg),
                        Err(TryRecvError::Empty) => Err(RecvTimeoutError::Timeout),
                        Err(TryRecvError::Disconnected) => Err(RecvTimeoutError::Disconnected),
                    }
                } else {
                    rx.recv_timeout(wait)
                };
                match received {
                    Ok(WorkerMsg::Data(buf, n)) => {
                        let chunk = buf[..n].to_vec();
                        if let Some(recycle) = active.recycle_tx.as_ref() {
                            let _ = recycle.send(buf);
                        }
                        if *replay_valid {
                            if replay.len().saturating_add(n) <= *replay_limit {
                                replay.extend_from_slice(&chunk);
                                *replay_pos = replay.len();
                            } else {
                                replay.clear();
                                replay.shrink_to_fit();
                                *replay_pos = 0;
                                *replay_valid = false;
                            }
                        }
                        *handed_out = true;
                        StdinPoll::Data(chunk)
                    }
                    Ok(WorkerMsg::Eof) => {
                        active.done = true;
                        if *replay_valid {
                            *replay_eof = true;
                        }
                        *handed_out = true;
                        StdinPoll::Eof
                    }
                    Ok(WorkerMsg::Err(error)) => {
                        active.done = true;
                        *replay_valid = false;
                        StdinPoll::Err(error)
                    }
                    Err(RecvTimeoutError::Timeout) => StdinPoll::Pending,
                    Err(RecvTimeoutError::Disconnected) => {
                        active.done = true;
                        *replay_valid = false;
                        StdinPoll::Err(io::Error::other("standard input reader stopped unexpectedly"))
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Cursor, Write};
    use std::sync::atomic::{AtomicBool, Ordering};

    /// Checks that nobody can read what goes into `tx` any more. A child that another test starts has a copy
    /// of every descriptor until its program runs, so that is waited for. Only a reader that stays is found,
    /// not one that is late.
    #[track_caller]
    fn assert_no_reader_left(tx: &mut PipeWriter, why: &str) {
        let patience = Timespec { tv_sec: 10, tv_nsec: 0 };
        // A pipe says only that its last reader has gone when it is asked for nothing.
        let _ = poll(&mut [PollFd::new(&*tx, PollFlags::empty())], Some(&patience));
        let written = tx.write(b"x");
        assert!(
            matches!(&written, Err(error) if error.kind() == ErrorKind::BrokenPipe),
            "{why}: {written:?}"
        );
    }

    #[test]
    fn bytes_source_chunks_and_rewinds_without_spawning_threads() {
        let data: Vec<u8> = (0..(MAX_PAYLOAD_LEN * 2 + 13)).map(|i| (i % 251) as u8).collect();
        let mut pump = StdinPump::new(StdinSource::Bytes(Arc::from(data.clone())));
        assert!(pump.is_enabled());
        for _ in 0..2 {
            let mut got = Vec::new();
            loop {
                match pump.poll_chunk(Duration::from_millis(5)) {
                    StdinPoll::Data(chunk) => {
                        assert!(chunk.len() <= MAX_PAYLOAD_LEN);
                        got.extend_from_slice(&chunk);
                    }
                    StdinPoll::Eof => break,
                    other => panic!("unexpected {other:?}"),
                }
            }
            assert_eq!(got, data);
            assert!(pump.rewind_for_retry());
        }
    }

    #[test]
    fn stream_source_is_lazy_replays_within_limit_and_refuses_retry_past_limit() {
        struct CountingReader {
            inner: Cursor<Vec<u8>>,
            touched: Arc<AtomicBool>,
        }
        impl Read for CountingReader {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                self.touched.store(true, Ordering::SeqCst);
                self.inner.read(buf)
            }
        }

        let touched = Arc::new(AtomicBool::new(false));
        let payload = b"hello\x00world!".to_vec();
        let reader = CountingReader { inner: Cursor::new(payload.clone()), touched: touched.clone() };
        let mut pump = StdinPump::with_replay_limit(StdinSource::Stream(Box::new(reader)), 64);
        assert!(pump.rewind_for_retry());
        assert!(!touched.load(Ordering::SeqCst), "stream must not be read before first poll");

        let mut first = Vec::new();
        loop {
            match pump.poll_chunk(Duration::from_millis(50)) {
                StdinPoll::Data(chunk) => first.extend_from_slice(&chunk),
                StdinPoll::Eof => break,
                StdinPoll::Pending => continue,
                StdinPoll::Err(err) => panic!("{err}"),
            }
        }
        assert_eq!(first, payload);
        assert!(pump.rewind_for_retry());

        let mut second = Vec::new();
        loop {
            match pump.poll_chunk(Duration::from_millis(50)) {
                StdinPoll::Data(chunk) => second.extend_from_slice(&chunk),
                StdinPoll::Eof => break,
                StdinPoll::Pending => continue,
                StdinPoll::Err(err) => panic!("{err}"),
            }
        }
        assert_eq!(second, payload);

        // Once input exceeds replay_limit, rewind_for_retry refuses so input is never silently dropped.
        let big = vec![0xAB; 100];
        let mut pump = StdinPump::with_replay_limit(StdinSource::Stream(Box::new(Cursor::new(big))), 32);
        let mut got = 0;
        loop {
            match pump.poll_chunk(Duration::from_millis(50)) {
                StdinPoll::Data(chunk) => got += chunk.len(),
                StdinPoll::Eof => break,
                StdinPoll::Pending => continue,
                StdinPoll::Err(err) => panic!("{err}"),
            }
        }
        assert_eq!(got, 100);
        assert!(!pump.rewind_for_retry());
    }

    #[test]
    fn stream_source_surfaces_read_errors_and_does_not_hang_on_blocked_pipe_drop() {
        struct FailingReader;
        impl Read for FailingReader {
            fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
                Err(io::Error::new(ErrorKind::BrokenPipe, "boom"))
            }
        }
        let mut pump = StdinPump::new(StdinSource::Stream(Box::new(FailingReader)));
        let err = loop {
            match pump.poll_chunk(Duration::from_millis(50)) {
                StdinPoll::Pending => continue,
                StdinPoll::Err(err) => break err,
                other => panic!("expected error, got {other:?}"),
            }
        };
        assert_eq!(err.kind(), ErrorKind::BrokenPipe);

        // Dropping an `Fd` pump blocked on an open pipe wakes, joins, and closes the fd cleanly.
        let (rx, mut tx) = io::pipe().unwrap();
        let mut pump = StdinPump::new(StdinSource::Fd(rx.into()));
        assert!(matches!(pump.poll_chunk(Duration::from_millis(5)), StdinPoll::Pending));
        let start = Instant::now();
        drop(pump);
        assert!(start.elapsed() < Duration::from_millis(200), "fd drop hung on blocked pipe");
        // Write end now sees BrokenPipe, proving the reader thread ended and dropped its fd.
        assert_no_reader_left(&mut tx, "the reader thread kept its fd");

        // `StdinPoll::Data` Debug never leaks raw bytes.
        let shown = format!("{:?}", StdinPoll::Data(b"TOP_SECRET_BYTES".to_vec()));
        assert!(shown.contains("16 bytes"), "{shown}");
        assert!(!shown.contains("TOP_SECRET"), "{shown}");

        // Two `Fd` pumps sharing the same anonymous pipe (same open file description) never clear
        // each other's `O_NONBLOCK`, never hang on drop, and close both descriptors cleanly.
        let (rx_a, mut tx) = io::pipe().unwrap();
        let rx_b = rx_a.try_clone().unwrap();
        let rx_probe = rx_a.try_clone().unwrap();
        let mut pump_a = StdinPump::new(StdinSource::Fd(rx_a.into()));
        let mut pump_b = StdinPump::new(StdinSource::Fd(rx_b.into()));
        assert!(matches!(pump_a.poll_chunk(Duration::from_millis(5)), StdinPoll::Pending));
        assert!(matches!(pump_b.poll_chunk(Duration::from_millis(5)), StdinPoll::Pending));
        tx.write_all(b"r").unwrap();
        // Wait until one of the two pumps deterministically consumes the single byte while the
        // other races on the shared pipe and hits `WouldBlock`.
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut got_byte = false;
        while !got_byte && Instant::now() < deadline {
            if matches!(pump_a.poll_chunk(Duration::from_millis(2)), StdinPoll::Data(ref b) if b == b"r")
                || matches!(pump_b.poll_chunk(Duration::from_millis(2)), StdinPoll::Data(ref b) if b == b"r")
            {
                got_byte = true;
            }
        }
        assert!(got_byte, "neither competing Fd pump received the written byte");
        let start = Instant::now();
        drop(pump_a);
        drop(pump_b);
        assert!(start.elapsed() < Duration::from_millis(200), "competing Fd drops hung");
        assert!(!fcntl_getfl(&rx_probe).unwrap().contains(OFlags::NONBLOCK), "O_NONBLOCK leaked onto pipe");
        drop(rx_probe);
        // Both reader threads ended and closed their fds, so writing now gets BrokenPipe.
        assert_no_reader_left(&mut tx, "a competing reader thread kept its fd");
    }

    #[test]
    fn take_error_surfaces_read_failure_ahead_of_queued_chunks() {
        struct GatedChunkThenError {
            step: u8,
            allow_err: std::sync::mpsc::Receiver<()>,
        }
        impl Read for GatedChunkThenError {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                if self.step == 0 {
                    self.step = 1;
                    buf[..4].copy_from_slice(b"data");
                    Ok(4)
                } else {
                    self.allow_err.recv().unwrap();
                    Err(io::Error::new(ErrorKind::PermissionDenied, "boom-behind-queue"))
                }
            }
        }
        let (allow_err_tx, allow_err_rx) = std::sync::mpsc::channel();
        let mut pump = StdinPump::new(StdinSource::Stream(Box::new(GatedChunkThenError {
            step: 0,
            allow_err: allow_err_rx,
        })));
        // First chunk is delivered deterministically before the second read fails.
        let first = loop {
            match pump.poll_chunk(Duration::from_millis(50)) {
                StdinPoll::Pending => continue,
                StdinPoll::Data(bytes) => break bytes,
                other => panic!("expected Data, got {other:?}"),
            }
        };
        assert_eq!(first, b"data");
        allow_err_tx.send(()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        let err = loop {
            if let Some(err) = pump.take_error() {
                break err;
            }
            assert!(Instant::now() < deadline, "take_error did not surface out-of-band read error");
            thread::sleep(Duration::from_millis(5));
        };
        assert_eq!(err.kind(), ErrorKind::PermissionDenied);
        assert!(err.to_string().contains("boom-behind-queue"), "{err}");
    }

    #[test]
    fn regular_file_bypasses_nonblock_lock_and_pipe_lock_wait_is_interruptible() {
        let path = std::env::temp_dir().join(format!(
            "guesthouse-stdin-reg-{}-{}.bin",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        ));
        let payload = b"regular-file-payload\x00ok";
        std::fs::write(&path, payload).unwrap();
        let file = File::open(&path).unwrap();
        let _ = std::fs::remove_file(&path);

        // Hold the global non-blocking read lock across both checks.
        let held = NONBLOCK_READ_LOCK.lock().unwrap_or_else(|e| e.into_inner());

        // 1. A regular file must bypass `NONBLOCK_READ_LOCK` completely and read to EOF.
        let mut reg_pump = StdinPump::new(StdinSource::Fd(file.into()));
        let mut got = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(1);
        loop {
            assert!(Instant::now() < deadline, "regular file fd stalled on NONBLOCK_READ_LOCK");
            match reg_pump.poll_chunk(Duration::from_millis(20)) {
                StdinPoll::Data(chunk) => got.extend_from_slice(&chunk),
                StdinPoll::Eof => break,
                StdinPoll::Pending => continue,
                StdinPoll::Err(err) => panic!("{err}"),
            }
        }
        assert_eq!(got, payload);
        drop(reg_pump);

        // 2. A pipe reader waiting on `NONBLOCK_READ_LOCK` must abort promptly on drop without
        //    blocking on the lock and without consuming buffered bytes once the lock is released.
        let (rx, mut tx) = io::pipe().unwrap();
        let mut rx_probe = rx.try_clone().unwrap();
        let mut pipe_pump = StdinPump::new(StdinSource::Fd(rx.into()));
        // Spawn worker lazily, then make the pipe readable so the worker enters lock acquisition.
        assert!(matches!(pipe_pump.poll_chunk(Duration::from_millis(5)), StdinPoll::Pending));
        tx.write_all(b"Q").unwrap();
        // Give the worker time to wake from poll() and block in `enter_interruptible`.
        assert!(matches!(pipe_pump.poll_chunk(Duration::from_millis(15)), StdinPoll::Pending));

        let start = Instant::now();
        drop(pipe_pump);
        assert!(start.elapsed() < FD_JOIN_GRACE, "pipe drop waited past FD_JOIN_GRACE on held lock");

        // Still holding `NONBLOCK_READ_LOCK`: verify the buffered byte is still present using a
        // zero-timeout poll (so a missing byte fails immediately instead of hanging `read_exact`),
        // then drop `rx_probe` and prove the worker actually exited and closed its `rx` fd while
        // the lock is still held (an abandoned thread stuck on `lock()` would keep `rx` open).
        let mut probe_fds = [PollFd::new(&rx_probe, PollFlags::IN)];
        let zero = Timespec { tv_sec: 0, tv_nsec: 0 };
        let ready = poll(&mut probe_fds, Some(&zero)).unwrap();
        assert_eq!(ready, 1, "buffered byte was consumed before shutdown");
        assert!(probe_fds[0].revents().contains(PollFlags::IN), "pipe no longer readable");
        let mut byte = [0u8; 1];
        rx_probe.read_exact(&mut byte).unwrap();
        assert_eq!(&byte, b"Q");
        drop(rx_probe);
        assert_no_reader_left(
            &mut tx,
            "worker thread was abandoned instead of exiting while NONBLOCK_READ_LOCK was held",
        );
        drop(held);
    }
}
