// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! `guesthouse-vm mcp-agent MACHINE`: single-request stdio JSON boundary for `ruxn-mcp` `exec`/`cp`.
//!
//! Matches the Linux `mcp-agent` wire contract verbatim: reads one JSON line (<= 256 KiB) on stdin,
//! cancels on stdin EOF or SIGTERM/SIGINT, re-reads `machine.json` on every invocation, connects
//! strictly to `agent-v2.sock`, and writes `{"ok":true,"result":...}` or
//! `{"ok":false,"code":...,"message":...}` with exit code 0 in both cases (2 only on bad CLI args).

use crate::cli::exec::SignalRelay;
use crate::cli::mcp_files::{LONGEST_PATH, open_source, open_source_dir, open_target, open_target_dir};
use crate::cli::stdin_base64::{
    INVALID_BASE64_MESSAGE, RedactedStdin, StdinBase64Error, decode_stdin_base64,
};
use crate::cli::{Problem, find_machine};
use crate::guest_exec::copy_dir::{DirCopyOutcome, has_concrete_leaf};
use crate::guest_exec::copy_mcp::{
    CopyLimits, LimitedCopy, run_cp_dir_get_mcp, run_cp_dir_put_mcp, run_cp_get_anchored, run_cp_put_opened,
};
use crate::guest_exec::{
    AgentSockConnector, CpOptions, ExecOptions, GuestConnector, Output, StdinSource, run_exec_with_lens,
};
use crate::store::{self, Machine, McpFolder};
use guesthouse_basics::capped_line::read_capped_line;
use guesthouse_basics::json_text::compact;
use guesthouse_guest_exec::lens::LensDepth;
use guesthouse_guest_exec::result::MCP_STREAM_LIMIT;
use guesthouse_guest_exec::{CpResult, ExecError, ExecOpen, ExecResult, LensMode, LensOpen};
use guesthouse_lens_capture::validate_pdb_paths;
use serde::Serialize;
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::fmt;
use std::io::{self, BufRead, BufReader, ErrorKind, Write};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{RecvTimeoutError, SyncSender, sync_channel};
use std::thread;
use std::time::{Duration, Instant};

const LONGEST_REQUEST: usize = 256 * 1024;
const LONGEST_TIMEOUT_MS: u64 = 600_000;
const EXEC_TIMEOUT_MS: u64 = 60_000;
const COPY_TIMEOUT_MS: u64 = 120_000;
const LOOK: Duration = Duration::from_millis(50);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Code {
    PermissionDenied,
    InvalidArgument,
    NotFound,
    SizeLimitExceeded,
    Cancelled,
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
pub(super) type Connect<'a> = &'a dyn Fn(Machine, Arc<AtomicBool>) -> Box<dyn GuestConnector>;

pub fn report_context_error(out: &mut dyn Write) -> u8 {
    u8::from(say(&Err(Refusal::internal("Guesthouse isn't set up right on this Mac.")), out).is_err())
}

pub(super) fn run(machines: &Path, name: &str, out: &mut dyn Write) -> Result<(), Problem> {
    let cancel = Arc::new(AtomicBool::new(false));
    let _signals = SignalRelay::start(cancel.clone());
    let input = BufReader::new(io::stdin());
    let machines_owned = machines.to_path_buf();
    let connect = move |machine: Machine, cancel: Arc<AtomicBool>| -> Box<dyn GuestConnector> {
        Box::new(AgentSockConnector::new(machines_owned.clone(), machine).with_cancel(cancel))
    };
    serve(machines, name, input, out, &cancel, &connect)
}

pub(super) fn serve(
    machines: &Path,
    name: &str,
    input: impl BufRead + Send + 'static,
    out: &mut dyn Write,
    cancel: &Arc<AtomicBool>,
    connect: Connect,
) -> Result<(), Problem> {
    let answer = wait_for_request(input, cancel)
        .and_then(|line| Work { machines, cancel, connect }.answer(name, &line));
    say(&answer, out)
}

fn say(answer: &Answer, out: &mut dyn Write) -> Result<(), Problem> {
    let line = match answer {
        Ok(result) => json!({ "ok": true, "result": result }),
        Err(Refusal { code, message }) => json!({ "ok": false, "code": code, "message": message }),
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
        items
            .into_iter()
            .map(|item| match item {
                Value::String(text) => no_nul(name, &text).map(|()| text),
                _ => Err(wrong(name, what)),
            })
            .collect()
    }

    fn env(&mut self) -> Result<BTreeMap<String, String>, Refusal> {
        let what = "an object of texts";
        let items = match self.take("env") {
            None => return Ok(BTreeMap::new()),
            Some(Value::Object(items)) => items,
            Some(_) => return Err(wrong("env", what)),
        };
        items
            .into_iter()
            .map(|(key, value)| {
                let Value::String(value) = value else { return Err(wrong("env", what)) };
                if key.is_empty() || key.contains(['=', '\0']) {
                    return Err(Refusal::invalid("A name in env can't be empty or hold = or a NUL byte."));
                }
                no_nul("env", &value)?;
                Ok((key, value))
            })
            .collect()
    }

    fn timeout_ms(&mut self, otherwise: u64) -> Result<u64, Refusal> {
        match self.take("timeout_ms") {
            None => Ok(otherwise),
            Some(value) => {
                value.as_u64().filter(|ms| (1..=LONGEST_TIMEOUT_MS).contains(ms)).ok_or_else(|| {
                    wrong("timeout_ms", &format!("a whole number from 1 to {LONGEST_TIMEOUT_MS}"))
                })
            }
        }
    }

    fn stdin_base64(&mut self) -> Result<Option<RedactedStdin>, Refusal> {
        match self.take("stdin_base64") {
            None => Ok(None),
            Some(Value::String(raw)) => decode_stdin_base64(&raw).map(Some).map_err(|err| match err {
                StdinBase64Error::InvalidBase64 => Refusal::invalid(err.message()),
                StdinBase64Error::TooLarge => Refusal::new(Code::SizeLimitExceeded, err.message()),
            }),
            Some(_) => Err(Refusal::invalid(INVALID_BASE64_MESSAGE)),
        }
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

    fn lens_depth(&mut self) -> Result<Option<LensDepth>, Refusal> {
        let Some(raw) = self.text_if_any("lens_depth")? else { return Ok(None) };
        match raw.as_str() {
            "light" => Ok(Some(LensDepth::Light)),
            "deep" => Ok(Some(LensDepth::Deep)),
            _ => Err(wrong("lens_depth", "light or deep")),
        }
    }

    fn lens_pdb_paths(&mut self) -> Result<Vec<String>, Refusal> {
        let raw = self.texts("lens_pdb_paths")?;
        if raw.is_empty() {
            return Ok(Vec::new());
        }
        validate_pdb_paths(&raw).map_err(|error| Refusal::invalid(format!("lens_pdb_paths: {error}.")))
    }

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
    stdin_base64: Option<RedactedStdin>,
    lens: Option<LensMode>,
    lens_depth: Option<LensDepth>,
    lens_pdb_paths: Vec<String>,
    timeout_ms: u64,
}

impl fmt::Debug for ExecAsk {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let env: BTreeMap<&str, &str> = self.env.keys().map(|key| (key.as_str(), "<redacted>")).collect();
        f.debug_struct("ExecAsk")
            .field("command", &self.command)
            .field("args", &self.args)
            .field("cwd", &self.cwd)
            .field("env", &env)
            .field("admin", &self.admin)
            .field("stdin_base64", &self.stdin_base64)
            .field("lens", &self.lens)
            .field("lens_depth", &self.lens_depth)
            .field("lens_pdb_paths", &format_args!("<{} redacted>", self.lens_pdb_paths.len()))
            .field("timeout_ms", &self.timeout_ms)
            .finish()
    }
}

impl ExecAsk {
    fn of(mut fields: Fields) -> Result<Self, Refusal> {
        let mut lens = fields.lens_mode()?;
        let lens_depth = fields.lens_depth()?;
        let lens_pdb_paths = fields.lens_pdb_paths()?;
        if !lens_pdb_paths.is_empty() {
            if lens == Some(LensMode::Off) {
                return Err(Refusal::invalid("lens_pdb_paths cannot be used when lens is off."));
            }
            lens.get_or_insert(LensMode::Auto);
        }
        if lens_depth.is_some() {
            if lens == Some(LensMode::Off) {
                return Err(Refusal::invalid("lens_depth cannot be used when lens is off."));
            }
            lens.get_or_insert(LensMode::Auto);
        }
        let ask = Self {
            command: fields.text("command")?,
            args: fields.texts("args")?,
            cwd: fields.text_if_any("cwd")?,
            env: fields.env()?,
            admin: fields.flag("admin")?,
            stdin_base64: fields.stdin_base64()?,
            lens,
            lens_depth,
            lens_pdb_paths,
            timeout_ms: fields.timeout_ms(EXEC_TIMEOUT_MS)?,
        };
        fields.end()?;
        Ok(ask)
    }

    fn into_open_and_stdin(self) -> (ExecOpen, StdinSource) {
        let Self {
            command,
            args,
            cwd,
            env,
            admin,
            stdin_base64,
            lens,
            lens_depth,
            lens_pdb_paths,
            timeout_ms,
        } = self;
        let has_stdin = stdin_base64.is_some();
        let stdin = match stdin_base64 {
            Some(bytes) => StdinSource::Bytes(bytes.into_bytes()),
            None => StdinSource::None,
        };
        let lens = match lens {
            None | Some(LensMode::Off) => None,
            Some(mode) => {
                Some(LensOpen { mode, pdb_paths: lens_pdb_paths, depth: lens_depth, ..LensOpen::default() })
            }
        };
        (
            ExecOpen {
                command,
                args,
                cwd,
                env: env.into_iter().collect(),
                admin,
                unprivileged: false,
                desktop: false,
                stdin: has_stdin,
                timeout_ms: Some(timeout_ms),
                lens,
            },
            stdin,
        )
    }
}

#[derive(Debug, PartialEq, Eq)]
struct CopyAsk {
    folder: String,
    host_path: String,
    guest_path: String,
    recursive: bool,
    timeout_ms: u64,
}

impl CopyAsk {
    fn of(mut fields: Fields) -> Result<Self, Refusal> {
        let ask = Self {
            folder: fields.text("folder")?,
            host_path: fields.raw_text("host_path")?,
            guest_path: fields.text("guest_path")?,
            recursive: fields.flag("recursive")?,
            timeout_ms: fields.timeout_ms(COPY_TIMEOUT_MS)?,
        };
        fields.end()?;
        if ask.guest_path.len() > LONGEST_PATH {
            return Err(Refusal::invalid("guest_path is too long."));
        }
        Ok(ask)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Direction {
    In,
    Out,
}

struct Work<'a> {
    machines: &'a Path,
    cancel: &'a Arc<AtomicBool>,
    connect: Connect<'a>,
}

impl Work<'_> {
    fn answer(&self, name: &str, line: &str) -> Answer {
        let machine = find_machine(self.machines, name).map_err(|_| {
            Refusal::not_found("No machine has that id or name, or more than one has the name. Give its id.")
        })?;
        if !machine.allow_mcp {
            return Err(off("MCP control", "allow-mcp"));
        }
        let mut fields = Fields::of(line)?;
        match fields.text("op")?.as_str() {
            "exec" => self.exec(machine, fields),
            "cp_in" => self.copy(machine, fields, Direction::In),
            "cp_out" => self.copy(machine, fields, Direction::Out),
            _ => Err(wrong("op", "exec, cp_in or cp_out")),
        }
    }

    fn exec(&self, machine: Machine, fields: Fields) -> Answer {
        if !machine.allow_mcp_exec {
            return Err(off("Running commands through MCP", "allow-mcp-exec"));
        }
        let ask = ExecAsk::of(fields)?;
        if ask.admin && !machine.allow_mcp_admin {
            return Err(off("Running commands as an administrator through MCP", "allow-mcp-admin"));
        }
        let vm_name = if machine.name.is_empty() { machine.id.clone() } else { machine.name.clone() };
        let options = ExecOptions { cancel: self.cancel.clone(), ..ExecOptions::default() };
        let run_dir = store::run_folder(self.machines, &machine.id);
        let connector = (self.connect)(machine, self.cancel.clone());
        let kept = Output::Kept { limit: MCP_STREAM_LIMIT };
        let (open, stdin) = ask.into_open_and_stdin();
        let from = (&*run_dir, &*vm_name);
        exec_answer(&run_exec_with_lens(connector.as_ref(), open, stdin, kept, &options, from))
    }

    fn copy(&self, machine: Machine, fields: Fields, direction: Direction) -> Answer {
        let ask = CopyAsk::of(fields)?;
        let folder = allowed_folder(&machine, &ask.folder, direction)?;
        let allow_hidden = folder.hidden;
        let max_bytes = machine.effective_mcp_cp_max_bytes();
        let deadline = Instant::now() + Duration::from_millis(ask.timeout_ms);
        let limits_left = || {
            let timeout = deadline.saturating_duration_since(Instant::now());
            (!timeout.is_zero()).then_some(CopyLimits { max_bytes, timeout })
        };
        let options = CpOptions { cancel: self.cancel.clone(), ..CpOptions::default() };
        if ask.recursive {
            let outcome = match direction {
                Direction::In => {
                    if ask.host_path == "." && !has_concrete_leaf(&ask.guest_path) {
                        return Err(Refusal::invalid(
                            "guest_path has to name a destination folder when host_path is '.'.",
                        ));
                    }
                    let source_dir = open_source_dir(self.machines, folder, &ask.host_path)?;
                    let connector = (self.connect)(machine, self.cancel.clone());
                    let Some(limits) = limits_left() else { return time_was_up() };
                    run_cp_dir_put_mcp(
                        connector.as_ref(),
                        source_dir,
                        &ask.guest_path,
                        allow_hidden,
                        limits,
                        &options,
                    )
                }
                Direction::Out => {
                    let target = open_target_dir(self.machines, folder, &ask.host_path)?;
                    let connector = (self.connect)(machine, self.cancel.clone());
                    let Some(limits) = limits_left() else { return time_was_up() };
                    run_cp_dir_get_mcp(
                        connector.as_ref(),
                        &ask.guest_path,
                        target.dir,
                        &target.name,
                        allow_hidden,
                        limits,
                        &options,
                    )
                }
            };
            return match outcome {
                DirCopyOutcome::Ended(result) => copy_answer(&result),
                DirCopyOutcome::TooLarge(message) => Err(Refusal::new(Code::SizeLimitExceeded, message)),
                DirCopyOutcome::PermissionDenied(message) | DirCopyOutcome::PolicyRefused { message, .. } => {
                    Err(Refusal::denied(message))
                }
                DirCopyOutcome::GuestFailure { kind, mcp_message, .. } => match kind {
                    guesthouse_guest_exec::CpFailureKind::ByteLimit
                    | guesthouse_guest_exec::CpFailureKind::EntryLimit => {
                        Err(Refusal::new(Code::SizeLimitExceeded, mcp_message))
                    }
                    guesthouse_guest_exec::CpFailureKind::PolicyDenied => Err(Refusal::denied(mcp_message)),
                },
                DirCopyOutcome::Invalid(message) => Err(Refusal::invalid(message)),
            };
        }
        let copied = match direction {
            Direction::In => {
                let source = open_source(self.machines, folder, &ask.host_path)?;
                let connector = (self.connect)(machine, self.cancel.clone());
                let Some(limits) = limits_left() else { return time_was_up() };
                run_cp_put_opened(connector.as_ref(), source, &ask.guest_path, limits, &options)
            }
            Direction::Out => {
                let target = open_target(self.machines, folder, &ask.host_path)?;
                let connector = (self.connect)(machine, self.cancel.clone());
                let Some(limits) = limits_left() else { return time_was_up() };
                run_cp_get_anchored(
                    connector.as_ref(),
                    &ask.guest_path,
                    target.dir,
                    &target.name,
                    limits,
                    &options,
                )
            }
        };
        match copied {
            LimitedCopy::Ended(result) => copy_answer(&result),
            LimitedCopy::TooLarge(message) => Err(Refusal::new(Code::SizeLimitExceeded, message)),
        }
    }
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
    let folder = machine.mcp_folders.iter().find(|folder| folder.name == name).ok_or_else(|| {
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

fn copy_answer(result: &CpResult) -> Answer {
    answer_of(result, &["message", "skipped"])
}

fn time_was_up() -> Answer {
    copy_answer(&CpResult {
        error: Some(ExecError::Timeout),
        message: Some("The time was up.".into()),
        ..CpResult::default()
    })
}
