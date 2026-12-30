//! What a command's worker passes on to the agent, and when, with no I/O.
//!
//! The program's two outputs are read by a thread each, one thread writes its input if it has one, one
//! writes to the agent, one listens to it, one waits for the program's end, and the worker's first thread
//! sees the command through. They meet here. Of the output no more than [`MOST_QUEUED`] waits here, so a
//! program whose reader stands still has to wait, and it is the only one that does.
//!
//! Of the input no more waits here than the host has credit for, which only comes back once the program's
//! pipe took a piece. So the thread that listens never waits for a place, and a program that doesn't read
//! holds up neither a CANCEL nor its own output.

use super::control::lock;
use super::frames::STREAM;
use guesthouse_guest_exec::{
    CreditError, CreditPayload, CreditWindow, ExecError, FrameType, MAX_PAYLOAD_LEN, encode_frame,
};
use std::collections::VecDeque;
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

/// Two pieces of the biggest size: one can be read while the other is written.
const MOST_QUEUED: usize = 2 * MAX_PAYLOAD_LEN;
/// Standard output and standard error.
const OUTPUTS: usize = 2;
/// How long the last output of a command that was ended waits for credit. The host has asked for the
/// end, or is waiting for a time limit, so it isn't kept waiting for a reader that stands still.
pub const LAST_OUTPUT_FOR: Duration = Duration::from_secs(1);
/// An output whose reader waits for it this long in vain, once all of the command's processes are gone, is
/// held open by a process elsewhere that was handed it. A reader that waits for a place here isn't one.
const QUIET_FOR: Duration = Duration::from_millis(500);

/// Why the command's first thread goes on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum End {
    /// The program ended by itself.
    Ended,
    /// It has to end now, for this.
    Stopped(ExecError),
    /// The agent is gone or broke the rules, so nobody hears of this command any more.
    Unheard,
}

/// What became of the output that was left when all of the command's processes were gone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rest {
    /// Both outputs came to their end, and all of it went out.
    Sent,
    /// All that came went out, but a process elsewhere holds an output open, so its end was never seen.
    HeldOpen,
    /// Some of it is left, as the command has to be over.
    LeftOut,
}

struct Piece {
    kind: FrameType,
    bytes: Vec<u8>,
    /// How much of it went out.
    sent: usize,
}

#[derive(Default)]
struct State {
    window: CreditWindow,
    output: VecDeque<Piece>,
    queued: usize,
    /// How many readers have a piece in their hands that isn't in the queue yet.
    holding: usize,
    /// When the last of them got rid of it, and went back to its output.
    last: Option<Instant>,
    /// How many of the outputs came to their end.
    outputs_ended: usize,
    ended: bool,
    /// Windows couldn't say when the program ends.
    lost: bool,
    cancelled: bool,
    unheard: bool,
    /// What came for the program's input and wasn't taken by the thread that writes it.
    stdin: VecDeque<Vec<u8>>,
    /// Nothing comes after what is there of the input.
    stdin_eof: bool,
    /// No input is wanted any more.
    stdin_closed: bool,
    /// How much of the input was written since the agent was last told.
    stdin_credit: u32,
    /// Whether to say that only output is left.
    says_ended: bool,
    /// No output is taken any more.
    deaf: bool,
    /// Whether the last frame that was handed out is still being written.
    writing: bool,
    result: Option<Vec<u8>>,
    result_taken: bool,
}

impl State {
    /// Drops what is left of the input. What is dropped gets no credit, and neither does what was written
    /// and not said yet: nobody is to send more.
    fn close_stdin(&mut self) {
        self.stdin_closed = true;
        self.stdin.clear();
        self.stdin_credit = 0;
    }
}

#[derive(Default)]
pub struct Flow {
    state: Mutex<State>,
    changed: Condvar,
}

impl Flow {
    /// One whose host takes so much at first.
    pub fn with_window(window: u32) -> Self {
        let window = CreditWindow::with_initial(window);
        Self { state: Mutex::new(State { window, ..State::default() }), changed: Condvar::new() }
    }

    fn change<T>(&self, change: impl FnOnce(&mut State) -> T) -> T {
        let changed = change(&mut lock(&self.state));
        self.changed.notify_all();
        changed
    }

    fn wait<'a>(&self, state: MutexGuard<'a, State>, until: Option<Instant>) -> MutexGuard<'a, State> {
        let Some(until) = until else {
            return self.changed.wait(state).unwrap_or_else(PoisonError::into_inner);
        };
        let left = until.saturating_duration_since(Instant::now());
        self.changed.wait_timeout(state, left).unwrap_or_else(PoisonError::into_inner).0
    }

    /// Takes a piece of output once there is a place for it. False when none is wanted any more.
    pub fn push(&self, kind: FrameType, bytes: &[u8]) -> bool {
        let mut state = lock(&self.state);
        state.holding += 1;
        while !state.deaf && !state.unheard && state.queued >= MOST_QUEUED {
            state = self.wait(state, None);
        }
        state.holding -= 1;
        let is_wanted = !state.deaf && !state.unheard;
        if is_wanted {
            state.queued += bytes.len();
            state.last = Some(Instant::now());
            state.output.push_back(Piece { kind, bytes: bytes.to_vec(), sent: 0 });
        }
        drop(state);
        self.changed.notify_all();
        is_wanted
    }

    /// Takes a piece of the program's input, or its end if it is empty. It never waits, and what comes after
    /// the end or once no input is wanted is dropped.
    pub fn push_stdin(&self, bytes: &[u8]) {
        self.change(|state| {
            if state.stdin_closed || state.stdin_eof {
                return;
            }
            if bytes.is_empty() {
                state.stdin_eof = true;
            } else {
                state.stdin.push_back(bytes.to_vec());
            }
        });
    }

    /// The next piece to write to the program, once there is one. `None` is the end of its input.
    pub fn next_stdin(&self) -> Option<Vec<u8>> {
        let mut state = lock(&self.state);
        loop {
            if state.stdin_closed || state.unheard {
                return None;
            }
            if let Some(piece) = state.stdin.pop_front() {
                return Some(piece);
            }
            if state.stdin_eof {
                return None;
            }
            state = self.wait(state, None);
        }
    }

    /// So much of the input went to the program, so the host may send as much again.
    pub fn stdin_written(&self, bytes: u32) {
        self.change(|state| {
            if !state.deaf && !state.stdin_closed && !state.unheard {
                state.stdin_credit = state.stdin_credit.saturating_add(bytes);
            }
        });
    }

    /// The program takes no input any more. Whoever waits to write some to it goes on.
    pub fn stop_stdin(&self) {
        self.change(State::close_stdin);
    }

    /// One of the outputs came to its end.
    pub fn output_ended(&self) {
        self.change(|state| state.outputs_ended += 1);
    }

    /// The program ended.
    pub fn program_ended(&self) {
        self.change(|state| state.ended = true);
    }

    /// Nobody knows whether the program runs, so the command has to be ended.
    pub fn program_lost(&self) {
        self.change(|state| state.lost = true);
    }

    pub fn grant(&self, bytes: u32) -> Result<(), CreditError> {
        self.change(|state| state.window.grant(bytes))
    }

    pub fn cancel(&self) {
        self.change(|state| state.cancelled = true);
    }

    /// The agent is gone.
    pub fn unheard(&self) {
        self.change(|state| {
            state.unheard = true;
            state.close_stdin();
        });
    }

    /// Why the command has to end now, if it does. One that didn't start by then doesn't start.
    pub fn has_to_end(&self, time_up: Option<Instant>) -> Option<End> {
        has_to_end(&lock(&self.state), time_up)
    }

    /// Waits until the program ends or has to.
    pub fn wait_for_end(&self, time_up: Option<Instant>) -> End {
        let mut state = lock(&self.state);
        loop {
            // First, as one that ended just before its time was up has an exit code.
            if state.ended && !state.unheard {
                return End::Ended;
            }
            if let Some(end) = has_to_end(&state, time_up) {
                return end;
            }
            state = self.wait(state, time_up);
        }
    }

    pub fn was_cancelled(&self) -> bool {
        lock(&self.state).cancelled
    }

    /// Says that all of the command's processes are gone, and waits until the rest of the output went
    /// out: what is queued, what the readers still hold, and what is left in the program's pipes.
    ///
    /// The time limit was the command's own, so a slow reader has all the time it wants after that,
    /// unless it is `hurried` or the host cancels.
    pub fn send_rest(&self, hurried: bool) -> Rest {
        let gone = Instant::now();
        let mut until = hurried.then(|| gone + LAST_OUTPUT_FOR);
        let mut state = lock(&self.state);
        state.says_ended = true;
        state.close_stdin();
        self.changed.notify_all();
        loop {
            let now = Instant::now();
            if state.unheard {
                return Rest::LeftOut;
            }
            let quiet_at = quiet_at(&state, gone);
            if quiet_at.is_some() && state.outputs_ended >= OUTPUTS {
                return Rest::Sent;
            }
            if quiet_at.is_some_and(|quiet_at| now >= quiet_at) {
                return Rest::HeldOpen;
            }
            if state.cancelled && until.is_none() {
                until = Some(now + LAST_OUTPUT_FOR);
            }
            if until.is_some_and(|until| now >= until) {
                return Rest::LeftOut;
            }
            state = self.wait(state, [until, quiet_at].into_iter().flatten().min());
        }
    }

    /// Hands in the RESULT's frame, which goes out next, and waits until it did or `until`. Output that
    /// is left is dropped.
    pub fn finish(&self, result: Vec<u8>, until: Instant) -> bool {
        let mut state = lock(&self.state);
        state.deaf = true;
        state.output.clear();
        state.close_stdin();
        state.result = Some(result);
        self.changed.notify_all();
        loop {
            if state.result_taken && !state.writing {
                return true;
            }
            if state.unheard || Instant::now() >= until {
                return false;
            }
            state = self.wait(state, Some(until));
        }
    }

    /// The next frame to write, once the last one is written. `None` means that there won't be any.
    pub fn next_to_write(&self) -> Option<Vec<u8>> {
        let mut state = lock(&self.state);
        state.writing = false;
        self.changed.notify_all();
        loop {
            if state.unheard || state.result_taken {
                return None;
            }
            if let Some(frame) = take_next(&mut state) {
                state.writing = true;
                drop(state);
                self.changed.notify_all();
                return Some(frame);
            }
            state = self.wait(state, None);
        }
    }
}

/// From when on an output that isn't at its end counts as held open, if nothing comes until then. `None`
/// while there is output that has to go out first, be it queued or in a reader's hands: that waits for the
/// host's credit, which takes as long as it takes.
fn quiet_at(state: &State, gone: Instant) -> Option<Instant> {
    let is_all_out = state.output.is_empty() && !state.writing && state.holding == 0;
    is_all_out.then(|| state.last.map_or(gone, |last| last.max(gone)) + QUIET_FOR)
}

fn has_to_end(state: &State, time_up: Option<Instant>) -> Option<End> {
    if state.unheard {
        Some(End::Unheard)
    } else if state.lost {
        Some(End::Stopped(ExecError::ConnectionLost))
    } else if state.cancelled {
        Some(End::Stopped(ExecError::Cancelled))
    } else {
        let time_is_up = time_up.is_some_and(|time_up| Instant::now() >= time_up);
        time_is_up.then_some(End::Stopped(ExecError::Timeout))
    }
}

/// The words that need no credit first, so that neither waits behind output that does, and the RESULT last.
fn take_next(state: &mut State) -> Option<Vec<u8>> {
    let frame = |kind, bytes: &[u8]| encode_frame(kind, STREAM, bytes).expect("it is no more than a frame's");
    if std::mem::take(&mut state.says_ended) {
        return Some(frame(FrameType::Data, &[]));
    }
    if state.stdin_credit > 0 {
        let credit = CreditPayload(std::mem::take(&mut state.stdin_credit));
        return Some(frame(FrameType::Credit, &credit.encode()));
    }
    let State { window, output, queued, result, result_taken, .. } = state;
    let Some(piece) = output.front_mut() else {
        let result = result.take()?;
        *result_taken = true;
        return Some(result);
    };
    let rest = &piece.bytes[piece.sent..];
    let length = rest.len().min(window.left() as usize).min(MAX_PAYLOAD_LEN);
    if length == 0 || window.consume(length).is_err() {
        return None;
    }
    let next = frame(piece.kind, &rest[..length]);
    piece.sent += length;
    *queued -= length;
    if piece.sent == piece.bytes.len() {
        output.pop_front();
    }
    Some(next)
}

#[cfg(test)]
#[path = "flow_tests.rs"]
mod tests;
