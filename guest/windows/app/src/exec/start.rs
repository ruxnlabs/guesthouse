//! Starting this program again as the user's, for one command, one copy or one question of Lens's.

use super::job::{Job, end_process, is_error, own_image, system_folder};
use super::run::END_FOR;
use super::token::User;
use crate::broker::windows::launch::Environment;
use crate::broker::windows::sys::{Owned, wide};
use std::io::Error;
use std::thread;
use std::time::Duration;
use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, WAIT_OBJECT_0};
use windows_sys::Win32::System::Threading::{
    CREATE_NO_WINDOW, CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT, CreateProcessAsUserW,
    PROCESS_INFORMATION, ResumeThread, STARTUPINFOW, WaitForSingleObject,
};

/// How often a worker is tried to be started while this program's file gets another name, and the pause between.
const MOST_TRIES: u32 = 5;
const BETWEEN_TRIES: Duration = Duration::from_millis(20);

/// What a worker is for.
#[derive(Debug, Clone, Copy)]
pub enum Part {
    /// A command or a copy.
    Exec,
    /// A question of Lens's.
    Lens,
}

impl Part {
    /// The word that this program knows it by.
    fn word(self) -> &'static str {
        match self {
            Self::Exec => "exec-worker",
            Self::Lens => "lens-worker",
        }
    }
}

/// A worker's process that was made.
pub struct Worker {
    pub process: Owned,
    pub id: u32,
    /// Otherwise it stands still at its start, and Windows didn't say that it is gone.
    pub goes: bool,
}

impl Worker {
    pub fn is_alive(&self) -> bool {
        // SAFETY: the handle is open.
        unsafe { WaitForSingleObject(self.process.raw(), 0) != WAIT_OBJECT_0 }
    }
}

/// Starts this program again as the user's, on their desktop, for what `part` says. It runs its first
/// instruction inside the job. No secret is on its command line, which any program can read, only the pipe's
/// name, and only this one process is let in there.
pub fn start_worker(user: &User, part: Part, pipe: &str, job: &Job) -> Result<Worker, Error> {
    let environment = Environment::of(&user.token)?;
    let mut tries = 1;
    let made = loop {
        // An agent that waits for a command before it gives way to a newer one still starts workers of its own
        // kind.
        let program = own_image().ok_or_else(Error::last_os_error)?;
        match make_process(user, &program, part, pipe, &environment) {
            // An update gave this program's file another name just now.
            Err(error) if is_error(&error, ERROR_FILE_NOT_FOUND) && tries < MOST_TRIES => {
                tries += 1;
                thread::sleep(BETWEEN_TRIES);
            }
            made => break made?,
        }
    };
    let (process, thread) = (Owned::new(made.hProcess)?, Owned::new(made.hThread)?);
    let goes = job.assign(process.raw()).and_then(|()| {
        // SAFETY: the handle is of the new process's one thread, which was made suspended.
        if unsafe { ResumeThread(thread.raw()) } == u32::MAX { Err(Error::last_os_error()) } else { Ok(()) }
    });
    let id = made.dwProcessId;
    match goes {
        Ok(()) => Ok(Worker { process, id, goes: true }),
        // It may not be in the job, and would stay as it is for ever.
        Err(error) if end_process(&process, END_FOR) => Err(error),
        Err(_) => Ok(Worker { process, id, goes: false }),
    }
}

/// Makes the worker's process, which stands still at its start.
fn make_process(
    user: &User,
    program: &str,
    part: Part,
    pipe: &str,
    environment: &Environment,
) -> Result<PROCESS_INFORMATION, Error> {
    let (mut line, program) = (wide(&format!("\"{program}\" {} {pipe}", part.word())), wide(program));
    let (folder, mut desktop) = (wide(&system_folder()?), wide(r"winsta0\default"));
    let startup = STARTUPINFOW {
        cb: size_of::<STARTUPINFOW>() as u32,
        lpDesktop: desktop.as_mut_ptr(),
        ..Default::default()
    };
    let mut made = PROCESS_INFORMATION::default();
    // SAFETY: every text ends with a nul and lives until after the call, as the token and the environment
    // do. The new process inherits no handle.
    let started = unsafe {
        CreateProcessAsUserW(
            user.token.raw(),
            program.as_ptr(),
            line.as_mut_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            0,
            CREATE_UNICODE_ENVIRONMENT | CREATE_NO_WINDOW | CREATE_SUSPENDED,
            environment.raw(),
            folder.as_ptr(),
            &startup,
            &mut made,
        )
    };
    if started == 0 { Err(Error::last_os_error()) } else { Ok(made) }
}
