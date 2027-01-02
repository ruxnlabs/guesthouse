//! Sees one command through, from its OPEN to its RESULT.
//!
//! One thread does it for each command. It waits for all that can happen at once: output, credit, the
//! program's end, the time limit and a CANCEL. It never sends a RESULT before the command's whole tree
//! is gone, or before the output that got as far as the pipes is sent, as far as the host still takes it.
//!
//! If the tree can't be ended, there is no telling how the command ended. The RESULT says so and is an
//! error, whatever the program's own end was, and the connection is over with it. The trying goes on.

use crate::account::{self, ACCOUNT_FILE, Account, NoAccount};
use crate::cgroup::{Group, Root};
use crate::child::{Child, Environment, State};
use crate::copy;
use crate::desktop::Desktop;
use crate::lens::clock::ClockBracket;
use crate::lens::session::LinuxLensSession;
use crate::link::{Control, Input, Stop, Ticket};
use crate::sys::{self, For};
use guesthouse_guest_exec::{
    CreditReturn, ExecError, ExecOpen, ExecResultPayload, FrameType, LensMode, MAX_PAYLOAD_LEN, OpenKind,
    ResultPayload,
};
use std::io::{ErrorKind, PipeReader, PipeWriter, Read, Write};
use std::os::fd::AsFd;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// How long the last output of a command that was ended waits for credit. The host has asked for the
/// end, or is waiting for a time limit, so it isn't kept waiting for a reader that stands still.
const LAST_OUTPUT_FOR: Duration = Duration::from_secs(1);

const NOT_ALL_ENDED: &str = "some of what the command started can't be ended and may still run";
const OUTPUT_LEFT_OUT: &str = "the end of the output is missing, as it wasn't read in time";

/// Why nothing was started.
#[derive(Debug, PartialEq, Eq)]
pub struct NotStarted {
    pub error: ExecError,
    pub why: String,
}

impl From<String> for NotStarted {
    fn from(why: String) -> Self {
        Self { error: ExecError::StartFailed, why }
    }
}

/// What to say when there is no account for the command. One that may not have root's rights and could only
/// have had those is told so.
fn no_account(open: &ExecOpen, why: NoAccount) -> NotStarted {
    let is_denied = open.unprivileged && matches!(why, NoAccount::IsRoot(_));
    let error = if is_denied { ExecError::PermissionDenied } else { ExecError::StartFailed };
    NotStarted { error, why: why.to_string() }
}

/// What is the same for every command and copy.
pub struct Runner {
    cgroup_root: Option<PathBuf>,
    default_user: Option<String>,
    desktop: Desktop,
}

impl Runner {
    pub fn new(cgroup_root: Option<PathBuf>, default_user: Option<String>) -> Self {
        Self { cgroup_root, default_user, desktop: Desktop::default() }
    }

    #[cfg(test)]
    pub fn with_desktop(self, desktop: Desktop) -> Self {
        Self { desktop, ..self }
    }

    /// Whether a command's processes can be held together here. It is asked again for every command.
    pub fn check(&self) -> Result<(), String> {
        self.new_group(0).map(drop)
    }

    fn new_group(&self, stream_id: u32) -> Result<Group, String> {
        Root::find(self.cgroup_root.as_deref())?.create(stream_id)
    }

    /// Whom a command or a copy runs as.
    pub fn account(&self, admin: bool) -> Result<Account, NoAccount> {
        account::find(admin, self.default_user.as_deref(), Path::new(ACCOUNT_FILE))
    }

    /// Whom a command runs as. Without `admin` that is never root, whether it is `unprivileged` or not.
    fn account_for(&self, open: &ExecOpen) -> Result<Account, NotStarted> {
        if open.admin && open.unprivileged {
            let why = "the command was asked for both with and without administrator rights".to_owned();
            return Err(NotStarted { error: ExecError::PermissionDenied, why });
        }
        if open.admin && open.desktop {
            return Err("the command was asked for both as root and in the user's desktop session"
                .to_owned()
                .into());
        }
        self.account(open.admin).map_err(|why| no_account(open, why))
    }

    pub fn serve_any(&self, ticket: Ticket, open: &OpenKind) {
        match open {
            OpenKind::Exec(open) => self.serve(ticket, open),
            OpenKind::CpGet(_) | OpenKind::CpPut(_) => {
                copy::serve(self, self.new_group(ticket.stream_id()), ticket, open);
            }
        }
    }

    pub fn serve(&self, ticket: Ticket, open: &ExecOpen) {
        let started = Instant::now();
        self.serve_in(self.new_group(ticket.stream_id()), ticket, open, started);
    }

    pub fn serve_in(&self, group: Result<Group, String>, ticket: Ticket, open: &ExecOpen, started: Instant) {
        let group = group.map_err(NotStarted::from);
        let running = match group.and_then(|group| self.start(&ticket, open, group, started)) {
            Ok(running) => running,
            Err(NotStarted { error, why }) => {
                let result = failure(error, why, started);
                return ticket.finish(&ResultPayload::Exec(result));
            }
        };
        let (result, running) = running.see_through();
        let result = ResultPayload::Exec(result);
        if let Some(stuck) = running {
            ticket.give_up(&result);
            while !stuck.group.end_all_for_good(|| stuck.child.is_alive()) {}
        }
        // Only now is the command's place free again.
        ticket.finish(&result);
    }

    fn start<'a>(
        &self,
        ticket: &'a Ticket,
        open: &ExecOpen,
        group: Group,
        started: Instant,
    ) -> Result<Running<'a>, NotStarted> {
        let lens_cfg = open.lens.as_ref().filter(|cfg| cfg.mode != LensMode::Off);
        // Capture the start clock bracket before account lookup, desktop lookup, and directory creation.
        let lens_clock = lens_cfg.map(|_| ClockBracket::start());
        let account = self.account_for(open)?;
        // A limit further off than the clock goes is none.
        let limit = open.timeout_ms.map(Duration::from_millis);
        let time_up = limit.and_then(|limit| started.checked_add(limit));
        let control = ticket.control().clone();
        let mut session = if open.desktop {
            self.desktop.environment(&account, &group, &control, time_up)?
        } else {
            Environment::new()
        };
        let lens = lens_cfg.zip(lens_clock).map(|(cfg, clock)| {
            LinuxLensSession::start(ticket.stream_id(), open, cfg, &account, &mut session, clock)
        });
        let (child, stdin, stdout, stderr) =
            Child::start(open, &account, &session, &group, control, time_up)?;
        let stdin = stdin.map(|pipe| Stdin::new(pipe, ticket.window()));
        let outputs = vec![Output::new(FrameType::Stdout, stdout), Output::new(FrameType::Stderr, stderr)];
        Ok(Running {
            ticket,
            group,
            child,
            stdin,
            outputs,
            lens,
            started,
            time_up,
            piece: vec![0; MAX_PAYLOAD_LEN],
        })
    }
}

fn failure(error: ExecError, why: String, started: Instant) -> ExecResultPayload {
    let duration_ms = milliseconds(started, Instant::now());
    ExecResultPayload { error: Some(error), message: Some(why), duration_ms, ..Default::default() }
}

fn milliseconds(from: Instant, to: Instant) -> u64 {
    u64::try_from(to.saturating_duration_since(from).as_millis()).unwrap_or(u64::MAX)
}

/// One of the pipes a command writes to.
struct Output {
    kind: FrameType,
    pipe: PipeReader,
    /// How much is still to come, once no one is left who writes to it.
    left: Option<usize>,
}

impl Output {
    fn new(kind: FrameType, pipe: PipeReader) -> Self {
        Self { kind, pipe, left: None }
    }

    /// Sends one piece, and says whether there can be more.
    fn send_piece(&mut self, ticket: &Ticket, piece: &mut [u8]) -> bool {
        let room = ticket.room().min(self.left.unwrap_or(usize::MAX)).min(piece.len());
        if room == 0 {
            return true;
        }
        match self.pipe.read(&mut piece[..room]) {
            Ok(read @ 1..) => {
                ticket.send(self.kind, &piece[..read]);
                self.left = self.left.map(|left| left - read);
                self.left != Some(0)
            }
            Err(error) if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => true,
            Ok(0) | Err(_) => false,
        }
    }
}

/// The pipe a command reads standard input from, while it is still open.
struct Stdin {
    pipe: PipeWriter,
    /// Bytes from the host waiting to be written, starting at `written`. Strictly bounded by the
    /// stream's credit window, since credit only comes back after bytes are written into the pipe.
    buffer: Vec<u8>,
    written: usize,
    /// The host sent the empty DATA that marks EOF.
    eof: bool,
    back: CreditReturn,
}

impl Stdin {
    fn new(pipe: PipeWriter, window: u32) -> Self {
        Self { pipe, buffer: Vec::new(), written: 0, eof: false, back: CreditReturn::with_window(window) }
    }

    fn has_pending(&self) -> bool {
        self.written < self.buffer.len()
    }

    /// Appends what came from the host, compacting first so the buffer stays within the credit window.
    fn take_from(&mut self, control: &Control) {
        let Input { bytes, is_whole } = control.take_input();
        if !bytes.is_empty() {
            if !self.has_pending() {
                self.buffer = bytes;
                self.written = 0;
            } else {
                if self.written > 0 {
                    self.buffer.drain(..self.written);
                    self.written = 0;
                }
                self.buffer.extend_from_slice(&bytes);
            }
        }
        if is_whole {
            self.eof = true;
        }
    }

    /// Pulls arriving input and writes as much as the pipe accepts without blocking. Returns `false`
    /// when the pipe should be closed now (all bytes written up to EOF, or the reader closed/failed).
    fn pump(&mut self, ticket: &Ticket) -> bool {
        self.take_from(ticket.control());
        let mut total_written = 0;
        while self.written < self.buffer.len() {
            match self.pipe.write(&self.buffer[self.written..]) {
                Ok(0) => return false,
                Ok(written) => {
                    self.written += written;
                    total_written += written;
                }
                Err(error) if error.kind() == ErrorKind::Interrupted => {}
                Err(error) if error.kind() == ErrorKind::WouldBlock => break,
                // The child closed fd 0 or exited: drop the pipe and buffer without granting more credit.
                Err(_) => return false,
            }
        }
        if !self.has_pending() && !self.buffer.is_empty() {
            self.buffer = Vec::new();
            self.written = 0;
        }
        if self.eof && !self.has_pending() {
            return false;
        }
        if !self.eof
            && total_written > 0
            && let Some(bytes) = self.back.dealt_with(total_written)
        {
            ticket.grant(bytes);
        }
        true
    }
}

/// How a command's first process came to its end.
enum End {
    Exited { exit_code: i64, signal: Option<i32>, at: Instant },
    Failed(ExecError, String),
    Stopped(ExecError),
}

struct Running<'a> {
    ticket: &'a Ticket,
    /// Dropped with the rest at the end, which is before the RESULT, unless that says it can't be.
    group: Group,
    child: Child,
    /// Present only while the program's stdin pipe is open.
    stdin: Option<Stdin>,
    /// Those that can still bring something.
    outputs: Vec<Output>,
    /// Active when the host requested Lens capture for this command.
    lens: Option<LinuxLensSession>,
    started: Instant,
    time_up: Option<Instant>,
    piece: Vec<u8>,
}

impl Running<'_> {
    /// How the command ended, once all of it did. If that can't be brought about, this comes back too.
    fn see_through(mut self) -> (ExecResultPayload, Option<Self>) {
        let mut result = ExecResultPayload::default();
        let mut at = None;
        let mut exit_signal = None;
        let mut hang_sample = None;
        let end = self.wait_for_end();
        // Close stdin before ending leftovers and draining output so any child still reading fd 0 sees EOF.
        self.stdin = None;
        let first = self.child.first_process();
        let all_ended = match end {
            End::Failed(error, why) => {
                (result.error, result.message) = (Some(error), Some(why));
                if let Some(lens) = self.lens.as_mut() {
                    lens.stop_clock();
                }
                self.outputs.clear();
                let ended_all = self.group.end_all(|| false);
                if first.is_some()
                    && let Some(lens) = self.lens.as_mut()
                {
                    if ended_all {
                        lens.final_drain(&self.group, first);
                        lens.cleanup();
                    }
                } else if let Some(mut lens) = self.lens.take() {
                    lens.cleanup();
                }
                ended_all
            }
            End::Exited { exit_code, signal, at: ended } => {
                (result.exit_code, exit_signal, at) = (Some(exit_code), signal, Some(ended));
                result.killed_children = self.group.has_leftovers(first);
                if let Some(lens) = self.lens.as_mut() {
                    lens.stop_clock();
                    lens.poll(&self.group, first);
                }
                let ended_all = !result.killed_children || self.group.end_all(|| false);
                if ended_all && let Some(lens) = self.lens.as_mut() {
                    if result.killed_children {
                        lens.final_drain(&self.group, first);
                    }
                    lens.cleanup();
                }
                ended_all
            }
            End::Stopped(error) => {
                // Before its number is known, only that process itself can be in there.
                result.killed_children = first.is_some() && self.group.holds_others(first);
                result.error = Some(error);
                if let Some(lens) = self.lens.as_mut() {
                    if first.is_some() && error == ExecError::Timeout {
                        hang_sample = Some(lens.sample_hang(&self.group, first));
                    }
                    lens.stop_clock();
                }
                let ended_all = self.group.end_all(|| self.child.is_alive());
                if first.is_some()
                    && let Some(lens) = self.lens.as_mut()
                {
                    if ended_all {
                        lens.final_drain(&self.group, first);
                        lens.cleanup();
                    }
                } else if let Some(mut lens) = self.lens.take() {
                    lens.cleanup();
                }
                ended_all
            }
        };
        result.duration_ms = milliseconds(self.started, at.unwrap_or_else(Instant::now));
        let ended_by_itself = result.error.is_none();
        let all_sent = self.send_rest(!ended_by_itself || !all_ended);
        if !all_sent
            && ended_by_itself
            && let Some(stop) = self.ticket.control().stopped()
        {
            (result.exit_code, result.error) = (None, Some(stop.error()));
        }
        if !all_ended {
            (result.exit_code, result.error) = (None, Some(ExecError::ConnectionLost));
        }
        if let Some(lens) = self.lens.take() {
            result.lens =
                Some(Box::new(lens.build_result(&result, exit_signal, first, hang_sample.as_ref())));
        }
        let notes = [(all_ended, NOT_ALL_ENDED), (all_sent, OUTPUT_LEFT_OUT)];
        let notes = notes.iter().filter(|(fine, _)| !fine).map(|(_, note)| (*note).to_owned());
        let said: Vec<_> = result.message.into_iter().chain(notes).collect();
        result.message = (!said.is_empty()).then(|| said.join(", and "));
        (result, (!all_ended).then_some(self))
    }

    /// Passes input and output on until the first process ends or has to.
    fn wait_for_end(&mut self) -> End {
        loop {
            // Before the look at what changed, so a change right after it ends the wait below.
            self.ticket.control().wake.clear();
            let mut first = None;
            if let Some(lens) = &mut self.lens {
                first = self.child.first_process();
                if first.is_some() {
                    lens.poll_if_due(&self.group, first);
                }
            }
            match self.child.state() {
                State::Starting | State::Running => {}
                State::Ended { exit_code, signal, at } => return End::Exited { exit_code, signal, at },
                State::Failed(error, why) => return End::Failed(error, why),
            }
            if let Some(error) = self.ticket.control().has_to_end(self.time_up) {
                return End::Stopped(error);
            }
            self.feed_stdin();
            let until = match (self.lens.as_ref().filter(|_| first.is_some()), self.time_up) {
                (Some(lens), Some(time_up)) => Some(time_up.min(lens.next_poll())),
                (Some(lens), None) => Some(lens.next_poll()),
                (None, time_up) => time_up,
            };
            self.pass_on(until);
        }
    }

    /// Moves arriving host input into the child's stdin pipe, or discards leftovers once stdin is closed.
    fn feed_stdin(&mut self) {
        let Some(stdin) = &mut self.stdin else {
            let _ = self.ticket.control().take_input();
            return;
        };
        if !stdin.pump(self.ticket) {
            self.stdin = None;
        }
    }

    /// Sends what is left in the pipes, and says whether all of it went out. The command's processes are
    /// gone, so that is a fixed amount: a process elsewhere that was handed a pipe can't draw it out.
    ///
    /// The time limit was the command's own, so a slow reader has all the time it wants after that,
    /// unless it is `hurried` or the host cancels.
    fn send_rest(&mut self, hurried: bool) -> bool {
        self.outputs.retain_mut(|output| {
            let waiting = sys::bytes_waiting(output.pipe.as_fd()).unwrap_or(0);
            output.left = Some(waiting);
            waiting > 0
        });
        let mut until = hurried.then(|| Instant::now() + LAST_OUTPUT_FOR);
        while !self.outputs.is_empty() {
            self.ticket.control().wake.clear();
            let _ = self.ticket.control().take_input();
            match self.ticket.control().stopped() {
                Some(Stop::SessionOver) => return false,
                Some(Stop::Cancelled) if until.is_none() => until = Some(Instant::now() + LAST_OUTPUT_FOR),
                _ => {}
            }
            if until.is_some_and(|until| Instant::now() >= until) {
                return false;
            }
            self.pass_on(until);
        }
        true
    }

    /// Waits until something happens or it is `until`, and sends what output there is. Without room for
    /// any, the output pipes aren't looked at, so the program that fills them has to wait, and only that
    /// one. Standard input is watched for writing only while unwritten bytes wait in its buffer.
    fn pass_on(&mut self, until: Option<Instant>) {
        let has_room = self.ticket.room() > 0;
        let mut watched = vec![(self.ticket.control().wake.as_fd(), For::Reading)];
        if has_room {
            watched.extend(self.outputs.iter().map(|output| (output.pipe.as_fd(), For::Reading)));
        }
        if let Some(stdin) = self.stdin.as_ref().filter(|stdin| stdin.has_pending()) {
            watched.push((stdin.pipe.as_fd(), For::Writing));
        }
        let ready = sys::wait_for(&watched, until);
        if has_room {
            let mut ready = ready.into_iter().skip(1);
            self.outputs.retain_mut(|output| {
                ready.next() != Some(true) || output.send_piece(self.ticket, &mut self.piece)
            });
        }
    }
}

#[cfg(test)]
#[path = "exec_tests.rs"]
mod tests;
