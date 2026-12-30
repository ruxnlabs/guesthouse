//! A command's worker: this program again, as the user and on their desktop, for one command. It takes
//! the command from the agent over the private pipe, starts it, passes its output on, and says how it
//! ended. For a copy it starts nothing, and opens the file itself. What is said is in
//! [`frames`](super::frames).
//!
//! It is the user's own process, so the agent takes nothing it says for more than the user's word. A
//! user who starts one by hand gets nothing from it either: it only connects to a pipe that is SYSTEM's.

use super::child::Child;
use super::command::is_pipe_name;
use super::copy::{CopyOutcome, Failure, Side, Talk, result_of, send_file, take_file};
use super::dir_copy::{send_dir, take_dir};
use super::flow::{End, Flow, Rest};
use super::frames::{Asked, Frames, STREAM, folder_payload};
use super::handover::{given_folder, number_of};
use super::place::{Place, remove_temporary_in_folder};
use super::place_dir::{DirPlace, open_source};
use super::wire::Protocol;
use crate::broker::SYSTEM_SID;
use crate::helper::windows::pipe::SessionPipe;
use guesthouse_guest_exec::frame::encode_hello;
use guesthouse_guest_exec::{
    CpPutOpen, CreditPayload, ExecError, ExecOpen, ExecResultPayload, FrameType, Hello, OpenKind,
    ResultPayload, encode_frame, windows_exit_code,
};
use std::os::windows::io::OwnedHandle;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

const USAGE_ERROR: i32 = 64;
const NOT_CONNECTED: i32 = 1;
/// How long the agent has to take the RESULT. It ends this process after a shorter time anyway if the
/// command had to end.
const RESULT_FOR: Duration = Duration::from_secs(30);

const NOT_ALL_ENDED: &str = "some of what the command started can't be ended and may still run";
const OUTPUT_LEFT_OUT: &str = "the end of the output is missing, as it wasn't read in time";
const OUTPUT_HELD_OPEN: &str =
    "the end of the output may be missing, as a program that isn't the command's holds it open";
const END_NOT_SEEN: &str = "how the command ended isn't known, as Windows couldn't wait for its end";

/// Runs the command the agent has for the worker with this pipe; the exit code, which is nobody's word
/// on how the command ended.
pub fn run(words: &[String]) -> i32 {
    let [name] = words else { return USAGE_ERROR };
    if !is_pipe_name(name) {
        return USAGE_ERROR;
    }
    let pipe = SessionPipe::open(&format!(r"\\.\pipe\{name}"), SYSTEM_SID);
    pipe.and_then(|pipe| work(Arc::new(pipe))).map_or(NOT_CONNECTED, |()| 0)
}

/// `None` when the agent didn't hear how the command ended.
fn work(pipe: Arc<SessionPipe>) -> Option<()> {
    // Windows tells the agent who this is once it read something.
    pipe.write(&encode_hello(&Hello::new(0, 1))).then_some(())?;
    let mut frames = Frames::new();
    let (asked, window) = Asked::read(&mut frames, |buffer| pipe.read(buffer))?;
    let started = Instant::now();
    let Asked::Open(OpenKind::Exec(open)) = asked else { return copy(&pipe, frames, &asked, window) };
    let flow = Arc::new(Flow::with_window(window));
    let (listening, writing) = ((pipe.clone(), flow.clone()), (pipe, flow.clone()));
    let takes_stdin = open.stdin;
    thread::Builder::new().spawn(move || listen(&listening.0, frames, &listening.1, takes_stdin)).ok()?;
    thread::Builder::new().spawn(move || write(&writing.0, &writing.1)).ok()?;
    let result = see_through(&open, &flow, started)?;
    let result = Protocol::V1.result_frame(STREAM, &ResultPayload::Exec(result));
    flow.finish(result, Instant::now() + RESULT_FOR).then_some(())
}

/// Does a copy, or removes the unfinished file of one that is over. `None` when the agent didn't hear how it ended.
fn copy(pipe: &Arc<SessionPipe>, mut frames: Frames, asked: &Asked, window: u32) -> Option<()> {
    let talk = Arc::new(Talk::with_window(window));
    let listening = (pipe.clone(), talk.clone());
    thread::Builder::new()
        .spawn(move || {
            let (pipe, talk) = listening;
            while let Ok(Some(frame)) = frames.next(|buffer| pipe.read(buffer)) {
                if !talk.hear(&frame) {
                    break;
                }
            }
            talk.unheard();
        })
        .ok()?;
    let say =
        |kind, payload: &[u8]| encode_frame(kind, STREAM, payload).is_ok_and(|frame| pipe.write(&frame));
    let home = std::env::var("USERPROFILE").ok();
    let done = match asked {
        Asked::Open(OpenKind::CpGet(open)) if open.recursive => open_source(&open.path, home.as_deref())
            .map_err(Failure::from)
            .and_then(|source| send_dir(&talk, &source, &open.path, say)),
        Asked::Open(OpenKind::CpGet(open)) => Place::find(&open.path, Side::Source, home.as_deref())
            .and_then(|place| place.open())
            .map_err(Failure::from)
            .and_then(|file| send_file(&talk, file, say))
            .map(CopyOutcome::one_file),
        Asked::Clear { temporary, folder } => {
            // SAFETY: only the agent is at the other end of the pipe, which is SYSTEM's. It made this handle
            // for this process and says its number once.
            unsafe { given_folder(*folder) }
                .and_then(|folder| remove_temporary_in_folder(&folder, temporary))
                .map(|()| CopyOutcome::default())
                .map_err(Failure::from)
        }
        Asked::Put { open: CpPutOpen { path, recursive: true, .. }, temporary } => {
            put_dir(&talk, path, home.as_deref(), temporary, say)
        }
        Asked::Put { open, temporary } => {
            put(&talk, &open.path, home.as_deref(), temporary, say).map(CopyOutcome::one_file)
        }
        Asked::Open(_) => return None,
    };
    // Everything of the copy is closed by now.
    let result = ResultPayload::Cp(result_of(done)?);
    pipe.write(&Protocol::V1.result_frame(STREAM, &result)).then_some(())
}

fn put(
    talk: &Talk,
    path: &str,
    home: Option<&str>,
    temporary: &str,
    mut say: impl FnMut(FrameType, &[u8]) -> bool,
) -> Result<u64, Failure> {
    let place = Place::find(path, Side::Destination, home)?;
    place.check()?;
    hand_over(talk, place.folder(), &mut say)?;
    let mut file = place.begin(temporary)?;
    take_file(talk, |piece| file.write(piece), say)?;
    file.finish(|| talk.goes_on().is_ok())?.map_or_else(|| Err(talk.why_over()), Ok)
}

fn put_dir(
    talk: &Talk,
    path: &str,
    home: Option<&str>,
    temporary: &str,
    mut say: impl FnMut(FrameType, &[u8]) -> bool,
) -> Result<CopyOutcome, Failure> {
    let place = DirPlace::find(path, home)?;
    place.check()?;
    hand_over(talk, place.folder(), &mut say)?;
    take_dir(talk, place.begin(temporary)?, say)
}

/// Has the agent take the folder in which something unfinished is about to be made. If this process is ended,
/// the agent has another one look for that in this very folder.
fn hand_over(
    talk: &Talk,
    folder: &OwnedHandle,
    say: &mut impl FnMut(FrameType, &[u8]) -> bool,
) -> Result<(), Failure> {
    if !say(FrameType::Open, &folder_payload(number_of(folder))) {
        return Err(Failure::Unheard);
    }
    talk.wait_for_folder()
}

/// Takes what the agent says until it is gone. It never waits for the program, so a CANCEL always gets through.
fn listen(pipe: &SessionPipe, mut frames: Frames, flow: &Flow, takes_stdin: bool) {
    while let Ok(Some(frame)) = frames.next(|buffer| pipe.read(buffer)) {
        match frame.kind {
            FrameType::Cancel => flow.cancel(),
            FrameType::Credit => {
                let credit = CreditPayload::decode(&frame.payload);
                if !credit.is_ok_and(|CreditPayload(bytes)| flow.grant(bytes).is_ok()) {
                    break;
                }
            }
            FrameType::Data if takes_stdin => flow.push_stdin(&frame.payload),
            _ => break,
        }
    }
    flow.unheard();
}

fn write(pipe: &SessionPipe, flow: &Flow) {
    while let Some(frame) = flow.next_to_write() {
        if !pipe.write(&frame) {
            flow.unheard();
        }
    }
}

/// How the command ended, once all of it did. `None` if nobody is left to hear it.
fn see_through(open: &ExecOpen, flow: &Arc<Flow>, started: Instant) -> Option<ExecResultPayload> {
    // A limit further off than the clock goes is none.
    let time_up = open.timeout_ms.and_then(|limit| started.checked_add(Duration::from_millis(limit)));
    let mut result = ExecResultPayload::default();
    let child = match Child::start(open, flow, time_up) {
        Ok(child) => child,
        Err(refusal) => {
            (result.error, result.message) = (Some(refusal.error), Some(refusal.message));
            result.duration_ms = milliseconds(started.elapsed());
            return Some(result);
        }
    };
    let end = flow.wait_for_end(time_up);
    let ended = Instant::now();
    match end {
        End::Unheard => {
            child.end_all();
            flow.stop_stdin();
            return None;
        }
        End::Stopped(error) => {
            result.error = Some(error);
            // It has no other reason to lose it than that the wait for the program failed.
            result.message = (error == ExecError::ConnectionLost).then(|| END_NOT_SEEN.to_owned());
        }
        End::Ended => match child.exit_code() {
            Ok(code) => result.exit_code = Some(windows_exit_code(code)),
            Err(error) => {
                result.error = Some(ExecError::ConnectionLost);
                result.message = Some(format!("how the command ended isn't known: {error}"));
            }
        },
    }
    result.killed_children = child.has_left_something();
    let all_ended = child.end_all();
    // Nobody reads it any more, so the thread that writes it ends too.
    flow.stop_stdin();
    // Of one that ended by itself, that is when its first process did, and of any other when all did.
    let ended = if end == End::Ended { ended } else { Instant::now() };
    result.duration_ms = milliseconds(ended.duration_since(started));
    let ended_by_itself = end == End::Ended;
    let rest = flow.send_rest(!ended_by_itself || !all_ended);
    if rest == Rest::LeftOut && ended_by_itself && flow.was_cancelled() {
        (result.exit_code, result.error) = (None, Some(ExecError::Cancelled));
    }
    if !all_ended {
        (result.exit_code, result.error) = (None, Some(ExecError::ConnectionLost));
    }
    let about_output = match rest {
        Rest::Sent => None,
        Rest::HeldOpen => Some(OUTPUT_HELD_OPEN),
        Rest::LeftOut => Some(OUTPUT_LEFT_OUT),
    };
    let notes =
        [(!all_ended).then_some(NOT_ALL_ENDED), about_output].into_iter().flatten().map(str::to_owned);
    let said: Vec<_> = result.message.into_iter().chain(notes).collect();
    result.message = (!said.is_empty()).then(|| said.join(", and "));
    Some(result)
}

fn milliseconds(time: Duration) -> u64 {
    u64::try_from(time.as_millis()).unwrap_or(u64::MAX)
}

#[cfg(test)]
#[path = "worker_tests.rs"]
mod tests;
