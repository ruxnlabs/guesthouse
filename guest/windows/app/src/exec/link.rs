//! What one connection's threads share: the session, the streams that are at work, and the frames that
//! wait to be written. It is the Windows side of the Linux agent's link, and goes by the same rules.
//!
//! The thread that reads never waits for a command's output or for credit. It changes the state here and
//! wakes whom that concerns.
//!
//! All that waits to be written is bounded, however little the host reads:
//!
//! - A stream's output by its credit, and by [`MOST_QUEUED`] of its bytes that the writing thread didn't
//!   get to yet, which also keeps a loud stream from getting far ahead of the others.
//! - The streams that have any by their places. A stream keeps its own until its RESULT is written, and
//!   not only until the command is over, so nothing waits here for a stream without a place.
//! - What is refused, as it never has a place, by [`MOST_ANSWERS_QUEUED`].
//! - A copy's or a command's bytes from the host by the credit it was given for them, which only comes back
//!   once they are written. So the CREDITs that wait are few too: the host has to use one up before the next.
//!
//! Only the thread that passes a command's output on waits for the host to read. So a CANCEL and the
//! connection's end always get through.
//!
//! A new session has the old one's work ended before it is answered, so the old work takes no place
//! that the answer promises. If some of it can't be ended, there is no answer: the connection is over.
//!
//! What the host hears, and in which words, is [`wire`](super::wire)'s.

use super::control::{Control, Stop, lock, try_lock_until};
use super::wire::{Event, Protocol, Wire};
use guesthouse_guest_exec::{
    CpResultPayload, CreditPayload, ExecError, ExecResultPayload, Frame, FrameType, MAX_PAYLOAD_LEN,
    OpenKind, ResultPayload, SessionError, encode_frame,
};
use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError, TryLockError};
use std::time::{Duration, Instant};
use std::{fmt, io};

/// Two frames of the biggest size: one can be made while the other is written.
const MOST_QUEUED: usize = 2 * MAX_PAYLOAD_LEN;
/// What a queued frame takes beside its output, so a program that writes single bytes is bounded too.
const FRAME_COST: usize = 128;
/// The answers a host may leave unread while it goes on asking. Without a limit, a host that never
/// reads could fill the guest's memory.
const MOST_ANSWERS_QUEUED: usize = 1024;
/// A killed command is gone long before this. If one isn't, the connection is over.
const END_FOR: Duration = Duration::from_secs(10);
/// How long a connection that is closed already waits for what couldn't be ended. The agent gives way to
/// a newer one only after that.
const TRY_ON_FOR: Duration = Duration::from_secs(10);
/// For the last RESULTs, once the host closed its end for sending.
const WRITE_OUT_FOR: Duration = Duration::from_millis(500);

/// To whoever asks for something when an agent gives way to the next. Nothing was started, so the host may ask
/// the next one.
const GIVES_WAY: &str = "the guest's agent gives way to a new one";

/// Why nothing can be read any more, or not written.
type Over = io::Result<()>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Running,
    /// Its command is over, and its RESULT waits to be written.
    Answered,
    /// Its command can't be ended, so the connection is over.
    Stuck,
}

/// What a stream is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Job {
    Exec {
        /// Its input comes from the host. Otherwise it has none.
        stdin: bool,
    },
    /// A copy out of the guest.
    Get,
    /// A copy into it.
    Put,
}

impl Job {
    fn of(open: &OpenKind) -> Self {
        match open {
            OpenKind::Exec(open) => Self::Exec { stdin: open.stdin },
            OpenKind::CpGet(_) => Self::Get,
            OpenKind::CpPut(_) => Self::Put,
        }
    }

    /// Whether what the host sends is for it.
    fn takes_input(self) -> bool {
        matches!(self, Self::Exec { stdin: true } | Self::Put)
    }

    fn failed(self, error: ExecError, why: &str) -> ResultPayload {
        match self {
            Self::Exec { .. } => ResultPayload::failed_exec(error, why),
            Self::Get | Self::Put => {
                let (error, message) = (Some(error), Some(why.to_owned()));
                ResultPayload::Cp(CpResultPayload { error, message, ..Default::default() })
            }
        }
    }
}

/// A stream that has a place.
struct Work {
    /// Streams have the same numbers in every session, so work is known by a number of its own.
    number: u64,
    job: Job,
    control: Arc<Control>,
    phase: Phase,
    /// What waits to be written of its output, with [`FRAME_COST`] for each frame.
    queued: usize,
    /// What still comes of its output is thrown away.
    deaf: bool,
    cancelled_at: Option<Instant>,
}

/// What a frame in the queue is, and so what its writing frees.
enum Sort {
    /// A HELLO.
    Answer,
    /// The RESULT of a stream that never had a place. No work knows when the host cancelled it, so this does.
    Refused { stream_id: u32, cancelled_at: Option<Instant> },
    /// It counts as this much of its work's output.
    Output { stream_id: u32, number: u64, cost: usize },
    /// How much more the host may send, which only the session's books know of.
    Credit { stream_id: u32, number: u64 },
    /// The RESULT that gives its work's place back.
    Result { stream_id: u32, number: u64 },
}

struct Queued {
    bytes: Vec<u8>,
    sort: Sort,
}

struct State {
    session: Wire,
    /// By their streams.
    work: BTreeMap<u32, Work>,
    next_number: u64,
    queue: VecDeque<Queued>,
    /// The HELLOs and refusals in the queue, which are of no stream with a place.
    answers: usize,
    writing: bool,
    /// The host ever began a session.
    was_connected: bool,
    /// The highest number of an OPEN in this session, or 0 before the first.
    last_open: u32,
    /// Nothing new is begun.
    refuses: bool,
    /// The agent ends, so the connection is over with the host still there.
    leaves: bool,
    over: Option<Over>,
    /// The thread that writes has nothing more to do.
    closed: bool,
}

impl State {
    fn is_idle(&self) -> bool {
        self.work.is_empty() && self.queue.is_empty() && !self.writing
    }

    fn answer(&mut self, bytes: Vec<u8>) {
        self.answers += 1;
        self.queue.push_back(Queued { bytes, sort: Sort::Answer });
    }

    /// Queues the RESULT of a stream that is over in the session's books already.
    fn refuse(&mut self, stream_id: u32, bytes: Vec<u8>) -> Result<(), Broken> {
        if self.answers >= MOST_ANSWERS_QUEUED {
            return Err(Broken::HostDoesNotRead);
        }
        self.answers += 1;
        self.queue.push_back(Queued { bytes, sort: Sort::Refused { stream_id, cancelled_at: None } });
        Ok(())
    }

    /// Notes when the host cancelled a stream whose refusal still waits. The session has no use for that
    /// CANCEL, but the host forgets this stream like any other. The first one counts, as it does there.
    fn cancel_refused(&mut self, cancelled: u32) {
        for queued in &mut self.queue {
            if let Sort::Refused { stream_id, cancelled_at } = &mut queued.sort
                && *stream_id == cancelled
            {
                cancelled_at.get_or_insert_with(Instant::now);
            }
        }
    }

    fn greet(&mut self) {
        if let Some(hello) = self.session.greeting() {
            self.answer(hello);
        }
    }

    fn drop_queue(&mut self) {
        self.queue.clear();
        self.answers = 0;
    }

    fn work_of(&mut self, stream_id: u32, number: u64) -> Option<&mut Work> {
        self.work.get_mut(&stream_id).filter(|work| work.number == number)
    }

    fn has_work(&self, phase: Phase) -> bool {
        self.work.values().any(|work| work.phase == phase)
    }

    fn answer_work(&mut self, stream_id: u32, number: u64, bytes: Vec<u8>) {
        // Nobody is left to hear it if the stream's session is over.
        if self.session.sending_credit(stream_id).is_some() {
            self.queue.push_back(Queued { bytes, sort: Sort::Result { stream_id, number } });
        }
    }

    /// Takes the next frame out, and frees what it took. A stream that the host may not know of any more
    /// gives its place back like any other, but nothing of it goes out.
    fn take_next(&mut self) -> Option<Vec<u8>> {
        while let Some(Queued { bytes, sort }) = self.queue.pop_front() {
            if !self.is_forgotten(&sort) {
                self.free(sort);
                return Some(bytes);
            }
            self.free(sort);
        }
        None
    }

    fn is_forgotten(&mut self, sort: &Sort) -> bool {
        let cancelled_at = match *sort {
            Sort::Answer => None,
            Sort::Refused { cancelled_at, .. } => cancelled_at,
            Sort::Output { stream_id, number, .. }
            | Sort::Credit { stream_id, number }
            | Sort::Result { stream_id, number } => {
                self.work_of(stream_id, number).and_then(|work| work.cancelled_at)
            }
        };
        self.session.protocol().is_forgotten(cancelled_at)
    }

    fn free(&mut self, sort: Sort) {
        match sort {
            Sort::Answer | Sort::Refused { .. } => self.answers -= 1,
            Sort::Credit { .. } => {}
            Sort::Output { stream_id, number, cost } => {
                if let Some(work) = self.work_of(stream_id, number) {
                    work.queued -= cost;
                }
            }
            // Before it is written, as the host may open the next stream as soon as it reads this.
            Sort::Result { stream_id, number } => {
                if let Some(phase) = self.work_of(stream_id, number).map(|work| work.phase) {
                    self.session.finish(stream_id);
                    if phase == Phase::Answered {
                        self.work.remove(&stream_id);
                    }
                }
            }
        }
    }
}

fn cannot_end() -> io::Error {
    io::Error::other("a command's processes can't be ended")
}

/// The session can't go on. Only [`Link::start_over`] does from there, if the protocol has that.
#[derive(Debug)]
pub enum Broken {
    Session(SessionError),
    HostDoesNotRead,
}

impl fmt::Display for Broken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Session(error) => error.fmt(f),
            Self::HostDoesNotRead => f.write_str("the host asks for more and doesn't read the answers"),
        }
    }
}

pub struct Link {
    state: Mutex<State>,
    changed: Condvar,
    protocol: Protocol,
    /// Wait-free refusal latch raised before acquiring `state` when refusing new `OPEN`s so a
    /// timed-out `refuse_new_until` still blocks command acceptance.
    refuses: AtomicBool,
    /// Monotonic shutdown latch raised before acquiring `state` in `end_now_until` so a timed-out
    /// forced end still blocks command acceptance and cannot be cleared by `refuse_new(false)`.
    leaves: AtomicBool,
    /// Shared atomic shutdown flags from `Served` (`leaves`, `is_over`), attached when serving on
    /// a managed listener so new `OPEN`s are refused even if `Served.state` is contended.
    served_leaves: OnceLock<Arc<AtomicBool>>,
    served_is_over: OnceLock<Arc<AtomicBool>>,
    /// Shared listener `stop` flag so new `OPEN`s are refused immediately once `stop` is raised.
    stop: OnceLock<Arc<AtomicBool>>,
}

impl Link {
    /// Says a first HELLO, with a number of the agent's own, if the protocol has the agent do so.
    pub fn new(protocol: Protocol, max_streams: u32) -> Arc<Self> {
        let mut state = State {
            session: Wire::new(protocol, max_streams),
            work: BTreeMap::new(),
            next_number: 0,
            queue: VecDeque::new(),
            answers: 0,
            writing: false,
            was_connected: false,
            last_open: 0,
            refuses: false,
            leaves: false,
            over: None,
            closed: false,
        };
        state.greet();
        Arc::new(Self {
            state: Mutex::new(state),
            changed: Condvar::new(),
            protocol,
            refuses: AtomicBool::new(false),
            leaves: AtomicBool::new(false),
            served_leaves: OnceLock::new(),
            served_is_over: OnceLock::new(),
            stop: OnceLock::new(),
        })
    }

    pub fn protocol(&self) -> Protocol {
        self.protocol
    }

    /// Attaches shared `Served` shutdown signals (`leaves`, `is_over`) without acquiring `state`.
    pub fn attach_served(&self, leaves: Arc<AtomicBool>, is_over: Arc<AtomicBool>) {
        let _ = self.served_leaves.set(leaves);
        let _ = self.served_is_over.set(is_over);
    }

    /// Attaches the listener's shared `stop` signal without acquiring `state`.
    pub fn attach_stop(&self, stop: Arc<AtomicBool>) {
        let _ = self.stop.set(stop);
    }

    fn is_shutdown_refusing(&self) -> bool {
        self.leaves.load(Ordering::SeqCst)
            || self.served_leaves.get().is_some_and(|flag| flag.load(Ordering::SeqCst))
            || self.served_is_over.get().is_some_and(|flag| flag.load(Ordering::SeqCst))
            || self.stop.get().is_some_and(|flag| flag.load(Ordering::SeqCst))
    }

    fn is_refusing(&self, state: &State) -> bool {
        state.refuses || state.leaves || self.refuses.load(Ordering::SeqCst) || self.is_shutdown_refusing()
    }

    fn state(&self) -> MutexGuard<'_, State> {
        lock(&self.state)
    }

    /// Takes a frame from the host, and says what is to be run because of it.
    pub fn receive(self: &Arc<Self>, frame: Frame) -> Result<Option<(Ticket, OpenKind)>, Broken> {
        let mut state = self.state();
        if state.over.is_some() {
            return Ok(None);
        }
        let cancelled = (frame.kind == FrameType::Cancel).then_some(frame.stream_id);
        let opened = (frame.kind == FrameType::Open).then_some(frame.stream_id);
        let event = state.session.receive(frame).map_err(Broken::Session)?;
        if let Some(stream_id) = cancelled {
            state.cancel_refused(stream_id);
        }
        state.last_open = state.last_open.max(opened.unwrap_or(0));
        match event {
            Event::Connected { answer } => {
                state = self.end_work(state);
                // Otherwise the last session's work isn't over, or the connection is.
                if state.over.is_none() {
                    state.was_connected = true;
                    state.last_open = 0;
                    state.answer(answer);
                }
            }
            Event::Open { stream_id, open } if self.is_refusing(&state) => {
                state.session.finish(stream_id);
                let result = Job::of(&open).failed(ExecError::AgentUnreachable, GIVES_WAY);
                state.refuse(stream_id, self.protocol.result_frame(stream_id, &result))?;
            }
            Event::Open { stream_id, open } => {
                return Ok(Some((self.take_place(&mut state, stream_id, Job::of(&open)), open)));
            }
            Event::Refused { stream_id, answer } => state.refuse(stream_id, answer)?,
            Event::Credit { stream_id, bytes } => {
                if let Some(work) = state.work.get(&stream_id) {
                    work.control.granted(bytes);
                }
            }
            Event::Cancel { stream_id } => {
                if let Some(work) = state.work.get_mut(&stream_id) {
                    work.cancelled_at = Some(Instant::now());
                    work.control.stop(Stop::Cancelled);
                }
            }
            Event::Data { stream_id, bytes } => {
                // A command that wasn't asked for with an input has none, and neither has a copy out of the
                // guest. What comes for one gets no new credit, so it ends by itself.
                if let Some(work) = state.work.get(&stream_id).filter(|work| work.job.takes_input()) {
                    work.control.give(&bytes);
                }
            }
            Event::Dropped => {}
        }
        drop(state);
        self.changed.notify_all();
        Ok(None)
    }

    fn take_place(self: &Arc<Self>, state: &mut State, stream_id: u32, job: Job) -> Ticket {
        let number = state.next_number;
        state.next_number += 1;
        let control = Arc::new(Control::default());
        let (phase, window) = (Phase::Running, state.session.window());
        let (queued, deaf, cancelled_at) = (0, false, None);
        let work = Work { number, job, control: control.clone(), phase, queued, deaf, cancelled_at };
        state.work.insert(stream_id, work);
        Ticket { link: self.clone(), stream_id, number, job, control, window, finished: false }
    }

    /// Ends the session and its work, and says a HELLO with a new number.
    pub fn start_over(&self) {
        let mut state = self.state();
        state.session.disconnect();
        state = self.end_work(state);
        if state.over.is_none() {
            state.greet();
        }
        drop(state);
        self.changed.notify_all();
    }

    /// Stops all work and waits until it is over. Nothing of its session is written after that. If some of
    /// it can't be ended, the connection is over.
    fn end_work<'a>(&'a self, state: MutexGuard<'a, State>) -> MutexGuard<'a, State> {
        state.work.values().for_each(|work| work.control.stop(Stop::SessionOver));
        // For output that waits to be queued.
        self.changed.notify_all();
        let at_work = |state: &mut State| state.has_work(Phase::Running);
        let (mut state, _) =
            self.changed.wait_timeout_while(state, END_FOR, at_work).unwrap_or_else(PoisonError::into_inner);
        for work in state.work.values_mut().filter(|work| work.phase == Phase::Running) {
            work.phase = Phase::Stuck;
        }
        // After the host closed its end, it may still read how the last commands ended.
        if state.over.is_none() {
            state.drop_queue();
            state.work.retain(|_, work| work.phase != Phase::Answered);
        }
        if state.has_work(Phase::Stuck) {
            state.over.get_or_insert_with(|| Err(cannot_end()));
        }
        state
    }

    /// The connection is over in one direction, and so for good. The first reason counts.
    ///
    /// An unexpected end is that of a serial port, at whose other end the next host can be any moment. So
    /// nothing that is left for the last one goes out any more, however long its work still takes to end.
    pub fn end(&self, why: Over) {
        let mut state = self.state();
        if state.over.is_none() && why.as_ref().is_err_and(|why| why.kind() == io::ErrorKind::UnexpectedEof) {
            state.closed = true;
            state.drop_queue();
        }
        state.over.get_or_insert(why);
        drop(state);
        self.changed.notify_all();
    }

    /// Whether the host ever began a session, and so knows that it has none now.
    pub fn was_connected(&self) -> bool {
        self.state().was_connected
    }

    /// Has the host hear of each OPEN from now on that nothing was started for it, for as long as this is so.
    /// What runs goes on.
    pub fn refuse_new(&self, is_so: bool) {
        if is_so {
            self.refuses.store(true, Ordering::SeqCst);
        }
        let mut state = self.state();
        let refuses = is_so || state.leaves || self.is_shutdown_refusing();
        state.refuses = refuses;
        self.refuses.store(refuses, Ordering::SeqCst);
    }

    /// Like [`refuse_new`](Self::refuse_new), but returns `false` if `state` stays contended past
    /// `deadline`. When `is_so` is `true`, the atomic refusal latch is raised before acquiring
    /// `state` so new `OPEN`s are still refused if the lock wait times out.
    pub fn refuse_new_until(&self, is_so: bool, deadline: Option<Instant>) -> bool {
        if is_so {
            self.refuses.store(true, Ordering::SeqCst);
        }
        let Some(mut state) = try_lock_until(&self.state, deadline) else {
            return false;
        };
        let refuses = is_so || state.leaves || self.is_shutdown_refusing();
        state.refuses = refuses;
        self.refuses.store(refuses, Ordering::SeqCst);
        true
    }

    /// The RESULTs that say of the next OPENs that nothing was started for them, as many as fit in `room`
    /// bytes. For the last word of an agent that goes: its host may just have sent some, which nobody reads
    /// any more. The host numbers its streams one after another, and a RESULT of a stream that it doesn't
    /// have ends the session, as this agent's end does anyway.
    pub fn parting_refusals(&self, room: usize) -> Vec<u8> {
        let mut last = self.state().last_open;
        // Without words of its own, so that there is one for each of the most streams a host has.
        let error = Some(ExecError::AgentUnreachable);
        let result = ResultPayload::Exec(ExecResultPayload { error, ..Default::default() });
        let mut refusals = Vec::new();
        // There is none after the last number. An older host begins at the first one again, whose stream may be here.
        while let Some(stream_id) = last.checked_add(1) {
            let next = self.protocol.result_frame(stream_id, &result);
            if refusals.len() + next.len() > room {
                break;
            }
            refusals.extend(next);
            last = stream_id;
        }
        refusals
    }

    /// Ends the connection if nothing runs for the host and all that it is to hear is written,
    /// invoking `before_end` while `state` is locked strictly before marking the link ended and
    /// waking waiters. Whatever the host asks for after that isn't begun.
    pub fn end_if_idle_with(&self, before_end: impl FnOnce()) -> bool {
        self.end_if_idle_locked(self.state(), before_end)
    }

    /// Non-blocking variant of [`end_if_idle_with`](Self::end_if_idle_with): returns `None`
    /// immediately if `state` is currently contended.
    pub fn try_end_if_idle_with(&self, before_end: impl FnOnce()) -> Option<bool> {
        let state = match self.state.try_lock() {
            Ok(guard) => guard,
            Err(TryLockError::Poisoned(err)) => err.into_inner(),
            Err(TryLockError::WouldBlock) => return None,
        };
        Some(self.end_if_idle_locked(state, before_end))
    }

    /// Returns whether the link is currently idle without ending it, or `None` if `state` stays
    /// contended past `deadline`.
    pub fn is_idle_until(&self, deadline: Option<Instant>) -> Option<bool> {
        let state = try_lock_until(&self.state, deadline)?;
        Some(state.is_idle())
    }

    fn end_if_idle_locked(&self, mut state: MutexGuard<'_, State>, before_end: impl FnOnce()) -> bool {
        let is_idle = state.is_idle();
        if is_idle {
            before_end();
            state.closed = true;
            state.over.get_or_insert_with(|| Err(io::Error::other("the agent gives way to another")));
        }
        drop(state);
        if is_idle {
            self.changed.notify_all();
        }
        is_idle
    }

    /// Ends the connection whatever runs for the host, bounding `state` lock acquisition by
    /// `deadline`. It still hears all that waits to be written, so that nothing which was refused
    /// is left in doubt. Returns `false` if `state` stays contended past `deadline`.
    pub fn end_now_until(&self, deadline: Option<Instant>) -> bool {
        self.leaves.store(true, Ordering::SeqCst);
        self.refuses.store(true, Ordering::SeqCst);
        let Some(mut state) = try_lock_until(&self.state, deadline) else {
            return false;
        };
        state.refuses = true;
        state.leaves = true;
        state.over.get_or_insert_with(|| Err(io::Error::other("the agent ends")));
        drop(state);
        self.changed.notify_all();
        true
    }

    pub fn wait_for_end(&self) {
        let goes_on = |state: &mut State| state.over.is_none();
        drop(self.changed.wait_while(self.state(), goes_on).unwrap_or_else(PoisonError::into_inner));
    }

    /// Ends all work, lets the last frames out, and says why the connection ended. It is to be closed
    /// then, before [`wait_for_rest`](Self::wait_for_rest).
    pub fn wind_up(&self) -> Over {
        let mut state = self.state();
        // If it is over because a command can't be ended, the host still reads, and may not see for a
        // while that the connection closed. So the others' RESULTs tell it.
        if !state.has_work(Phase::Stuck) {
            state.session.disconnect();
        }
        state = self.end_work(state);
        if state.has_work(Phase::Stuck) || state.leaves || matches!(state.over, Some(Ok(()))) {
            let unwritten = |state: &mut State| state.writing || !state.queue.is_empty();
            let waited = self.changed.wait_timeout_while(state, WRITE_OUT_FOR, unwritten);
            state = waited.unwrap_or_else(PoisonError::into_inner).0;
        }
        state.closed = true;
        self.changed.notify_all();
        state.session.disconnect();
        state.drop_queue();
        state.work.retain(|_, work| work.phase != Phase::Answered);
        // Work that is left, and a thread that still reads, must not find it open again.
        state.over.replace(Ok(())).unwrap_or(Ok(()))
    }

    /// Waits for what couldn't be ended, for a while. Whether nothing is left of it.
    pub fn wait_for_rest(&self) -> bool {
        let left = |state: &mut State| !state.work.is_empty();
        let waited = self.changed.wait_timeout_while(self.state(), TRY_ON_FOR, left);
        waited.unwrap_or_else(PoisonError::into_inner).0.work.is_empty()
    }

    /// The next frame to write, once the last one is written. `None` means that there won't be any.
    pub fn next_to_write(&self) -> Option<Vec<u8>> {
        let mut state = self.state();
        state.writing = false;
        loop {
            self.changed.notify_all();
            let idle = |state: &mut State| state.queue.is_empty() && !state.closed;
            state = self.changed.wait_while(state, idle).unwrap_or_else(PoisonError::into_inner);
            if state.closed {
                return None;
            }
            // There may be only what nobody is to hear, and then its places are free now.
            if let Some(frame) = state.take_next() {
                state.writing = true;
                drop(state);
                self.changed.notify_all();
                return Some(frame);
            }
        }
    }
}

/// The command's worker sent more than the host gave credit for.
#[derive(Debug, PartialEq, Eq)]
pub struct OverCredit;

/// A command's or a copy's hold on its stream. The stream's place is taken until this is gone and the
/// RESULT written.
pub struct Ticket {
    link: Arc<Link>,
    stream_id: u32,
    number: u64,
    job: Job,
    control: Arc<Control>,
    window: u32,
    finished: bool,
}

impl Ticket {
    pub fn stream_id(&self) -> u32 {
        self.stream_id
    }

    pub fn control(&self) -> &Arc<Control> {
        &self.control
    }

    /// What the host's end started with for this stream, in each direction.
    pub fn window(&self) -> u32 {
        self.window
    }

    /// The RESULT of work that failed, in the kind that the host asked for.
    pub fn failed(&self, error: ExecError, why: &str) -> ResultPayload {
        self.job.failed(error, why)
    }

    /// Lets the host send that many bytes more, as so many of its earlier ones were dealt with.
    pub fn grant(&self, bytes: u32) {
        let credit = encode_frame(FrameType::Credit, self.stream_id, &CreditPayload(bytes).encode())
            .expect("a CREDIT is four bytes");
        let mut state = self.link.state();
        if state.work_of(self.stream_id, self.number).is_none() {
            return;
        }
        // Otherwise the session is over, and so will this work be.
        if state.session.grant(self.stream_id, bytes) {
            let sort = Sort::Credit { stream_id: self.stream_id, number: self.number };
            state.queue.push_back(Queued { bytes: credit, sort });
        }
        drop(state);
        self.link.changed.notify_all();
    }

    /// Queues output, no longer than a frame's most, after waiting for a place in the queue. Credit isn't
    /// waited for: whoever sends this was told how much there is. What nobody hears any more is dropped.
    pub fn send(&self, kind: FrameType, output: &[u8]) -> Result<(), OverCredit> {
        let bytes = encode_frame(kind, self.stream_id, output).map_err(|_| OverCredit)?;
        let cost = output.len() + FRAME_COST;
        let mut state = self.link.state();
        loop {
            let credit = state.session.sending_credit(self.stream_id);
            let Some(work) = state.work_of(self.stream_id, self.number) else { return Ok(()) };
            let Some(credit) = credit.filter(|_| !work.deaf) else { return Ok(()) };
            if work.control.stopped() == Some(Stop::SessionOver) {
                return Ok(());
            }
            if output.len() > credit as usize {
                return Err(OverCredit);
            }
            // One of any size has a place in an empty queue.
            if work.queued == 0 || work.queued + cost <= MOST_QUEUED {
                work.queued += cost;
                break;
            }
            state = self.link.changed.wait(state).unwrap_or_else(PoisonError::into_inner);
        }
        state.session.send_output(self.stream_id, output.len()).map_err(|_| OverCredit)?;
        let sort = Sort::Output { stream_id: self.stream_id, number: self.number, cost };
        state.queue.push_back(Queued { bytes, sort });
        drop(state);
        self.link.changed.notify_all();
        Ok(())
    }

    /// Drops the output that still comes, so no thread waits any longer to queue some.
    pub fn stop_listening(&self) {
        if let Some(work) = self.link.state().work_of(self.stream_id, self.number) {
            work.deaf = true;
        }
        self.link.changed.notify_all();
    }

    /// Ends the stream with nothing begun, as the agent makes way.
    pub fn refuse(self) {
        let refused = self.failed(ExecError::AgentUnreachable, GIVES_WAY);
        self.finish(&refused);
    }

    /// Ends the stream, whose work must be over. Its place is free once the RESULT is on its way.
    ///
    /// Before that of a file that was copied out whole, and of no other, comes the end of the file.
    pub fn finish(mut self, result: &ResultPayload) {
        self.end(result);
    }

    /// Says that the command can't be ended, which is the connection's end. The place stays taken until
    /// [`finish`](Self::finish), whose RESULT isn't sent any more then.
    pub fn give_up(&self, result: &ResultPayload) {
        self.set_stuck(Some(self.link.protocol.result_frame(self.stream_id, result)));
    }

    /// The same without a RESULT, for a copy: whatever it said of the file could still change, as long as
    /// one of the copy's processes is there. The host only sees that the connection is over.
    pub fn abandon_stuck(&self) {
        self.set_stuck(None);
    }

    fn set_stuck(&self, result: Option<Vec<u8>>) {
        let mut state = self.link.state();
        if let Some(work) = state.work_of(self.stream_id, self.number) {
            work.phase = Phase::Stuck;
            if let Some(result) = result {
                state.answer_work(self.stream_id, self.number, result);
            }
        }
        state.over.get_or_insert_with(|| Err(cannot_end()));
        drop(state);
        self.link.changed.notify_all();
    }

    fn end(&mut self, result: &ResultPayload) {
        self.finished = true;
        let bytes = self.link.protocol.result_frame(self.stream_id, result);
        let mut state = self.link.state();
        let is_heard = state.session.sending_credit(self.stream_id).is_some();
        if let Some(work) = state.work_of(self.stream_id, self.number) {
            if work.phase == Phase::Running && is_heard {
                work.phase = Phase::Answered;
                if self.job == Job::Get && result.error().is_none() {
                    let end = encode_frame(FrameType::Data, self.stream_id, &[]).expect("it is empty");
                    let sort = Sort::Output { stream_id: self.stream_id, number: self.number, cost: 0 };
                    state.queue.push_back(Queued { bytes: end, sort });
                }
                state.answer_work(self.stream_id, self.number, bytes);
            } else {
                state.work.remove(&self.stream_id);
            }
        }
        drop(state);
        self.link.changed.notify_all();
    }
}

impl Drop for Ticket {
    /// The host is told something in any case.
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        let result = if std::thread::panicking() {
            self.failed(ExecError::ConnectionLost, "the guest's agent failed while it ran this")
        } else {
            self.failed(ExecError::StartFailed, "the guest's agent has no room to run this")
        };
        self.end(&result);
    }
}

#[cfg(test)]
pub(super) struct TestStateGuard<'a> {
    _guard: MutexGuard<'a, State>,
}

#[cfg(test)]
impl Link {
    pub(super) fn lock_state_for_test(&self) -> TestStateGuard<'_> {
        TestStateGuard { _guard: self.state() }
    }

    pub(super) fn is_refusing_for_test(&self) -> bool {
        let state = self.state();
        self.is_refusing(&state)
    }

    pub(super) fn is_ended_for_test(&self) -> bool {
        self.state().over.is_some()
    }

    pub(super) fn take_queued_frames_for_test(&self) -> Vec<Vec<u8>> {
        let mut state = self.state();
        std::iter::from_fn(|| state.take_next()).collect()
    }
}

#[cfg(test)]
#[path = "link_tests.rs"]
mod tests;
