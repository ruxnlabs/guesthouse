//! The command's side of a capture, which goes on in a thread of its own.
//!
//! The command never waits for Lens beyond the limits here: the capture gets a moment to start, and that is
//! not taken from the command's own time, and the result goes out in time without what isn't ready. A capture
//! that is late goes on to its end by itself, and nobody hears of it.

use super::etw_parse::EtwDropStats;
use super::hang::{CapturedThread, Trigger};
use super::report::{Missing, VM_LABEL, finalize_result, make_run_id};
use guesthouse_guest_exec::{ClockSync, ExecError, ExecResultPayload, LensMode, LensOpen};
use guesthouse_lens_capture::FrameProfileReport;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, TryRecvError, channel};
use std::thread;
use std::time::{Duration, Instant};

/// How long the command waits for the capture to start.
pub const START_FOR: Duration = Duration::from_millis(500);
/// How often the capture hears which processes there are.
pub const LOOK_EVERY: Duration = Duration::from_millis(250);
/// How long the result waits for the capture's data if no limit of the command's is nearer.
const FINISH_FOR: Duration = Duration::from_secs(10);
/// While it waits, how often it looks whether the host wants the result sooner.
const LOOK: Duration = Duration::from_millis(20);
/// The most captures there are at a time, with those that are late.
const MOST: usize = 16;

pub const NOT_STARTED: &str = "the capture can't be started";
pub const TOO_MANY: &str = "too many captures run, so this command got none";
pub const TOO_LATE: &str = "the capture's data was not ready in time, so it was left out";
pub const DISABLED_BY_PEER: &str =
    "Lens capture is disabled in this agent because another Guesthouse agent owns it";

static RUNNING: AtomicUsize = AtomicUsize::new(0);
static DISABLED: AtomicBool = AtomicBool::new(false);

/// Disables or enables Lens captures in this process. Set to `true` by the full agent in mixed
/// mode when `agent-v2` already holds the shared serial/Lens ownership guard so TCP V1 requests
/// cannot contend for ETW sessions or volatile `LocalDumps` keys.
pub fn set_disabled(disabled: bool) {
    DISABLED.store(disabled, Ordering::SeqCst);
}

/// Whether Lens captures are disabled in this process because another agent instance owns them.
pub fn is_disabled() -> bool {
    DISABLED.load(Ordering::SeqCst)
}

/// Waits up to `within` for active detached Lens capture threads to finish dropping their ETW and
/// `LocalDumps` leases during an orderly agent shutdown. Returns `true` when all captures ended.
pub fn drain(within: Duration) -> bool {
    let until = Instant::now().checked_add(within);
    while RUNNING.load(Ordering::SeqCst) > 0 {
        let Some(until) = until else {
            thread::sleep(LOOK);
            continue;
        };
        let remaining = until.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        thread::sleep(remaining.min(LOOK));
    }
    RUNNING.load(Ordering::SeqCst) == 0
}

#[cfg(test)]
static TEST_STATE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Serializes unit tests that touch the process-wide `DISABLED` / `RUNNING` Lens atomics.
#[cfg(test)]
pub(crate) fn lock_test_state() -> std::sync::MutexGuard<'static, ()> {
    TEST_STATE_LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Starts a [`LensRun`] for an exec request when Lens is enabled (`mode != Off`). If Lens is
/// disabled in this process because another agent owns the shared ETW/`LocalDumps` resources,
/// `make_capture` is never called and the returned [`LensRun`] reports [`DISABLED_BY_PEER`].
pub fn start_for_request<F>(
    lens: Option<&LensOpen>,
    result_by: Option<Instant>,
    make_capture: impl FnOnce(LensOpen) -> F,
) -> Option<LensRun>
where
    F: FnOnce(&Ears) + Send + 'static,
{
    let cfg = lens.filter(|cfg| cfg.mode != LensMode::Off)?.clone();
    if is_disabled() {
        return Some(LensRun::disabled(result_by));
    }
    Some(LensRun::start(result_by, make_capture(cfg)))
}

/// What the capture hears of the command.
#[derive(Debug)]
pub enum Word {
    /// The command starts now, and has until then.
    Starts { time_up: Option<Instant> },
    /// Windows made this process in the command's job.
    New { pid: u32, born: u64 },
    /// The job reported this process gone at this counter reading.
    #[cfg(windows)]
    Left { pid: u32, at: u64 },
    /// The processes in the command's job, and the processor time that all of them took so far, in 100 ns.
    Seen { pids: Vec<u32>, cpu_100ns: u64 },
    /// What the worker said of the command's threads, or why it said nothing. The capture asked for it.
    Stacks { trigger: Trigger, threads: Result<Vec<CapturedThread>, &'static str> },
    /// The command ended like this, and the data has to be there by then.
    Over { exit_code: Option<i64>, error: Option<ExecError>, until: Instant },
    /// Nobody waits for the data any more.
    Dropped,
}

/// The capture's ends of the channels.
pub struct Ears {
    pub words: Receiver<Word>,
    /// For what the capture has done beside itself.
    pub own: Sender<Word>,
    ready: Sender<()>,
    /// Only what Lens has in a result counts of this.
    data: Sender<Box<ExecResultPayload>>,
}

impl Ears {
    pub fn is_ready(&self) {
        let _ = self.ready.send(());
    }

    pub fn say(&self, data: Box<ExecResultPayload>) {
        let _ = self.data.send(data);
    }
}

pub struct LensRun {
    words: Sender<Word>,
    ready: Receiver<()>,
    data: Receiver<Box<ExecResultPayload>>,
    start_by: Instant,
    next_look: Instant,
    /// By when the result has to go out for the command's limit, and for a CANCEL.
    limits: [Option<Instant>; 2],
    /// Why there is no capture.
    missing: Option<&'static str>,
}

impl LensRun {
    fn missing(result_by: Option<Instant>, why: &'static str) -> Self {
        let ((words, _words_in), (_ready_out, ready), (_data_out, data)) = (channel(), channel(), channel());
        let now = Instant::now();
        Self {
            words,
            ready,
            data,
            start_by: now + START_FOR,
            next_look: now,
            limits: [result_by, None],
            missing: Some(why),
        }
    }

    fn disabled(result_by: Option<Instant>) -> Self {
        Self::missing(result_by, DISABLED_BY_PEER)
    }

    /// Runs `capture` in a thread. `result_by` is when the host has to have the command's result.
    pub fn start(result_by: Option<Instant>, capture: impl FnOnce(&Ears) + Send + 'static) -> Self {
        Self::start_with_hook(result_by, capture, || {})
    }

    fn start_with_hook(
        result_by: Option<Instant>,
        capture: impl FnOnce(&Ears) + Send + 'static,
        after_take: impl FnOnce(),
    ) -> Self {
        if is_disabled() {
            return Self::disabled(result_by);
        }
        let Some(place) = Place::take() else {
            return Self::missing(result_by, TOO_MANY);
        };
        after_take();
        // `SeqCst` store-load fence against `set_disabled(true)` + `drain()`: either `drain()`
        // sees our `RUNNING` increment from `Place::take()` and waits, or this re-check sees
        // `DISABLED` and drops `place` before spawning a capture thread.
        if is_disabled() {
            drop(place);
            return Self::disabled(result_by);
        }
        let ((words, words_in), (ready_out, ready), (data_out, data)) = (channel(), channel(), channel());
        let ears = Ears { words: words_in, own: words.clone(), ready: ready_out, data: data_out };
        let run = move || {
            let _place = place;
            capture(&ears);
        };
        let started = thread::Builder::new().name("lens".to_owned()).spawn(run);
        let missing = started.is_err().then_some(NOT_STARTED);
        let now = Instant::now();
        let limits = [result_by, None];
        Self { words, ready, data, start_by: now + START_FOR, next_look: now, limits, missing }
    }

    /// Whether a capture thread is actually running for this command.
    pub fn is_active(&self) -> bool {
        self.missing.is_none()
    }

    /// Whether the command can start, as the capture has or took too long for it.
    pub fn lets_start(&self) -> bool {
        self.ready.try_recv() != Err(TryRecvError::Empty) || Instant::now() >= self.start_by
    }

    pub fn command_starts(&self, time_up: Option<Instant>) {
        self.say(Word::Starts { time_up });
    }

    /// Record the time at the completion port, before any delays on the capture thread.
    #[cfg(windows)]
    pub fn hears_of_changes(&self) -> impl Fn(u32, bool) + Send + 'static {
        let words = self.words.clone();
        move |pid, joined| {
            let word = if joined {
                Word::New { pid, born: super::processes::birth_or_arrival(pid) }
            } else {
                Word::Left { pid, at: super::clock::query_qpc() }
            };
            drop(words.send(word));
        }
    }

    pub fn next_look(&self) -> Instant {
        self.next_look
    }

    pub fn saw(&mut self, pids: Vec<u32>, cpu_100ns: u64) {
        self.next_look = Instant::now() + LOOK_EVERY;
        self.say(Word::Seen { pids, cpu_100ns });
    }

    /// The host cancelled the command, and has to have the result by then.
    pub fn result_by(&mut self, until: Instant) {
        self.limits[1].get_or_insert(until);
    }

    /// The command ended. The capture works out its data from here on, while the command is cleaned up after.
    pub fn over(&mut self, exit_code: Option<i64>, error: Option<ExecError>) {
        self.limits[0] = Some(self.until(Instant::now()));
        self.say(Word::Over { exit_code, error, until: self.until(Instant::now()) });
    }

    fn until(&self, now: Instant) -> Instant {
        self.limits.iter().flatten().fold(now + FINISH_FOR, |until, &limit| until.min(limit))
    }

    /// Puts the data in the result once it is there, or says in it that it is missing. `host_wants_by` says by
    /// when a host that no longer waits for the command has to have the result.
    pub fn finish(mut self, result: &mut ExecResultPayload, host_wants_by: impl Fn() -> Option<Instant>) {
        let mut why = self.missing.unwrap_or(TOO_LATE);
        loop {
            if let Some(until) = host_wants_by() {
                self.result_by(until);
            }
            let left = self.until(Instant::now()).saturating_duration_since(Instant::now());
            match self.data.recv_timeout(left.min(LOOK)) {
                Ok(data) => return take_lens(result, *data),
                Err(RecvTimeoutError::Timeout) if !left.is_zero() => {}
                Err(RecvTimeoutError::Timeout) => break,
                Err(RecvTimeoutError::Disconnected) => {
                    why = self.missing.unwrap_or(NOT_STARTED);
                    break;
                }
            }
        }
        without_data(result, why);
    }

    fn say(&self, word: Word) {
        // A capture that is gone already needs no word.
        let _ = self.words.send(word);
    }
}

impl Drop for LensRun {
    fn drop(&mut self) {
        self.say(Word::Dropped);
    }
}

/// What Lens has in a result, from one result to the other.
fn take_lens(to: &mut ExecResultPayload, from: ExecResultPayload) {
    to.lens = from.lens;
}

/// Says in the result why it has no data, with what the exit code alone says.
fn without_data(result: &mut ExecResultPayload, why: &str) {
    finalize_result(
        &make_run_id(),
        VM_LABEL,
        guesthouse_guest_exec::LensOpen::DEFAULT_SLOW_FRAME_MS,
        ClockSync::default(),
        &FrameProfileReport::default(),
        None,
        None,
        None,
        EtwDropStats::default(),
        Missing { notes: &[why], is_blind: true },
        result,
    );
    // No clock was read.
    if let Some(lens) = &mut result.lens {
        lens.clock_sync = None;
    }
}

/// One of the places for a capture.
struct Place;

impl Place {
    fn take() -> Option<Self> {
        // Counted first, so that two at once can't both have the last place.
        let place = Self;
        (RUNNING.fetch_add(1, Ordering::SeqCst) < MOST).then_some(place)
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        RUNNING.fetch_sub(1, Ordering::SeqCst);
    }
}

#[cfg(test)]
#[path = "run_tests.rs"]
mod tests;
