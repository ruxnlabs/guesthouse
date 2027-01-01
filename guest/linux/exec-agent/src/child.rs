//! Starts a command's program, and waits for it to end.
//!
//! A new process first joins its cgroup, then gives up root's rights, then goes to its folder, and only
//! then becomes the program. So not one instruction of the program runs outside of the cgroup or with
//! rights it shouldn't have, and it can only start in a folder its own user may enter.
//!
//! No shell is ever in between. The program is looked for in the command's own `PATH`, by the new
//! process, so with the user's rights and from the command's folder. A file the kernel can't run isn't
//! handed to `/bin/sh`, as the C library would do it, but is an error.
//!
//! All of it is done on a thread of its own, as a start can hang, on a folder of a dead network drive
//! for one. A command's time limit and its CANCEL count from the first moment on.

use crate::account::{Account, Identity};
use crate::cgroup::{Group, JOIN};
use crate::link::Control;
use crate::sys::{self, Program};
use guesthouse_guest_exec::{ExecError, ExecOpen};
use std::collections::BTreeMap;
use std::convert::Infallible;
use std::ffi::{CString, OsStr, OsString};
use std::fs::File;
use std::io::{self, PipeReader, PipeWriter, Read, Write};
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::Instant;

/// What a shell adds to a signal's number to say that a process ended by it.
const SIGNAL_BASE: i64 = 128;
/// The longest name a file can have, which Linux' file systems have in common.
const MOST_NAME_BYTES: usize = 255;
const NEVER_STARTED: &str = "the command was to end before it started, so it didn't";
/// This program's own file, wherever it is and even if it was replaced since.
const OWN_PROGRAM: &str = "/proc/self/exe";

/// Names and values, whatever they hold.
pub type Environment = BTreeMap<OsString, OsString>;

/// How far a new process got. It writes this down if it fails, as std only passes on the error.
#[derive(Clone, Copy)]
#[repr(u8)]
enum Step {
    JoinCgroup = 1,
    StartSession = 2,
    ChangeUser = 3,
    ChangeFolder = 4,
}

impl Step {
    fn failure(step: Option<u8>) -> &'static str {
        match step {
            Some(step) if step == Self::JoinCgroup as u8 => "the command can't join its cgroup",
            Some(step) if step == Self::StartSession as u8 => "the command can't have a session of its own",
            Some(step) if step == Self::ChangeUser as u8 => "the command can't run as the guest's user",
            Some(step) if step == Self::ChangeFolder as u8 => "the command can't start in that folder",
            _ => "the command can't be started",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum State {
    Starting,
    Running,
    Ended {
        exit_code: i64,
        signal: Option<i32>,
        at: Instant,
    },
    /// It never started, or nobody can say how it ended.
    Failed(ExecError, String),
}

/// A program that was started, or is about to be.
pub struct Child {
    shared: Arc<Shared>,
}

struct Shared {
    /// The state, and the number of the first process once there is one.
    state: Mutex<(State, Option<u32>)>,
    control: Arc<Control>,
}

impl Shared {
    fn state(&self) -> MutexGuard<'_, (State, Option<u32>)> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn set(&self, state: State) {
        self.state().0 = state;
        self.control.wake.raise();
    }
}

impl Child {
    /// The program has the account's environment, what is in `session` on top of that, and on top of both what the
    /// OPEN sets.
    ///
    /// Answers with the program's standard input write end (when `open.stdin` is set) and the read ends of
    /// its standard output and standard error. Wakes `control` whenever the state changes. An error means
    /// that nothing was started. Nor is anything if the command has to end, or it is `time_up`, before its
    /// process is made.
    pub fn start(
        open: &ExecOpen,
        account: &Account,
        session: &Environment,
        group: &Group,
        control: Arc<Control>,
        time_up: Option<Instant>,
    ) -> Result<(Self, Option<PipeWriter>, PipeReader, PipeReader), String> {
        let failed = |error: io::Error| format!("the command can't be started: {error}");
        let (stdin_end, stdin) = if open.stdin {
            let (read, write) = io::pipe().map_err(failed)?;
            sys::set_nonblocking(write.as_fd()).map_err(failed)?;
            (read.into(), Some(write))
        } else {
            (Stdio::null(), None)
        };
        let (stdout, stdout_end) = io::pipe().map_err(failed)?;
        let (stderr, stderr_end) = io::pipe().map_err(failed)?;
        for pipe in [&stdout, &stderr] {
            sys::set_nonblocking(pipe.as_fd()).map_err(failed)?;
        }
        let program = program_for(open, account, session)?;
        let folder = open.cwd.as_deref().map(CString::new).transpose();
        let folder = folder.map_err(|_| "the command's folder has a zero byte in its name")?;
        let ends = [stdin_end, stdout_end.into(), stderr_end.into()];
        let child = Self::spawn(program, account.change_to.clone(), folder, ends, group, control, time_up);
        Ok((child.map_err(failed)?, stdin, stdout, stderr))
    }

    /// Starts this program again, as the account's user, with `words` on its command line and `socket`
    /// as its standard input. Nothing else of the agent's comes with it, and `secret` isn't on its command
    /// line, which every user can read, but in its environment. The rest is as with a command.
    pub fn start_own(
        words: &[&str],
        secret: (&str, &str),
        account: &Account,
        group: &Group,
        control: Arc<Control>,
        socket: OwnedFd,
    ) -> Result<Self, String> {
        let failed = |error: io::Error| format!("the copy can't be started: {error}");
        let args = ["guesthouse-exec-agent"].iter().chain(words).map(|word| word.as_bytes().to_vec());
        let (name, value) = secret;
        let own = account.environment().into_iter().map(|(name, value)| variable(OsStr::new(name), &value));
        let environment = own.chain([variable(OsStr::new(name), OsStr::new(value))]);
        let program = Program::new([OWN_PROGRAM.into()], args, environment)
            .map_err(|_| "the copy can't be started: the user's entry has a zero byte in it")?;
        let ends = [socket.into(), Stdio::null(), Stdio::null()];
        let folder = Some(c"/".to_owned());
        Self::spawn(program, account.change_to.clone(), folder, ends, group, control, None).map_err(failed)
    }

    fn spawn(
        program: Program,
        change_to: Option<Identity>,
        folder: Option<CString>,
        [stdin, stdout, stderr]: [Stdio; 3],
        group: &Group,
        control: Arc<Control>,
        time_up: Option<Instant>,
    ) -> io::Result<Self> {
        let (failed_step, failed_step_end) = io::pipe()?;
        sys::set_nonblocking(failed_step.as_fd())?;
        // The new process becomes the program by itself. There is none that std could find by this name.
        let mut command = Command::new("");
        command.stdin(stdin).stdout(stdout).stderr(stderr);
        let entry = Entry { door: group.door()?, change_to, folder, program, failed_step: failed_step_end };
        // SAFETY: `Entry::enter` only makes system calls, which is all a new process may do here.
        unsafe { command.pre_exec(move || entry.enter().map(|never| match never {})) };

        let shared = Arc::new(Shared { state: Mutex::new((State::Starting, None)), control });
        let watching = shared.clone();
        let thread = thread::Builder::new().name("exec child".to_owned());
        thread.spawn(move || watch(command, failed_step, time_up, &watching))?;
        Ok(Self { shared })
    }

    pub fn state(&self) -> State {
        self.shared.state().0.clone()
    }

    /// Whether the program may still come to life or go on living.
    pub fn is_alive(&self) -> bool {
        matches!(self.shared.state().0, State::Starting | State::Running)
    }

    pub fn first_process(&self) -> Option<u32> {
        self.shared.state().1
    }
}

/// Every argument arrives as it was given.
fn program_for(open: &ExecOpen, account: &Account, session: &Environment) -> Result<Program, String> {
    let own = account.environment().map(|(name, value)| (OsString::from(name), value));
    let mut environment = Environment::from(own);
    environment.extend(session.iter().map(|(name, value)| (name.clone(), value.clone())));
    for (name, value) in &open.env {
        if name.is_empty() || name.contains(['=', '\0']) || value.contains('\0') {
            return Err("the command's environment has a name or a value that can't be set".to_owned());
        }
        environment.insert(name.into(), value.into());
    }
    let search_path = environment.get(OsStr::new("PATH")).map_or(&[][..], |path| path.as_bytes());
    let paths = places(&open.command, search_path)?;
    let args = [&open.command].into_iter().chain(&open.args).map(|arg| arg.clone().into_bytes());
    let environment = environment.iter().map(|(name, value)| variable(name, value));
    Program::new(paths, args, environment)
        .map_err(|_| "the command can't be started: it has a zero byte in its name or an argument".to_owned())
}

/// One as a program finds it in its environment.
fn variable(name: &OsStr, value: &OsStr) -> Vec<u8> {
    [name.as_bytes(), b"=", value.as_bytes()].concat()
}

/// Where the command can be, in order: only where it says if it names a folder, and otherwise in each
/// of the search path's. An empty one of those is the folder the command starts in.
fn places(command: &str, search_path: &[u8]) -> Result<Vec<Vec<u8>>, String> {
    if command.is_empty() {
        return Err("the command can't be started: it has no name".to_owned());
    }
    if command.contains('/') {
        return Ok(vec![command.as_bytes().to_vec()]);
    }
    // Checked here, so that a long name isn't copied for every folder.
    if command.len() > MOST_NAME_BYTES {
        return Err("the command can't be started: its name is too long".to_owned());
    }
    let place = |folder: &[u8]| match folder {
        [] => command.as_bytes().to_vec(),
        folder => [folder, b"/", command.as_bytes()].concat(),
    };
    Ok(search_path.split(|byte| *byte == b':').map(place).collect())
}

fn watch(mut command: Command, mut failed_step: PipeReader, time_up: Option<Instant>, shared: &Shared) {
    // The last moment to look. After it, whoever ends the command has a process to kill.
    if let Some(error) = shared.control.has_to_end(time_up) {
        return shared.set(State::Failed(error, NEVER_STARTED.to_owned()));
    }
    let spawned = command.spawn();
    // It holds this end's copies of the child's standard pipes.
    drop(command);
    let mut child = match spawned {
        Ok(child) => child,
        Err(error) => {
            let mut step = [0];
            let step = failed_step.read(&mut step).is_ok_and(|read| read == 1).then_some(step[0]);
            let why = format!("{}: {error}", Step::failure(step));
            return shared.set(State::Failed(ExecError::StartFailed, why));
        }
    };
    *shared.state() = (State::Running, Some(child.id()));
    shared.control.wake.raise();
    match child.wait() {
        Ok(status) => {
            let (exit_code, signal) = exit_code(status);
            shared.set(State::Ended { exit_code, signal, at: Instant::now() });
        }
        // The agent was started with its children's ends ignored, so the kernel kept nothing of it.
        Err(error) => {
            let why = format!("how the command ended isn't known: {error}");
            shared.set(State::Failed(ExecError::ConnectionLost, why));
        }
    }
}

/// The program's own code (0 to 255) with `None`, or `128 + signal` with the raw terminating signal.
fn exit_code(status: ExitStatus) -> (i64, Option<i32>) {
    match (status.code(), status.signal()) {
        (Some(code), _) => (i64::from(code), None),
        (None, signal) => (SIGNAL_BASE + i64::from(signal.unwrap_or(0)), signal),
    }
}

/// What a new process does before it becomes the program. Its files close when it does.
struct Entry {
    door: File,
    change_to: Option<Identity>,
    folder: Option<CString>,
    program: Program,
    failed_step: PipeWriter,
}

impl Entry {
    /// In the new process, where nothing may take memory or a lock. It only comes back with an error.
    fn enter(&self) -> io::Result<Infallible> {
        self.step(Step::JoinCgroup, || (&self.door).write_all(JOIN))?;
        // So a Ctrl+C or a hangup of the agent's own terminal, in a test, isn't the command's.
        self.step(Step::StartSession, sys::start_own_session)?;
        if let Some(user) = &self.change_to {
            self.step(Step::ChangeUser, || sys::become_user(user))?;
        }
        if let Some(folder) = &self.folder {
            self.step(Step::ChangeFolder, || sys::change_folder(folder))?;
        }
        Err(sys::become_program(&self.program))
    }

    fn step(&self, step: Step, work: impl FnOnce() -> io::Result<()>) -> io::Result<()> {
        let done = work();
        if done.is_err() {
            let _ = (&self.failed_step).write(&[step as u8]);
        }
        done
    }
}

#[cfg(test)]
#[path = "child_tests.rs"]
mod tests;
