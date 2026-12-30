//! The time that a request has, from when it was asked for.

use crate::guest_exec::client::ExecOptions;
use crate::guest_exec::connect::WireMode;
use crate::guest_exec::copy_fs::cp_failed;
use crate::guest_exec::v2_client::encode_open_for_mode;
use guesthouse_guest_exec::{CpResult, ExecError, ExecOpen, ExecResult, OpenKind};
use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{RecvTimeoutError, SyncSender, sync_channel};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub(crate) const UP_BEFORE_START: &str = "The time was up. Nothing was started.";

/// Cancels a request whose time is up, unless somebody else cancelled it first.
pub(crate) struct Clock {
    done: SyncSender<()>,
    thread: JoinHandle<bool>,
}

impl Clock {
    pub(crate) fn start(timeout: Duration, cancel: Arc<AtomicBool>) -> io::Result<Self> {
        let (done, ended) = sync_channel::<()>(0);
        let thread = thread::Builder::new().name("guest-timeout".into()).spawn(move || {
            ended.recv_timeout(timeout) == Err(RecvTimeoutError::Timeout)
                && cancel.compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire).is_ok()
        })?;
        Ok(Self { done, thread })
    }

    /// Whether it was the one that cancelled the request.
    pub(crate) fn stop(self) -> bool {
        drop(self.done);
        self.thread.join().unwrap_or(false)
    }
}

/// How long a try that is under way when the wait is over still has. It may be the one that comes through.
const LAST_TRY: Duration = Duration::from_secs(2);
const NOT_IN_THE_WAIT: &str = "The guest's agent didn't answer while it was waited for. Nothing was started.";

fn wait_left(until: Instant) -> Duration {
    until.saturating_duration_since(Instant::now()) + LAST_TRY
}

/// The time that a command has. A time no clock reaches is none.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Time {
    /// From when it was asked for, with all in it that comes before it.
    Until(Option<Instant>),
    /// Its own from when it is sent. Before that it is waited for the agent, until then.
    OnceThere(Option<Instant>),
}

impl Time {
    pub(crate) fn of(command: &ExecOpen, options: &ExecOptions) -> Self {
        let begun = options.begun.unwrap_or_else(Instant::now);
        match options.wait {
            Some(wait) => Self::OnceThere(Instant::now().checked_add(wait)),
            None => {
                Self::Until(command.timeout_ms.and_then(|ms| begun.checked_add(Duration::from_millis(ms))))
            }
        }
    }

    /// What is left of the command's own time before it is sent.
    pub(crate) fn left(self) -> Option<Duration> {
        let Self::Until(until) = self else { return None };
        until.map(|until| until.saturating_duration_since(Instant::now()))
    }
}

/// One try of a command. Until its OPEN goes out the clock ends whatever the try waits for, and from then on the
/// guest does that, by the time that the OPEN tells it.
pub(crate) struct Try<'a> {
    command: &'a ExecOpen,
    mode: WireMode,
    time: Time,
    clock: Option<Clock>,
    drop_lens: bool,
}

impl<'a> Try<'a> {
    pub(crate) fn start(
        command: &'a ExecOpen,
        mode: WireMode,
        time: Time,
        cancel: &Arc<AtomicBool>,
    ) -> Result<Self, ExecResult> {
        if time.left().is_some_and(|left| left.is_zero()) {
            return Err(up_before_start());
        }
        let left = match time {
            Time::Until(_) => time.left(),
            Time::OnceThere(until) => until.map(wait_left),
        };
        let clock = left.map(|left| Clock::start(left, cancel.clone())).transpose();
        let clock = clock.map_err(|error| ExecResult::failed(ExecError::StartFailed, error.to_string()))?;
        Ok(Self { command, mode, time, clock, drop_lens: false })
    }

    pub(crate) fn set_mode(&mut self, mode: WireMode) {
        self.mode = mode;
    }

    pub(crate) fn clear_lens(&mut self) {
        self.drop_lens = true;
    }

    /// The payload of the OPEN, which is to go out now, and the time in it.
    pub(crate) fn open(&mut self) -> Result<(Vec<u8>, Option<Duration>), ExecResult> {
        if self.clock.take().is_some_and(Clock::stop) {
            return Err(self.cut_short());
        }
        let left = self.time.left().map(|left| u64::try_from(left.as_millis()).unwrap_or(u64::MAX));
        let timeout_ms = left.or(self.command.timeout_ms);
        if timeout_ms == Some(0) {
            return Err(up_before_start());
        }
        let mut command = ExecOpen { timeout_ms, ..self.command.clone() };
        if self.drop_lens {
            command.lens = None;
        } else if let Some(lens) = command.lens.as_mut()
            && lens.host_t0_ns.is_none()
        {
            lens.host_t0_ns = Some(
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map_or(0, |d| u64::try_from(d.as_nanos()).unwrap_or(u64::MAX)),
            );
        }
        let open = OpenKind::Exec(command);
        let open = encode_open_for_mode(self.mode, &open)
            .map_err(|error| ExecResult::failed(ExecError::StartFailed, error.to_string()))?;
        Ok((open, timeout_ms.map(Duration::from_millis)))
    }

    /// What the try came to, which is that the time was up if the clock cut it short.
    pub(crate) fn end(mut self, result: ExecResult) -> ExecResult {
        let was_cut_short = self.clock.take().is_some_and(Clock::stop);
        if was_cut_short && result.error() == Some(ExecError::Cancelled) { self.cut_short() } else { result }
    }

    fn cut_short(&self) -> ExecResult {
        match self.time {
            Time::Until(_) => up_before_start(),
            Time::OnceThere(_) => ExecResult::failed(ExecError::AgentUnreachable, NOT_IN_THE_WAIT),
        }
    }
}

pub(crate) fn up_before_start() -> ExecResult {
    ExecResult::failed(ExecError::Timeout, UP_BEFORE_START)
}

/// Wait clock for one try of a copy until its OPEN is about to go out, matching [`Try`] for commands.
pub(crate) struct CopyWait {
    clock: Option<Clock>,
}

impl CopyWait {
    pub(crate) fn start(until: Option<Instant>, cancel: &Arc<AtomicBool>) -> Result<Self, CpResult> {
        let clock = until.map(|until| Clock::start(wait_left(until), cancel.clone())).transpose();
        let clock = clock.map_err(|error| cp_failed(ExecError::StartFailed, error.to_string()))?;
        Ok(Self { clock })
    }

    /// Stops the wait clock right before OPEN goes out, refusing to start if it already fired.
    pub(crate) fn open(&mut self) -> Result<(), CpResult> {
        if self.clock.take().is_some_and(Clock::stop) {
            return Err(cp_not_in_the_wait());
        }
        Ok(())
    }

    /// Stops the wait clock if still running and turns its cancellation into the wait-expired error.
    pub(crate) fn end(mut self, result: CpResult) -> CpResult {
        let was_cut_short = self.clock.take().is_some_and(Clock::stop);
        if was_cut_short && result.error == Some(ExecError::Cancelled) {
            cp_not_in_the_wait()
        } else {
            result
        }
    }
}

fn cp_not_in_the_wait() -> CpResult {
    cp_failed(ExecError::AgentUnreachable, NOT_IN_THE_WAIT)
}
