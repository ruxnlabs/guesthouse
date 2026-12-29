// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Handle-anchored, size- and timeout-capped single-file copies for `guesthouse-vm mcp-agent`.

use crate::guest_exec::connect::GuestConnector;
use crate::guest_exec::copy::{CpOptions, run_cp_get_with_async_sink, run_cp_put_with_async_source};
use crate::guest_exec::copy_dir::{
    DirCopyOutcome, has_concrete_leaf, run_cp_dir_get_anchored, run_cp_dir_put_opened,
};
use crate::guest_exec::copy_dir_fs::OpenedLocalDir;
use crate::guest_exec::copy_fs::{
    AnchoredDir, AnchoredFileSink, CommitError, CommitGate, CpSink, OpenedLocalSource, StagedFileCleanup,
    cp_cancelled_before_start, cp_failed, resolve_remote_dst,
};
use crate::guest_exec::copy_io::{AsyncCpSink, AsyncCpSource};
use guesthouse_guest_exec::pax::PaxLimits;
use guesthouse_guest_exec::{CpResult, ExecError};
use std::io::{self, Read};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{RecvTimeoutError, SyncSender, sync_channel};
use std::thread::{self, JoinHandle};
use std::time::Duration;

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
    TooLarge(String),
}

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
    let reader = LimitedReader { inner: file, left: limits.max_bytes, passed: passed.clone() };
    within(limits, options, &passed, || {
        match AsyncCpSource::from_reader(reader, options.cancel.clone(), options.timing.look) {
            Ok(source) => run_cp_put_with_async_source(connector, source, &remote_dst, Some(size), options).0,
            Err(result) => result,
        }
    })
}

pub(crate) fn run_cp_get_anchored(
    connector: &dyn GuestConnector,
    remote_src: &str,
    dir: AnchoredDir,
    name: &str,
    limits: CopyLimits,
    options: &CpOptions,
) -> LimitedCopy {
    if remote_src.is_empty() {
        return LimitedCopy::Ended(cp_failed(
            ExecError::StartFailed,
            "The remote source path cannot be empty.",
        ));
    }
    let file = AnchoredFileSink::with_cleanup(dir, name.to_owned(), StagedFileCleanup::new(), None);
    let passed = Arc::new(AtomicBool::new(false));
    let sink = BoundedCpSink { inner: file, left: limits.max_bytes, passed: passed.clone() };
    within(limits, options, &passed, || {
        match AsyncCpSink::from_sink(sink, options.cancel.clone(), options.timing.look) {
            Ok(sink) => run_cp_get_with_async_sink(connector, remote_src, sink, options).0,
            Err(result) => result,
        }
    })
}

/// Uploads a handle-confined MCP source folder recursively with strict entry/byte/hidden/timeout limits.
pub(crate) fn run_cp_dir_put_mcp(
    connector: &dyn GuestConnector,
    opened: OpenedLocalDir,
    remote_dst: &str,
    allow_hidden: bool,
    limits: CopyLimits,
    options: &CpOptions,
) -> DirCopyOutcome {
    let effective_dst = match &opened.basename {
        Some(base) => match resolve_remote_dst(remote_dst, base, connector.path_style()) {
            Ok(path) => path,
            Err(message) => return DirCopyOutcome::Invalid(message),
        },
        None => {
            if !has_concrete_leaf(remote_dst) {
                return DirCopyOutcome::Invalid(
                    "guest_path has to name a destination folder when host_path is '.'.".into(),
                );
            }
            remote_dst.to_owned()
        }
    };
    let pax_limits = PaxLimits::for_mcp(limits.max_bytes, allow_hidden);
    within_dir(limits, options, || {
        run_cp_dir_put_opened(connector, opened, &effective_dst, pax_limits, true, options)
    })
}

/// Downloads a guest folder recursively into a handle-anchored MCP parent folder with strict limits.
pub(crate) fn run_cp_dir_get_mcp(
    connector: &dyn GuestConnector,
    remote_src: &str,
    dir: AnchoredDir,
    name: &str,
    allow_hidden: bool,
    limits: CopyLimits,
    options: &CpOptions,
) -> DirCopyOutcome {
    if remote_src.is_empty() {
        return DirCopyOutcome::Invalid("The remote source path cannot be empty.".into());
    }
    let pax_limits = PaxLimits::for_mcp(limits.max_bytes, allow_hidden);
    within_dir(limits, options, || {
        run_cp_dir_get_anchored(connector, remote_src, dir, name, pax_limits, options)
    })
}

fn within_dir(
    limits: CopyLimits,
    options: &CpOptions,
    copy: impl FnOnce() -> DirCopyOutcome,
) -> DirCopyOutcome {
    if options.cancel.load(Ordering::Acquire) {
        return DirCopyOutcome::Ended(cp_cancelled_before_start());
    }
    let clock = match Watchdog::start(limits.timeout, options.cancel.clone()) {
        Ok(clock) => clock,
        Err(error) => return DirCopyOutcome::Ended(cp_failed(ExecError::StartFailed, error.to_string())),
    };
    let outcome = copy();
    let time_was_up = clock.stop();
    match outcome {
        DirCopyOutcome::Ended(result) if time_was_up => DirCopyOutcome::Ended(as_timeout(result)),
        other => other,
    }
}

fn within(
    limits: CopyLimits,
    options: &CpOptions,
    passed: &AtomicBool,
    copy: impl FnOnce() -> CpResult,
) -> LimitedCopy {
    if options.cancel.load(Ordering::Acquire) {
        return LimitedCopy::Ended(cp_cancelled_before_start());
    }
    let clock = match Watchdog::start(limits.timeout, options.cancel.clone()) {
        Ok(clock) => clock,
        Err(error) => return LimitedCopy::Ended(cp_failed(ExecError::StartFailed, error.to_string())),
    };
    let result = copy();
    let time_was_up = clock.stop();
    if passed.load(Ordering::Acquire) {
        let limit = too_large(limits.max_bytes);
        return LimitedCopy::TooLarge(match result.message.filter(|text| !text.trim().is_empty()) {
            Some(more) => format!("{limit} {more}"),
            None => limit,
        });
    }
    LimitedCopy::Ended(if time_was_up { as_timeout(result) } else { result })
}

fn too_large(max_bytes: u64) -> String {
    let limit = if max_bytes >= BYTES_PER_MIB && max_bytes.is_multiple_of(BYTES_PER_MIB) {
        format!("{} MiB", max_bytes / BYTES_PER_MIB)
    } else {
        format!("{max_bytes} bytes")
    };
    format!("The file is larger than the copy limit of {limit}.")
}

fn as_timeout(mut result: CpResult) -> CpResult {
    if result.error != Some(ExecError::Cancelled) {
        return result;
    }
    result.error = Some(ExecError::Timeout);
    let said = result.message.take().unwrap_or_default();
    let more = said.strip_prefix(WAS_CANCELLED).unwrap_or(&said).trim();
    result.message = Some(if more.is_empty() { TIME_WAS_UP.into() } else { format!("{TIME_WAS_UP} {more}") });
    result
}

struct Watchdog {
    done: SyncSender<()>,
    thread: JoinHandle<bool>,
}

impl Watchdog {
    fn start(timeout: Duration, cancel: Arc<AtomicBool>) -> io::Result<Self> {
        let (done, ended) = sync_channel::<()>(0);
        let thread = thread::Builder::new().name("cp-timeout".into()).spawn(move || {
            ended.recv_timeout(timeout) == Err(RecvTimeoutError::Timeout)
                && cancel.compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire).is_ok()
        })?;
        Ok(Self { done, thread })
    }

    fn stop(self) -> bool {
        drop(self.done);
        self.thread.join().unwrap_or(false)
    }
}

struct LimitedReader<R> {
    inner: R,
    left: u64,
    passed: Arc<AtomicBool>,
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
