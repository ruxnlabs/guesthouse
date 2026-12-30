//! The agent's side of one command: it starts the worker in the user's session, passes on what goes
//! both ways, and only answers once Windows says that no process of the command is left.
//!
//! The worker ends the command when its time is up or the host cancels it, as it can still send the last
//! output then. It runs as the user though, who can stop or change it. So the agent has a later limit of
//! its own, and its own job object around the worker, which ends all of it.

use super::command::not_connected;
use super::control::{Input, Stop, WithWorker};
use super::copy_run;
use super::frames::{Frames, window_frame};
use super::handover::{give_folder, take_folder};
use super::job::{Job, end_process};
use super::lens::{self, Arrivals, LensRun};
use super::link::Ticket;
use super::pipe::{Expected, PrivatePipe};
use super::start::{Part, Worker, start_worker};
use super::token::{Refusal, User, command_user};
use super::{Handed, control::lock};
use crate::broker::windows::sys::Owned;
use guesthouse_guest_exec::{
    CreditPayload, CreditReturn, ExecError, ExecOpen, ExecResultPayload, FrameType, LensMode,
    MAX_PAYLOAD_LEN, OpenKind, ResultPayload, encode_open,
};
use std::collections::VecDeque;
use std::io::Error;
use std::os::windows::io::OwnedHandle;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::WAIT_OBJECT_0;
use windows_sys::Win32::System::Threading::{GetExitCodeProcess, WaitForSingleObject};

/// How long the worker has to start and connect, on a PC that is busy with a sign-in.
pub const CONNECT_FOR: Duration = Duration::from_secs(20);
/// While it does, how often the agent looks whether it is still there.
pub const LOOK: Duration = Duration::from_millis(200);
/// While the command waits for Lens to start, how often it looks whether it has.
const LOOK_AT_LENS: Duration = Duration::from_millis(10);
/// How long the worker has to take a frame. It always reads.
pub const TAKE_FOR: Duration = Duration::from_secs(3);
/// How long the worker has for the RESULT after a CANCEL and after the command's time was up. The host
/// itself waits for 3 and 5 seconds.
pub const AFTER_CANCEL: Duration = Duration::from_millis(2200);
const AFTER_TIME: Duration = Duration::from_millis(3500);
/// The same for the result with what Lens has for it, which is a little more as the command is over by then.
const LENS_AFTER_CANCEL: Duration = Duration::from_millis(2600);
const LENS_AFTER_TIME: Duration = Duration::from_millis(4200);
/// How long the worker has to be gone after its RESULT, and how long an ended process has.
pub const LEAVE_FOR: Duration = Duration::from_secs(2);
pub const END_FOR: Duration = Duration::from_secs(5);
/// How long the agent goes on trying to end what can't be ended, and for how long each time.
const TRIES: u32 = 10;
const TRY_FOR: Duration = Duration::from_secs(1);

const NOT_ALL_ENDED: &str = "some of what the command started can't be ended and may still run";
const WORKER_NOT_ENDED: &str = "the command's worker can't be started, and can't be ended either";
const NEVER_STARTED: &str = "the command was to end before it started, so it didn't";
const NOT_TAKEN: &str = "the command's worker didn't take the command's input";
const NOT_HEARD: &str = "the command's worker stopped taking frames";

/// Sees one command or copy through, on a thread of its own.
pub fn serve(ticket: Ticket, open: OpenKind) {
    match open {
        OpenKind::Exec(open) => serve_command(ticket, open),
        copy => copy_run::serve(ticket, copy),
    }
}

fn serve_command(ticket: Ticket, open: ExecOpen) {
    let started = Instant::now();
    let running = match command_user(&open).map_err(NotRunning::from).and_then(start) {
        Ok(running) => running,
        Err(NotRunning::Refused(refusal)) => {
            let result = failure(&ticket, refusal.error, &refusal.message, started);
            return ticket.finish(&result);
        }
        Err(NotRunning::Stuck(worker)) => {
            // It is still there, so this is no plain "didn't start", and the connection is over with it.
            let result = failure(&ticket, ExecError::ConnectionLost, WORKER_NOT_ENDED, started);
            ticket.give_up(&result);
            for _ in 0..TRIES {
                if end_process(&worker.process, TRY_FOR) {
                    break;
                }
            }
            return ticket.finish(&result);
        }
    };
    let lens_cfg = open.lens.clone().filter(|cfg| cfg.mode != LensMode::Off);
    let mut lens = lens_cfg.map(|cfg| {
        let result_by = time_up(&open, started).and_then(|time_up| time_up.checked_add(LENS_AFTER_TIME));
        LensRun::start(
            result_by,
            lens::capture(cfg, open.command.clone(), running.user.clone(), running.id, open.timeout_ms),
        )
    });
    // Without it, Lens still sees the processes that are there for a moment.
    let arrivals = lens.as_ref().map(|lens| Arrivals::of(&running.job, lens.hears_of_new()));
    let outcome = running.talk(&ticket, open, started, lens.as_mut());
    drop(arrivals);
    if let Some(lens) = &mut lens {
        match &outcome {
            Outcome::Said(result, _) => lens.over(result.exit_code, result.error),
            Outcome::Over(error, _) => lens.over(None, Some(*error)),
        }
    }
    let mut result = running.settle(outcome, started);
    if let (Some(lens), Ok(ResultPayload::Exec(result))) = (lens, &mut result) {
        let control = ticket.control();
        lens.finish(result, || match control.stopped()? {
            Stop::SessionOver => Some(Instant::now()),
            _ => Some(Instant::now() + LENS_AFTER_CANCEL),
        });
    }
    if let Err(result) = &result {
        // How it ended isn't known then, and the connection is over with it.
        ticket.give_up(result);
        for _ in 0..TRIES {
            if running.job.end_all(TRY_FOR) {
                break;
            }
        }
    }
    drop(running);
    let (Ok(result) | Err(result)) = &result;
    // Only now is the command's place free again.
    ticket.finish(result);
}

/// When the command's time is up. A limit further off than the clock goes is none.
fn time_up(open: &ExecOpen, started: Instant) -> Option<Instant> {
    open.timeout_ms.and_then(|limit| started.checked_add(Duration::from_millis(limit)))
}

fn failure(ticket: &Ticket, error: ExecError, why: &str, started: Instant) -> ResultPayload {
    let mut result = ticket.failed(error, why);
    if let ResultPayload::Exec(result) = &mut result {
        result.duration_ms = milliseconds(started.elapsed());
    }
    result
}

fn milliseconds(time: Duration) -> u64 {
    u64::try_from(time.as_millis()).unwrap_or(u64::MAX)
}

/// A worker that was started, with everything it takes with it.
pub struct Running {
    user: Arc<User>,
    pub pipe: PrivatePipe,
    process: Owned,
    id: u32,
    pub job: Job,
}

/// Why there is no worker to talk to.
pub enum NotRunning {
    /// None is there, so nothing runs.
    Refused(Refusal),
    /// It was made but can't go on, and Windows didn't say that it is gone. It ran no instruction.
    Stuck(Box<Running>),
}

impl From<Refusal> for NotRunning {
    fn from(refusal: Refusal) -> Self {
        Self::Refused(refusal)
    }
}

impl From<Error> for NotRunning {
    fn from(error: Error) -> Self {
        Self::Refused(Refusal::from_windows("the command's worker can't be started", &error))
    }
}

pub fn start(user: User) -> Result<Running, NotRunning> {
    let pipe = PrivatePipe::new(&user.account)?;
    let job = Job::create_kill_on_close()?;
    let Worker { process, id, goes } = start_worker(&user, Part::Exec, &pipe.name, &job)?;
    let running = Running { user: Arc::new(user), pipe, process, id, job };
    if goes { Ok(running) } else { Err(NotRunning::Stuck(Box::new(running))) }
}

/// How the talk with the worker ended.
enum Outcome {
    /// It said how the command ended, this long after the command's start here.
    Said(ExecResultPayload, Duration),
    /// The command has to be ended from here, or is gone without a word.
    Over(ExecError, String),
}

/// What the thread that listens to the worker tells the one that sees the command through.
#[derive(Default)]
struct Heard {
    connected: bool,
    /// The command's processes are gone, and only output is left.
    ended: bool,
}

/// How the listening ended: the worker's RESULT, or why there is none.
type Last = Result<ExecResultPayload, String>;

/// The DATA that says an input to the worker, which ends with an empty one.
fn payloads(Input { bytes, is_whole }: Input) -> VecDeque<Vec<u8>> {
    let end = is_whole.then(Vec::new);
    bytes.chunks(MAX_PAYLOAD_LEN).map(<[u8]>::to_vec).chain(end).collect()
}

impl Running {
    /// Has the worker run the command, and passes on what is said until there is nothing more.
    fn talk(&self, ticket: &Ticket, open: ExecOpen, started: Instant, lens: Option<&mut LensRun>) -> Outcome {
        let (heard, last) = (Mutex::new(Heard::default()), Handed::new());
        // There is one for a command with an input, along with shared credit accounting.
        let input = open
            .stdin
            .then(|| (WithWorker::default(), Mutex::new(CreditReturn::with_window(ticket.window()))));
        thread::scope(|scope| {
            let listening = thread::Builder::new().name("exec listener".to_owned());
            let listener = listening.spawn_scoped(scope, || {
                last.give(self.listen(ticket, input.as_ref(), &heard));
                ticket.control().wake.raise();
            });
            let outcome = match listener {
                Ok(_) => self.see_through(ticket, open, started, input.as_ref(), &heard, &last, lens),
                Err(error) => Outcome::Over(ExecError::StartFailed, error.to_string()),
            };
            // The listener ends with this, wherever it is.
            ticket.stop_listening();
            self.pipe.close();
            outcome
        })
    }

    /// Waits for the worker to connect, and for its first word.
    pub fn accept(&self, frames: &mut Frames) -> Result<(), String> {
        let expected = Expected { process: self.id, session: self.user.session, account: &self.user.account };
        self.pipe.accept(frames, &expected).map_err(|error| {
            // Whoever it is, it is cut off, and the worker with it.
            let _ = self.job.terminate(1);
            format!("the command's worker didn't connect: {error}")
        })
    }

    /// Reads all that the worker says, and passes its output on, and the credit for the command's `input`.
    fn listen(
        &self,
        ticket: &Ticket,
        input: Option<&(WithWorker, Mutex<CreditReturn>)>,
        heard: &Mutex<Heard>,
    ) -> Last {
        let mut frames = Frames::new();
        self.accept(&mut frames)?;
        lock(heard).connected = true;
        ticket.control().wake.raise();
        loop {
            let frame = match self.pipe.next(&mut frames) {
                Ok(Some(frame)) => frame,
                Ok(None) | Err(_) => return Err("the command's worker ended without a word".to_owned()),
            };
            match frame.kind {
                kind @ (FrameType::Stdout | FrameType::Stderr) => {
                    let sent = ticket.send(kind, &frame.payload);
                    sent.map_err(|_| "the command's worker sent more than it was asked for".to_owned())?;
                }
                FrameType::Data if frame.payload.is_empty() => {
                    lock(heard).ended = true;
                    ticket.control().wake.raise();
                }
                FrameType::Credit if let Some((input, back)) = input => {
                    let bytes = CreditPayload::decode(&frame.payload).map_or(0, |CreditPayload(bytes)| bytes);
                    let Some(ready) = input.dealt_with(bytes) else {
                        return Err("the command's worker took more input than it was sent".to_owned());
                    };
                    if ready > 0
                        && let Some(grant) = lock(back).dealt_with(ready as usize)
                    {
                        ticket.grant(grant);
                    }
                }
                FrameType::Result => {
                    return match ResultPayload::decode(&frame.payload) {
                        Ok(ResultPayload::Exec(result)) => Ok(result),
                        _ => Err("the command's worker gave no result that can be read".to_owned()),
                    };
                }
                _ => return Err("the command's worker said something that has no place".to_owned()),
            }
        }
    }

    /// Waits for whatever comes first: the worker's last word, credit, a piece of the command's `input`, the
    /// time limit, a CANCEL or the session's end.
    #[allow(clippy::too_many_arguments)]
    fn see_through(
        &self,
        ticket: &Ticket,
        mut open: ExecOpen,
        started: Instant,
        input: Option<&(WithWorker, Mutex<CreditReturn>)>,
        heard: &Mutex<Heard>,
        last: &Handed<Last>,
        mut lens: Option<&mut LensRun>,
    ) -> Outcome {
        let control = ticket.control();
        let limit = time_up(&open, started);
        let mut time_up = limit;
        // Since when the command only waits for Lens, which is no time of the command's.
        let mut held: Option<Instant> = None;
        let connect_by = Instant::now() + CONNECT_FOR;
        // When the OPEN went out, and by when the RESULT has to be here after a CANCEL.
        let (mut asked, mut cancelled): (Option<Instant>, Option<Instant>) = (None, None);
        // What is still to go to the worker of the input that was taken. The host gets no credit for it before
        // that, so it is never more than a window.
        let mut waiting = VecDeque::new();
        // The worker of a command with an input didn't take a frame. Some of that may be with it, so whatever
        // came next would be read as the rest. And by when it has to be gone then.
        let (mut is_cut, mut stuck): (bool, Option<Instant>) = (false, None);
        loop {
            let stop = control.stopped();
            if stop == Some(Stop::SessionOver) {
                return Outcome::Over(ExecError::ConnectionLost, "the connection is over".to_owned());
            }
            let now = Instant::now();
            let is_late = |limit: Option<Instant>| limit.is_some_and(|limit| Instant::now() >= limit);
            if let Some(last) = last.take() {
                return match (last, asked, stop) {
                    (Ok(result), Some(asked), _) => Outcome::Said(result, asked.duration_since(started)),
                    (Err(why), None, None) => Outcome::Over(ExecError::StartFailed, why),
                    (Err(why), _, None) => Outcome::Over(ExecError::ConnectionLost, why),
                    (_, _, stop) => {
                        let error = stop.map_or(ExecError::ConnectionLost, Stop::error);
                        Outcome::Over(error, "the command was ended without its worker's word".to_owned())
                    }
                };
            }
            let (connected, ended) = {
                let heard = lock(heard);
                (heard.connected, heard.ended)
            };
            let Some(_) = asked else {
                if stop.is_some() {
                    return Outcome::Over(ExecError::Cancelled, NEVER_STARTED.to_owned());
                }
                if held.is_none() && is_late(time_up) {
                    return Outcome::Over(ExecError::Timeout, NEVER_STARTED.to_owned());
                }
                if connected && lens.as_deref().is_some_and(|lens| !lens.lets_start()) {
                    held.get_or_insert(now);
                    control.wake.wait(Some(now + LOOK_AT_LENS));
                } else if connected {
                    time_up = time_up.and_then(|time_up| {
                        time_up.checked_add(held.map_or(Duration::ZERO, |held| now - held))
                    });
                    // What is left of the time, as the worker's clock starts with this.
                    open.timeout_ms = time_up.map(|time_up| milliseconds(time_up - now).max(1));
                    if let Err(why) = self.ask(&open, ticket.window()) {
                        return Outcome::Over(ExecError::StartFailed, why);
                    }
                    asked = Some(Instant::now());
                    if let Some(lens) = lens.as_deref() {
                        lens.command_starts(time_up);
                    }
                } else if now >= connect_by || !self.is_alive() {
                    let (error, why) = not_connected("command", self.ended_with());
                    return Outcome::Over(error, why);
                } else {
                    let look = now + LOOK;
                    control.wake.wait(Some(time_up.map_or(look, |time_up| time_up.min(look))));
                }
                continue;
            };
            if stop.is_some() && cancelled.is_none() {
                let deadline = Instant::now() + AFTER_CANCEL;
                cancelled = Some(deadline);
                if let Some(lens) = lens.as_deref_mut() {
                    lens.result_by(Instant::now() + LENS_AFTER_CANCEL);
                }
                // One that can't be told is ended from here all the same; stop further writes if it fails.
                if !is_cut && self.pipe.send(FrameType::Cancel, &[], deadline).is_err() {
                    is_cut = true;
                    stuck.get_or_insert_with(|| Instant::now() + LEAVE_FOR);
                }
            }
            if is_late(cancelled) {
                return Outcome::Over(ExecError::Cancelled, "the command was cancelled".to_owned());
            }
            // Output that waits for credit has all the time it wants, once the command itself is over. The host
            // doesn't know of a wait for Lens, so this goes by the limit it set.
            let backup = limit.filter(|_| !ended).and_then(|limit| limit.checked_add(AFTER_TIME));
            if is_late(backup) {
                return Outcome::Over(ExecError::Timeout, "the command's time was up".to_owned());
            }
            if is_late(stuck) {
                if self.is_alive() {
                    let error = stop.map_or(ExecError::ConnectionLost, Stop::error);
                    let why = if input.is_some() { NOT_TAKEN } else { NOT_HEARD };
                    return Outcome::Over(error, why.to_owned());
                }
                // It left by itself, and its word may still wait behind output that the host is slow to read.
                stuck = None;
            }
            let mut lens_look = None;
            if !ended && let Some(lens) = lens.as_deref_mut() {
                if now >= lens.next_look() {
                    self.show(lens);
                }
                lens_look = Some(lens.next_look());
            }
            let wake_at = [cancelled, backup, stuck, lens_look].into_iter().flatten().min();
            if is_cut {
                control.wake.wait(wake_at);
                continue;
            }
            let credit = control.take_credit();
            // One piece at a time, so that whatever else happened is seen between two.
            let mut piece = None;
            if input.is_some() && stop.is_none() && !ended {
                if waiting.is_empty() {
                    waiting = payloads(control.take_input());
                }
                piece = waiting.pop_front();
            }
            if credit == 0 && piece.is_none() {
                control.wake.wait(wake_at);
                continue;
            }
            if credit > 0 {
                let payload = CreditPayload(credit).encode();
                if self.pipe.send(FrameType::Credit, &payload, Instant::now() + TAKE_FOR).is_err() {
                    is_cut = true;
                    stuck.get_or_insert_with(|| Instant::now() + LEAVE_FOR);
                    continue;
                }
            }
            if let (Some((input, back)), Some(piece)) = (input, piece) {
                let len = piece.len();
                input.begin_sending(len);
                if self.pipe.send(FrameType::Data, &piece, Instant::now() + TAKE_FOR).is_ok() {
                    let released = input.finish_sending(len);
                    if released > 0
                        && let Some(grant) = lock(back).dealt_with(released as usize)
                    {
                        ticket.grant(grant);
                    }
                } else {
                    input.abort_sending(len);
                    is_cut = true;
                    stuck.get_or_insert_with(|| Instant::now() + LEAVE_FOR);
                }
            }
        }
    }

    fn ask(&self, open: &ExecOpen, window: u32) -> Result<(), String> {
        let open = encode_open(&OpenKind::Exec(open.clone())).map_err(|error| error.to_string())?;
        let until = Instant::now() + TAKE_FOR;
        let mut frames = window_frame(window).into_iter().chain([(FrameType::Open, open)]);
        let sent = frames.try_for_each(|(kind, payload)| self.pipe.send(kind, &payload, until));
        sent.map_err(|error| format!("the command's worker didn't take the command: {error}"))
    }

    /// Tells Lens which processes there are and what they took. The job itself stays here, as whoever has it
    /// keeps the command going.
    fn show(&self, lens: &mut LensRun) {
        let used = self.job.accounting().unwrap_or_default();
        let [user, kernel] = [used.TotalUserTime, used.TotalKernelTime].map(|time| time.max(0) as u64);
        lens.saw(self.job.processes().unwrap_or_default(), user.saturating_add(kernel));
    }

    /// Starts another worker in place of this one, which has to be gone, with the very same token. Whether
    /// there is one to talk to.
    pub fn start_again(&mut self) -> bool {
        let Ok(pipe) = PrivatePipe::new(&self.user.account) else { return false };
        let Ok(job) = Job::create_kill_on_close() else { return false };
        let Ok(Worker { process, id, goes }) = start_worker(&self.user, Part::Exec, &pipe.name, &job) else {
            return false;
        };
        (self.pipe, self.job, self.process, self.id) = (pipe, job, process, id);
        goes
    }

    /// Ends the worker and all in its job, and waits for that. Only true if Windows says that nothing is
    /// left in the job and that the worker is over, so everything it had open is closed.
    pub fn end(&self, within: Duration) -> bool {
        self.job.end_all(within) && end_process(&self.process, within)
    }

    /// Gets a handle for the folder that the worker says it has open by this number.
    pub fn take_folder(&self, number: u64) -> Result<OwnedHandle, Error> {
        // SAFETY: the worker's handle is open as long as this is there.
        unsafe { take_folder(self.process.raw(), number) }
    }

    /// Gives the worker a handle for the folder, and says which number it has there.
    pub fn give_folder(&self, folder: &OwnedHandle) -> Result<u64, Error> {
        // SAFETY: as above.
        unsafe { give_folder(folder, self.process.raw()) }
    }

    pub fn is_alive(&self) -> bool {
        // SAFETY: the handle is open.
        unsafe { WaitForSingleObject(self.process.raw(), 0) != WAIT_OBJECT_0 }
    }

    /// What the worker's process ended with, or `None` while it is there.
    pub fn ended_with(&self) -> Option<u32> {
        let mut code = 0;
        // SAFETY: the handle is open, and the number is written during the call.
        let is_known = !self.is_alive() && unsafe { GetExitCodeProcess(self.process.raw(), &mut code) } != 0;
        is_known.then_some(code)
    }

    /// Makes sure that all of the command is gone, and gives what to tell the host. The error is for when
    /// some of it may still run.
    fn settle(&self, outcome: Outcome, started: Instant) -> Result<ResultPayload, ResultPayload> {
        let (result, all_ended) = match outcome {
            Outcome::Said(mut result, before) => {
                result.duration_ms = result.duration_ms.saturating_add(milliseconds(before));
                // The worker is the last one there, and leaves by itself.
                (result, self.job.is_empty_within(LEAVE_FOR) || self.job.end_all(END_FOR))
            }
            Outcome::Over(error, message) => {
                // Beside the worker, the command's own first process isn't one it left behind.
                let killed_children = self.job.count_others(self.id).is_ok_and(|count| count > 1);
                let all_ended = self.job.end_all(END_FOR);
                let duration_ms = milliseconds(started.elapsed());
                let (error, message) = (Some(error), Some(message));
                (
                    ExecResultPayload {
                        exit_code: None,
                        error,
                        message,
                        duration_ms,
                        killed_children,
                        ..Default::default()
                    },
                    all_ended,
                )
            }
        };
        if all_ended {
            return Ok(ResultPayload::Exec(result));
        }
        Err(ResultPayload::Exec(ExecResultPayload {
            exit_code: None,
            error: Some(ExecError::ConnectionLost),
            message: Some(NOT_ALL_ENDED.to_owned()),
            ..result
        }))
    }
}
