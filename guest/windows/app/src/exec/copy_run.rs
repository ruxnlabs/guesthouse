//! The agent's side of one copy, whose worker opens the file. Its start, and the end of all that it could
//! have left, are the same as a command's ([`run`](super::run)).
//!
//! Nothing piles up here, however big the file is: neither side sends more than it has credit for, and
//! that only comes back once a piece went on.
//!
//! Every worker of a copy has a token that Windows says is without admin rights, and one that cleans up
//! after another has the very same. When it is needed and when the host is answered is in
//! [`settle`](super::settle). The agent never looks for the file itself, as it is SYSTEM. It only keeps a
//! handle of the file's folder from before there is a file, and gives that to the worker that cleans up.

use super::Handed;
use super::command::not_connected;
use super::control::{Input, Stop, Wake, lock};
use super::copy::{CANCELLED, temporary_name};
use super::frames::{Asked, Frames, window_frame};
use super::link::Ticket;
use super::run::{AFTER_CANCEL, CONNECT_FOR, END_FOR, LEAVE_FOR, LOOK, NotRunning, Running, TAKE_FOR, start};
use super::settle::{Hold, Processes, Talked, settle};
use super::token::desktop_user_unprivileged;
use crate::viewer::windows::nonce;
use guesthouse_guest_exec::{
    CpResultPayload, CreditPayload, CreditReturn, ExecError, FrameType, MAX_PAYLOAD_LEN, OpenKind,
    ResultPayload,
};
use std::os::windows::io::OwnedHandle;
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant};

/// How long another worker has to start and to remove the unfinished file. The first look at a file that
/// somebody has open takes the worker a second.
const CLEAR_FOR: Duration = Duration::from_secs(5);
/// The same for an unfinished folder, which can have many files in it. A connection that is over waits ten
/// seconds for its work, so it is less than that.
const CLEAR_FOLDER_FOR: Duration = Duration::from_secs(8);

const NOT_STARTED: &str = "the copy's worker can't be started";
const NOT_TAKEN: &str = "the copy's worker didn't take what came for it";

/// How the listening ended: the worker's RESULT, or why there is none.
type Last = Result<CpResultPayload, String>;

fn failure(error: ExecError, why: impl Into<String>) -> CpResultPayload {
    CpResultPayload { error: Some(error), message: Some(why.into()), ..Default::default() }
}

/// Sees one copy through, on a thread of its own.
pub fn serve(ticket: Ticket, open: OpenKind) {
    let refused = |ticket: Ticket, error, why: &str| {
        let result = ticket.failed(error, why);
        ticket.finish(&result);
    };
    let asked = if let OpenKind::CpPut(open) = open {
        let Some(nonce) = nonce() else {
            return refused(ticket, ExecError::StartFailed, "Windows gave no random number");
        };
        Asked::Put { open, temporary: temporary_name(&nonce) }
    } else {
        Asked::Open(open)
    };
    let (running, talked) = match desktop_user_unprivileged().map_err(NotRunning::from).and_then(start) {
        Ok(running) => {
            let talked = see_through(&running, &ticket, &asked);
            (running, talked)
        }
        Err(NotRunning::Refused(refusal)) => return refused(ticket, refusal.error, &refusal.message),
        Err(NotRunning::Stuck(running)) => {
            let result = failure(ExecError::StartFailed, NOT_STARTED);
            (*running, Talked { result, folder: None })
        }
    };
    let (temporary, clear_for) = match asked {
        Asked::Put { open, temporary } if open.recursive => (temporary, CLEAR_FOLDER_FOR),
        Asked::Put { temporary, .. } => (temporary, CLEAR_FOR),
        _ => (String::new(), CLEAR_FOR),
    };
    settle(ticket, Copy { running, temporary, clear_for }, talked);
}

/// A copy's worker, and the name that it was given for an unfinished file or folder.
struct Copy {
    running: Running,
    temporary: String,
    /// How long another worker has to remove that.
    clear_for: Duration,
}

impl Processes for Copy {
    type Folder = OwnedHandle;

    fn end(&mut self) -> bool {
        self.running.end(END_FOR)
    }

    fn clear(&mut self, folder: &OwnedHandle) -> Option<CpResultPayload> {
        if !self.running.start_again() {
            return None;
        }
        let (running, temporary) = (&self.running, &self.temporary);
        let (connected, last, wake) = (Mutex::new(false), Handed::new(), Wake::default());
        thread::scope(|scope| {
            let listening = thread::Builder::new().name("copy cleanup".to_owned());
            let listener = listening.spawn_scoped(scope, || {
                last.give(hear_cleared(running, temporary, folder, &connected));
                wake.raise();
            });
            let until = Instant::now() + self.clear_for;
            let mut said = None;
            while listener.is_ok() {
                if let Some(last) = last.take() {
                    said = last;
                    break;
                }
                let now = Instant::now();
                if now >= until || !*lock(&connected) && !running.is_alive() {
                    break;
                }
                wake.wait(Some(until.min(now + LOOK)));
            }
            // The listener ends with this, wherever it is.
            running.pipe.close();
            said
        })
    }
}

/// Gives the folder to the worker that cleans up, and waits for its one word.
fn hear_cleared(
    running: &Running,
    temporary: &str,
    folder: &OwnedHandle,
    connected: &Mutex<bool>,
) -> Option<CpResultPayload> {
    let mut frames = Frames::new();
    running.accept(&mut frames).ok()?;
    *lock(connected) = true;
    let folder = running.give_folder(folder).ok()?;
    ask(running, None, &Asked::Clear { temporary: temporary.to_owned(), folder }).ok()?;
    let word = running.pipe.next(&mut frames).ok()??;
    match ResultPayload::decode(&word.payload) {
        Ok(ResultPayload::Cp(result)) if word.kind == FrameType::Result => Some(result),
        _ => None,
    }
}

/// Has the worker do the copy, until that is over one way or the other. The worker can still be there then.
fn see_through(running: &Running, ticket: &Ticket, asked: &Asked) -> Talked<OwnedHandle> {
    let hold = matches!(asked, Asked::Put { .. }).then(Hold::new);
    let (connected, last) = (Mutex::new(false), Handed::new());
    let result = thread::scope(|scope| {
        let listening = thread::Builder::new().name("copy listener".to_owned());
        let listener = listening.spawn_scoped(scope, || {
            last.give(listen(running, ticket, hold.as_ref(), &connected));
            ticket.control().wake.raise();
        });
        let result = match listener {
            Ok(_) => pass_on(running, ticket, asked, hold.as_ref(), &connected, &last),
            Err(error) => failure(ExecError::StartFailed, error.to_string()),
        };
        // The listener ends with this, wherever it is.
        ticket.stop_listening();
        running.pipe.close();
        result
    });
    // One that gave its word leaves by itself.
    if matches!(result.error, None | Some(ExecError::StartFailed)) {
        running.job.is_empty_within(LEAVE_FOR);
    }
    Talked { result, folder: hold.and_then(Hold::into_folder) }
}

/// Reads all that the worker says, and passes the file on. There is a `hold` for a copy into the guest.
fn listen(
    running: &Running,
    ticket: &Ticket,
    hold: Option<&Hold<OwnedHandle>>,
    connected: &Mutex<bool>,
) -> Last {
    let (mut frames, mut back) = (Frames::new(), CreditReturn::with_window(ticket.window()));
    running.accept(&mut frames)?;
    *lock(connected) = true;
    ticket.control().wake.raise();
    loop {
        let Ok(Some(frame)) = running.pipe.next(&mut frames) else {
            return Err("the copy's worker ended without a word".to_owned());
        };
        let has_place = match frame.kind {
            FrameType::Data if hold.is_none() && !frame.payload.is_empty() => {
                ticket.send(FrameType::Data, &frame.payload).is_ok()
            }
            FrameType::Open if let Some(hold) = hold => {
                let open = |number| running.take_folder(number).map_err(|error| error.to_string());
                let taken = hold.take(&frame.payload, open);
                taken.map_err(|why| format!("the agent didn't get the destination's folder: {why}"))?;
                ticket.control().wake.raise();
                true
            }
            FrameType::Credit if hold.is_some() => {
                let credit = CreditPayload::decode(&frame.payload);
                if let Ok(CreditPayload(bytes)) = credit
                    && let Some(bytes) = back.dealt_with(bytes as usize)
                {
                    ticket.grant(bytes);
                }
                credit.is_ok()
            }
            FrameType::Result => {
                return match ResultPayload::decode(&frame.payload) {
                    Ok(ResultPayload::Cp(result)) => Ok(result),
                    _ => Err("the copy's worker gave no result that can be read".to_owned()),
                };
            }
            _ => false,
        };
        if !has_place {
            return Err("the copy's worker said something that has no place".to_owned());
        }
    }
}

/// Passes on what comes for the worker until the copy is over: by the worker's last word, a CANCEL or the
/// session's end. Gives what the host is to be told.
fn pass_on(
    running: &Running,
    ticket: &Ticket,
    to_ask: &Asked,
    hold: Option<&Hold<OwnedHandle>>,
    connected: &Mutex<bool>,
    last: &Handed<Last>,
) -> CpResultPayload {
    let (control, is_put) = (ticket.control(), hold.is_some());
    let connect_by = Instant::now() + CONNECT_FOR;
    let mut asked = false;
    // Whether the worker still has to be told that its folder is here.
    let mut untold = hold;
    // By when the RESULT has to be here, after a CANCEL or once the worker takes nothing more.
    let (mut cancelled, mut stuck): (Option<Instant>, Option<Instant>) = (None, None);
    loop {
        let stop = control.stopped();
        if stop == Some(Stop::SessionOver) {
            return failure(ExecError::ConnectionLost, "the connection is over");
        }
        if let Some(last) = last.take() {
            return match (last, stop) {
                // If it was cancelled only once the file was in its place, the file is there all the same.
                (Ok(result), None) => result,
                (Ok(result), Some(_)) if result.error.is_none() => result,
                (_, Some(_)) => failure(ExecError::Cancelled, CANCELLED),
                (Err(why), None) if !asked => failure(ExecError::StartFailed, why),
                (Err(why), None) => failure(ExecError::ConnectionLost, why),
            };
        }
        let now = Instant::now();
        // A worker that was asked for nothing yet, or that only reads, has nothing to clean up.
        if stop.is_some() && (!asked || !is_put) || cancelled.is_some_and(|until| now >= until) {
            return failure(ExecError::Cancelled, CANCELLED);
        }
        if stuck.is_some_and(|until| now >= until) {
            return failure(ExecError::ConnectionLost, NOT_TAKEN);
        }
        if !asked {
            if *lock(connected) {
                if let Err(why) = ask(running, window_frame(ticket.window()), to_ask) {
                    return failure(ExecError::StartFailed, why);
                }
                asked = true;
            } else if now >= connect_by || !running.is_alive() {
                let (error, why) = not_connected("copy", running.ended_with());
                return failure(error, why);
            } else {
                control.wake.wait(Some(now + LOOK));
            }
            continue;
        }
        if stop.is_some() {
            if cancelled.is_none() {
                cancelled = Some(now + AFTER_CANCEL);
                // One that can't be told is ended from here all the same.
                let _ = running.pipe.send(FrameType::Cancel, &[], now + AFTER_CANCEL);
            }
            control.wake.wait(cancelled);
            continue;
        }
        if let Some(hold) = untold {
            // What comes of the file waits until there can be one.
            if !hold.is_news() {
                control.wake.wait(None);
                continue;
            }
            untold = None;
            if running.pipe.send(FrameType::Open, &[], now + TAKE_FOR).is_err() {
                stuck = Some(Instant::now() + LEAVE_FOR);
            }
        }
        let (credit, Input { bytes, is_whole }) = (control.take_credit(), control.take_input());
        let has_news = credit > 0 || is_whole || !bytes.is_empty();
        if stuck.is_none() && has_news && !say(running, is_put, credit, &bytes, is_whole) {
            // It may have ended with a word, which is on its way then.
            stuck = Some(Instant::now() + LEAVE_FOR);
        } else if !has_news || stuck.is_some() {
            control.wake.wait(stuck);
        }
    }
}

/// Asks for it, after whatever goes `first`.
fn ask(running: &Running, first: Option<(FrameType, Vec<u8>)>, asked: &Asked) -> Result<(), String> {
    let until = Instant::now() + TAKE_FOR;
    first.into_iter().chain(asked.frames()?).try_for_each(|(kind, payload)| {
        let sent = running.pipe.send(kind, &payload, until);
        sent.map_err(|error| format!("the copy's worker didn't take the copy: {error}"))
    })
}

/// Tells the worker what the host sent, and says whether it took all of it. It always reads.
fn say(running: &Running, is_put: bool, credit: u32, bytes: &[u8], is_whole: bool) -> bool {
    let send = |kind, payload: &[u8]| running.pipe.send(kind, payload, Instant::now() + TAKE_FOR).is_ok();
    if !is_put {
        return credit == 0 || send(FrameType::Credit, &CreditPayload(credit).encode());
    }
    bytes.chunks(MAX_PAYLOAD_LEN).all(|piece| send(FrameType::Data, piece))
        && (!is_whole || send(FrameType::Data, &[]))
}
