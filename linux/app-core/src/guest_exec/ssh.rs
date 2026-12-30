//! Interim Linux guest-exec transport over hardened SSH stdio.
//!
//! Launches `guesthouse-exec-agent` inside a running Linux guest under `systemd-run --pipe --wait`
//! so the agent receives a delegated cgroup v2 subtree for process-tree containment while speaking
//! wire format v1 directly on raw binary stdin/stdout. SSH diagnostics on stderr are drained into a
//! bounded background buffer so they can never deadlock or corrupt framed stdout.
//!
//! Every remote command sent to SSH is a fixed static string; no user or guest text is ever
//! interpolated into a remote command line.

use crate::context::Context;
use crate::guest_end::GuestEnd;
use crate::guest_exec::connect::{ConnectError, GuestConnector, GuestPathStyle, GuestStream};
use crate::guest_exec::not_running_message;
use crate::guest_shell::{
    MOST_OUTPUT, ShellAnswer, ShellRequest, SshShell, hardened_ssh_args, last_kept, read_tail,
};
use crate::machine::{Kind, Machine};
use crate::slots;
use crate::tasks::{State, status};
use guesthouse_guest_exec::ExecError;
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::fs::{OFlags, fcntl_getfl, fcntl_setfl};
use rustix::io::Errno;
use rustix::process::{Pid, Signal, kill_process_group};
use sha2::{Digest, Sha256};
use std::env;
use std::ffi::OsStr;
use std::fs;
use std::io::{self, ErrorKind, Read, Write};
use std::os::fd::AsFd;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const GUEST_SSH_PORT: u16 = 22;
const AGENT_BINARY_NAME: &str = "guesthouse-exec-agent";
/// Optional environment override pointing at a specific host `guesthouse-exec-agent` binary.
pub const EXEC_AGENT_ENV: &str = "GUESTHOUSE_EXEC_AGENT";

pub(super) const CHECK_AGENT_COMMAND: &str = "[ -f /usr/local/lib/guesthouse/exec-agent ] && [ -x /usr/local/lib/guesthouse/exec-agent ] && \
     sha256sum /usr/local/lib/guesthouse/exec-agent";
pub(super) const INSTALL_AGENT_COMMAND: &str = "set -e; umask 022; mkdir -p /usr/local/lib/guesthouse; \
     IFS= read -r expected; \
     tmp=$(mktemp /usr/local/lib/guesthouse/.exec-agent.XXXXXX); \
     trap 'rm -f \"$tmp\"' EXIT; \
     cat > \"$tmp\"; \
     actual=$(sha256sum \"$tmp\"); \
     actual=${actual%% *}; \
     if [ -z \"$expected\" ] || [ \"$actual\" != \"$expected\" ]; then \
         echo \"checksum mismatch: got $actual\" >&2; exit 1; \
     fi; \
     chmod 0755 \"$tmp\"; \
     mv -f \"$tmp\" /usr/local/lib/guesthouse/exec-agent; \
     trap - EXIT; \
     printf '%s\\n' \"$actual\"";
pub(super) const LAUNCH_AGENT_COMMAND: &str =
    "systemd-run --quiet --pipe --wait --collect -p Delegate=yes /usr/local/lib/guesthouse/exec-agent";

const AGENT_CHECK_SECONDS: u64 = 15;
const AGENT_UPLOAD_SECONDS: u64 = 60;
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(5);
const WRITE_POLL_SLICE: Duration = Duration::from_millis(50);
const MAX_POLL_SLICE: Duration = Duration::from_secs(3600);
const EOF_WAIT_GRACE: Duration = Duration::from_millis(500);
const SHUTDOWN_GRACE: Duration = Duration::from_millis(200);
const EXIT_POLL: Duration = Duration::from_millis(5);
const STDERR_GRACE: Duration = Duration::from_millis(500);

/// Connects to a running Linux guest's `guesthouse-exec-agent` over hardened SSH stdio.
pub struct SshExecConnector {
    context: Context,
    machine: Machine,
    ssh_program: PathBuf,
    agent_binary: Option<PathBuf>,
    cancel: Arc<AtomicBool>,
}

impl SshExecConnector {
    pub fn new(context: Context, machine: Machine) -> Self {
        Self {
            context,
            machine,
            ssh_program: PathBuf::from("ssh"),
            agent_binary: None,
            cancel: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn with_cancel(mut self, cancel: Arc<AtomicBool>) -> Self {
        self.cancel = cancel;
        self
    }

    fn is_cancelled(&self) -> bool {
        self.cancel.load(Ordering::Acquire)
    }

    #[cfg(test)]
    pub(crate) fn with_ssh_program(mut self, program: PathBuf) -> Self {
        self.ssh_program = program;
        self
    }

    #[cfg(test)]
    pub(crate) fn with_agent_binary(mut self, binary: PathBuf) -> Self {
        self.agent_binary = Some(binary);
        self
    }
}

impl GuestConnector for SshExecConnector {
    fn path_style(&self) -> GuestPathStyle {
        GuestPathStyle::Posix
    }

    fn connect(&self) -> Result<Box<dyn GuestStream>, ConnectError> {
        if self.is_cancelled() {
            return Err(cancelled());
        }
        let found = status(&self.context, &self.machine);
        let Some(slot_number) = found.slot.filter(|_| found.state == State::Running) else {
            return Err(ConnectError {
                error: ExecError::VmNotRunning,
                message: not_running_message(&self.machine.name, found.state),
            });
        };

        // Windows guests use `TcpExecConnector` (`tcp.rs`); plain VMs have no guest agent at all.
        if self.machine.kind != Kind::Linux {
            return Err(unreachable("No guest agent is available for this machine."));
        }

        let (key, known_hosts) = self.machine.ssh_files(&self.context);
        if !key.is_file() {
            return Err(unreachable("This machine has no SSH key of its own."));
        }

        let slot = slots::number(slot_number);
        let end = GuestEnd::new(&self.context, &self.machine, Some(slot), GUEST_SSH_PORT);
        let check_port = verified_ssh_port(&end)?;

        let env_override = env::var_os(EXEC_AGENT_ENV).map(PathBuf::from);
        let current_exe = env::current_exe().ok();
        let agent_path = find_agent_binary(
            self.agent_binary.as_deref(),
            env_override.as_deref(),
            &self.context,
            current_exe.as_deref(),
        )?;
        let agent_bytes = fs::read(&agent_path)
            .map_err(|error| unreachable(format!("Could not read {AGENT_BINARY_NAME}: {error}")))?;
        let expected_sha = sha256_hex(&agent_bytes);

        self.ensure_agent_installed(&end, check_port, (&key, &known_hosts), &agent_bytes, &expected_sha)?;

        if self.is_cancelled() {
            return Err(cancelled());
        }

        // Re-verify right before launching `ssh` in case the VM or listener changed during upload.
        let launch_port = verified_ssh_port(&end)?;
        if self.is_cancelled() {
            return Err(cancelled());
        }
        let Some(args) = hardened_ssh_args(launch_port, &key, &known_hosts, true, LAUNCH_AGENT_COMMAND)
        else {
            return Err(unreachable("The machine's folder has a character SSH can't take in a path."));
        };
        let child = Command::new(&self.ssh_program)
            .args(&args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            // Put `ssh` in its own process group so a terminal SIGINT hits only `guesthouse-vm`,
            // letting `SignalRelay` send `CANCEL` over the live stream instead of killing `ssh`.
            .process_group(0)
            .spawn()
            .map_err(|error| unreachable(format!("ssh could not run: {error}")))?;

        let stream = SshStream::new_with_group(child, true).map_err(ConnectError::from)?;
        if self.is_cancelled() {
            let _ = stream.shutdown_both();
            return Err(cancelled());
        }
        stream.check_early_exit()?;
        Ok(Box::new(stream))
    }

    /// The agent at the other end is the one this PC has just checked or put there. Without admin rights it runs
    /// a command as the guest's own user, and nothing at all if that user is root by another name.
    fn connect_unprivileged(&self) -> Result<Box<dyn GuestStream>, ConnectError> {
        self.connect()
    }

    /// It is this PC's own, as above.
    fn knows_desktop(&self) -> bool {
        true
    }
}

/// Framed binary stream backed by a child `ssh` process's stdin/stdout pipes.
pub struct SshStream {
    stdin: Mutex<Option<ChildStdin>>,
    stdout: ChildStdout,
    child: Mutex<ChildState>,
    stderr: Mutex<StderrCollector>,
    timeouts: Mutex<(Duration, Duration)>,
    closed: AtomicBool,
}

impl SshStream {
    #[cfg(test)]
    pub(crate) fn new(child: Child) -> io::Result<Self> {
        Self::new_with_group(child, false)
    }

    fn new_with_group(mut child: Child, own_process_group: bool) -> io::Result<Self> {
        let Some(stdin) = child.stdin.take() else {
            terminate_orphan(child, own_process_group);
            return Err(io::Error::other("ssh child has no stdin pipe"));
        };
        let Some(stdout) = child.stdout.take() else {
            terminate_orphan(child, own_process_group);
            return Err(io::Error::other("ssh child has no stdout pipe"));
        };
        let Some(stderr) = child.stderr.take() else {
            terminate_orphan(child, own_process_group);
            return Err(io::Error::other("ssh child has no stderr pipe"));
        };
        if let Err(error) = set_nonblocking(&stdin).and_then(|()| set_nonblocking(&stdout)) {
            terminate_orphan(child, own_process_group);
            return Err(error);
        }
        let stderr = match StderrCollector::start(stderr) {
            Ok(collector) => collector,
            Err(error) => {
                terminate_orphan(child, own_process_group);
                return Err(error);
            }
        };
        Ok(Self {
            stdin: Mutex::new(Some(stdin)),
            stdout,
            child: Mutex::new(ChildState { child: Some(child), exit_status: None, own_process_group }),
            stderr: Mutex::new(stderr),
            timeouts: Mutex::new((DEFAULT_TIMEOUT, DEFAULT_TIMEOUT)),
            closed: AtomicBool::new(false),
        })
    }

    /// Fails fast when `ssh` has already exited right after spawning.
    fn check_early_exit(&self) -> Result<(), ConnectError> {
        let exited = self.child.lock().unwrap().try_reap();
        if let Some(status) = exited {
            let stderr = self.stderr.lock().unwrap().finish(STDERR_GRACE).to_owned();
            return Err(unreachable(format_ssh_exit(Some(status), &stderr)));
        }
        Ok(())
    }

    fn eof_result(&self) -> io::Result<usize> {
        if self.closed.load(Ordering::Acquire) {
            return Ok(0);
        }
        let status = self.child.lock().unwrap().wait_for_exit(EOF_WAIT_GRACE);
        if let Some(status) = status
            && !status.success()
        {
            let stderr = self.stderr.lock().unwrap().finish(STDERR_GRACE).to_owned();
            return Err(io::Error::other(format_ssh_exit(Some(status), &stderr)));
        }
        Ok(0)
    }

    fn error_after_exit(&self, original: io::Error) -> io::Error {
        if self.closed.load(Ordering::Acquire) {
            return original;
        }
        let status = self.child.lock().unwrap().wait_for_exit(EOF_WAIT_GRACE);
        if let Some(status) = status
            && !status.success()
        {
            let stderr = self.stderr.lock().unwrap().finish(STDERR_GRACE).to_owned();
            return io::Error::other(format_ssh_exit(Some(status), &stderr));
        }
        original
    }

    fn close_and_reap(&self) {
        self.closed.store(true, Ordering::Release);
        *self.stdin.lock().unwrap() = None;
        self.child.lock().unwrap().terminate_and_reap();
    }
}

impl Read for SshStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() || self.closed.load(Ordering::Acquire) {
            return Ok(0);
        }
        let timeout = self.timeouts.lock().unwrap().0;
        let deadline = Instant::now() + timeout;
        loop {
            if self.closed.load(Ordering::Acquire) {
                return Ok(0);
            }
            match self.stdout.read(buf) {
                Ok(0) => return self.eof_result(),
                Ok(read) => return Ok(read),
                Err(error) if error.kind() == ErrorKind::Interrupted => return Err(error),
                Err(error) if error.kind() == ErrorKind::WouldBlock => {}
                Err(error) => return Err(error),
            }
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return Err(ErrorKind::WouldBlock.into());
            };
            if remaining.is_zero() {
                return Err(ErrorKind::WouldBlock.into());
            }
            let ts = timespec_for(remaining);
            match poll(&mut [PollFd::new(&self.stdout, PollFlags::IN)], Some(&ts)) {
                Ok(0) => return Err(ErrorKind::WouldBlock.into()),
                Ok(_) => {}
                // Surface EINTR immediately so the client can react to Ctrl+C without waiting for
                // the poll timeout to elapse.
                Err(Errno::INTR) => return Err(ErrorKind::Interrupted.into()),
                Err(errno) => return Err(io::Error::from(errno)),
            }
        }
    }
}

impl Write for SshStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if self.closed.load(Ordering::Acquire) {
            return Err(ErrorKind::BrokenPipe.into());
        }
        let timeout = self.timeouts.lock().unwrap().1;
        let deadline = Instant::now() + timeout;
        loop {
            if self.closed.load(Ordering::Acquire) {
                return Err(ErrorKind::BrokenPipe.into());
            }
            let mut guard = self.stdin.lock().unwrap();
            let Some(stdin) = guard.as_mut() else {
                return Err(ErrorKind::BrokenPipe.into());
            };
            match stdin.write(buf) {
                Ok(written) => return Ok(written),
                Err(error) if error.kind() == ErrorKind::Interrupted => return Err(error),
                Err(error) if error.kind() == ErrorKind::BrokenPipe => {
                    drop(guard);
                    return Err(self.error_after_exit(error));
                }
                Err(error) if error.kind() == ErrorKind::WouldBlock => {
                    let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                        return Err(ErrorKind::TimedOut.into());
                    };
                    if remaining.is_zero() {
                        return Err(ErrorKind::TimedOut.into());
                    }
                    let slice = remaining.min(WRITE_POLL_SLICE);
                    let ts = timespec_for(slice);
                    match poll(&mut [PollFd::new(stdin, PollFlags::OUT)], Some(&ts)) {
                        Ok(_) => {}
                        Err(Errno::INTR) => return Err(ErrorKind::Interrupted.into()),
                        Err(errno) => return Err(io::Error::from(errno)),
                    }
                }
                Err(error) => return Err(error),
            }
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        if self.closed.load(Ordering::Acquire) {
            return Err(ErrorKind::BrokenPipe.into());
        }
        Ok(())
    }
}

impl GuestStream for SshStream {
    fn set_timeouts(&self, read: Duration, write: Duration) -> io::Result<()> {
        if read.is_zero() || write.is_zero() {
            return Err(io::Error::new(ErrorKind::InvalidInput, "timeout may not be zero"));
        }
        *self.timeouts.lock().unwrap() = (read, write);
        Ok(())
    }

    fn shutdown_both(&self) -> io::Result<()> {
        self.close_and_reap();
        Ok(())
    }
}

impl Drop for SshStream {
    fn drop(&mut self) {
        self.close_and_reap();
    }
}

struct ChildState {
    child: Option<Child>,
    exit_status: Option<ExitStatus>,
    own_process_group: bool,
}

impl ChildState {
    fn try_reap(&mut self) -> Option<ExitStatus> {
        if let Some(status) = self.exit_status {
            return Some(status);
        }
        let child = self.child.as_mut()?;
        match child.try_wait() {
            Ok(Some(status)) => {
                self.child = None;
                self.exit_status = Some(status);
                Some(status)
            }
            Ok(None) => None,
            Err(_) => {
                self.child = None;
                None
            }
        }
    }

    fn wait_for_exit(&mut self, grace: Duration) -> Option<ExitStatus> {
        let deadline = Instant::now() + grace;
        loop {
            if let Some(status) = self.try_reap() {
                return Some(status);
            }
            if self.child.is_none() || Instant::now() >= deadline {
                return None;
            }
            thread::sleep(EXIT_POLL);
        }
    }

    fn terminate_and_reap(&mut self) {
        let Some(mut child) = self.child.take() else { return };
        let deadline = Instant::now() + SHUTDOWN_GRACE;
        loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    self.exit_status = Some(status);
                    return;
                }
                Ok(None) if Instant::now() < deadline => thread::sleep(EXIT_POLL),
                _ => {
                    kill_child(&mut child, self.own_process_group);
                    if let Ok(status) = child.wait() {
                        self.exit_status = Some(status);
                    }
                    return;
                }
            }
        }
    }
}

struct StderrCollector {
    rx: Option<Receiver<Vec<u8>>>,
    collected: Option<String>,
}

impl StderrCollector {
    fn start(mut stderr: ChildStderr) -> io::Result<Self> {
        let (tx, rx) = mpsc::channel();
        thread::Builder::new().name("ssh-exec-stderr".into()).spawn(move || {
            let kept = Mutex::new(Vec::new());
            read_tail(&mut stderr, MOST_OUTPUT, &kept, || {});
            let _ = tx.send(last_kept(&kept, MOST_OUTPUT));
        })?;
        Ok(Self { rx: Some(rx), collected: None })
    }

    fn finish(&mut self, wait: Duration) -> &str {
        if self.collected.is_none() {
            let bytes = self.rx.take().and_then(|rx| rx.recv_timeout(wait).ok()).unwrap_or_default();
            self.collected = Some(String::from_utf8_lossy(&bytes).trim().to_owned());
        }
        self.collected.as_deref().unwrap_or("")
    }
}

impl SshExecConnector {
    fn ensure_agent_installed(
        &self,
        end: &GuestEnd,
        check_port: u16,
        ssh_files: (&Path, &Path),
        agent_bytes: &[u8],
        expected_sha: &str,
    ) -> Result<(), ConnectError> {
        if self.is_cancelled() {
            return Err(cancelled());
        }
        let (key, known_hosts) = ssh_files;
        let shell = SshShell { program: self.ssh_program.clone() };
        let check = shell.run_cancellable(
            &ShellRequest {
                port: check_port,
                key,
                accept_new_host: true,
                known_hosts,
                command: CHECK_AGENT_COMMAND,
                input: &[],
                seconds: AGENT_CHECK_SECONDS,
            },
            &self.cancel,
        );
        match check {
            None => return Err(cancelled()),
            Some(ShellAnswer::Ran { status: 0, output }) if has_matching_sha256(&output, expected_sha) => {
                return Ok(());
            }
            Some(ShellAnswer::Unreachable(message)) => {
                return Err(unreachable(non_empty_or(message, "Could not reach the guest over SSH.")));
            }
            Some(ShellAnswer::TimedOut) => {
                return Err(unreachable("Timed out checking the guest exec agent over SSH."));
            }
            Some(ShellAnswer::Ran { .. }) => {}
        }

        if self.is_cancelled() {
            return Err(cancelled());
        }

        // Re-verify right before uploading in case the VM or listener changed during the check.
        let upload_port = verified_ssh_port(end)?;
        if self.is_cancelled() {
            return Err(cancelled());
        }

        let mut upload_input = Vec::with_capacity(expected_sha.len() + 1 + agent_bytes.len());
        upload_input.extend_from_slice(expected_sha.as_bytes());
        upload_input.push(b'\n');
        upload_input.extend_from_slice(agent_bytes);

        let install = shell.run_cancellable(
            &ShellRequest {
                port: upload_port,
                key,
                accept_new_host: true,
                known_hosts,
                command: INSTALL_AGENT_COMMAND,
                input: &upload_input,
                seconds: AGENT_UPLOAD_SECONDS,
            },
            &self.cancel,
        );
        match install {
            None => Err(cancelled()),
            Some(ShellAnswer::Ran { status: 0, output }) if has_matching_sha256(&output, expected_sha) => {
                Ok(())
            }
            Some(ShellAnswer::Ran { status: 0, .. }) => {
                Err(unreachable("Uploaded guest exec agent failed SHA-256 verification."))
            }
            Some(ShellAnswer::Ran { status, output }) => {
                let detail = output.trim();
                let message = if detail.is_empty() {
                    format!("Could not install the guest exec agent (exit status {status}).")
                } else {
                    format!("Could not install the guest exec agent (exit status {status}): {detail}")
                };
                Err(unreachable(message))
            }
            Some(ShellAnswer::Unreachable(message)) => {
                Err(unreachable(non_empty_or(message, "Could not reach the guest over SSH.")))
            }
            Some(ShellAnswer::TimedOut) => {
                Err(unreachable("Timed out uploading the guest exec agent over SSH."))
            }
        }
    }
}

pub(crate) fn find_agent_binary(
    explicit: Option<&Path>,
    env_override: Option<&Path>,
    context: &Context,
    current_exe: Option<&Path>,
) -> Result<PathBuf, ConnectError> {
    if let Some(path) = explicit {
        return if path.is_file() {
            Ok(path.to_path_buf())
        } else {
            Err(unreachable(format!("Configured {AGENT_BINARY_NAME} was not found at {}.", path.display())))
        };
    }
    if let Some(path) = env_override.filter(|path| !path.as_os_str().is_empty()) {
        return if path.is_file() {
            Ok(path.to_path_buf())
        } else {
            Err(unreachable(format!("{EXEC_AGENT_ENV} points to {}, which is not a file.", path.display())))
        };
    }

    let mut candidates = vec![
        context.paths.binaries.join(AGENT_BINARY_NAME),
        context.paths.program.join(AGENT_BINARY_NAME),
        context.paths.guest_files().join(AGENT_BINARY_NAME),
    ];
    if let Some(parent) = current_exe.and_then(Path::parent) {
        candidates.push(parent.join(AGENT_BINARY_NAME));
        if parent.file_name() == Some(OsStr::new("deps"))
            && let Some(target_dir) = parent.parent()
        {
            candidates.push(target_dir.join(AGENT_BINARY_NAME));
        }
    }
    candidates
        .into_iter()
        .find(|candidate| candidate.is_file())
        .ok_or_else(|| unreachable(format!("Could not find {AGENT_BINARY_NAME} on this PC.")))
}

fn has_matching_sha256(output: &str, expected: &str) -> bool {
    output.lines().any(|line| {
        line.split_whitespace()
            .next()
            .is_some_and(|token| token.len() == 64 && token.eq_ignore_ascii_case(expected))
    })
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().map(|byte| format!("{byte:02x}")).collect()
}

fn unreachable(message: impl Into<String>) -> ConnectError {
    ConnectError { error: ExecError::AgentUnreachable, message: message.into() }
}

fn cancelled() -> ConnectError {
    ConnectError { error: ExecError::Cancelled, message: "Nothing was started.".into() }
}

fn non_empty_or(text: String, fallback: &str) -> String {
    if text.trim().is_empty() { fallback.to_owned() } else { text }
}

fn format_ssh_exit(status: Option<ExitStatus>, stderr: &str) -> String {
    let why = match status.and_then(|status| status.code()) {
        Some(code) => format!("ssh exited with status {code}"),
        None => "ssh exited unexpectedly".to_owned(),
    };
    if stderr.is_empty() { why } else { format!("{why}: {stderr}") }
}

fn set_nonblocking(fd: impl AsFd) -> io::Result<()> {
    let flags = fcntl_getfl(&fd).map_err(io::Error::from)?;
    fcntl_setfl(&fd, flags | OFlags::NONBLOCK).map_err(io::Error::from)
}

fn timespec_for(duration: Duration) -> Timespec {
    let clamped = duration.min(MAX_POLL_SLICE);
    Timespec { tv_sec: clamped.as_secs() as i64, tv_nsec: i64::from(clamped.subsec_nanos()) }
}

fn verified_ssh_port(end: &GuestEnd) -> Result<u16, ConnectError> {
    match end.verified_forwarded_from() {
        Ok(Some(port)) => Ok(port),
        Ok(None) => Err(unreachable("This machine has no forwarded SSH port.")),
        Err(error) => Err(unreachable(format!("Could not verify this machine's SSH port: {error}"))),
    }
}

fn kill_child(child: &mut Child, own_process_group: bool) {
    if own_process_group
        && let Ok(raw) = i32::try_from(child.id())
        && let Some(pgid) = Pid::from_raw(raw)
    {
        let _ = kill_process_group(pgid, Signal::KILL);
    }
    let _ = child.kill();
}

fn terminate_orphan(mut child: Child, own_process_group: bool) {
    kill_child(&mut child, own_process_group);
    let _ = child.wait();
}
