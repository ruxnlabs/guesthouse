//! The end of a copy: when its RESULT may be sent, and that no unfinished file stays. Nothing here is
//! Windows' own, so it is tested on any system. What is, is behind [`Processes`].
//!
//! Windows deletes an unfinished file with the worker that has it open. That isn't so in two moments: right
//! after the file was made, and right before it gets its place. So after each copy into the guest that
//! didn't end well, another worker looks for the file by its name, as the same user. It only does once the
//! first is certain to be gone, and there is no RESULT before both are.
//!
//! It looks in the open folder that the first worker had and never by the path, as another folder can have
//! that by then, and to find no file there says nothing. For this the agent gets a [`Hold`] of the folder
//! before the first worker makes a file.

use super::control::lock;
use super::frames::folder_number;
use super::link::Ticket;
use guesthouse_guest_exec::{CpResultPayload, ResultPayload};
use std::io::{self, ErrorKind};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::thread;
use std::time::Duration;

pub const LEFT_BEHIND: &str = "its unfinished file, whose name starts with .gh-cp-, may still be there";

/// How long the agent waits for Windows to say what a folder handle from a worker stands for.
#[cfg_attr(not(windows), allow(dead_code))]
pub const HANDLE_CHECK_FOR: Duration = Duration::from_secs(2);

/// How many handle checks may still be stuck past their time limit before new ones are refused outright.
#[cfg_attr(not(windows), allow(dead_code))]
pub const MOST_STUCK_CHECKS: usize = 8;

/// Runs a blocking handle check with a time limit so an untrusted handle that never answers can't hold
/// up the agent or its serial port.
#[cfg_attr(not(windows), allow(dead_code))]
pub struct BoundedCheck {
    stuck: Arc<Mutex<usize>>,
    limit: usize,
}

#[cfg_attr(not(windows), allow(dead_code))]
struct OnExit {
    stuck: Arc<Mutex<usize>>,
    detached: Arc<AtomicBool>,
}

impl Drop for OnExit {
    fn drop(&mut self) {
        let mut stuck = lock(&self.stuck);
        if self.detached.swap(true, Ordering::AcqRel) {
            *stuck -= 1;
        }
    }
}

#[cfg_attr(not(windows), allow(dead_code))]
impl BoundedCheck {
    pub fn new(limit: usize) -> Self {
        Self { stuck: Arc::new(Mutex::new(0)), limit }
    }

    pub fn is_full(&self) -> bool {
        *lock(&self.stuck) >= self.limit
    }

    #[cfg(test)]
    pub fn stuck(&self) -> usize {
        *lock(&self.stuck)
    }

    pub fn run<T, R>(
        &self,
        value: T,
        within: Duration,
        check: impl FnOnce(&T) -> io::Result<R> + Send + 'static,
        cancel: impl FnOnce(&thread::JoinHandle<()>),
    ) -> io::Result<(T, R)>
    where
        T: Send + 'static,
        R: Send + 'static,
    {
        if self.is_full() {
            return Err(io::Error::new(
                ErrorKind::TimedOut,
                "too many folder handle checks are already stuck",
            ));
        }
        let (done_tx, done_rx) = mpsc::sync_channel(1);
        let detached = Arc::new(AtomicBool::new(false));
        let guard = OnExit { stuck: Arc::clone(&self.stuck), detached: Arc::clone(&detached) };
        let handle = thread::Builder::new().name("folder check".to_owned()).spawn(move || {
            let _exit = guard;
            // Rebind `value` after `_exit` so a dropped handle closes before the stuck slot is released.
            let value = value;
            let outcome = check(&value).map(|result| (value, result));
            let _ = done_tx.send(outcome);
        })?;
        match done_rx.recv_timeout(within) {
            Ok(outcome) => {
                let _ = handle.join();
                outcome
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                let _ = handle.join();
                Err(io::Error::other("checking the folder handle failed"))
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                let still_running = {
                    let mut stuck = lock(&self.stuck);
                    if !detached.swap(true, Ordering::AcqRel) {
                        *stuck += 1;
                        true
                    } else {
                        false
                    }
                };
                if still_running {
                    cancel(&handle);
                    drop(handle);
                    return Err(io::Error::new(ErrorKind::TimedOut, "checking the folder handle timed out"));
                }
                let _ = handle.join();
                done_rx.try_recv().unwrap_or_else(|_| {
                    Err(io::Error::new(ErrorKind::TimedOut, "checking the folder handle timed out"))
                })
            }
        }
    }
}

/// The folder of a copy into the guest, once the agent has it open too. The worker makes no file before it
/// is told that, and it is only told after [`is_news`](Self::is_news) said so. So as long as there is no
/// folder here, there is no unfinished file either.
pub struct Hold<F>(Mutex<Held<F>>);

enum Held<F> {
    Nothing,
    /// The worker wasn't told.
    Untold(F),
    Told(F),
}

impl<F> Hold<F> {
    pub fn new() -> Self {
        Self(Mutex::new(Held::Nothing))
    }

    /// Takes the worker's word on where it has the folder, which has a place only once. `open` makes the
    /// folder of that number the agent's own. After an error nothing changed here. It is for the one thread
    /// that listens to the worker.
    pub fn take(&self, word: &[u8], open: impl FnOnce(u64) -> Result<F, String>) -> Result<(), String> {
        let number = folder_number(word).filter(|_| matches!(*lock(&self.0), Held::Nothing));
        // It can take its time, and nobody waits for the lock meanwhile.
        let folder = open(number.ok_or("it said something that has no place")?)?;
        *lock(&self.0) = Held::Untold(folder);
        Ok(())
    }

    /// Whether the worker is to be told now that the folder is here. This is only true once.
    pub fn is_news(&self) -> bool {
        let mut held = lock(&self.0);
        match std::mem::replace(&mut *held, Held::Nothing) {
            Held::Untold(folder) => {
                *held = Held::Told(folder);
                true
            }
            other => {
                *held = other;
                false
            }
        }
    }

    pub fn into_folder(self) -> Option<F> {
        match self.0.into_inner().unwrap_or_else(PoisonError::into_inner) {
            Held::Nothing => None,
            Held::Untold(folder) | Held::Told(folder) => Some(folder),
        }
    }
}

/// A copy's workers, of which there is one at a time.
pub trait Processes {
    /// What the agent has of an open folder.
    type Folder;

    /// Ends the worker, and says whether Windows said that it is gone. It takes its time before a no.
    fn end(&mut self) -> bool;

    /// Has another worker, in place of the one that is gone, remove the unfinished file from this folder as
    /// the same user. Its own word on that, if it gave one. It may still be there after this.
    fn clear(&mut self, folder: &Self::Folder) -> Option<CpResultPayload>;
}

/// How the talk with a copy's worker ended.
pub struct Talked<F> {
    /// What the host is to be told.
    pub result: CpResultPayload,
    /// Where the worker can have made a file. Without one it made none.
    pub folder: Option<F>,
}

/// Some of the copy's processes can't be ended, so nobody can say what becomes of the file.
struct Stuck;

/// Sees that nothing is left of a copy, and answers the host. If a worker can't be ended, the connection is
/// over without a RESULT, and the stream has its place until the worker is gone after all.
pub fn settle<P: Processes>(ticket: Ticket, mut processes: P, talked: Talked<P::Folder>) {
    let Talked { mut result, folder } = talked;
    // One that went well has its place, and there is nothing beside it.
    let folder = folder.filter(|_| result.error.is_some());
    match end_and_clear(&mut processes, folder.as_ref()) {
        Ok(true) => {}
        Ok(false) => {
            let message = result.message.get_or_insert_default();
            message.push_str(if message.is_empty() { "" } else { ", and " });
            message.push_str(LEFT_BEHIND);
        }
        Err(Stuck) => {
            ticket.abandon_stuck();
            while !processes.end() {}
            if let Some(folder) = &folder {
                processes.clear(folder);
                while !processes.end() {}
            }
            // Nobody hears the RESULT below. It only gives the place back.
        }
    }
    // Whoever hears the RESULT may want to do something with the folder.
    drop((processes, folder));
    ticket.finish(&ResultPayload::Cp(result));
}

/// Whether it is certain that there is no unfinished file.
fn end_and_clear<P: Processes>(processes: &mut P, folder: Option<&P::Folder>) -> Result<bool, Stuck> {
    if !processes.end() {
        return Err(Stuck);
    }
    let Some(folder) = folder else { return Ok(true) };
    let cleared = processes.clear(folder);
    if !processes.end() {
        return Err(Stuck);
    }
    Ok(cleared.is_some_and(|cleared| cleared.error.is_none()))
}

#[cfg(test)]
#[path = "settle_tests.rs"]
mod tests;
