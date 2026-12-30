//! A shell in an Ubuntu guest, as root, over the SSH port QEMU forwards to the host's loopback. The
//! install gave the guest a key of the machine's own, and this is the first thing the host does with it.
//!
//! The command is always a fixed text from this program, and what a command works on goes in on its
//! standard input. SSH hands a command to the guest's shell as one line to be read again, so anything
//! of a user's put in the command could change what it means. On stdin it is only data.

use crate::context::Context;
use crate::machine::Machine;
use crate::vm_args::ssh_port;
use rustix::process::{Pid, Signal, kill_process_group};
use std::io::{Read, Write};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

/// The user's own `ssh_config`, agent and known hosts have no part in this: the guest is the machine's
/// own, and its key and its host key are in the machine's folder.
const SSH_FOLDER: &str = "ssh";
const KEY_FILE: &str = "id";
const KNOWN_HOSTS_FILE: &str = "known_hosts";
const CONNECT_SECONDS: u64 = 10;
const SSH_FAILED: i32 = 255;
/// The end of what a command said is what a person needs: the reason is last.
pub(crate) const MOST_OUTPUT: usize = 8 * 1024;
const WATCH: Duration = Duration::from_millis(100);
const CANCEL_WATCH: Duration = Duration::from_millis(10);
/// How long what a command said is waited for once it has ended. All it wrote is in the pipe by then, but
/// something it started can hold the pipe open for as long as it likes.
const LAST_WORDS: Duration = Duration::from_secs(2);
const DRAIN: Duration = Duration::from_millis(5);

/// Reads `stream` to its end and leaves only the last `most` bytes or up to twice that in `kept`, so what
/// a guest says over a long time takes no more room than that. `heard` is called whenever it says something.
pub(crate) fn read_tail(stream: &mut impl Read, most: usize, kept: &Mutex<Vec<u8>>, mut heard: impl FnMut()) {
    let mut piece = [0u8; 8192];
    while let Ok(read) = stream.read(&mut piece) {
        if read == 0 {
            break;
        }
        heard();
        let mut kept = kept.lock().unwrap_or_else(PoisonError::into_inner);
        kept.extend_from_slice(&piece[..read]);
        if kept.len() > most * 2 {
            let start = kept.len() - most;
            kept.drain(..start);
        }
    }
}

/// The last `most` bytes of what `read_tail` has left in `kept` so far.
pub(crate) fn last_kept(kept: &Mutex<Vec<u8>>, most: usize) -> Vec<u8> {
    let kept = kept.lock().unwrap_or_else(PoisonError::into_inner);
    kept[kept.len().saturating_sub(most)..].to_vec()
}

pub struct ShellRequest<'a> {
    pub port: u16,
    pub key: &'a Path,
    /// Only setup and the normal management path may learn a new guest key.
    pub accept_new_host: bool,
    pub known_hosts: &'a Path,
    pub command: &'a str,
    pub input: &'a [u8],
    pub seconds: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShellAnswer {
    /// SSH never got a shell: the guest isn't up, or its SSH isn't, or the key isn't one it knows.
    Unreachable(String),
    /// The command was still going when the time was up, and was stopped.
    TimedOut,
    /// What the command said, its errors included, and its exit status.
    Ran { status: i32, output: String },
}

pub trait GuestShell: Send + Sync {
    fn run(&self, request: &ShellRequest) -> ShellAnswer;
    /// The same, with the request's time counted from the last thing the command said and not from its
    /// start, so one that keeps talking goes on for as long as it takes.
    fn run_while_heard(&self, request: &ShellRequest) -> ShellAnswer;
}

/// The program is `ssh` unless a test says another.
pub struct SshShell {
    pub program: PathBuf,
}

impl Default for SshShell {
    fn default() -> Self {
        Self { program: PathBuf::from("ssh") }
    }
}

/// A value in ssh's own options, which reads a space or a quote as the end of the value.
fn option_safe(path: &Path) -> Option<&str> {
    path.to_str().filter(|text| !text.chars().any(|c| c.is_control() || c == '"'))
}

fn tail(mut bytes: Vec<u8>) -> String {
    if bytes.len() > MOST_OUTPUT {
        bytes.drain(..bytes.len() - MOST_OUTPUT);
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

/// Hardened SSH arguments for reaching a machine's guest as root over loopback, ignoring the
/// user's `ssh_config`, agent and known hosts. Returns `None` if a path contains a character SSH
/// would treat as an option delimiter.
pub(crate) fn hardened_ssh_args(
    port: u16,
    key: &Path,
    known_hosts: &Path,
    accept_new_host: bool,
    command: &str,
) -> Option<Vec<String>> {
    let (key, known_hosts) = (option_safe(key)?, option_safe(known_hosts)?);
    let strict =
        if accept_new_host { "StrictHostKeyChecking=accept-new" } else { "StrictHostKeyChecking=yes" };
    Some(vec![
        // The user's own configuration, agent and keys are not this machine's.
        "-F".into(),
        "/dev/null".into(),
        "-o".into(),
        "IdentitiesOnly=yes".into(),
        "-o".into(),
        "IdentityAgent=none".into(),
        "-o".into(),
        "BatchMode=yes".into(),
        "-o".into(),
        "RequestTTY=no".into(),
        "-o".into(),
        "ControlPath=none".into(),
        // The key the guest has is one only the machine's own install made, and its host key is
        // learned on the first connection of an install and kept in the machine's folder.
        "-o".into(),
        strict.into(),
        "-o".into(),
        "LogLevel=ERROR".into(),
        "-o".into(),
        format!("UserKnownHostsFile=\"{known_hosts}\""),
        "-o".into(),
        format!("ConnectTimeout={CONNECT_SECONDS}"),
        "-o".into(),
        "ServerAliveInterval=30".into(),
        "-i".into(),
        key.into(),
        "-p".into(),
        port.to_string(),
        "root@127.0.0.1".into(),
        command.into(),
    ])
}

impl SshShell {
    /// Runs `request`, isolating the child in its own process group and aborting it promptly when
    /// `cancel` becomes `true`. Returns `None` if cancelled.
    pub(crate) fn run_cancellable(&self, request: &ShellRequest, cancel: &AtomicBool) -> Option<ShellAnswer> {
        self.ask(request, false, Some(cancel))
    }

    /// `None` is a command that was cancelled, which only one with a `cancel` can be.
    fn ask(
        &self,
        request: &ShellRequest,
        while_heard: bool,
        cancel: Option<&AtomicBool>,
    ) -> Option<ShellAnswer> {
        let is_cancelled = || cancel.is_some_and(|flag| flag.load(Ordering::Acquire));
        if is_cancelled() {
            return None;
        }
        let Some(args) = hardened_ssh_args(
            request.port,
            request.key,
            request.known_hosts,
            request.accept_new_host,
            request.command,
        ) else {
            return Some(ShellAnswer::Unreachable(
                "The machine's folder has a character SSH can't take in a path.".into(),
            ));
        };
        let own_process_group = cancel.is_some();
        let mut command = Command::new(&self.program);
        command.args(&args).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
        if own_process_group {
            // Put prep `ssh` in its own process group so terminal SIGINT hits only the host CLI,
            // letting cancellation kill the entire prep process group cleanly.
            command.process_group(0);
        }
        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(error) => return Some(ShellAnswer::Unreachable(format!("ssh could not run: {error}"))),
        };
        // The input goes from a thread of its own, as a guest that stops reading would hold this one.
        let input = request.input.to_vec();
        let stdin = child.stdin.take();
        thread::spawn(move || {
            if let Some(mut stdin) = stdin {
                let _ = stdin.write_all(&input);
            }
        });
        let start = Instant::now();
        let last_heard = Arc::new(Mutex::new(start));
        let readers: Vec<_> = [
            child.stdout.take().map(|s| Box::new(s) as Box<dyn Read + Send>),
            child.stderr.take().map(|s| Box::new(s) as Box<dyn Read + Send>),
        ]
        .into_iter()
        .flatten()
        .map(|mut stream| {
            let last_heard = Arc::clone(&last_heard);
            let heard = move || *last_heard.lock().unwrap_or_else(PoisonError::into_inner) = Instant::now();
            let kept = Arc::new(Mutex::new(Vec::new()));
            let keeps = Arc::clone(&kept);
            (kept, thread::spawn(move || read_tail(&mut stream, MOST_OUTPUT, &keeps, heard)))
        })
        .collect();
        let patience = Duration::from_secs(request.seconds);
        let since = || {
            if while_heard { *last_heard.lock().unwrap_or_else(PoisonError::into_inner) } else { start }
        };
        let watch = if cancel.is_some() { CANCEL_WATCH } else { WATCH };
        let status = loop {
            if is_cancelled() {
                kill_shell_child(&mut child, own_process_group);
                let _ = child.wait();
                return None;
            }
            match child.try_wait() {
                Ok(Some(status)) => break Some(status),
                Ok(None) if since().elapsed() < patience => thread::sleep(watch),
                _ => {
                    kill_shell_child(&mut child, own_process_group);
                    let _ = child.wait();
                    break None;
                }
            }
        };
        // None of the threads is waited for to its end: whatever the command started can hold a pipe open,
        // and a thread that is left ends when that does.
        let Some(status) = status else {
            return (!is_cancelled()).then_some(ShellAnswer::TimedOut);
        };
        let ended = Instant::now();
        while ended.elapsed() < LAST_WORDS
            && !is_cancelled()
            && !readers.iter().all(|(_, reader)| reader.is_finished())
        {
            thread::sleep(DRAIN);
        }
        if is_cancelled() {
            return None;
        }
        let output = readers.iter().flat_map(|(kept, _)| last_kept(kept, MOST_OUTPUT)).collect();
        let output = tail(output);
        Some(match status.code().unwrap_or(SSH_FAILED) {
            SSH_FAILED => ShellAnswer::Unreachable(output.trim().to_owned()),
            status => ShellAnswer::Ran { status, output },
        })
    }
}

fn kill_shell_child(child: &mut Child, own_process_group: bool) {
    if own_process_group
        && let Ok(raw) = i32::try_from(child.id())
        && let Some(pgid) = Pid::from_raw(raw)
    {
        let _ = kill_process_group(pgid, Signal::KILL);
    }
    let _ = child.kill();
}

impl GuestShell for SshShell {
    fn run(&self, request: &ShellRequest) -> ShellAnswer {
        self.ask(request, false, None).unwrap_or(ShellAnswer::TimedOut)
    }

    fn run_while_heard(&self, request: &ShellRequest) -> ShellAnswer {
        self.ask(request, true, None).unwrap_or(ShellAnswer::TimedOut)
    }
}

impl Machine {
    /// The key the guest knows this machine's host by, and the file its host key is learned into.
    pub(crate) fn ssh_files(&self, context: &Context) -> (PathBuf, PathBuf) {
        let folder = self.folder(context).join(SSH_FOLDER);
        (folder.join(KEY_FILE), folder.join(KNOWN_HOSTS_FILE))
    }

    pub fn has_ssh_key(&self, context: &Context) -> bool {
        self.ssh_files(context).0.is_file()
    }

    /// The host key this machine's guest had, which a new install no longer has.
    pub fn forget_guest_host_key(&self, context: &Context) {
        let _ = std::fs::remove_file(self.ssh_files(context).1);
    }
}

impl Context {
    /// Runs a fixed command in this machine's Ubuntu guest, as root, with `input` on its stdin.
    pub fn ask_shell(&self, machine: &Machine, command: &str, input: &[u8], seconds: u64) -> ShellAnswer {
        self.with_shell(machine, command, input, seconds, |request| self.shell.run(request))
    }

    /// The same with nothing on stdin, for a command that can take long. It is given up on once it has
    /// said nothing for `seconds`.
    pub fn ask_shell_while_heard(&self, machine: &Machine, command: &str, seconds: u64) -> ShellAnswer {
        self.with_shell(machine, command, b"", seconds, |request| self.shell.run_while_heard(request))
    }

    fn with_shell(
        &self,
        machine: &Machine,
        command: &str,
        input: &[u8],
        seconds: u64,
        run: impl FnOnce(&ShellRequest) -> ShellAnswer,
    ) -> ShellAnswer {
        let (key, known_hosts) = machine.ssh_files(self);
        if !key.is_file() {
            return ShellAnswer::Unreachable("This machine has no SSH key of its own.".into());
        }
        run(&ShellRequest {
            port: ssh_port(self.slot),
            accept_new_host: true,
            key: &key,
            known_hosts: &known_hosts,
            command,
            input,
            seconds,
        })
    }
}

pub mod stand_in {
    //! A shell that answers from a list and remembers what it was asked.

    use super::*;
    use std::collections::VecDeque;
    use std::sync::Mutex;

    /// What one request was: the command and what went in on stdin.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct Asked {
        pub command: String,
        pub input: Vec<u8>,
        /// How long it may be silent, for one that is waited for while it is heard from.
        pub silence: Option<u64>,
    }

    #[derive(Default)]
    pub struct ScriptedShell {
        pub answers: Mutex<VecDeque<ShellAnswer>>,
        pub requests: Mutex<Vec<Asked>>,
        /// What it says when the list has run out.
        pub otherwise: Mutex<Option<ShellAnswer>>,
    }

    impl ScriptedShell {
        pub fn answering(answers: Vec<ShellAnswer>) -> Self {
            Self { answers: Mutex::new(answers.into()), ..Self::default() }
        }

        pub fn asked(&self) -> Vec<Asked> {
            self.requests.lock().unwrap().clone()
        }

        fn answer(&self, request: &ShellRequest, silence: Option<u64>) -> ShellAnswer {
            let asked = Asked { command: request.command.to_owned(), input: request.input.to_vec(), silence };
            self.requests.lock().unwrap().push(asked);
            let next = self.answers.lock().unwrap().pop_front();
            next.or_else(|| self.otherwise.lock().unwrap().clone())
                .unwrap_or(ShellAnswer::Unreachable("nothing answers".into()))
        }
    }

    impl GuestShell for ScriptedShell {
        fn run(&self, request: &ShellRequest) -> ShellAnswer {
            self.answer(request, None)
        }

        fn run_while_heard(&self, request: &ShellRequest) -> ShellAnswer {
            self.answer(request, Some(request.seconds))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{Scratch, scratch_context};
    use std::fs;

    #[test]
    fn a_guest_that_never_stops_talking_leaves_only_the_end_of_it() {
        let mut endless = std::io::repeat(b'x').take(64 << 20).chain(&b"the end"[..]);
        let kept = Mutex::new(Vec::new());
        read_tail(&mut endless, MOST_OUTPUT, &kept, || {});
        let kept = kept.into_inner().unwrap();
        assert!((MOST_OUTPUT..=2 * MOST_OUTPUT).contains(&kept.len()) && kept.ends_with(b"the end"));
        let short = Mutex::new(Vec::new());
        read_tail(&mut &b"short"[..], MOST_OUTPUT, &short, || {});
        assert_eq!(short.into_inner().unwrap(), b"short");
    }

    /// An `ssh` that writes down its arguments and stdin, and then does what the test's first word said.
    fn fake_ssh(scratch: &Scratch, behaviour: &str) -> SshShell {
        let text = format!(
            "#!/bin/sh\nfor word in \"$@\"; do printf '%s\\n' \"$word\"; done > {args}\ncat > {stdin}\n{behaviour}\n",
            args = scratch.path("args").display(),
            stdin = scratch.path("stdin").display()
        );
        SshShell { program: scratch.program("ssh", &text) }
    }

    fn request<'a>(command: &'a str, input: &'a [u8], seconds: u64, key: &'a Path) -> ShellRequest<'a> {
        ShellRequest { port: 2228, accept_new_host: true, key, known_hosts: key, command, input, seconds }
    }

    #[test]
    fn the_command_is_one_argument_and_the_input_goes_in_on_stdin() {
        let scratch = Scratch::new();
        let shell = fake_ssh(&scratch, "echo said; exit 3");
        let hostile = "x; rm -rf / $(id) `id`";
        let key = scratch.path("id");
        let answer = shell.run(&request("sh /var/lib/x/run.sh ready", hostile.as_bytes(), 20, &key));
        assert_eq!(answer, ShellAnswer::Ran { status: 3, output: "said\n".into() });
        let args = fs::read_to_string(scratch.path("args")).unwrap();
        let lines: Vec<&str> = args.lines().collect();
        assert_eq!(lines.last(), Some(&"sh /var/lib/x/run.sh ready"));
        assert_eq!(lines[lines.len() - 2], "root@127.0.0.1");
        for needed in ["-F", "/dev/null", "IdentityAgent=none", "IdentitiesOnly=yes", "BatchMode=yes", "2228"]
        {
            assert!(lines.contains(&needed), "{needed} in {lines:?}");
        }
        assert_eq!(fs::read_to_string(scratch.path("stdin")).unwrap(), hostile);
    }

    #[test]
    fn reading_a_guest_cannot_enroll_a_new_ssh_host_key() {
        let scratch = Scratch::new();
        let shell = fake_ssh(&scratch, "exit 0");
        let key = scratch.path("id");
        let mut read = request("true", b"", 5, &key);
        read.accept_new_host = false;
        shell.run(&read);
        let args = fs::read_to_string(scratch.path("args")).unwrap();
        assert!(args.lines().any(|arg| arg == "StrictHostKeyChecking=yes"));
        assert!(!args.contains("accept-new"));
    }

    #[test]
    fn ssh_failing_is_the_guest_not_being_there_and_a_late_command_is_stopped() {
        let scratch = Scratch::new();
        let key = scratch.path("id");
        let down = fake_ssh(&scratch, "echo 'Connection refused' >&2; exit 255");
        let answer = down.run(&request("true", b"", 20, &key));
        assert_eq!(answer, ShellAnswer::Unreachable("Connection refused".into()));
        let slow = fake_ssh(&scratch, "exec sleep 30");
        assert_eq!(slow.run(&request("true", b"", 1, &key)), ShellAnswer::TimedOut);
    }

    #[test]
    fn a_command_that_is_heard_from_goes_on_and_one_that_falls_silent_is_stopped() {
        let scratch = Scratch::new();
        let key = scratch.path("id");
        let talks = fake_ssh(&scratch, "for i in 1 2 3 4 5 6; do echo $i; sleep 0.4; done; echo done");
        let request = request("true", b"", 1, &key);
        assert_eq!(talks.run(&request), ShellAnswer::TimedOut, "by the clock it has a second");
        let answer = talks.run_while_heard(&request);
        assert_eq!(answer, ShellAnswer::Ran { status: 0, output: "1\n2\n3\n4\n5\n6\ndone\n".into() });
        let falls_silent = fake_ssh(&scratch, "echo 1; exec sleep 30");
        assert_eq!(falls_silent.run_while_heard(&request), ShellAnswer::TimedOut);
    }

    /// What it leaves behind holds its ways out open for 30 seconds, and its way in with them.
    #[test]
    fn a_command_whose_child_keeps_the_pipes_open_is_not_waited_for() {
        let scratch = Scratch::new();
        let key = scratch.path("id");
        let input = vec![b'x'; 1 << 20];
        let begun = Instant::now();
        let hangs = fake_ssh(&scratch, "sleep 30 & wait");
        assert_eq!(hangs.run_while_heard(&request("true", b"", 1, &key)), ShellAnswer::TimedOut);
        let unread = SshShell { program: scratch.program("ssh-unread", "#!/bin/sh\nsleep 30 <&0 &\nwait\n") };
        assert_eq!(unread.run(&request("true", &input, 1, &key)), ShellAnswer::TimedOut);
        let leaves = fake_ssh(&scratch, "echo said; echo why >&2; sleep 30 & exit 3");
        let answer = leaves.run(&request("true", b"", 20, &key));
        assert_eq!(answer, ShellAnswer::Ran { status: 3, output: "said\nwhy\n".into() });
        assert!(begun.elapsed() < Duration::from_secs(10), "{:?}", begun.elapsed());
    }

    #[test]
    fn only_the_end_of_a_long_answer_is_kept() {
        let scratch = Scratch::new();
        let key = scratch.path("id");
        let shell = fake_ssh(&scratch, "head -c 20000 /dev/zero | tr '\\0' a; echo END");
        let ShellAnswer::Ran { output, .. } = shell.run(&request("true", b"", 20, &key)) else { panic!() };
        assert!(output.len() <= MOST_OUTPUT && output.ends_with("END\n"));
    }

    #[test]
    fn a_machine_with_no_key_has_no_way_in() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let vm = Machine::new("box", "Box", "/d", "");
        assert!(matches!(context.ask_shell(&vm, "true", b"", 5), ShellAnswer::Unreachable(_)));
    }

    #[test]
    fn a_path_ssh_would_read_wrong_is_refused_before_ssh_runs() {
        let scratch = Scratch::new();
        let shell = fake_ssh(&scratch, "exit 0");
        let odd = scratch.path("a\"b");
        let answer = shell.run(&request("true", b"", 5, &odd));
        assert!(matches!(answer, ShellAnswer::Unreachable(_)));
        assert!(!scratch.path("args").exists(), "ssh was not run");
    }
}
