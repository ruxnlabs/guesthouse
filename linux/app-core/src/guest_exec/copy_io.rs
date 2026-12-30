//! Background local disk I/O workers for single-file guest `cp`.
//!
//! Blocking filesystem calls (resolving or opening local paths, reading source chunks, writing
//! temp files, and `sync_all()` / `renameat`) run on dedicated worker threads connected by
//! bounded channels and a fixed 64 KiB buffer pool (`O(1)` memory regardless of file size).
//! If a local filesystem call stalls (for example on FUSE, NFS, or a slow sync), the protocol loop
//! keeps polling cancellation every `look` interval, coordinates the final `renameat` point of no
//! return through [`CommitGate`], unlinks staged temp files synchronously on cancellation, joins
//! workers that exit within a brief grace window, and caps genuinely stalled detached workers.

use crate::guest_exec::connect::GuestPathStyle;
use crate::guest_exec::copy_fs::{
    AnchoredFileSink, CommitError, CommitGate, CpSink, StagedFileCleanup, cp_failed, open_local_source,
    resolve_local_dst,
};
use guesthouse_guest_exec::{CpResult, ExecError, MAX_PAYLOAD_LEN};
use std::fs::File;
use std::io::{self, ErrorKind, Read};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, TryRecvError, sync_channel};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// Number of reusable 64 KiB read buffers in the `CpPut` pool (`4 * 64 KiB = 256 KiB` total).
const SOURCE_POOL_BUFFERS: usize = 4;
/// Hard cap on total live (active + detached) local disk I/O worker threads in the process.
pub(crate) const MAX_IO_WORKERS: usize = 4;
/// Alias for the hard detached-worker cap (bounded by [`MAX_IO_WORKERS`]).
#[cfg(test)]
pub(crate) const MAX_DETACHED_IO_WORKERS: usize = MAX_IO_WORKERS;
/// Brief grace window to join a worker that wakes up after channel close instead of detaching it.
const WORKER_JOIN_GRACE: Duration = Duration::from_millis(50);
/// Short wait budget when all slots are held by active (non-detached) workers.
#[cfg(not(test))]
const SLOT_WAIT_BUDGET: Duration = Duration::from_millis(250);
/// The tests of one process share these few threads, and some hold one for seconds.
#[cfg(test)]
const SLOT_WAIT_BUDGET: Duration = Duration::from_secs(20);
pub(crate) const TOO_MANY_STALLED_IO_MESSAGE: &str =
    "Too many stalled local file operations are still pending.";

struct WorkerPoolState {
    active: usize,
    detached: usize,
    #[cfg(test)]
    peak_live: usize,
}

struct WorkerPool {
    state: Mutex<WorkerPoolState>,
    cond: Condvar,
}

static WORKER_POOL: WorkerPool = WorkerPool {
    state: Mutex::new(WorkerPoolState {
        active: 0,
        detached: 0,
        #[cfg(test)]
        peak_live: 0,
    }),
    cond: Condvar::new(),
};

#[cfg(test)]
pub(crate) fn detached_io_workers() -> usize {
    WORKER_POOL.state.lock().unwrap_or_else(PoisonError::into_inner).detached
}

#[cfg(test)]
pub(crate) fn live_io_workers() -> usize {
    let pool = WORKER_POOL.state.lock().unwrap_or_else(PoisonError::into_inner);
    pool.active + pool.detached
}

#[cfg(test)]
pub(crate) fn peak_live_io_workers() -> usize {
    WORKER_POOL.state.lock().unwrap_or_else(PoisonError::into_inner).peak_live
}

#[cfg(test)]
pub(crate) fn reset_peak_live_io_workers() {
    let mut pool = WORKER_POOL.state.lock().unwrap_or_else(PoisonError::into_inner);
    pool.peak_live = pool.active + pool.detached;
}

/// RAII reservation of one `active` worker slot in [`WORKER_POOL`]. If dropped before being
/// handed off to [`WorkerExitGuard`] (e.g. if `thread::Builder::spawn` fails), immediately
/// releases the reserved `active` slot.
struct WorkerSlot {
    released: bool,
}

impl WorkerSlot {
    fn disarm(&mut self) {
        self.released = true;
    }
}

impl Drop for WorkerSlot {
    fn drop(&mut self) {
        if self.released {
            return;
        }
        let mut pool = WORKER_POOL.state.lock().unwrap_or_else(PoisonError::into_inner);
        pool.active = pool.active.saturating_sub(1);
        WORKER_POOL.cond.notify_all();
    }
}

/// Atomically reserves an `active` worker slot BEFORE spawning any I/O thread, enforcing the
/// strict invariant `active + detached <= MAX_IO_WORKERS` at all times.
fn reserve_slot(cancel: &AtomicBool, look: Duration) -> Result<WorkerSlot, CpResult> {
    if cancel.load(Ordering::Acquire) {
        return Err(cp_failed(ExecError::Cancelled, "Nothing was started."));
    }
    let slice_cap = look.max(Duration::from_millis(1));
    let deadline = Instant::now() + SLOT_WAIT_BUDGET;
    let mut pool = WORKER_POOL.state.lock().unwrap_or_else(PoisonError::into_inner);
    loop {
        if cancel.load(Ordering::Acquire) {
            return Err(cp_failed(ExecError::Cancelled, "Nothing was started."));
        }
        if pool.active + pool.detached < MAX_IO_WORKERS {
            pool.active += 1;
            #[cfg(test)]
            {
                pool.peak_live = pool.peak_live.max(pool.active + pool.detached);
            }
            return Ok(WorkerSlot { released: false });
        }
        if pool.detached >= MAX_IO_WORKERS {
            return Err(cp_failed(ExecError::StartFailed, TOO_MANY_STALLED_IO_MESSAGE));
        }
        let Some(remaining) = deadline.checked_duration_since(Instant::now()).filter(|d| !d.is_zero()) else {
            return Err(cp_failed(ExecError::StartFailed, TOO_MANY_STALLED_IO_MESSAGE));
        };
        let (guard, _) = WORKER_POOL
            .cond
            .wait_timeout(pool, remaining.min(slice_cap))
            .unwrap_or_else(PoisonError::into_inner);
        pool = guard;
    }
}

struct WorkerExitState {
    exited: bool,
    detached: bool,
}

struct WorkerTracker {
    state: Mutex<WorkerExitState>,
    cond: Condvar,
}

impl WorkerTracker {
    fn new() -> Self {
        Self { state: Mutex::new(WorkerExitState { exited: false, detached: false }), cond: Condvar::new() }
    }
}

/// RAII guard living on the worker thread stack. Marks the worker exited on normal return or
/// unwind and atomically releases its `active` or `detached` slot in [`WORKER_POOL`].
/// Lock ordering is strictly `WorkerTracker::state` -> `WORKER_POOL.state`.
struct WorkerExitGuard {
    tracker: Arc<WorkerTracker>,
    slot: WorkerSlot,
}

impl WorkerExitGuard {
    fn new(tracker: Arc<WorkerTracker>, slot: WorkerSlot) -> Self {
        Self { tracker, slot }
    }
}

impl Drop for WorkerExitGuard {
    fn drop(&mut self) {
        let mut state = self.tracker.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.exited = true;
        let was_detached = state.detached;
        {
            let mut pool = WORKER_POOL.state.lock().unwrap_or_else(PoisonError::into_inner);
            if was_detached {
                pool.detached = pool.detached.saturating_sub(1);
            } else {
                pool.active = pool.active.saturating_sub(1);
            }
            self.slot.disarm();
            WORKER_POOL.cond.notify_all();
        }
        self.tracker.cond.notify_all();
    }
}

struct ManagedWorker<T> {
    tracker: Arc<WorkerTracker>,
    thread: Option<JoinHandle<Option<T>>>,
}

impl<T> ManagedWorker<T> {
    fn new(tracker: Arc<WorkerTracker>, thread: JoinHandle<Option<T>>) -> Self {
        Self { tracker, thread: Some(thread) }
    }

    fn join(mut self) -> Option<T> {
        self.thread.take().and_then(|handle| handle.join().ok().flatten())
    }

    fn finish(mut self, grace: Duration) -> Option<T> {
        let handle = self.thread.take()?;
        finish_or_detach(&self.tracker, handle, grace)
    }
}

impl<T> Drop for ManagedWorker<T> {
    fn drop(&mut self) {
        if let Some(handle) = self.thread.take() {
            let _ = finish_or_detach(&self.tracker, handle, WORKER_JOIN_GRACE);
        }
    }
}

fn finish_or_detach<T>(tracker: &WorkerTracker, handle: JoinHandle<Option<T>>, grace: Duration) -> Option<T> {
    let mut state = tracker.state.lock().unwrap_or_else(PoisonError::into_inner);
    if !state.exited {
        let deadline = Instant::now() + grace;
        while !state.exited {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                break;
            };
            let (guard, wait) =
                tracker.cond.wait_timeout(state, remaining).unwrap_or_else(|e| e.into_inner());
            state = guard;
            if wait.timed_out() {
                break;
            }
        }
    }
    if state.exited {
        drop(state);
        return handle.join().ok().flatten();
    }
    state.detached = true;
    {
        let mut pool = WORKER_POOL.state.lock().unwrap_or_else(PoisonError::into_inner);
        pool.active = pool.active.saturating_sub(1);
        pool.detached += 1;
        WORKER_POOL.cond.notify_all();
    }
    drop(state);
    None
}

#[derive(Debug)]
pub(crate) enum SinkError {
    Cancelled(Option<String>),
    Io(io::Error),
}

pub(crate) fn sink_error_to_pair(error: SinkError, action: &str) -> (ExecError, String) {
    match error {
        SinkError::Cancelled(warning) => {
            (ExecError::Cancelled, warning.unwrap_or_else(|| "It was cancelled.".into()))
        }
        SinkError::Io(error) => {
            (ExecError::StartFailed, format!("Could not {action} destination file: {error}."))
        }
    }
}

enum SinkCmd {
    Prepare,
    Write(Vec<u8>),
    Commit,
}

/// Runs all local destination operations (`resolve_local_dst`, `prepare`, `write_chunk`, `commit`)
/// on a dedicated thread so a stalled filesystem never blocks cancellation.
pub(crate) struct AsyncCpSink<S: CpSink + Send + 'static> {
    cmd_tx: Option<SyncSender<SinkCmd>>,
    done_rx: Option<Receiver<Result<(), SinkError>>>,
    worker: Option<ManagedWorker<S>>,
    cancel: Arc<AtomicBool>,
    gate: CommitGate,
    staged_cleanup: Option<StagedFileCleanup>,
    abandoned: bool,
}

impl AsyncCpSink<AnchoredFileSink> {
    /// Resolves `local_dst` on the writer thread and prepares an [`AnchoredFileSink`] while
    /// polling `cancel` every `look` interval.
    pub(crate) fn open_local(
        remote_src: String,
        local_dst: String,
        path_style: GuestPathStyle,
        cancel: Arc<AtomicBool>,
        look: Duration,
    ) -> Result<Self, CpResult> {
        let slot = reserve_slot(&cancel, look)?;

        let (open_tx, open_rx) = sync_channel::<Result<(), String>>(1);
        let (cmd_tx, cmd_rx) = sync_channel::<SinkCmd>(1);
        let (done_tx, done_rx) = sync_channel::<Result<(), SinkError>>(1);
        let gate = CommitGate::new();
        let staged_cleanup = StagedFileCleanup::new();
        let tracker = Arc::new(WorkerTracker::new());

        let worker_cancel = cancel.clone();
        let worker_gate = gate.clone();
        let worker_cleanup = staged_cleanup.clone();
        let worker_tracker = tracker.clone();
        let thread = thread::Builder::new()
            .name("cp-disk-write".into())
            .spawn(move || {
                let _exit_guard = WorkerExitGuard::new(worker_tracker, slot);
                let (dir, final_name) = match resolve_local_dst(&remote_src, &local_dst, path_style) {
                    Ok(target) => {
                        if open_tx.send(Ok(())).is_err() {
                            return None;
                        }
                        target
                    }
                    Err(message) => {
                        let _ = open_tx.send(Err(message));
                        return None;
                    }
                };
                sink_worker_loop(
                    AnchoredFileSink::with_cleanup(
                        dir,
                        final_name,
                        worker_cleanup,
                        Some(worker_gate.clone()),
                    ),
                    cmd_rx,
                    done_tx,
                    worker_cancel,
                    worker_gate,
                )
            })
            .map_err(|error| cp_failed(ExecError::StartFailed, error.to_string()))?;
        let worker = ManagedWorker::new(tracker, thread);

        loop {
            match open_rx.recv_timeout(look) {
                Ok(Ok(())) => {
                    return Ok(Self {
                        cmd_tx: Some(cmd_tx),
                        done_rx: Some(done_rx),
                        worker: Some(worker),
                        cancel,
                        gate,
                        staged_cleanup: Some(staged_cleanup),
                        abandoned: false,
                    });
                }
                Ok(Err(message)) => {
                    drop(open_rx);
                    drop(cmd_tx);
                    drop(done_rx);
                    let _ = worker.join();
                    return Err(cp_failed(ExecError::StartFailed, message));
                }
                Err(RecvTimeoutError::Timeout) => {
                    if cancel.load(Ordering::Acquire) {
                        let _ = gate.try_cancel();
                        let warning = staged_cleanup.cleanup().err();
                        drop(open_rx);
                        drop(cmd_tx);
                        drop(done_rx);
                        let _ = worker.finish(WORKER_JOIN_GRACE);
                        return Err(cp_failed(
                            ExecError::Cancelled,
                            warning.unwrap_or_else(|| "Nothing was started.".into()),
                        ));
                    }
                }
                Err(RecvTimeoutError::Disconnected) => {
                    let _ = gate.try_cancel();
                    let warning = staged_cleanup.cleanup().err();
                    drop(open_rx);
                    drop(cmd_tx);
                    drop(done_rx);
                    let _ = worker.finish(WORKER_JOIN_GRACE);
                    return Err(cp_failed(
                        ExecError::StartFailed,
                        warning.unwrap_or_else(|| "Local destination worker ended unexpectedly.".into()),
                    ));
                }
            }
        }
    }
}

impl<S: CpSink + Send + 'static> AsyncCpSink<S> {
    pub(crate) fn from_sink(mut sink: S, cancel: Arc<AtomicBool>, look: Duration) -> Result<Self, CpResult> {
        let slot = reserve_slot(&cancel, look)?;

        let (cmd_tx, cmd_rx) = sync_channel::<SinkCmd>(1);
        let (done_tx, done_rx) = sync_channel::<Result<(), SinkError>>(1);
        let gate = CommitGate::new();
        sink.set_gate(gate.clone());
        let staged_cleanup = sink.staged_cleanup();
        let tracker = Arc::new(WorkerTracker::new());

        let worker_cancel = cancel.clone();
        let worker_gate = gate.clone();
        let worker_tracker = tracker.clone();
        let thread = thread::Builder::new()
            .name("cp-disk-write".into())
            .spawn(move || {
                let _exit_guard = WorkerExitGuard::new(worker_tracker, slot);
                sink_worker_loop(sink, cmd_rx, done_tx, worker_cancel, worker_gate)
            })
            .map_err(|error| cp_failed(ExecError::StartFailed, error.to_string()))?;
        Ok(Self {
            cmd_tx: Some(cmd_tx),
            done_rx: Some(done_rx),
            worker: Some(ManagedWorker::new(tracker, thread)),
            cancel,
            gate,
            staged_cleanup,
            abandoned: false,
        })
    }

    pub(crate) fn prepare(&mut self, look: Duration) -> Result<(), SinkError> {
        self.request(SinkCmd::Prepare, look)
    }

    pub(crate) fn write_chunk(&mut self, bytes: Vec<u8>, look: Duration) -> Result<(), SinkError> {
        self.request(SinkCmd::Write(bytes), look)
    }

    pub(crate) fn commit(&mut self, look: Duration) -> Result<(), SinkError> {
        self.request(SinkCmd::Commit, look)
    }

    fn cleanup_staged(&self) -> Option<String> {
        self.staged_cleanup.as_ref().and_then(|cleanup| cleanup.cleanup().err())
    }

    fn request(&mut self, cmd: SinkCmd, look: Duration) -> Result<(), SinkError> {
        if self.abandoned || self.cancel.load(Ordering::Acquire) {
            let warning = if self.gate.try_cancel() { self.cleanup_staged() } else { None };
            return Err(SinkError::Cancelled(warning));
        }
        let is_commit = matches!(cmd, SinkCmd::Commit);
        let Some(tx) = self.cmd_tx.as_ref() else {
            return Err(SinkError::Io(ErrorKind::BrokenPipe.into()));
        };
        if tx.send(cmd).is_err() {
            return Err(SinkError::Io(ErrorKind::BrokenPipe.into()));
        }
        loop {
            let Some(done_rx) = self.done_rx.as_ref() else {
                return Err(SinkError::Io(ErrorKind::BrokenPipe.into()));
            };
            match done_rx.recv_timeout(look) {
                Ok(Err(SinkError::Cancelled(None))) => {
                    let warning = if self.gate.try_cancel() { self.cleanup_staged() } else { None };
                    return Err(SinkError::Cancelled(warning));
                }
                Ok(outcome) => return outcome,
                Err(RecvTimeoutError::Timeout) => {
                    if self.cancel.load(Ordering::Acquire) {
                        if is_commit && !self.gate.try_cancel() {
                            // Worker already crossed the point of no return (`COMMITTING`) and
                            // is executing `renameat`; wait for its truthful outcome instead of
                            // falsely reporting `Cancelled`.
                            #[cfg(test)]
                            self.gate.notify_wait_after_claim();
                            return match done_rx.recv() {
                                Ok(outcome) => outcome,
                                Err(_) => Err(SinkError::Io(ErrorKind::BrokenPipe.into())),
                            };
                        }
                        if !is_commit {
                            let _ = self.gate.try_cancel();
                        }
                        let warning = self.cleanup_staged();
                        self.abandoned = true;
                        self.cmd_tx = None;
                        self.done_rx = None;
                        return Err(SinkError::Cancelled(warning));
                    }
                }
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(SinkError::Io(ErrorKind::BrokenPipe.into()));
                }
            }
        }
    }

    fn shutdown_channels(&mut self) -> Option<String> {
        let warning = if self.gate.try_cancel() { self.cleanup_staged() } else { None };
        self.cmd_tx = None;
        self.done_rx = None;
        warning
    }

    /// Stops the worker and joins it when not abandoned (or when it exits within the brief grace
    /// window), ensuring any uncommitted staging file is unlinked before the caller returns and
    /// surfacing any staging cleanup error.
    pub(crate) fn close(mut self) -> (Option<S>, Option<String>) {
        let mut warning = self.shutdown_channels();
        let returned = self.worker.take().and_then(|worker| {
            if !self.abandoned { worker.join() } else { worker.finish(WORKER_JOIN_GRACE) }
        });
        if warning.is_none() {
            warning = self.staged_cleanup.as_ref().and_then(StagedFileCleanup::last_error);
        }
        (returned, warning)
    }
}

impl<S: CpSink + Send + 'static> Drop for AsyncCpSink<S> {
    fn drop(&mut self) {
        let _ = self.shutdown_channels();
        if let Some(worker) = self.worker.take() {
            if !self.abandoned {
                let _ = worker.join();
            } else {
                let _ = worker.finish(WORKER_JOIN_GRACE);
            }
        }
    }
}

fn sink_worker_loop<S: CpSink + Send + 'static>(
    mut sink: S,
    cmd_rx: Receiver<SinkCmd>,
    done_tx: SyncSender<Result<(), SinkError>>,
    cancel: Arc<AtomicBool>,
    gate: CommitGate,
) -> Option<S> {
    while let Ok(cmd) = cmd_rx.recv() {
        let outcome = match cmd {
            SinkCmd::Prepare => {
                if cancel.load(Ordering::Acquire) || gate.is_cancelled() {
                    Err(SinkError::Cancelled(None))
                } else {
                    match sink.prepare() {
                        Ok(()) => Ok(()),
                        Err(_) if cancel.load(Ordering::Acquire) || gate.is_cancelled() => {
                            Err(SinkError::Cancelled(None))
                        }
                        Err(error) => Err(SinkError::Io(error)),
                    }
                }
            }
            SinkCmd::Write(bytes) => {
                if cancel.load(Ordering::Acquire) || gate.is_cancelled() {
                    Err(SinkError::Cancelled(None))
                } else {
                    match sink.write_chunk(&bytes) {
                        Ok(()) => Ok(()),
                        Err(_) if cancel.load(Ordering::Acquire) || gate.is_cancelled() => {
                            Err(SinkError::Cancelled(None))
                        }
                        Err(error) => Err(SinkError::Io(error)),
                    }
                }
            }
            SinkCmd::Commit => {
                let is_cancelled = || cancel.load(Ordering::Acquire) || gate.is_cancelled();
                match sink.commit(&is_cancelled, &gate) {
                    Ok(()) => Ok(()),
                    Err(CommitError::Cancelled) => Err(SinkError::Cancelled(None)),
                    Err(CommitError::Io(error)) => Err(SinkError::Io(error)),
                }
            }
        };
        if done_tx.send(outcome).is_err() {
            // Caller abandoned a stalled operation; drop the sink so any TempFile unlinks.
            drop(sink);
            return None;
        }
    }
    Some(sink)
}

enum SourceChunk {
    Data(Vec<u8>, usize),
    Eof,
    Err(io::Error),
}

pub(crate) enum SourcePoll {
    Data(Vec<u8>, usize),
    Eof,
    Err(io::Error),
    Pending,
}

/// Runs local source opening and buffered 64 KiB reads on a dedicated thread using a bounded pool
/// of reusable buffers (`O(1)` memory) so blocked disk reads never stall cancellation or guest
/// error handling.
pub(crate) struct AsyncCpSource<R: Read + Send + 'static> {
    empty_tx: Option<SyncSender<Vec<u8>>>,
    filled_rx: Option<Receiver<SourceChunk>>,
    stop: Arc<AtomicBool>,
    worker: Option<ManagedWorker<R>>,
    started: bool,
    finished: bool,
}

impl AsyncCpSource<File> {
    /// Opens `local_src` safely on the reader thread while polling `cancel` every `look` interval.
    /// Does not read any file bytes until the first [`recv_chunk`](Self::recv_chunk) call.
    pub(crate) fn open_local(
        local_src: String,
        cancel: Arc<AtomicBool>,
        look: Duration,
    ) -> Result<(Self, u64, String), CpResult> {
        let slot = reserve_slot(&cancel, look)?;

        let (open_tx, open_rx) = sync_channel::<Result<(u64, String), CpResult>>(1);
        let (empty_tx, empty_rx) = sync_channel::<Vec<u8>>(SOURCE_POOL_BUFFERS);
        let (filled_tx, filled_rx) = sync_channel::<SourceChunk>(SOURCE_POOL_BUFFERS);
        let stop = Arc::new(AtomicBool::new(false));
        let tracker = Arc::new(WorkerTracker::new());

        let worker_stop = stop.clone();
        let worker_tracker = tracker.clone();
        let thread = thread::Builder::new()
            .name("cp-disk-read".into())
            .spawn(move || {
                let _exit_guard = WorkerExitGuard::new(worker_tracker, slot);
                let opened = match open_local_source(&local_src) {
                    Ok(opened) => {
                        if open_tx.send(Ok((opened.size, opened.basename))).is_err() {
                            return None;
                        }
                        opened.file
                    }
                    Err(result) => {
                        let _ = open_tx.send(Err(result));
                        return None;
                    }
                };
                source_worker_loop(opened, empty_rx, filled_tx, worker_stop)
            })
            .map_err(|error| cp_failed(ExecError::StartFailed, error.to_string()))?;
        let worker = ManagedWorker::new(tracker, thread);

        loop {
            match open_rx.recv_timeout(look) {
                Ok(Ok((size, basename))) => {
                    let source = Self {
                        empty_tx: Some(empty_tx),
                        filled_rx: Some(filled_rx),
                        stop,
                        worker: Some(worker),
                        started: false,
                        finished: false,
                    };
                    return Ok((source, size, basename));
                }
                Ok(Err(result)) => {
                    drop(open_rx);
                    drop(empty_tx);
                    drop(filled_rx);
                    let _ = worker.join();
                    return Err(result);
                }
                Err(RecvTimeoutError::Timeout) => {
                    if cancel.load(Ordering::Acquire) {
                        stop.store(true, Ordering::Release);
                        drop(open_rx);
                        drop(empty_tx);
                        drop(filled_rx);
                        let _ = worker.finish(WORKER_JOIN_GRACE);
                        return Err(cp_failed(ExecError::Cancelled, "Nothing was started."));
                    }
                }
                Err(RecvTimeoutError::Disconnected) => {
                    stop.store(true, Ordering::Release);
                    drop(open_rx);
                    drop(empty_tx);
                    drop(filled_rx);
                    let _ = worker.finish(WORKER_JOIN_GRACE);
                    return Err(cp_failed(ExecError::StartFailed, "Local source worker ended unexpectedly."));
                }
            }
        }
    }
}

impl<R: Read + Send + 'static> AsyncCpSource<R> {
    pub(crate) fn from_reader(reader: R, cancel: Arc<AtomicBool>, look: Duration) -> Result<Self, CpResult> {
        let slot = reserve_slot(&cancel, look)?;

        let (empty_tx, empty_rx) = sync_channel::<Vec<u8>>(SOURCE_POOL_BUFFERS);
        let (filled_tx, filled_rx) = sync_channel::<SourceChunk>(SOURCE_POOL_BUFFERS);
        let stop = Arc::new(AtomicBool::new(false));
        let tracker = Arc::new(WorkerTracker::new());

        let worker_stop = stop.clone();
        let worker_tracker = tracker.clone();
        let thread = thread::Builder::new()
            .name("cp-disk-read".into())
            .spawn(move || {
                let _exit_guard = WorkerExitGuard::new(worker_tracker, slot);
                source_worker_loop(reader, empty_rx, filled_tx, worker_stop)
            })
            .map_err(|error| cp_failed(ExecError::StartFailed, error.to_string()))?;
        Ok(Self {
            empty_tx: Some(empty_tx),
            filled_rx: Some(filled_rx),
            stop,
            worker: Some(ManagedWorker::new(tracker, thread)),
            started: false,
            finished: false,
        })
    }

    /// Seeds the bounded 64 KiB buffer pool so the reader thread begins filling chunks.
    fn start_reading(&mut self) {
        if self.started {
            return;
        }
        self.started = true;
        if let Some(tx) = self.empty_tx.as_ref() {
            for _ in 0..SOURCE_POOL_BUFFERS {
                if tx.send(vec![0u8; MAX_PAYLOAD_LEN]).is_err() {
                    break;
                }
            }
        }
    }

    /// Returns the next buffered chunk if ready within `wait`, or [`SourcePoll::Pending`] so the
    /// protocol loop can poll cancellation and guest frames without blocking on slow disk I/O.
    /// Lazily starts background reading on the first poll.
    pub(crate) fn recv_chunk(&mut self, wait: Duration) -> SourcePoll {
        if !self.started {
            self.start_reading();
        }
        let Some(rx) = self.filled_rx.as_ref() else {
            return SourcePoll::Eof;
        };
        let chunk = match rx.try_recv() {
            Ok(chunk) => chunk,
            Err(TryRecvError::Empty) => match rx.recv_timeout(wait) {
                Ok(chunk) => chunk,
                Err(RecvTimeoutError::Timeout) => return SourcePoll::Pending,
                Err(RecvTimeoutError::Disconnected) => {
                    self.finished = true;
                    return SourcePoll::Eof;
                }
            },
            Err(TryRecvError::Disconnected) => {
                self.finished = true;
                return SourcePoll::Eof;
            }
        };
        match chunk {
            SourceChunk::Data(buf, len) => SourcePoll::Data(buf, len),
            SourceChunk::Eof => {
                self.finished = true;
                SourcePoll::Eof
            }
            SourceChunk::Err(error) => {
                self.finished = true;
                SourcePoll::Err(error)
            }
        }
    }

    /// Returns a consumed 64 KiB buffer back to the reader thread's pool.
    pub(crate) fn recycle(&self, buf: Vec<u8>) {
        if let Some(tx) = self.empty_tx.as_ref() {
            let _ = tx.try_send(buf);
        }
    }

    /// Signals the worker to stop without waiting if a read might still be blocked in the kernel.
    pub(crate) fn abandon(&mut self) {
        self.shutdown_channels();
    }

    fn shutdown_channels(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.empty_tx = None;
        self.filled_rx = None;
    }

    /// Joins the worker when it never started reading, already hit EOF/error, or exits within the
    /// brief grace window. Counts any worker that remains genuinely blocked against the detached
    /// worker cap until it exits.
    pub(crate) fn close(mut self) -> Option<R> {
        self.shutdown_channels();
        let worker = self.worker.take()?;
        if !self.started || self.finished { worker.join() } else { worker.finish(WORKER_JOIN_GRACE) }
    }
}

impl<R: Read + Send + 'static> Drop for AsyncCpSource<R> {
    fn drop(&mut self) {
        self.shutdown_channels();
        if let Some(worker) = self.worker.take() {
            if !self.started || self.finished {
                let _ = worker.join();
            } else {
                let _ = worker.finish(WORKER_JOIN_GRACE);
            }
        }
    }
}

fn source_worker_loop<R: Read + Send + 'static>(
    mut reader: R,
    empty_rx: Receiver<Vec<u8>>,
    filled_tx: SyncSender<SourceChunk>,
    stop: Arc<AtomicBool>,
) -> Option<R> {
    while let Ok(mut buf) = empty_rx.recv() {
        if stop.load(Ordering::Acquire) {
            return Some(reader);
        }
        match read_chunk(&mut reader, &mut buf) {
            Ok(0) => {
                let _ = filled_tx.send(SourceChunk::Eof);
                return Some(reader);
            }
            Ok(len) => {
                if filled_tx.send(SourceChunk::Data(buf, len)).is_err() {
                    return Some(reader);
                }
            }
            Err(error) => {
                let _ = filled_tx.send(SourceChunk::Err(error));
                return Some(reader);
            }
        }
    }
    Some(reader)
}

fn read_chunk(reader: &mut dyn Read, buf: &mut [u8]) -> io::Result<usize> {
    loop {
        match reader.read(buf) {
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            other => return other,
        }
    }
}
