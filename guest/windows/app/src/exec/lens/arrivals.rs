//! Hears of each process of a command as Windows makes it.
//!
//! A look every now and then is too late for a program that crashes right at its start, as Windows wants to know
//! by then whether it gets a dump.

use crate::broker::windows::sys::Owned;
use crate::exec::job::{Job, done};
use std::io::Result;
use std::sync::Arc;
use std::thread;
use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
use windows_sys::Win32::System::IO::{
    CreateIoCompletionPort, GetQueuedCompletionStatus, OVERLAPPED, PostQueuedCompletionStatus,
};
use windows_sys::Win32::System::Threading::INFINITE;

/// JOB_OBJECT_MSG_* from winnt.h.
const NEW_PROCESS: u32 = 6;
const EXIT_PROCESS: u32 = 7;
const ABNORMAL_EXIT_PROCESS: u32 = 8;
/// Whose word it is that comes out of the port, the job's or the one to stop.
const OF_THE_JOB: usize = 1;
const STOP: usize = 0;

/// Reports job membership changes until dropped.
pub struct Arrivals(Arc<Owned>);

impl Arrivals {
    /// Calls `say` with each PID and whether it joined the job, including current members.
    pub fn of(job: &Job, say: impl Fn(u32, bool) + Send + 'static) -> Result<Self> {
        // SAFETY: a plain call that makes a new port, whose handle is owned right away.
        let port = unsafe { CreateIoCompletionPort(INVALID_HANDLE_VALUE, std::ptr::null_mut(), 0, 1) };
        let port = Arc::new(Owned::new(port)?);
        let heard = port.clone();
        thread::Builder::new().name("lens arrivals".to_owned()).spawn(move || listen(&heard, &say))?;
        // Dropped, it ends the thread, so this comes before what can fail.
        let arrivals = Self(port);
        job.tell(arrivals.0.raw(), OF_THE_JOB)?;
        Ok(arrivals)
    }
}

impl Drop for Arrivals {
    fn drop(&mut self) {
        // SAFETY: the port is open, and nothing is behind the word.
        unsafe { PostQueuedCompletionStatus(self.0.raw(), 0, STOP, std::ptr::null()) };
    }
}

fn listen(port: &Owned, say: &impl Fn(u32, bool)) {
    while let Ok((message, whose, about)) = next(port) {
        match whose {
            OF_THE_JOB if message == NEW_PROCESS => say(about as u32, true),
            OF_THE_JOB if matches!(message, EXIT_PROCESS | ABNORMAL_EXIT_PROCESS) => say(about as u32, false),
            OF_THE_JOB => {}
            _ => return,
        }
    }
}

/// The next word: what it says, whose it is and what about, which for a job is the number of a process.
fn next(port: &Owned) -> Result<(u32, usize, usize)> {
    let (mut message, mut whose, mut about) = (0, 0, std::ptr::null_mut::<OVERLAPPED>());
    // SAFETY: the port is open, and the three are written during the call. The last is a number and no address.
    done(unsafe { GetQueuedCompletionStatus(port.raw(), &mut message, &mut whose, &mut about, INFINITE) })?;
    Ok((message, whose, about.addr()))
}

#[cfg(test)]
#[path = "arrivals_tests.rs"]
mod tests;
