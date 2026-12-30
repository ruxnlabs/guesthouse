//! What the agent's threads share: the session, the streams that are at work, and the frames that wait
//! to be written.
//!
//! The thread that reads never waits for a command's output or for credit. It changes the state here and
//! wakes whom that concerns. A command's own thread asks how much it may send, and is woken when that
//! changes.
//!
//! All that waits to be written is bounded, however little the host reads:
//!
//! - A stream's output by its credit, and by [`MOST_QUEUED`] of its bytes that the writing thread didn't
//!   get to yet, which also keeps a loud stream from getting far ahead of the others.
//! - The streams that have any by their places. A stream keeps its own until its RESULT is written, and
//!   not only until the command is over, so nothing waits here for a stream without a place.
//! - What is refused, as it never has a place, by [`MOST_ANSWERS_QUEUED`].
//! - A copy's or command's input bytes from the host by the credit it was given for them, which only comes
//!   back once they are written. So the CREDITs that wait are few too: the host has to use one up before the
//!   next.
//!
//! No thread waits for the host to read, so a CANCEL and the connection's end always get through.
//!
//! A new session has the old one's work ended before it is answered, so the old work takes no place
//! that the answer promises. If some of it can't be ended, there is no answer: the connection is over.
//!
//! What the host hears, and in which words, is [`wire`](crate::wire)'s.

use crate::sys::{self, Asked, For, Wake};
use crate::wire::{Event, Protocol, Wire};
use guesthouse_guest_exec::frame::HEADER_LEN;
use guesthouse_guest_exec::messages::is_eof_data;
use guesthouse_guest_exec::{
    CpResultPayload, CreditPayload, ExecError, ExecResultPayload, Frame, FrameType, MAX_PAYLOAD_LEN,
    OpenKind, ResultPayload, SessionError, encode_frame,
};
use std::collections::{BTreeMap, VecDeque};
use std::fmt;
use std::io;
use std::os::fd::{AsFd, BorrowedFd};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

/// Two frames of the biggest size: one can be made while the other is written.
const MOST_QUEUED: usize = 2 * MAX_PAYLOAD_LEN;
/// The most output in one frame. A port takes up to 32 KiB at once, and all of that or nothing. So whenever the
/// agent dies, none of its frames is left half written, for whose rest the host would wait.
const MOST_OUTPUT: usize = 32 * 1024 - HEADER_LEN;
/// What a queued frame takes beside its output, so a program that writes single bytes is bounded too.
const FRAME_COST: usize = 128;
/// The answers a host may leave unread while it goes on asking. Without a limit, a host that never
/// reads could fill the guest's memory.
const MOST_ANSWERS_QUEUED: usize = 1024;
/// A killed command is gone long before this. If one isn't, the connection is over.
const END_FOR: Duration = Duration::from_secs(10);
/// How long the agent goes on trying to end what can't be ended, once its connection is closed. The host
/// may only see that when the agent is gone, so it can't be for ever. What is left then was killed, so
/// it ends as soon as the kernel lets go of it, and the agent's service ends with all that is in it.
const TRY_ON_FOR: Duration = Duration::from_secs(10);
/// For the last RESULTs, once the host closed its end for sending.
const WRITE_OUT_FOR: Duration = Duration::from_millis(500);

/// Why a command has to end before it is done.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stop {
    /// The host asked for it, and waits for the RESULT.
    Cancelled,
    /// The session is over, so nobody hears of this command any more.
    SessionOver,
}

impl Stop {
    /// What the RESULT says, if there is one.
    pub fn error(self) -> ExecError {
        match self {
            Self::Cancelled => ExecError::Cancelled,
            Self::SessionOver => ExecError::ConnectionLost,
        }
    }
}

/// What came from the host for a copy or a command's standard input and wasn't taken yet.
#[derive(Debug, Default)]
pub struct Input {
    /// Never more than there was credit for.
    pub bytes: Vec<u8>,
    /// The input ends with these bytes. It is only said once.
    pub is_whole: bool,
}

#[derive(Default)]
struct Arriving {
    input: Input,
    /// The input's end was here.
    is_over: bool,
}

/// How the other threads reach the one that sees a command or a copy through.
pub struct Control {
    /// Raised when credit or input came, output was written, the program's state changed, or it has to
    /// stop.
    pub wake: Wake,
    stop: Mutex<Option<Stop>>,
    arriving: Mutex<Arriving>,
}

impl Control {
    pub fn new() -> io::Result<Self> {
        Ok(Self { wake: Wake::new()?, stop: Mutex::new(None), arriving: Mutex::default() })
    }

    /// All that came since the last call.
    pub fn take_input(&self) -> Input {
        std::mem::take(&mut self.arriving.lock().unwrap_or_else(PoisonError::into_inner).input)
    }

    /// Whether the host already sent the empty DATA frame that marks the end of input.
    pub fn is_input_over(&self) -> bool {
        self.arriving.lock().unwrap_or_else(PoisonError::into_inner).is_over
    }

    /// What a host says after its input's end belongs to nothing.
    fn give(&self, bytes: &[u8]) {
        let mut arriving = self.arriving.lock().unwrap_or_else(PoisonError::into_inner);
        if !arriving.is_over {
            arriving.input.bytes.extend_from_slice(bytes);
            arriving.is_over = is_eof_data(bytes);
            arriving.input.is_whole = arriving.is_over;
        }
        drop(arriving);
        self.wake.raise();
    }

    pub fn stopped(&self) -> Option<Stop> {
        *self.stop.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Why the command has to end now, if it does. One that didn't start by then doesn't start.
    pub fn has_to_end(&self, time_up: Option<Instant>) -> Option<ExecError> {
        let time_is_up = time_up.is_some_and(|time_up| Instant::now() >= time_up);
        self.stopped().map(Stop::error).or(time_is_up.then_some(ExecError::Timeout))
    }

    fn stop(&self, why: Stop) {
        let mut stop = self.stop.lock().unwrap_or_else(PoisonError::into_inner);
        if *stop != Some(Stop::SessionOver) {
            *stop = Some(why);
        }
        drop(stop);
        self.wake.raise();
    }
}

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
    /// The host started a session on this connection.
    was_connected: bool,
    /// By their streams.
    work: BTreeMap<u32, Work>,
    next_number: u64,
    queue: VecDeque<Queued>,
    /// The HELLOs and refusals in the queue, which are of no stream with a place.
    answers: usize,
    writing: bool,
    /// The connection is over as soon as nothing runs any more.
    gives_way: bool,
    /// The highest number of an OPEN in this session, or 0 before the first.
    last_open: u32,
    over: Option<Over>,
    /// The thread that writes has nothing more to do.
    closed: bool,
}

impl State {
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

    /// Whether nothing runs for the host, and all that it is to hear is written.
    fn is_idle(&self) -> bool {
        self.work.is_empty() && self.queue.is_empty() && !self.writing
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
                    work.control.wake.raise();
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

pub struct Link {
    state: Mutex<State>,
    changed: Condvar,
    /// Raised for good once the thread that reads has nothing more to do.
    closing: Wake,
    protocol: Protocol,
}

/// The session can't go on.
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

impl Link {
    /// Says a first HELLO, with a number of the agent's own, if the protocol has the agent do so.
    pub fn new(protocol: Protocol, max_streams: u32) -> io::Result<Arc<Self>> {
        let mut state = State {
            session: Wire::new(protocol, max_streams),
            was_connected: false,
            work: BTreeMap::new(),
            next_number: 0,
            queue: VecDeque::new(),
            answers: 0,
            writing: false,
            gives_way: false,
            last_open: 0,
            over: None,
            closed: false,
        };
        state.greet();
        let (state, changed, closing) = (Mutex::new(state), Condvar::new(), Wake::new()?);
        Ok(Arc::new(Self { state, changed, closing, protocol }))
    }

    pub fn protocol(&self) -> Protocol {
        self.protocol
    }

    /// Whether the host ever started a session.
    pub fn was_connected(&self) -> bool {
        self.state().was_connected
    }

    /// Whether nothing is left of any command or copy.
    pub fn is_idle(&self) -> bool {
        self.state().work.is_empty()
    }

    /// Nothing here is left half done by a panic, so the lock stays good after one.
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Takes a frame from the host, and says what is to be run because of it. After an error, only
    /// [`start_over`](Self::start_over) goes on, if the protocol has that.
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
                state.was_connected = true;
                state.last_open = 0;
                state = self.end_work(state);
                // Otherwise the last session's work isn't over, or the connection is.
                if state.over.is_none() {
                    state.answer(answer);
                }
            }
            Event::Open { stream_id, open } => return self.open(state, stream_id, open),
            Event::Refused { stream_id, answer } => state.refuse(stream_id, answer)?,
            Event::Credit { stream_id } => {
                if let Some(work) = state.work.get(&stream_id) {
                    work.control.wake.raise();
                }
            }
            Event::Cancel { stream_id } => {
                if let Some(work) = state.work.get_mut(&stream_id) {
                    work.cancelled_at = Some(Instant::now());
                    work.control.stop(Stop::Cancelled);
                }
            }
            Event::Data { stream_id, bytes } => {
                // Only a copy into the guest and a command with `stdin` take DATA. What comes for
                // another gets no new credit, so it ends by itself.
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

    fn open(
        self: &Arc<Self>,
        mut state: MutexGuard<'_, State>,
        stream_id: u32,
        open: OpenKind,
    ) -> Result<Option<(Ticket, OpenKind)>, Broken> {
        let job = Job::of(&open);
        let control = match Control::new() {
            Ok(control) => Arc::new(control),
            Err(error) => {
                let why = format!("the agent has no room for another command: {error}");
                state.session.finish(stream_id);
                let result = job.failed(ExecError::StartFailed, &why);
                state.refuse(stream_id, self.protocol.result_frame(stream_id, &result))?;
                drop(state);
                self.changed.notify_all();
                return Ok(None);
            }
        };
        let number = state.next_number;
        state.next_number += 1;
        let (phase, window) = (Phase::Running, state.session.window());
        let work = Work { number, job, control: control.clone(), phase, queued: 0, cancelled_at: None };
        state.work.insert(stream_id, work);
        let ticket = Ticket { link: self.clone(), stream_id, number, job, control, window, finished: false };
        Ok(Some((ticket, open)))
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
    /// An unexpected end is that of a port, at whose other end the next host can be any moment. So nothing
    /// that is left for the last one goes out any more, however long its work still takes to end.
    pub fn end(&self, why: Over) {
        let mut state = self.state();
        if state.over.is_none() && why.as_ref().is_err_and(|why| why.kind() == io::ErrorKind::UnexpectedEof) {
            state.closed = true;
            state.drop_queue();
            self.closing.raise();
        }
        state.over.get_or_insert(why);
        drop(state);
        self.changed.notify_all();
    }

    /// Waits until there is something to read, or the connection's end was, or the agent is asked to stop. Says
    /// whether to read. One that is asked to give way does so from then on.
    pub fn wait_for_input(&self, input: BorrowedFd<'_>, asked: Option<&Asked>) -> bool {
        let stop = asked.map_or(&self.closing, |asked| &asked.stop);
        loop {
            let give_way = asked.filter(|_| !self.state().gives_way);
            let give_way = give_way.map_or(&self.closing, |asked| &asked.give_way);
            let watched = [input, self.closing.as_fd(), stop.as_fd(), give_way.as_fd()];
            let ready = sys::wait(&watched, None);
            if ready[1] || ready[2] {
                return false;
            }
            if ready[3] {
                self.state().gives_way = true;
                self.changed.notify_all();
            }
            if ready[0] {
                return true;
            }
        }
    }

    /// Waits until more can be written to an output that takes no more just now, and says whether to. It is
    /// an error if nobody is at its other end: a port only takes something again once somebody new is
    /// there, who has no use for the rest of this.
    pub fn wait_for_output(&self, output: BorrowedFd<'_>) -> io::Result<bool> {
        loop {
            match sys::wait_for(&[(self.closing.as_fd(), For::Reading), (output, For::Writing)], None)[..] {
                [false, false] => {}
                [false, true] if sys::has_hung_up(output) => return Err(io::ErrorKind::BrokenPipe.into()),
                [false, true] => return Ok(true),
                _ => return Ok(false),
            }
        }
    }

    pub fn wait_for_end(&self) {
        let goes_on = |state: &mut State| {
            // Whatever the host asks for after this isn't begun.
            if state.gives_way && state.is_idle() {
                state.over.get_or_insert_with(|| Err(io::Error::other("the agent gives way to a newer one")));
            }
            state.over.is_none()
        };
        drop(self.changed.wait_while(self.state(), goes_on).unwrap_or_else(PoisonError::into_inner));
    }

    /// The RESULTs that say of the next OPENs that nothing was started for them, as many as fit in `room` bytes.
    /// For the last word of an agent that ends: its host may just have sent some, which nobody reads any more. The
    /// host numbers its streams one after another, and a RESULT of a stream that it doesn't have ends the session,
    /// as this agent's end does anyway.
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

    /// Ends all work, lets the last frames out, closes the connection, and says why it ended. It only
    /// comes back without an error if no work is left.
    pub fn close(&self) -> Over {
        let mut state = self.state();
        // If it is over because a command can't be ended, the host still reads, and may not see for a
        // while that the connection closed. So the others' RESULTs tell it.
        if !state.has_work(Phase::Stuck) {
            state.session.disconnect();
        }
        state = self.end_work(state);
        if state.has_work(Phase::Stuck) || matches!(state.over, Some(Ok(()))) {
            let unwritten = |state: &mut State| state.writing || !state.queue.is_empty();
            let waited = self.changed.wait_timeout_while(state, WRITE_OUT_FOR, unwritten);
            state = waited.unwrap_or_else(PoisonError::into_inner).0;
        }
        state.closed = true;
        self.closing.raise();
        self.changed.notify_all();
        state.session.disconnect();
        state.drop_queue();
        state.work.retain(|_, work| work.phase != Phase::Answered);
        // Work that is left, and a thread that still reads, must not find it open again.
        let over = state.over.replace(Ok(())).unwrap_or(Ok(()));
        let left = |state: &mut State| !state.work.is_empty();
        let waited = self.changed.wait_timeout_while(state, TRY_ON_FOR, left);
        let (state, _) = waited.unwrap_or_else(PoisonError::into_inner);
        if state.work.is_empty() { over } else { Err(cannot_end()) }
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
                return Some(frame);
            }
        }
    }
}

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

    /// How many bytes of output may be sent now. It only grows until some are sent, and is 0 for good
    /// once the session is over.
    pub fn room(&self) -> usize {
        let mut state = self.link.state();
        let Some(work) = state.work_of(self.stream_id, self.number) else { return 0 };
        let queue_room = MOST_QUEUED.saturating_sub(work.queued + FRAME_COST);
        let credit = state.session.sending_credit(self.stream_id).unwrap_or(0);
        queue_room.min(credit as usize).min(MOST_OUTPUT)
    }

    /// Queues output, no more than there is [`room`](Self::room) for.
    pub fn send(&self, kind: FrameType, output: &[u8]) {
        let bytes = encode_frame(kind, self.stream_id, output).expect("room is never more than a frame");
        let mut state = self.link.state();
        let cost = output.len() + FRAME_COST;
        let Some(work) = state.work_of(self.stream_id, self.number) else { return };
        work.queued += cost;
        if state.session.send_output(self.stream_id, output.len()).is_err() {
            // The session is over, and whoever ended it is waiting for this work to stop.
            return;
        }
        let sort = Sort::Output { stream_id: self.stream_id, number: self.number, cost };
        state.queue.push_back(Queued { bytes, sort });
        drop(state);
        self.link.changed.notify_all();
    }

    /// Lets the host send that many bytes more, as so many of its earlier ones were dealt with.
    pub fn grant(&self, bytes: u32) {
        let credit = encode_frame(FrameType::Credit, self.stream_id, &CreditPayload(bytes).encode())
            .expect("a CREDIT is four bytes");
        let mut state = self.link.state();
        let Some(work) = state.work_of(self.stream_id, self.number) else {
            return;
        };
        // Checked under `link.state()`, which serializes `Link::receive` setting `is_over`, so no
        // credit goes out after a concurrent EOF frame arrived for this stream.
        if work.control.is_input_over() {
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
            self.job.failed(ExecError::ConnectionLost, "the guest's agent failed while it ran this")
        } else {
            self.job.failed(ExecError::StartFailed, "the guest's agent has no room to run this")
        };
        self.end(&result);
    }
}

#[cfg(test)]
#[path = "link_tests.rs"]
mod tests;
