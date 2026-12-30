//! Having the Lens worker answer one question, for no longer than there is time.

use super::ask::{Ask, MAX_TOLD_BYTES, Told, gather, pieces};
use crate::exec::frames::Frames;
use crate::exec::job::Job;
use crate::exec::pipe::{Expected, PrivatePipe};
use crate::exec::run::LOOK;
use crate::exec::start::{Part, Worker, start_worker};
use crate::exec::token::User;
use guesthouse_guest_exec::FrameType;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{RecvTimeoutError, channel};
use std::thread;
use std::time::Instant;

const NOT_STARTED: &str = "the worker that reads symbols and dumps can't be started";
const TOO_SLOW: &str = "the worker that reads symbols and dumps took too long and was ended";
const NO_ANSWER: &str = "the worker that reads symbols and dumps gave no answer that can be used";

/// Starts a worker as this user, and gives its answer. The worker is gone when this returns, which is right
/// after `until` at the latest. The error says why there is no answer.
pub fn ask(user: &User, ask: &Ask, until: Instant) -> Result<Told, &'static str> {
    if Instant::now() >= until {
        return Err(TOO_SLOW);
    }
    let started = || {
        let (pipe, job) = (PrivatePipe::new(&user.account)?, Job::create_kill_on_close()?);
        let worker = start_worker(user, Part::Lens, &pipe.name, &job)?;
        std::io::Result::Ok((pipe, job, worker))
    };
    // The job ends the worker when it is dropped.
    let (pipe, job, worker) = &started().map_err(|_| NOT_STARTED)?;
    if !worker.goes {
        return Err(NOT_STARTED);
    }
    let is_connected = &AtomicBool::new(false);
    let (answered, is_over) = channel::<()>();
    let said = thread::scope(|scope| {
        let watch = move || {
            loop {
                let left = until.saturating_duration_since(Instant::now());
                if is_over.recv_timeout(left.min(LOOK)) != Err(RecvTimeoutError::Timeout) {
                    return false;
                }
                let is_late = Instant::now() >= until;
                // One that is gone never connects. What one that did connect said may still be on its way.
                if is_late || !is_connected.load(Ordering::SeqCst) && !worker.is_alive() {
                    let _ = job.terminate(1);
                    pipe.close();
                    return is_late;
                }
            }
        };
        let watching = thread::Builder::new().name("lens worker's watch".to_owned());
        let watching = watching.spawn_scoped(scope, watch).map_err(|_| NOT_STARTED)?;
        let said = talk(user, ask, pipe, worker, is_connected, until);
        drop(answered);
        let was_late = watching.join().unwrap_or(false);
        said.ok_or(if was_late { TOO_SLOW } else { NO_ANSWER })
    })?;
    ask.answer(&said).ok_or(NO_ANSWER)
}

fn talk(
    user: &User,
    ask: &Ask,
    pipe: &PrivatePipe,
    worker: &Worker,
    is_connected: &AtomicBool,
    until: Instant,
) -> Option<Vec<u8>> {
    let mut frames = Frames::new();
    let expected = Expected { process: worker.id, session: user.session, account: &user.account };
    pipe.accept(&mut frames, &expected).ok()?;
    is_connected.store(true, Ordering::SeqCst);
    pieces(&ask.encode()).try_for_each(|piece| pipe.send(FrameType::Data, piece, until)).ok()?;
    gather(MAX_TOLD_BYTES, || pipe.next(&mut frames).ok().flatten())
}
