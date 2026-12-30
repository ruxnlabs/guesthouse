//! File and recursive directory copies for `guesthouse-vm mcp-agent`, which start from what is open already.
//!
//! Its caller opens the host's side beneath a folder the user allowed and checks it there. From then
//! on only that handle is used, and never a path again, so nothing can be put in its place between the
//! check and the copy. On top of what `cp` does, a copy here has a size it may not pass, counted while
//! the bytes come and whatever either side said before, and a time it has to end in.

use crate::guest_exec::clock::{Clock, CopyWait, UP_BEFORE_START};
use crate::guest_exec::connect::{
    AGENT_BACK_WITHIN, GuestConnector, GuestStream, Patience, WireMode, ask_until_there,
};
use crate::guest_exec::copy::{CpOptions, run_cp_get_with_async_sink, run_cp_put_with_async_source};
use crate::guest_exec::copy_dir::{run_cp_get_dir_anchored, run_cp_put_dir_opened_loop};
use crate::guest_exec::copy_dir_fs::{
    DirTransferProblem, OpenedLocalDir, SharedDirState, dir_state_snapshot, new_shared_dir_state,
};
use crate::guest_exec::copy_fs::{
    AnchoredDir, AnchoredFileSink, CommitError, CommitGate, CpSink, OpenedLocalSource, StagedFileCleanup,
    cp_cancelled_before_start, cp_failed, resolve_remote_dst,
};
use crate::guest_exec::copy_io::{AsyncCpSink, AsyncCpSource};
use crate::guest_exec::v2_client::encode_open_for_mode;
use guesthouse_guest_exec::pax::{MCP_CP_DIR_MAX_ENTRIES, PaxLimits};
use guesthouse_guest_exec::{CpResult, ExecError, OpenKind};
use std::fs::File;
use std::io::{self, Read};
use std::os::unix::fs::FileExt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const BYTES_PER_MIB: u64 = 1024 * 1024;
const LIMIT_REACHED: &str = "the copy limit was reached";
const WAS_CANCELLED: &str = "It was cancelled.";
const TIME_WAS_UP: &str = "The time was up.";

#[derive(Debug, Clone, Copy)]
pub(crate) struct CopyLimits {
    pub(crate) max_bytes: u64,
    pub(crate) timeout: Duration,
}

#[derive(Debug)]
pub(crate) enum LimitedCopy {
    Ended(CpResult),
    /// The file or directory exceeded the configured size or entry limit, and nothing of it was kept.
    /// Says so, and what else there is to know, such as a temporary file or folder that couldn't be
    /// taken away.
    TooLarge(String),
    /// A policy violation (hidden entry when disallowed, or a symbolic link inside the tree) stopped
    /// the transfer before anything was committed.
    Denied(String),
}

/// Copies an open file of this PC to `remote_dst` in the guest.
pub(crate) fn run_cp_put_opened(
    connector: &dyn GuestConnector,
    source: OpenedLocalSource,
    remote_dst: &str,
    limits: CopyLimits,
    options: &CpOptions,
) -> LimitedCopy {
    let OpenedLocalSource { file, size, basename } = source;
    if size > limits.max_bytes {
        return LimitedCopy::TooLarge(too_large(limits.max_bytes));
    }
    let remote_dst = match resolve_remote_dst(remote_dst, &basename, connector.path_style()) {
        Ok(path) => path,
        Err(message) => return LimitedCopy::Ended(cp_failed(ExecError::StartFailed, message)),
    };
    let passed = Arc::new(AtomicBool::new(false));
    let put = |options: &CpOptions, wait_until: Option<Instant>| {
        let inner = match file.try_clone() {
            Ok(file) => FromStart { file, at: 0 },
            Err(error) => return cp_failed(ExecError::StartFailed, error.to_string()),
        };
        let reader = LimitedReader { inner, left: limits.max_bytes, passed: passed.clone() };
        match AsyncCpSource::from_reader(reader, options.cancel.clone(), options.timing.look) {
            Ok(source) => {
                run_cp_put_with_async_source(connector, source, &remote_dst, Some(size), options, wait_until)
                    .0
            }
            Err(result) => result,
        }
    };
    let patience = Patience::of(options.wait, AGENT_BACK_WITHIN);
    within(limits, options, &passed, |options| {
        let wait_until = options.wait.and_then(|wait| Instant::now().checked_add(wait));
        ask_until_there(connector, &options.cancel, patience, || put(options, wait_until))
    })
}

/// Copies `remote_src` of the guest to `name` in an open folder of this PC, which is whole there or
/// isn't there at all.
pub(crate) fn run_cp_get_anchored(
    connector: &dyn GuestConnector,
    remote_src: &str,
    dir: AnchoredDir,
    name: &str,
    limits: CopyLimits,
    options: &CpOptions,
) -> LimitedCopy {
    if remote_src.is_empty() {
        let message = "The remote source path cannot be empty.";
        return LimitedCopy::Ended(cp_failed(ExecError::StartFailed, message));
    }
    let file = AnchoredFileSink::with_cleanup(dir, name.to_owned(), StagedFileCleanup::new(), None);
    let passed = Arc::new(AtomicBool::new(false));
    let sink = BoundedCpSink { inner: file, left: limits.max_bytes, passed: passed.clone() };
    within(limits, options, &passed, |options| {
        match AsyncCpSink::from_sink(sink, options.cancel.clone(), options.timing.look) {
            Ok(sink) => run_cp_get_with_async_sink(connector, remote_src, sink, options).0,
            Err(result) => result,
        }
    })
}

/// Recursively copies an open directory of this PC to `remote_dst` in the guest over `agent.sock` v2.
pub(crate) fn run_cp_put_dir_opened(
    connector: &dyn GuestConnector,
    source: OpenedLocalDir,
    remote_dst: &str,
    limits: CopyLimits,
    allow_hidden: bool,
    options: &CpOptions,
) -> LimitedCopy {
    let pax_limits = PaxLimits::for_mcp(limits.max_bytes, allow_hidden);
    let state = new_shared_dir_state();
    within_dir(limits, options, &state, |options| {
        run_cp_put_dir_opened_loop(connector, &source, remote_dst, pax_limits, state.clone(), options)
    })
}

/// Recursively copies `remote_src` of the guest into a new directory `name` inside an open folder of
/// this PC over `agent.sock` v2, never overwriting an existing target.
pub(crate) fn run_cp_get_dir_anchored_limited(
    connector: &dyn GuestConnector,
    remote_src: &str,
    dir: AnchoredDir,
    name: String,
    limits: CopyLimits,
    allow_hidden: bool,
    options: &CpOptions,
) -> LimitedCopy {
    let pax_limits = PaxLimits::for_mcp(limits.max_bytes, allow_hidden);
    let state = new_shared_dir_state();
    within_dir(limits, options, &state, |options| {
        run_cp_get_dir_anchored(connector, remote_src, dir, name, pax_limits, state.clone(), options)
    })
}

/// Runs a bounded recursive directory copy within its timeout and maps size/entry/policy violations
/// from `state` into typed [`LimitedCopy`] outcomes without exposing host paths.
fn within_dir(
    limits: CopyLimits,
    options: &CpOptions,
    state: &SharedDirState,
    copy: impl FnOnce(&CpOptions) -> CpResult,
) -> LimitedCopy {
    if options.cancel.load(Ordering::Acquire) {
        return LimitedCopy::Ended(cp_cancelled_before_start());
    }
    let result = match options.wait {
        Some(_) => copy(&CpOptions { each_try: Some(limits.timeout), ..options.clone() }),
        None => in_time(Some(limits.timeout), options, || copy(options)),
    };
    let cleanup_note = result
        .message
        .as_deref()
        .filter(|text| text.contains(".gh-cp-"))
        .map(str::trim)
        .filter(|text| !text.is_empty());
    match dir_state_snapshot(state).1 {
        Some(DirTransferProblem::ByteLimit(_)) => {
            LimitedCopy::TooLarge(with_cleanup_note(too_large_dir(limits.max_bytes), cleanup_note))
        }
        Some(DirTransferProblem::EntryLimit(_)) => LimitedCopy::TooLarge(with_cleanup_note(
            format!("The directory exceeds the copy limit of {MCP_CP_DIR_MAX_ENTRIES} entries."),
            cleanup_note,
        )),
        Some(DirTransferProblem::MetadataLimit(message)) => {
            LimitedCopy::TooLarge(with_cleanup_note(message, cleanup_note))
        }
        Some(DirTransferProblem::Hidden(_)) => LimitedCopy::Denied(with_cleanup_note(
            "The directory contains a hidden file or folder, which isn't allowed for this folder.".into(),
            cleanup_note,
        )),
        Some(DirTransferProblem::Symlink { .. }) => LimitedCopy::Denied(with_cleanup_note(
            "The directory contains a symbolic link, which is never followed.".into(),
            cleanup_note,
        )),
        Some(DirTransferProblem::PolicyViolation(message)) => {
            LimitedCopy::Denied(with_cleanup_note(message, cleanup_note))
        }
        None => LimitedCopy::Ended(result),
    }
}

fn with_cleanup_note(base: String, note: Option<&str>) -> String {
    match note {
        Some(more) => format!("{base} {more}"),
        None => base,
    }
}

fn too_large_dir(max_bytes: u64) -> String {
    let limit = format_byte_limit(max_bytes);
    format!("The directory is larger than the copy limit of {limit}.")
}

/// Runs a copy that has to end in its time, and says so when it was the limit or the clock that ended it. If it is
/// to wait for the agent, `copy` gets the time for its tries, and none of the wait counts.
fn within(
    limits: CopyLimits,
    options: &CpOptions,
    passed: &AtomicBool,
    copy: impl FnOnce(&CpOptions) -> CpResult,
) -> LimitedCopy {
    if options.cancel.load(Ordering::Acquire) {
        return LimitedCopy::Ended(cp_cancelled_before_start());
    }
    let result = match options.wait {
        Some(_) => copy(&CpOptions { each_try: Some(limits.timeout), ..options.clone() }),
        None => in_time(Some(limits.timeout), options, || copy(options)),
    };
    if passed.load(Ordering::Acquire) {
        let limit = too_large(limits.max_bytes);
        return LimitedCopy::TooLarge(match result.message.filter(|text| !text.trim().is_empty()) {
            Some(more) => format!("{limit} {more}"),
            None => limit,
        });
    }
    LimitedCopy::Ended(result)
}

/// Runs one copy try: bounds connection and handshake with [`CopyWait`], then starts [`in_time`]
/// once OPEN is about to go out so what began in time gets its whole timeout.
pub(super) fn try_copy<T>(
    connector: &dyn GuestConnector,
    kind: &OpenKind,
    options: &CpOptions,
    wait_until: Option<Instant>,
    state: &mut T,
    run_v1: impl FnOnce(&mut dyn GuestStream, &[u8], &mut T, &mut CopyWait) -> CpResult,
    run_v2: impl FnOnce(&mut dyn GuestStream, &[u8], &mut T) -> CpResult,
) -> CpResult {
    let initial_mode = connector.wire_mode();
    let mut open = match encode_open_for_mode(initial_mode, kind) {
        Ok(open) => open,
        Err(error) => return cp_failed(ExecError::StartFailed, error.to_string()),
    };
    let mut wait_try = match CopyWait::start(wait_until, &options.cancel) {
        Ok(wait_try) => wait_try,
        Err(result) => return result,
    };
    let mut stream = match connector.connect() {
        Ok(stream) => stream,
        Err(error) => return wait_try.end(cp_failed(error.error, error.message)),
    };
    let wire_mode = connector.wire_mode();
    if wire_mode != initial_mode {
        open = match encode_open_for_mode(wire_mode, kind) {
            Ok(open) => open,
            Err(error) => {
                let _ = stream.shutdown_both();
                return wait_try.end(cp_failed(ExecError::StartFailed, error.to_string()));
            }
        };
    }
    let result = match wire_mode {
        WireMode::V1Direct => run_v1(&mut *stream, &open, state, &mut wait_try),
        WireMode::V2Broker => match wait_try.open() {
            Ok(()) => in_time(options.each_try, options, || run_v2(&mut *stream, &open, state)),
            Err(result) => result,
        },
    };
    let _ = stream.shutdown_both();
    wait_try.end(result)
}

/// Runs a copy that has to end in `time`, if there is one, and says so when it was the clock that ended it.
pub(super) fn in_time(
    time: Option<Duration>,
    options: &CpOptions,
    copy: impl FnOnce() -> CpResult,
) -> CpResult {
    let Some(time) = time else { return copy() };
    let clock = match Clock::start(time, options.cancel.clone()) {
        Ok(clock) => clock,
        // With nothing to end it, it isn't begun.
        Err(error) => return cp_failed(ExecError::StartFailed, error.to_string()),
    };
    let result = copy();
    if clock.stop() { as_timeout(result) } else { result }
}

fn format_byte_limit(max_bytes: u64) -> String {
    if max_bytes >= BYTES_PER_MIB && max_bytes.is_multiple_of(BYTES_PER_MIB) {
        format!("{} MiB", max_bytes / BYTES_PER_MIB)
    } else {
        format!("{max_bytes} bytes")
    }
}

fn too_large(max_bytes: u64) -> String {
    let limit = format_byte_limit(max_bytes);
    format!("The file is larger than the copy limit of {limit}.")
}

/// A copy that the clock cancelled ran out of time. What was said about the end of it stays, such as a
/// temporary file that may still be there. One that ended in another way ended as it says.
fn as_timeout(mut result: CpResult) -> CpResult {
    if result.error == Some(ExecError::AgentUnreachable) {
        return cp_failed(ExecError::Timeout, UP_BEFORE_START);
    }
    if result.error != Some(ExecError::Cancelled) {
        return result;
    }
    result.error = Some(ExecError::Timeout);
    let said = result.message.take().unwrap_or_default();
    let more = said.strip_prefix(WAS_CANCELLED).unwrap_or(&said).trim();
    result.message = Some(if more.is_empty() { TIME_WAS_UP.into() } else { format!("{TIME_WAS_UP} {more}") });
    result
}

/// Reads up to `left` bytes and fails if there is more, as in a file that grew since it was opened.
struct LimitedReader<R> {
    inner: R,
    left: u64,
    passed: Arc<AtomicBool>,
}

/// Reads an open file from its start, wherever another handle of it is.
struct FromStart {
    file: File,
    at: u64,
}

impl Read for FromStart {
    fn read(&mut self, into: &mut [u8]) -> io::Result<usize> {
        let read = self.file.read_at(into, self.at)?;
        self.at += read as u64;
        Ok(read)
    }
}

impl<R: Read> Read for LimitedReader<R> {
    fn read(&mut self, into: &mut [u8]) -> io::Result<usize> {
        if into.is_empty() {
            return Ok(0);
        }
        if self.left == 0 {
            return match self.inner.read(&mut [0])? {
                0 => Ok(0),
                _ => Err(past_the_limit(&self.passed)),
            };
        }
        let most = into.len().min(usize::try_from(self.left).unwrap_or(usize::MAX));
        let read = self.inner.read(&mut into[..most])?;
        self.left = self.left.saturating_sub(read as u64);
        Ok(read)
    }
}

/// Takes up to `left` bytes. Past that nothing more is written, and nothing is ever published.
struct BoundedCpSink<S> {
    inner: S,
    left: u64,
    passed: Arc<AtomicBool>,
}

impl<S: CpSink> CpSink for BoundedCpSink<S> {
    fn prepare(&mut self) -> io::Result<()> {
        self.inner.prepare()
    }

    fn write_chunk(&mut self, bytes: &[u8]) -> io::Result<()> {
        match self.left.checked_sub(bytes.len() as u64) {
            Some(left) if !self.passed.load(Ordering::Acquire) => {
                self.inner.write_chunk(bytes)?;
                self.left = left;
                Ok(())
            }
            _ => Err(past_the_limit(&self.passed)),
        }
    }

    fn commit(&mut self, is_cancelled: &dyn Fn() -> bool, gate: &CommitGate) -> Result<(), CommitError> {
        if self.passed.load(Ordering::Acquire) {
            return Err(CommitError::Io(io::Error::other(LIMIT_REACHED)));
        }
        self.inner.commit(is_cancelled, gate)
    }

    fn staged_cleanup(&self) -> Option<StagedFileCleanup> {
        self.inner.staged_cleanup()
    }

    fn set_gate(&mut self, gate: CommitGate) {
        self.inner.set_gate(gate);
    }
}

fn past_the_limit(passed: &AtomicBool) -> io::Error {
    passed.store(true, Ordering::Release);
    io::Error::other(LIMIT_REACHED)
}
