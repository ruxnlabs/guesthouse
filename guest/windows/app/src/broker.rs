//! The session broker, in the service: session-broker.cs and session-pipes.cs in Rust. It is the
//! agent's way into the users' sessions. Each session has a helper of its own ([`crate::helper`]),
//! which Windows starts at sign-in for whoever signs in, or the service starts when the agent asks for
//! a session that has none, and which runs as that user. Helpers connect to the session pipe; the
//! agent, which runs as SYSTEM, asks on the control pipe for something to run in a session, and the
//! service passes that on to the session's helper and its answer back. The service keeps the pipes
//! only while the VM's serial controller is there, so on a PC there are none.
//!
//! The session pipe is open to anyone signed in, so whom it serves is settled by Windows and not by
//! what a helper says: the session Windows records for the connection, and the account of the
//! connecting process, which has to be the one signed in to that session. A helper is only ever sent
//! work; nothing a helper says makes the service do anything but pass its answer on. The control pipe
//! is SYSTEM's alone. Each start of the pipes gives them new names no one can guess, which the service
//! makes with SYSTEM as their owner, first, and then tells in a key of the registry only SYSTEM and
//! administrators may change, which is gone at the next restart; a helper and the agent each check the
//! owner before they say anything. Nothing a user does keeps the pipes from being made, and nothing a
//! user makes under another name is taken for them.
//!
//! This file holds what has no Windows in it: what travels on the pipes, which session a request
//! means, when the console's work is due, how lines are read, and the logs. [`windows`] has the rest.

use guesthouse_basics::text::{base64_decode, base64_encode};
use std::io::Write;
use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, Instant};

#[cfg(windows)]
pub mod windows;

/// SYSTEM owns both pipes and may do anything with them. Interactive users may read and write the
/// session pipe (FILE_GENERIC_READ | FILE_WRITE_DATA) and not make an instance of it, which for a
/// pipe is appending to it. The protection keeps rules from above out.
pub const SESSION_SECURITY: &str = "O:SYG:SYD:P(A;;GA;;;SY)(A;;0x12008b;;;IU)";
pub const CONTROL_SECURITY: &str = "O:SYG:SYD:P(A;;GA;;;SY)";
pub const SYSTEM_SID: &str = "S-1-5-18";
/// The script the service has a helper run in the session at Windows' console, as that session comes
/// there ([`ConsoleTurns`]).
pub const CONSOLE_SCRIPT: &str = "console.ps1";
/// How long a helper or the agent has to send its whole first line, and the most it may be.
pub const FIRST_LINE_MS: i32 = 10000;
pub const MOST_HELLO: usize = 256;
pub const MOST_LINE: usize = 4 << 20;
/// How many connections from one session may be waiting to say who they are, and from all.
pub const MOST_WAITING_FROM_ONE: i32 = 2;
pub const MOST_WAITING: usize = 32;
/// How many of the agent's requests are served at once.
pub const MOST_CONTROL: usize = 16;
pub const CONSOLE_WORK_MS: i32 = 120000;
/// How long a request waits for the console's work in its session before it goes ahead.
pub const READY_MS: i32 = 45000;
/// How long a request waits for the helper the service started in a session to connect.
pub const LAUNCH_MS: i32 = 15000;
/// How long a helper has to start something.
const START_MS: i32 = 25000;
/// The most a helper's answer may be: a script's output, up to a mebibyte, in Base64.
pub const MOST_ANSWER: usize = 4 << 20;
/// What a session's state is called, by Windows' number for it.
const STATES: [&str; 10] = [
    "active",
    "connected",
    "connect-query",
    "shadow",
    "disconnected",
    "idle",
    "listen",
    "reset",
    "down",
    "init",
];

/// A number as C#'s `int.TryParse` takes it: spaces around it and a sign are fine.
pub fn parse_int(word: &str) -> Option<i32> {
    word.trim_matches([' ', '\t', '\n', '\u{b}', '\u{c}', '\r']).parse().ok()
}

/// One of the agent's requests: what it asks, of which session, the command for the helper, and how
/// long the helper may take.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Request {
    pub verb: String,
    pub target: String,
    pub command: String,
    pub wait: i32,
    /// How long the agent waits for the answer to a run or a start, from when it is taken.
    pub within: i32,
}

/// The agent's request, or nothing for one this doesn't take:
///   sessions | quit
///   run TARGET MS ARGUMENTS INPUT WITHIN    a script in a session, for up to MS
///   start TARGET NAME ARGUMENTS INPUT WITHIN    one that goes on running, by a name
///   stop NAME MS    those of that name in every session, each after MS of grace
/// where WITHIN is how long the agent waits for the answer, in all, which the service keeps to;
/// and the command it makes for a helper, which gets its number when it is sent.
pub fn parse_request(line: &str) -> Option<Request> {
    let words: Vec<&str> = line.split(' ').collect();
    let mut request = Request { verb: words[0].to_owned(), ..Request::default() };
    if (request.verb == "sessions" || request.verb == "quit") && words.len() == 1 {
        return Some(request);
    }
    if request.verb == "stop"
        && words.len() == 3
        && is_name(words[1])
        && let Some(wait) = parse_int(words[2]).filter(|wait| *wait >= 0)
    {
        request.command = format!("stop {} {wait}", words[1]);
        request.wait = wait;
        return Some(request);
    }
    if words.len() != 6 || !is_word(words[3]) || !is_word(words[4]) {
        return None;
    }
    request.within = parse_int(words[5]).filter(|within| *within > 0)?;
    request.target = words[1].to_owned();
    if request.verb == "start" && is_name(words[2]) {
        request.command = format!("start {} {} {}", words[2], words[3], words[4]);
        request.wait = START_MS;
        return Some(request);
    }
    if request.verb == "run" {
        let wait = parse_int(words[2]).filter(|wait| *wait >= 0)?;
        request.command = format!("run {wait} {} {}", words[3], words[4]);
        request.wait = wait;
        return Some(request);
    }
    None
}

/// Letters, digits and dashes, up to 64, as C# counts them: a character outside the first plane is
/// two halves there, and neither is a letter.
fn is_name(word: &str) -> bool {
    let length = word.encode_utf16().count();
    length > 0
        && length <= 64
        && word.chars().all(|letter| letter == '-' || (letter.len_utf16() == 1 && letter.is_alphanumeric()))
}

/// Base64, or a dash for nothing.
fn is_word(word: &str) -> bool {
    word == "-" || (!word.is_empty() && decode(word).is_some())
}

/// Text in Base64 of its UTF-8.
pub fn encode(text: &str) -> String {
    base64_encode(text.as_bytes())
}

/// The text in Base64, as C#'s `Convert.FromBase64String` takes it: spaces, tabs and line ends are
/// passed over, the rest comes in fours, and padding is only at the end. Nothing when it isn't.
pub fn decode(text: &str) -> Option<String> {
    let text: String = text.chars().filter(|c| !matches!(c, ' ' | '\t' | '\r' | '\n')).collect();
    let body = text.trim_end_matches('=');
    if !text.len().is_multiple_of(4) || text.len() - body.len() > 2 || body.contains('=') {
        return None;
    }
    Some(String::from_utf8_lossy(&base64_decode(&text)?).into_owned())
}

/// The word at `index` of a line, or nothing.
pub fn word(line: Option<&str>, index: usize) -> &str {
    line.and_then(|line| line.split(' ').nth(index)).unwrap_or("")
}

/// PowerShell's arguments to run a file with, in Base64.
pub fn file_arguments(file: &str) -> String {
    encode(&format!("-NoProfile -NonInteractive -ExecutionPolicy Bypass -File \"{file}\""))
}

/// The session asked for, from those someone is signed in to: a number names itself, if it is one;
/// "console" names the console's, or else the lowest that someone is using, as by Remote Desktop, or
/// else the lowest. -1 when there is none.
pub fn choose(which: &str, signed_in: &[i32], active: &[i32], console: i32) -> i32 {
    if let Some(named) = parse_int(which) {
        return if signed_in.contains(&named) { named } else { -1 };
    }
    if which != "console" || signed_in.is_empty() {
        return -1;
    }
    if signed_in.contains(&console) {
        return console;
    }
    let lowest = signed_in.iter().copied().min().unwrap_or(-1);
    signed_in.iter().copied().filter(|session| active.contains(session)).min().unwrap_or(lowest)
}

/// A session in Windows' list: its number, state and account, which is empty when nobody is in it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionEntry {
    pub id: i32,
    pub state: String,
    pub user: String,
}

/// What a session's state is called.
pub fn state_name(state: i32) -> String {
    usize::try_from(state)
        .ok()
        .and_then(|at| STATES.get(at))
        .map_or_else(|| state.to_string(), |s| (*s).to_owned())
}

/// The session the host means, by Windows' list of sessions ([`choose`]).
pub fn target(which: &str, entries: &[SessionEntry], console: i32) -> i32 {
    let signed: Vec<i32> = entries.iter().filter(|e| !e.user.is_empty()).map(|e| e.id).collect();
    let active: Vec<i32> =
        entries.iter().filter(|e| !e.user.is_empty() && e.state == "active").map(|e| e.id).collect();
    choose(which, &signed, &active, console)
}

/// One line a session that has someone in it: its number, state, account, whether it is at the
/// console and whether its helper is connected, tab apart.
pub fn sessions_answer(entries: &[SessionEntry], console: i32, helped: impl Fn(i32) -> bool) -> String {
    let mut lines = String::from("sessions");
    for entry in entries.iter().filter(|e| !e.user.is_empty()) {
        let at_console = if entry.id == console { "console" } else { "-" };
        let helper = if helped(entry.id) { "helper" } else { "-" };
        lines.push_str(&format!("\n{}\t{}\t{}\t{at_console}\t{helper}", entry.id, entry.state, entry.user));
    }
    lines
}

/// A pipe's name, from 16 random bytes.
pub fn pipe_name(bytes: &[u8; 16]) -> String {
    let hex: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    format!("Guesthouse-{hex}")
}

/// A helper's answer to a command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reply {
    pub code: i32,
    pub output: String,
}

/// A command, VERB REST, as it goes to the helper: VERB ID REST.
pub fn framed(command: &str, id: i32) -> String {
    match command.split_once(' ') {
        Some((verb, rest)) => format!("{verb} {id} {rest}"),
        None => format!("{command} {id}"),
    }
}

/// A helper's answer, "done ID CODE OUTPUT", with the ID it answers. Output that isn't Base64 is
/// taken for none.
pub fn parse_done(line: &str) -> Option<(i32, Reply)> {
    let words: Vec<&str> = line.split(' ').collect();
    if words.len() != 4 || words[0] != "done" {
        return None;
    }
    let id = parse_int(words[1])?;
    let code = parse_int(words[2])?;
    Some((id, Reply { code, output: decode(words[3]).unwrap_or_default() }))
}

/// The helper the Run value names, which Windows starts at sign-in: the program and the command line
/// to start it with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignInHelper {
    pub program: String,
    pub command_line: String,
}

/// What the Run value says the helper is, when it is a program in `folder`: a quoted path, as the
/// helper named for its bytes has it, or a quoted path then ` session`, for this program in the
/// helper's part. Whether the file is there is for the caller to see.
pub fn sign_in_helper(command: &str, folder: &str) -> Result<SignInHelper, &'static str> {
    const SESSION: &str = "\" session";
    let (program, command_line) =
        if command.len() > SESSION.len() + 1 && command.starts_with('"') && command.ends_with(SESSION) {
            let program = &command[1..command.len() - SESSION.len()];
            (program, format!("\"{program}\" session"))
        } else if command.encode_utf16().count() >= 3 && command.starts_with('"') && command.ends_with('"') {
            let program = &command[1..command.len() - 1];
            (program, format!("\"{program}\""))
        } else {
            return Err("no helper at sign-in");
        };
    let normal = program.replace('/', "\\");
    let program_folder = normal.rfind('\\').map_or("", |at| &normal[..at]);
    let same =
        program_folder.trim_end_matches('\\').to_lowercase() == folder.trim_end_matches('\\').to_lowercase();
    if program.contains('"') || !same {
        return Err("the helper at sign-in isn't Guesthouse's");
    }
    Ok(SignInHelper { program: program.to_owned(), command_line })
}

/// When the console's work is due, and in which session: each time a session comes to Windows'
/// console, once, in that session, as soon as its helper is there to run it. A session signed in to
/// at the console comes there with its sign-in, and its helper's first hello is the turn; one that
/// comes later, by a switch of user or moved there, has its turn when Windows says so. A session that
/// isn't at the console never has it, so nothing it is asked waits for it. A session's time at the
/// console ends when Windows says it left: until then, neither a hello nor Windows' word of the same
/// arrival, whichever comes second, gives it another turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConsoleTurns {
    /// The session that came to the console before its helper was there, or -1.
    waiting: i32,
    /// The session and logon the work was last due in during their time at the console.
    done_session: i32,
    done_logon: i64,
    /// How many turns were given, so a turn lost with its helper is known as the last one.
    given: u64,
}

impl Default for ConsoleTurns {
    fn default() -> Self {
        Self { waiting: -1, done_session: -1, done_logon: 0, given: 0 }
    }
}

impl ConsoleTurns {
    /// The last turn given.
    pub fn given(&self) -> u64 {
        self.given
    }

    /// A session's helper said hello: first from a helper just started, by Windows or the service,
    /// and not from one that connects again after the service started again, which was there when its
    /// session came to the console. True when the work is due now.
    pub fn hello(&mut self, session: i32, logon: i64, first: bool, console: i32) -> bool {
        if session != console || (session == self.done_session && logon == self.done_logon) {
            return false;
        }
        let due = first || self.waiting == session;
        self.waiting = -1;
        self.done_session = session;
        self.done_logon = logon;
        if due {
            self.given += 1;
        }
        due
    }

    /// Windows says the session came to the console. True when the work is due now, in the helper the
    /// session has; without one it waits for that helper's hello.
    pub fn connected(&mut self, session: i32, helper: bool, logon: i64) -> bool {
        if helper && session == self.done_session && logon == self.done_logon {
            return false;
        }
        self.waiting = if helper { -1 } else { session };
        self.done_session = if helper { session } else { -1 };
        self.done_logon = logon;
        if helper {
            self.given += 1;
        }
        helper
    }

    /// Windows says the session left the console: its next arrival is a turn again.
    pub fn disconnected(&mut self, session: i32) {
        if self.done_session == session {
            self.done_session = -1;
        }
        if self.waiting == session {
            self.waiting = -1;
        }
    }

    /// The helper of the last turn given went before the work ran: the turn waits for the session's
    /// next helper. Of an earlier turn, nothing.
    pub fn missed(&mut self, turn: u64) {
        if turn != self.given || self.done_session < 0 {
            return;
        }
        self.waiting = self.done_session;
        self.done_session = -1;
    }

    pub fn clear(&mut self) {
        self.waiting = -1;
        self.done_session = -1;
    }
}

/// Where a [`LineReader`] reads from. A read that doesn't come within its wait gives up on the
/// source, which closes it.
pub trait ReadSome {
    /// What was read, nothing or 0 once the other end has gone, or nothing when the wait ran out.
    /// No wait is for as long as it takes.
    fn read_some(&mut self, buffer: &mut [u8], wait: Option<Duration>) -> Option<usize>;
}

/// Lines from a pipe, each up to a most of its own, within a time for the whole line.
pub struct LineReader<S> {
    source: S,
    buffer: Box<[u8]>,
    have: usize,
    at: usize,
}

impl<S: ReadSome> LineReader<S> {
    pub fn new(source: S) -> Self {
        Self { source, buffer: vec![0; 64 * 1024].into_boxed_slice(), have: 0, at: 0 }
    }

    /// The next line, or nothing once the other end has gone, the line is longer than the most, or
    /// it didn't come whole within the wait, which is for the whole line and not each read of it.
    pub fn read_line(&mut self, wait: Option<Duration>, most: usize) -> Option<String> {
        let clock = Instant::now();
        let mut line = Vec::new();
        loop {
            if self.at == self.have {
                self.at = 0;
                let left = wait.map(|wait| wait.saturating_sub(clock.elapsed()));
                match self.source.read_some(&mut self.buffer, left) {
                    Some(count) if count > 0 => self.have = count,
                    _ => {
                        self.have = 0;
                        return None;
                    }
                }
            }
            let end = self.buffer[self.at..self.have]
                .iter()
                .position(|byte| *byte == b'\n')
                .map(|end| self.at + end);
            line.extend_from_slice(&self.buffer[self.at..end.unwrap_or(self.have)]);
            if line.len() > most {
                return None;
            }
            self.at = end.map_or(self.have, |end| end + 1);
            if end.is_some() {
                return Some(String::from_utf8_lossy(&line).trim_end_matches('\r').to_owned());
            }
        }
    }
}

/// How big a log may grow before it is cut to its newer half.
const MOST_LOG_BYTES: u64 = 256 * 1024;
static LOG_GATE: Mutex<()> = Mutex::new(());

/// The newer half of a log, as C# cut it: the text read as UTF-8, without the mark that may start
/// it, and halved by its UTF-16 length.
pub fn newer_half(bytes: &[u8]) -> String {
    let bytes = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(bytes);
    let text: Vec<u16> = String::from_utf8_lossy(bytes).encode_utf16().collect();
    String::from_utf16_lossy(&text[text.len() / 2..])
}

/// Adds a line, after cutting the file to its newer half once it has grown past the most. A new file
/// starts with UTF-8's mark, as C#'s did. Nothing it can't do stops anything.
pub fn append_log(file: &Path, line: &str) {
    let _gate = LOG_GATE.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let _ = append_log_now(file, line);
}

fn append_log_now(file: &Path, line: &str) -> std::io::Result<()> {
    if let Some(folder) = file.parent() {
        std::fs::create_dir_all(folder)?;
    }
    if std::fs::metadata(file).is_ok_and(|meta| meta.len() > MOST_LOG_BYTES) {
        let half = newer_half(&std::fs::read(file)?);
        std::fs::write(file, half.as_bytes())?;
    }
    let mut out = std::fs::OpenOptions::new().append(true).create(true).open(file)?;
    let mut bytes = Vec::with_capacity(line.len() + 5);
    if out.metadata()?.len() == 0 {
        bytes.extend_from_slice(b"\xEF\xBB\xBF");
    }
    bytes.extend_from_slice(line.as_bytes());
    bytes.extend_from_slice(b"\r\n");
    out.write_all(&bytes)
}

#[cfg(test)]
mod tests;
