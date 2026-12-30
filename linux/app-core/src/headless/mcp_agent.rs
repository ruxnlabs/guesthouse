//! `guesthouse-vm mcp-agent MACHINE`: one command in a guest, or one file to or from it, for `ruxn-mcp`.
//!
//! It reads one line of JSON that says what to do and answers with one, `{"ok": true, "result": …}` or
//! `{"ok": false, "code": …, "message": …}`, and ends with 0 either way. `ok` says that the request was
//! allowed and tried, and how it went is in `result`, whose `error` is `null` if it went well.
//!
//! What a machine allows is read here from its settings, after the request came and again before each try
//! ([`super::mcp_tries`]), so whatever the other end thinks it may do doesn't count. Its input stays open
//! while it works: once it ends, or this program is asked to, what still runs is cancelled.

use super::Problem;
use super::exec::{SignalRelay, connector_for, way_to};
use super::mcp_files::{LONGEST_PATH, open_source, open_source_dir, open_target, open_target_dir};
use super::mcp_tries::EachTry;
use super::pick::find;
use crate::context::Context;
use crate::guest_exec::clock::UP_BEFORE_START;
use crate::guest_exec::copy_mcp::{
    CopyLimits, LimitedCopy, run_cp_get_anchored, run_cp_get_dir_anchored_limited, run_cp_put_dir_opened,
    run_cp_put_opened,
};
use crate::guest_exec::{
    CpOptions, ExecOptions, GuestConnector, Output, StdinSource, mark_guest_events, run_exec_with_stdin,
};
use crate::machine::{Machine, McpFolder};
use guesthouse_basics::capped_line::read_capped_line;
use guesthouse_basics::json_text::compact;
use guesthouse_basics::text::shown;
use guesthouse_guest_exec::result::MCP_STREAM_LIMIT;
use guesthouse_guest_exec::{CpResult, ExecError, ExecOpen, ExecResult, LensMode, LensOpen};
use guesthouse_lens_capture::validate_pdb_paths;
use serde::Serialize;
use serde_json::{Map, Value, json};
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::fmt;
use std::io::{self, BufRead, BufReader, ErrorKind, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{RecvTimeoutError, SyncSender, sync_channel};
use std::thread;
use std::time::{Duration, Instant};

const LONGEST_REQUEST: usize = 256 * 1024;
pub(super) const MAX_STDIN_BYTES: usize = 128 * 1024;
const LONGEST_TIMEOUT_MS: u64 = 600_000;
const LONGEST_WAIT_MS: u64 = 600_000;
pub(super) const EXEC_TIMEOUT_MS: u64 = 600_000;
pub(super) const COPY_TIMEOUT_MS: u64 = 120_000;
/// Between two looks at whether to end, while no request has come.
const LOOK: Duration = Duration::from_millis(50);

/// Why nothing was tried, in a word for a program to go by.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Code {
    /// The machine's settings don't allow it, it would leave the folder that they allow, or the guest can't
    /// keep admin rights from it that they don't allow.
    PermissionDenied,
    InvalidArgument,
    NotFound,
    SizeLimitExceeded,
    /// Before there was anything to do.
    Cancelled,
    /// This program failed, and not what was asked for.
    Error,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Refusal {
    pub(super) code: Code,
    pub(super) message: String,
}

impl Refusal {
    fn new(code: Code, message: impl Into<String>) -> Self {
        Self { code, message: message.into() }
    }

    pub(super) fn denied(message: impl Into<String>) -> Self {
        Self::new(Code::PermissionDenied, message)
    }

    pub(super) fn invalid(message: impl Into<String>) -> Self {
        Self::new(Code::InvalidArgument, message)
    }

    pub(super) fn not_found(message: impl Into<String>) -> Self {
        Self::new(Code::NotFound, message)
    }

    pub(super) fn internal(message: impl Into<String>) -> Self {
        Self::new(Code::Error, message)
    }
}

type Answer = Result<Value, Refusal>;

/// Leads to the guest's agent, and is a test's own there.
pub(super) type Connect<'a> = &'a dyn Fn(Machine, Arc<AtomicBool>) -> Box<dyn GuestConnector>;

/// What `mcp-agent` answers when this program can't tell where the user's machines are.
pub(super) fn report_context_error(out: &mut dyn Write) -> u8 {
    u8::from(say(&Err(Refusal::internal("Guesthouse isn't set up right on this PC.")), out).is_err())
}

pub(super) fn run(context: &Context, name: &str, out: &mut dyn Write) -> Result<(), Problem> {
    let cancel = Arc::new(AtomicBool::new(false));
    let _signals = SignalRelay::start(cancel.clone());
    // Not the lock on it, which can't go to the thread that reads.
    let input = BufReader::new(io::stdin());
    let connect = |machine, cancel| connector_for(context.clone(), machine, cancel);
    serve(context, name, input, out, &cancel, &connect)
}

/// Takes the one request from `input` and writes the one answer to `out`.
pub(super) fn serve(
    context: &Context,
    name: &str,
    input: impl BufRead + Send + 'static,
    out: &mut dyn Write,
    cancel: &Arc<AtomicBool>,
    connect: Connect,
) -> Result<(), Problem> {
    let answer = wait_for_request(input, cancel)
        .and_then(|line| Work { context, cancel, connect }.answer(name, &line));
    say(&answer, out)
}

fn say(answer: &Answer, out: &mut dyn Write) -> Result<(), Problem> {
    let line = match answer {
        Ok(result) => json!({"ok": true, "result": result}),
        Err(Refusal { code, message }) => json!({"ok": false, "code": code, "message": message}),
    };
    writeln!(out, "{}", compact(&line))?;
    Ok(out.flush()?)
}

fn wait_for_request(
    input: impl BufRead + Send + 'static,
    cancel: &Arc<AtomicBool>,
) -> Result<String, Refusal> {
    let (sender, line) = sync_channel(1);
    let watched = cancel.clone();
    // Left behind when this program ends, as nothing but the other end can stop its read.
    thread::Builder::new()
        .name("mcp-agent-input".into())
        .spawn(move || watch_input(input, &sender, &watched))
        .map_err(|error| Refusal::internal(format!("Could not read the request: {error}.")))?;
    loop {
        match line.recv_timeout(LOOK) {
            Ok(Ok(Some(line))) => return Ok(line),
            Ok(Ok(None)) => return Err(Refusal::invalid("The input ended before a request came.")),
            Ok(Err(error)) if error.kind() == ErrorKind::InvalidData => {
                return Err(Refusal::invalid(format!(
                    "The request has to be one line of UTF-8, of at most {LONGEST_REQUEST} bytes."
                )));
            }
            Ok(Err(error)) => return Err(Refusal::internal(format!("Could not read the request: {error}."))),
            Err(RecvTimeoutError::Timeout) if cancel.load(Ordering::Acquire) => {
                return Err(Refusal::new(Code::Cancelled, "It was cancelled before a request came."));
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => {
                return Err(Refusal::internal("Could not read the request."));
            }
        }
    }
}

/// Hands on the first line, and then only waits for the input's end, which cancels what the line asked
/// for. Whatever else comes is thrown away as it is read.
fn watch_input(mut input: impl BufRead, first: &SyncSender<io::Result<Option<String>>>, cancel: &AtomicBool) {
    let line = read_capped_line(&mut input, LONGEST_REQUEST);
    let asked = matches!(line, Ok(Some(_)));
    if first.send(line).is_err() || !asked {
        return;
    }
    loop {
        let read = match input.fill_buf() {
            Ok(bytes) => bytes.len(),
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            Err(_) => 0,
        };
        if read == 0 {
            break;
        }
        input.consume(read);
    }
    cancel.store(true, Ordering::Release);
}

/// A request's fields, taken one by one. What is wrong with one is said by its name and never with what
/// was in it, which can be a password.
struct Fields(Map<String, Value>);

fn wrong(name: &str, what: &str) -> Refusal {
    Refusal::invalid(format!("{name} has to be {what}."))
}

fn no_nul(name: &str, text: &str) -> Result<(), Refusal> {
    if text.contains('\0') {
        return Err(Refusal::invalid(format!("{name} can't hold a NUL byte.")));
    }
    Ok(())
}

impl Fields {
    fn of(line: &str) -> Result<Self, Refusal> {
        match serde_json::from_str(line) {
            Ok(Value::Object(fields)) => Ok(Self(fields)),
            _ => Err(Refusal::invalid("The request isn't a JSON object.")),
        }
    }

    /// A field left out and one that is null are the same.
    fn take(&mut self, name: &str) -> Option<Value> {
        self.0.remove(name).filter(|value| !value.is_null())
    }

    fn text_if_any(&mut self, name: &str) -> Result<Option<String>, Refusal> {
        let text = match self.take(name) {
            None => return Ok(None),
            Some(Value::String(text)) if !text.is_empty() => text,
            Some(_) => return Err(wrong(name, "text that isn't empty")),
        };
        no_nul(name, &text)?;
        Ok(Some(text))
    }

    fn text(&mut self, name: &str) -> Result<String, Refusal> {
        self.text_if_any(name)?.ok_or_else(|| Refusal::invalid(format!("The request needs {name}.")))
    }

    /// As it came, for a path that is looked at later.
    fn raw_text(&mut self, name: &str) -> Result<String, Refusal> {
        match self.take(name) {
            Some(Value::String(text)) => Ok(text),
            Some(_) => Err(wrong(name, "text")),
            None => Err(Refusal::invalid(format!("The request needs {name}."))),
        }
    }

    fn flag(&mut self, name: &str) -> Result<bool, Refusal> {
        match self.take(name) {
            None => Ok(false),
            Some(Value::Bool(flag)) => Ok(flag),
            Some(_) => Err(wrong(name, "true or false")),
        }
    }

    fn texts(&mut self, name: &str) -> Result<Vec<String>, Refusal> {
        let what = "a list of texts";
        let items = match self.take(name) {
            None => return Ok(Vec::new()),
            Some(Value::Array(items)) => items,
            Some(_) => return Err(wrong(name, what)),
        };
        let texts = items.into_iter().map(|item| match item {
            Value::String(text) => no_nul(name, &text).map(|()| text),
            _ => Err(wrong(name, what)),
        });
        texts.collect()
    }

    fn env(&mut self) -> Result<BTreeMap<String, String>, Refusal> {
        let what = "an object of texts";
        let items = match self.take("env") {
            None => return Ok(BTreeMap::new()),
            Some(Value::Object(items)) => items,
            Some(_) => return Err(wrong("env", what)),
        };
        let pairs = items.into_iter().map(|(key, value)| {
            let Value::String(value) = value else { return Err(wrong("env", what)) };
            if key.is_empty() || key.contains(['=', '\0']) {
                return Err(Refusal::invalid("A name in env can't be empty or hold = or a NUL byte."));
            }
            no_nul("env", &value)?;
            Ok((key, value))
        });
        pairs.collect()
    }

    fn timeout_ms(&mut self, otherwise: u64) -> Result<u64, Refusal> {
        Ok(self.milliseconds("timeout_ms", LONGEST_TIMEOUT_MS)?.unwrap_or(otherwise))
    }

    /// How long to wait for the machine's agent. Left out, it isn't waited for a machine that starts.
    fn wait(&mut self) -> Result<Option<Duration>, Refusal> {
        Ok(self.milliseconds("wait_ms", LONGEST_WAIT_MS)?.map(Duration::from_millis))
    }

    /// Optional standard base64-encoded bytes for command stdin, bounded to [`MAX_STDIN_BYTES`].
    /// Never echoes the input in error messages.
    fn stdin_base64(&mut self) -> Result<Option<Vec<u8>>, Refusal> {
        let Some(value) = self.take("stdin_base64") else { return Ok(None) };
        let Value::String(encoded) = value else {
            return Err(wrong("stdin_base64", "valid base64 text"));
        };
        match decode_strict_base64(&encoded, MAX_STDIN_BYTES) {
            Ok(bytes) => Ok(Some(bytes)),
            Err(Base64Error::Invalid) => Err(wrong("stdin_base64", "valid base64 text")),
            Err(Base64Error::TooLarge) => Err(Refusal::new(
                Code::SizeLimitExceeded,
                format!("stdin_base64 is too large: at most {MAX_STDIN_BYTES} bytes are allowed."),
            )),
        }
    }

    fn milliseconds(&mut self, name: &str, longest: u64) -> Result<Option<u64>, Refusal> {
        let Some(value) = self.take(name) else { return Ok(None) };
        let given = value.as_u64().filter(|ms| (1..=longest).contains(ms));
        given.map(Some).ok_or_else(|| wrong(name, &format!("a whole number from 1 to {longest}")))
    }

    fn lens_mode(&mut self) -> Result<Option<LensMode>, Refusal> {
        let Some(raw) = self.text_if_any("lens")? else { return Ok(None) };
        match raw.as_str() {
            "auto" => Ok(Some(LensMode::Auto)),
            "on" => Ok(Some(LensMode::On)),
            "off" => Ok(Some(LensMode::Off)),
            _ => Err(wrong("lens", "auto, on, or off")),
        }
    }

    fn lens_pdb_paths(&mut self) -> Result<Vec<String>, Refusal> {
        let raw = self.texts("lens_pdb_paths")?;
        if raw.is_empty() {
            return Ok(Vec::new());
        }
        validate_pdb_paths(&raw).map_err(|error| Refusal::invalid(format!("lens_pdb_paths: {error}.")))
    }

    /// Nothing may be left, so a field misspelt isn't taken for one left out.
    fn end(self) -> Result<(), Refusal> {
        if self.0.is_empty() {
            Ok(())
        } else {
            Err(Refusal::invalid("The request has a field that its op doesn't take."))
        }
    }
}

#[derive(PartialEq, Eq)]
struct ExecAsk {
    command: String,
    args: Vec<String>,
    cwd: Option<String>,
    env: BTreeMap<String, String>,
    admin: bool,
    desktop: bool,
    stdin: Option<Vec<u8>>,
    lens: Option<LensMode>,
    lens_pdb_paths: Vec<String>,
    timeout_ms: u64,
    wait: Option<Duration>,
}

/// With the names in `env` and without what they are set to, and only the length of `stdin`.
impl fmt::Debug for ExecAsk {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let env: BTreeMap<&str, &str> = self.env.keys().map(|key| (key.as_str(), "<redacted>")).collect();
        let stdin_bytes = self.stdin.as_ref().map(Vec::len);
        f.debug_struct("ExecAsk")
            .field("command", &self.command)
            .field("args", &self.args)
            .field("cwd", &self.cwd)
            .field("env", &env)
            .field("admin", &self.admin)
            .field("desktop", &self.desktop)
            .field("stdin_bytes", &stdin_bytes)
            .field("lens", &self.lens)
            .field("lens_pdb_paths", &format_args!("<{} redacted>", self.lens_pdb_paths.len()))
            .field("timeout_ms", &self.timeout_ms)
            .field("wait", &self.wait)
            .finish()
    }
}

impl ExecAsk {
    fn of(mut fields: Fields) -> Result<Self, Refusal> {
        let mut lens = fields.lens_mode()?;
        let lens_pdb_paths = fields.lens_pdb_paths()?;
        let ask = Self {
            command: fields.text("command")?,
            args: fields.texts("args")?,
            cwd: fields.text_if_any("cwd")?,
            env: fields.env()?,
            admin: fields.flag("admin")?,
            desktop: fields.flag("desktop")?,
            stdin: fields.stdin_base64()?,
            lens: {
                if !lens_pdb_paths.is_empty() {
                    if lens == Some(LensMode::Off) {
                        return Err(Refusal::invalid("lens_pdb_paths cannot be used when lens is off."));
                    }
                    lens.get_or_insert(LensMode::Auto);
                }
                lens
            },
            lens_pdb_paths,
            timeout_ms: fields.timeout_ms(EXEC_TIMEOUT_MS)?,
            wait: fields.wait()?,
        };
        fields.end()?;
        if ask.admin && ask.desktop {
            return Err(Refusal::invalid(
                "desktop and admin don't go together: the session has no such rights.",
            ));
        }
        Ok(ask)
    }

    /// Without `admin` the command must not have admin rights either way, as where Windows doesn't split them.
    fn into_open_and_stdin(self) -> (ExecOpen, StdinSource) {
        let Self {
            command,
            args,
            cwd,
            env,
            admin,
            desktop,
            stdin,
            lens,
            lens_pdb_paths,
            timeout_ms,
            wait: _,
        } = self;
        let (env, timeout_ms) = (env.into_iter().collect(), Some(timeout_ms));
        let has_stdin = stdin.is_some();
        let stdin_source = match stdin {
            Some(bytes) => StdinSource::Bytes(Arc::from(bytes)),
            None => StdinSource::None,
        };
        let lens = match lens {
            None | Some(LensMode::Off) => None,
            Some(mode) => Some(LensOpen { mode, pdb_paths: lens_pdb_paths, ..LensOpen::default() }),
        };
        let open = ExecOpen {
            command,
            args,
            cwd,
            env,
            admin,
            unprivileged: !admin,
            desktop,
            stdin: has_stdin,
            timeout_ms,
            lens,
        };
        (open, stdin_source)
    }
}

enum Base64Error {
    Invalid,
    TooLarge,
}

fn decode_base64_char(byte: u8) -> Option<u8> {
    match byte {
        b'A'..=b'Z' => Some(byte - b'A'),
        b'a'..=b'z' => Some(byte - b'a' + 26),
        b'0'..=b'9' => Some(byte - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}

/// Strict RFC 4648 standard base64 decoder (`=` padding required, no whitespace, canonical zero
/// trailing bits). Validates full syntax before checking `max_bytes` so invalid input always
/// produces [`Base64Error::Invalid`].
fn decode_strict_base64(input: &str, max_bytes: usize) -> Result<Vec<u8>, Base64Error> {
    let bytes = input.as_bytes();
    if bytes.is_empty() {
        return Ok(Vec::new());
    }
    let (chunks, rem) = bytes.as_chunks::<4>();
    if !rem.is_empty() {
        return Err(Base64Error::Invalid);
    }
    let pad = if bytes.ends_with(b"==") {
        2
    } else if bytes.ends_with(b"=") {
        1
    } else {
        0
    };
    let decoded_len = chunks.len() * 3 - pad;
    let mut out = Vec::with_capacity(decoded_len.min(max_bytes));
    let total_chunks = chunks.len();
    for (idx, chunk) in chunks.iter().enumerate() {
        let is_last = idx + 1 == total_chunks;
        let a = decode_base64_char(chunk[0]).ok_or(Base64Error::Invalid)?;
        let b = decode_base64_char(chunk[1]).ok_or(Base64Error::Invalid)?;
        match (chunk[2], chunk[3]) {
            (b'=', b'=') if is_last => {
                if (b & 0x0F) != 0 {
                    return Err(Base64Error::Invalid);
                }
                if decoded_len <= max_bytes {
                    out.push((a << 2) | (b >> 4));
                }
            }
            (c_byte, b'=') if is_last => {
                let c = decode_base64_char(c_byte).ok_or(Base64Error::Invalid)?;
                if (c & 0x03) != 0 {
                    return Err(Base64Error::Invalid);
                }
                if decoded_len <= max_bytes {
                    out.push((a << 2) | (b >> 4));
                    out.push((b << 4) | (c >> 2));
                }
            }
            (c_byte, d_byte) => {
                let c = decode_base64_char(c_byte).ok_or(Base64Error::Invalid)?;
                let d = decode_base64_char(d_byte).ok_or(Base64Error::Invalid)?;
                if decoded_len <= max_bytes {
                    out.push((a << 2) | (b >> 4));
                    out.push((b << 4) | (c >> 2));
                    out.push((c << 6) | d);
                }
            }
        }
    }
    if decoded_len > max_bytes {
        return Err(Base64Error::TooLarge);
    }
    Ok(out)
}

#[derive(Debug, PartialEq, Eq)]
struct CopyAsk {
    folder: String,
    host_path: String,
    guest_path: String,
    recursive: bool,
    timeout_ms: u64,
    wait: Option<Duration>,
}

impl CopyAsk {
    fn of(mut fields: Fields) -> Result<Self, Refusal> {
        let ask = Self {
            folder: fields.text("folder")?,
            host_path: fields.raw_text("host_path")?,
            guest_path: fields.text("guest_path")?,
            recursive: fields.flag("recursive")?,
            timeout_ms: fields.timeout_ms(COPY_TIMEOUT_MS)?,
            wait: fields.wait()?,
        };
        fields.end()?;
        if ask.guest_path.len() > LONGEST_PATH {
            return Err(Refusal::invalid("guest_path is too long."));
        }
        Ok(ask)
    }
}

/// Which way a copy goes, as the guest sees it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Direction {
    In,
    Out,
}

struct Work<'a> {
    context: &'a Context,
    cancel: &'a Arc<AtomicBool>,
    connect: Connect<'a>,
}

impl Work<'_> {
    fn answer(&self, name: &str, line: &str) -> Answer {
        // All that comes from here on takes from the time that the request has.
        let begun = Instant::now();
        let machine = find(self.context, name).map_err(|_| {
            // The rest of what it says lists this PC's machines.
            Refusal::not_found("No machine has that id or name, or more than one has the name. Give its id.")
        })?;
        may_use(&machine)?;
        let mut fields = Fields::of(line)?;
        match fields.text("op")?.as_str() {
            "exec" => self.exec(machine, fields, begun),
            "cp_in" => self.copy(machine, fields, begun, Direction::In),
            "cp_out" => self.copy(machine, fields, begun, Direction::Out),
            _ => Err(wrong("op", "exec, cp_in or cp_out")),
        }
    }

    fn each_try<'a>(
        &'a self,
        machine: Machine,
        wait: Option<Duration>,
        allows: &'a dyn Fn(&Machine) -> Result<(), Refusal>,
    ) -> EachTry<'a> {
        let find = |machine| (self.connect)(machine, self.cancel.clone());
        let to_guest = way_to(self.context, machine.clone(), wait, find);
        EachTry { context: self.context, machine, to_guest, allows, refused: RefCell::default() }
    }

    fn exec(&self, machine: Machine, fields: Fields, begun: Instant) -> Answer {
        may_run(&machine, false)?;
        let ask = ExecAsk::of(fields)?;
        may_run(&machine, ask.admin)?;
        let admin = ask.admin;
        let options = ExecOptions {
            cancel: self.cancel.clone(),
            begun: Some(begun),
            wait: ask.wait,
            ..ExecOptions::default()
        };
        let vm_name = if machine.name.is_empty() { machine.id.clone() } else { machine.name.clone() };
        let allows = |now: &Machine| may_run(now, admin);
        let connector = self.each_try(machine, ask.wait, &allows);
        let kept = Output::Kept { limit: MCP_STREAM_LIMIT };
        let (open, stdin) = ask.into_open_and_stdin();
        let mut result = run_exec_with_stdin(&connector, open, stdin, kept, &options);
        if let Some(refusal) = connector.refused.take() {
            return Err(refusal);
        }
        if result.error() == Some(ExecError::PermissionDenied) {
            return Err(Refusal::denied(why_denied(&result)));
        }
        mark_guest_events(&mut result, &vm_name);
        exec_answer(&result)
    }

    fn copy(&self, machine: Machine, fields: Fields, begun: Instant, direction: Direction) -> Answer {
        let ask = CopyAsk::of(fields)?;
        let folder = allowed_folder(&machine, &ask.folder, direction)?.clone();
        let max_bytes = machine.effective_mcp_cp_max_bytes();
        // What is opened of it now is copied by a later try too.
        let allows = |now: &Machine| {
            may_use(now)?;
            let now_folder = allowed_folder(now, &ask.folder, direction)?;
            if now_folder.path != folder.path || (!now_folder.hidden && folder.hidden) {
                return Err(Refusal::denied(format!(
                    "The folder {} was changed after the copy was asked for.",
                    now_folder.name
                )));
            }
            if now.effective_mcp_cp_max_bytes() < max_bytes {
                return Err(Refusal::denied("The copy size limit was lowered after the copy was asked for."));
            }
            Ok(())
        };
        let deadline = begun + Duration::from_millis(ask.timeout_ms);
        let limits_left = || {
            let timeout = match ask.wait {
                Some(_) => Duration::from_millis(ask.timeout_ms),
                None => deadline.saturating_duration_since(Instant::now()),
            };
            (!timeout.is_zero()).then_some(CopyLimits { max_bytes, timeout })
        };
        let options = CpOptions { cancel: self.cancel.clone(), wait: ask.wait, ..CpOptions::default() };
        let (copied, refused) = match (direction, ask.recursive) {
            (Direction::In, false) => {
                let source = open_source(self.context, &folder, &ask.host_path)?;
                let connector = self.each_try(machine, ask.wait, &allows);
                let Some(limits) = limits_left() else { return time_was_up() };
                let copied = run_cp_put_opened(&connector, source, &ask.guest_path, limits, &options);
                (copied, connector.refused.take())
            }
            (Direction::Out, false) => {
                let target = open_target(self.context, &folder, &ask.host_path)?;
                let connector = self.each_try(machine, ask.wait, &allows);
                let Some(limits) = limits_left() else { return time_was_up() };
                let (dir, name) = (target.dir, &target.name);
                let copied = run_cp_get_anchored(&connector, &ask.guest_path, dir, name, limits, &options);
                (copied, connector.refused.take())
            }
            (Direction::In, true) => {
                if ask.host_path == "." && (ask.guest_path.ends_with('/') || ask.guest_path.ends_with('\\')) {
                    return Err(Refusal::invalid(
                        "guest_path cannot end with / or \\ when host_path is \".\".",
                    ));
                }
                let source = open_source_dir(self.context, &folder, &ask.host_path)?;
                let connector = self.each_try(machine, ask.wait, &allows);
                let Some(limits) = limits_left() else { return time_was_up() };
                let copied = run_cp_put_dir_opened(
                    &connector,
                    source,
                    &ask.guest_path,
                    limits,
                    folder.hidden,
                    &options,
                );
                (copied, connector.refused.take())
            }
            (Direction::Out, true) => {
                let target = open_target_dir(self.context, &folder, &ask.host_path)?;
                let connector = self.each_try(machine, ask.wait, &allows);
                let Some(limits) = limits_left() else { return time_was_up() };
                let (dir, name) = (target.dir, target.name);
                let copied = run_cp_get_dir_anchored_limited(
                    &connector,
                    &ask.guest_path,
                    dir,
                    name,
                    limits,
                    folder.hidden,
                    &options,
                );
                (copied, connector.refused.take())
            }
        };
        if let Some(refusal) = refused {
            return Err(refusal);
        }
        match copied {
            LimitedCopy::Ended(result) => copy_answer(&result),
            LimitedCopy::TooLarge(message) => Err(Refusal::new(Code::SizeLimitExceeded, message)),
            LimitedCopy::Denied(message) => Err(Refusal::denied(message)),
        }
    }
}

pub(super) fn may_use(machine: &Machine) -> Result<(), Refusal> {
    if machine.allow_mcp { Ok(()) } else { Err(off("MCP control", "allow-mcp")) }
}

fn may_run(machine: &Machine, admin: bool) -> Result<(), Refusal> {
    may_use(machine)?;
    if !machine.allow_mcp_exec {
        return Err(off("Running commands through MCP", "allow-mcp-exec"));
    }
    if admin && !machine.allow_mcp_admin {
        return Err(off("Running commands as an administrator through MCP", "allow-mcp-admin"));
    }
    Ok(())
}

fn off(what: &str, setting: &str) -> Refusal {
    Refusal::denied(format!(
        "{what} is off for this machine. Its user turns it on with guesthouse-vm set MACHINE {setting} on."
    ))
}

fn allowed_folder<'a>(
    machine: &'a Machine,
    name: &str,
    direction: Direction,
) -> Result<&'a McpFolder, Refusal> {
    let folder = machine.mcp_folders.iter().find(|folder| folder.name == name);
    let folder = folder.ok_or_else(|| {
        Refusal::denied("This machine allows no folder of that name. guesthouse-vm mcp-folder adds one.")
    })?;
    match direction {
        Direction::In if !folder.mode.may_read() => {
            Err(Refusal::denied(format!("The folder {} is not for reading.", folder.name)))
        }
        Direction::Out if !folder.mode.may_write() => {
            Err(Refusal::denied(format!("The folder {} is not for writing.", folder.name)))
        }
        _ => Ok(folder),
    }
}

/// The result without what there is nothing to say about: `extras` that are null, false or empty.
fn answer_of(result: &impl Serialize, extras: &[&str]) -> Answer {
    let unsaid = |value: &Value| match value {
        Value::Null | Value::Bool(false) => true,
        Value::Array(items) => items.is_empty(),
        _ => false,
    };
    match serde_json::to_value(result) {
        Ok(Value::Object(mut fields)) => {
            fields.retain(|name, value| !(extras.contains(&name.as_str()) && unsaid(value)));
            Ok(Value::Object(fields))
        }
        _ => Err(Refusal::internal("Could not write the result down.")),
    }
}

fn exec_answer(result: &ExecResult) -> Answer {
    answer_of(
        result,
        &["message", "killed_children", "clock_sync", "lens_digest", "lens_events", "lens_events_dropped"],
    )
}

/// Why a command didn't run that would have had admin rights. It may be in the guest's own words.
fn why_denied(result: &ExecResult) -> String {
    match result.message.as_deref().filter(|message| !message.is_empty()) {
        Some(message) => shown(message, false),
        None => ExecError::PermissionDenied.to_string(),
    }
}

fn copy_answer(result: &CpResult) -> Answer {
    answer_of(result, &["message", "skipped"])
}

/// For a copy whose time went before it could begin.
fn time_was_up() -> Answer {
    copy_answer(&CpResult {
        error: Some(ExecError::Timeout),
        message: Some(UP_BEFORE_START.into()),
        ..CpResult::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exec_ask_debug_redacts_stdin_and_env_contents() {
        let fields = Fields::of(
            r#"{"op":"exec","command":"cat","env":{"TOKEN":"env_secret"},"stdin_base64":"c3RkaW5fc2VjcmV0"}"#,
        )
        .unwrap();
        let mut fields = fields;
        assert_eq!(fields.text("op").unwrap(), "exec");
        let ask = ExecAsk::of(fields).unwrap();
        let shown = format!("{ask:?}");
        assert!(shown.contains("stdin_bytes: Some(12)"), "{shown}");
        assert!(!shown.contains("stdin_secret"), "{shown}");
        assert!(!shown.contains("c3RkaW5fc2VjcmV0"), "{shown}");
        assert!(!shown.contains("env_secret"), "{shown}");
    }
}
