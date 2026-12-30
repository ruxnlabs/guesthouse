//! `exec`: runs one command in a running guest without a shell, streaming raw bytes or returning a
//! single JSON result object, and passing the guest's exit code back to the caller.

use super::Problem;
use super::args::mistake;
use super::awaited::AwaitedConnector;
use super::pick::find;
use crate::context::Context;
use crate::failure::Failure;
use crate::guest_exec::connect::WAIT_FOR;
use crate::guest_exec::{
    AgentOrFallback, AgentSockConnector, ConnectError, ExecOptions, GuestConnector, GuestStream, LiveWriter,
    Output, SshExecConnector, StdinSource, TcpExecConnector, agent_sock, lens_line, mark_guest_events,
    not_running_message, run_exec_with_stdin,
};
use crate::machine::{Kind, Machine};
use crate::tasks::{State, status};
use guesthouse_guest_exec::result::{CLI_OTHER_EXIT_CODE, DEFAULT_JSON_STREAM_LIMIT};
use guesthouse_guest_exec::{ExecError, ExecOpen, ExecResult, LensMode, LensOpen, map_cli_exit_code};
use guesthouse_lens_capture::{MAX_PDB_PATHS, validate_pdb_path};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::fs::{OFlags, fcntl_getfl, fcntl_setfl};
use rustix::io::{Errno, fcntl_dupfd_cloexec};
use std::fs::File;
use std::io::{self, ErrorKind, Write};
use std::os::fd::{AsFd, OwnedFd};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

const TIMEOUT: &str = "--timeout";
const CWD: &str = "--cwd";
const ENV: &str = "--env";
const ADMIN: &str = "--admin";
const DESKTOP: &str = "--desktop";
const STDIN: &str = "--stdin";
const LENS: &str = "--lens";
const LENS_PDB_PATH: &str = "--lens-pdb-path";
pub(super) const WAIT: &str = "--wait";
const JSON: &str = "--json";
const SEPARATOR: &str = "--";
const SIGNAL_POLL: Duration = Duration::from_millis(10);
pub(super) const DIAGNOSTIC_WRITE_TIMEOUT: Duration = Duration::from_millis(200);
const DIAGNOSTIC_RETRY_PAUSE: Duration = Duration::from_millis(5);
const MAX_POLL_SLICE: Duration = Duration::from_secs(60);

/// One `--env` argument: either an explicit `KEY=VALUE` pair, or a `KEY` whose value is read from
/// `guesthouse-vm`'s own environment so secrets stay out of the process list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum EnvArg<'a> {
    Set { key: &'a str, value: &'a str },
    FromHost(&'a str),
}

#[derive(PartialEq, Eq)]
pub(super) struct ExecRequest<'a> {
    pub machine: &'a str,
    pub command: &'a str,
    pub args: Vec<&'a str>,
    pub cwd: Option<&'a str>,
    pub env: Vec<EnvArg<'a>>,
    pub admin: bool,
    pub desktop: bool,
    pub stdin: bool,
    pub lens: Option<LensMode>,
    pub lens_pdb_paths: Vec<String>,
    pub json: bool,
    pub timeout_ms: Option<u64>,
    /// How long to wait for the machine's agent.
    pub wait: Option<Duration>,
}

impl std::fmt::Debug for ExecRequest<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ExecRequest")
            .field("machine", &self.machine)
            .field("command", &self.command)
            .field("args", &self.args)
            .field("cwd", &self.cwd)
            .field("env", &format_args!("<{} entries>", self.env.len()))
            .field("admin", &self.admin)
            .field("desktop", &self.desktop)
            .field("stdin", &self.stdin)
            .field("lens", &self.lens)
            .field("lens_pdb_paths", &format_args!("<{} redacted>", self.lens_pdb_paths.len()))
            .field("json", &self.json)
            .field("timeout_ms", &self.timeout_ms)
            .field("wait", &self.wait)
            .finish()
    }
}

impl ExecRequest<'_> {
    pub(super) fn to_open(&self) -> std::result::Result<ExecOpen, String> {
        self.to_open_with(|key| std::env::var(key))
    }

    pub(super) fn to_open_with(
        &self,
        mut lookup: impl FnMut(&str) -> std::result::Result<String, std::env::VarError>,
    ) -> std::result::Result<ExecOpen, String> {
        let mut env = Vec::with_capacity(self.env.len());
        for item in &self.env {
            match *item {
                EnvArg::Set { key, value } => env.push((key.to_owned(), value.to_owned())),
                EnvArg::FromHost(key) => {
                    let value = lookup(key).map_err(|error| match error {
                        std::env::VarError::NotPresent => {
                            format!("--env {key}: not set in the environment.")
                        }
                        std::env::VarError::NotUnicode(_) => {
                            format!("--env {key}: value is not valid UTF-8.")
                        }
                    })?;
                    env.push((key.to_owned(), value));
                }
            }
        }
        let lens = match self.lens {
            None | Some(LensMode::Off) => None,
            Some(mode) => {
                Some(LensOpen { mode, pdb_paths: self.lens_pdb_paths.clone(), ..LensOpen::default() })
            }
        };
        Ok(ExecOpen {
            command: self.command.to_owned(),
            args: self.args.iter().map(|arg| (*arg).to_owned()).collect(),
            cwd: self.cwd.map(str::to_owned),
            env,
            admin: self.admin,
            // The user's own command has the rights that the guest's user has.
            unprivileged: false,
            desktop: self.desktop,
            stdin: self.stdin,
            timeout_ms: self.timeout_ms,
            lens,
        })
    }
}

pub(super) enum ExecMode<'a> {
    Live { stdout: LiveWriter, stderr: LiveWriter, diagnostics: &'a mut dyn Write },
    Json { out: &'a mut dyn Write, limit: usize },
}

/// Returns `true` when `arguments` is a valid `exec` invocation requesting `--json` output.
pub fn wants_json(arguments: &[String]) -> bool {
    let Some((command, rest)) = arguments.split_first() else {
        return false;
    };
    command == "exec" && parse(rest).is_ok_and(|request| request.json)
}

/// Dedicated parser for `guesthouse-vm exec`: preserves `--` separation, repeatable `--env`, and
/// verbatim command arguments without touching a shell.
pub(super) fn parse(rest: &[String]) -> std::result::Result<ExecRequest<'_>, Problem> {
    let mut machine: Option<&str> = None;
    let mut extra_before_sep = false;
    let mut timeout_ms: Option<u64> = None;
    let mut cwd: Option<&str> = None;
    let mut env: Vec<EnvArg<'_>> = Vec::new();
    let mut admin = false;
    let mut desktop = false;
    let mut stdin = false;
    let mut lens: Option<LensMode> = None;
    let mut lens_pdb_paths: Vec<String> = Vec::new();
    let mut wait: Option<Duration> = None;
    let mut json = false;
    let mut command_words: Option<&[String]> = None;

    let mut index = 0;
    while index < rest.len() {
        let word = rest[index].as_str();
        match word {
            SEPARATOR => {
                command_words = Some(&rest[index + 1..]);
                break;
            }
            ADMIN => {
                admin = true;
                index += 1;
            }
            DESKTOP => {
                desktop = true;
                index += 1;
            }
            STDIN => {
                stdin = true;
                index += 1;
            }
            LENS => {
                if lens.is_some() {
                    return Err(mistake("Give --lens only once."));
                }
                let (mode, words) = read_lens(rest.get(index + 1), machine.is_some()).map_err(mistake)?;
                lens = Some(mode);
                index += words;
            }
            LENS_PDB_PATH => {
                if lens_pdb_paths.len() >= MAX_PDB_PATHS {
                    return Err(mistake(format!("Give --lens-pdb-path at most {MAX_PDB_PATHS} times.")));
                }
                let raw = take_value(rest, &mut index, LENS_PDB_PATH, "a Windows PDB path")?;
                let validated =
                    validate_pdb_path(raw).map_err(|error| mistake(format!("--lens-pdb-path: {error}.")))?;
                lens_pdb_paths.push(validated);
            }
            WAIT => {
                if wait.is_some() {
                    return Err(mistake("Give --wait only once."));
                }
                let (given, words) = read_wait(rest.get(index + 1), machine.is_some()).map_err(mistake)?;
                wait = Some(given);
                index += words;
            }
            JSON => {
                json = true;
                index += 1;
            }
            TIMEOUT => {
                if timeout_ms.is_some() {
                    return Err(mistake("Give --timeout only once."));
                }
                let raw = take_value(rest, &mut index, TIMEOUT, "a duration")?;
                timeout_ms = Some(parse_duration_ms(raw).map_err(mistake)?);
            }
            CWD => {
                if cwd.is_some() {
                    return Err(mistake("Give --cwd only once."));
                }
                let raw = take_value(rest, &mut index, CWD, "a directory")?;
                if raw.is_empty() {
                    return Err(mistake("--cwd cannot be empty."));
                }
                cwd = Some(raw);
            }
            ENV => {
                let raw = take_value(rest, &mut index, ENV, "KEY or KEY=VALUE")?;
                // Never echo the value in parse errors: `--env` may carry secrets.
                match raw.split_once('=') {
                    Some((key, value)) => {
                        if key.is_empty() {
                            return Err(mistake("--env key cannot be empty."));
                        }
                        if key.contains('\0') || value.contains('\0') {
                            return Err(mistake("--env cannot contain a NUL byte."));
                        }
                        env.push(EnvArg::Set { key, value });
                    }
                    None => {
                        if raw.is_empty() {
                            return Err(mistake("--env key cannot be empty."));
                        }
                        if raw.contains('\0') {
                            return Err(mistake("--env cannot contain a NUL byte."));
                        }
                        env.push(EnvArg::FromHost(raw));
                    }
                }
            }
            other if other.starts_with('-') => {
                // Strip everything from the first `=` onward so values such as
                // `--env=TOKEN=supersecret` are never echoed in error text.
                let option = other.split_once('=').map_or(other, |(name, _)| name);
                let message = match option {
                    ENV => "exec takes --env KEY or --env KEY=VALUE, not --env=...".to_owned(),
                    TIMEOUT => "exec takes --timeout DURATION, not --timeout=...".to_owned(),
                    CWD => "exec takes --cwd DIR, not --cwd=...".to_owned(),
                    WAIT => "exec takes --wait or --wait DURATION, not --wait=...".to_owned(),
                    LENS => "exec takes --lens or --lens auto|on|off, not --lens=...".to_owned(),
                    LENS_PDB_PATH => "exec takes --lens-pdb-path PATH, not --lens-pdb-path=...".to_owned(),
                    ADMIN | DESKTOP | STDIN | JSON if other.contains('=') => {
                        format!("{option} takes no value.")
                    }
                    _ => format!("exec has no option {option}."),
                };
                return Err(mistake(message));
            }
            word => {
                if machine.is_some() {
                    extra_before_sep = true;
                } else {
                    machine = Some(word);
                }
                index += 1;
            }
        }
    }

    let Some(command_words) = command_words else {
        return Err(mistake("exec needs -- before the command to run."));
    };
    if extra_before_sep {
        return Err(mistake("exec takes only one machine before --."));
    }
    let Some(machine) = machine else {
        return Err(mistake("exec needs a machine."));
    };
    let Some((command, args)) = command_words.split_first() else {
        return Err(mistake("exec needs a command after --."));
    };
    if command.is_empty() {
        return Err(mistake("exec needs a non-empty command after --."));
    }
    if admin && desktop {
        return Err(mistake(
            "Give --desktop or --admin, not both. The desktop session is its user's, and has no administrator rights.",
        ));
    }
    if !lens_pdb_paths.is_empty() {
        if lens == Some(LensMode::Off) {
            return Err(mistake("--lens-pdb-path cannot be combined with --lens off."));
        }
        lens.get_or_insert(LensMode::Auto);
    }

    Ok(ExecRequest {
        machine,
        command: command.as_str(),
        args: args.iter().map(String::as_str).collect(),
        cwd,
        env,
        admin,
        desktop,
        stdin,
        lens,
        lens_pdb_paths,
        json,
        timeout_ms,
        wait,
    })
}

/// Parses `--lens [auto|on|off]` without eating a following `<machine>` positional argument.
fn read_lens(next: Option<&String>, has_machine: bool) -> std::result::Result<(LensMode, usize), String> {
    match next.map(String::as_str) {
        Some("auto") => Ok((LensMode::Auto, 2)),
        Some("on") => Ok((LensMode::On, 2)),
        Some("off") => Ok((LensMode::Off, 2)),
        Some(other) if has_machine && !other.starts_with('-') => {
            Err("--lens takes auto, on, or off.".to_owned())
        }
        _ => Ok((LensMode::Auto, 1)),
    }
}

fn take_value<'a>(
    rest: &'a [String],
    index: &mut usize,
    option: &str,
    what: &str,
) -> std::result::Result<&'a str, Problem> {
    let Some(value) = rest.get(*index + 1).map(String::as_str) else {
        return Err(mistake(format!("{option} needs {what}.")));
    };
    // Reject any `--`-prefixed token (including `--` and `--env=...`) as a missing value without
    // echoing it so flag arguments carrying secrets can never leak in usage errors.
    if value.starts_with("--") {
        return Err(mistake(format!("{option} needs {what}.")));
    }
    *index += 2;
    Ok(value)
}

/// The time after `--wait`, which can be left out, and how many words that takes with it. A machine's name or a file
/// can come right after it too, so only what reads as a time is one, unless there is nothing else it could be.
pub(super) fn read_wait(
    next: Option<&String>,
    has_others: bool,
) -> std::result::Result<(Duration, usize), String> {
    let Some(next) = next.filter(|next| next.starts_with(|first: char| first.is_ascii_digit())) else {
        return Ok((WAIT_FOR, 1));
    };
    match parse_duration(next, "wait") {
        Ok(wait) => Ok((Duration::from_millis(wait), 2)),
        Err(error) if has_others => Err(error),
        Err(_) => Ok((WAIT_FOR, 1)),
    }
}

/// Parses human durations (`500ms`, `30s`, `10m`, `1h`, compound `1m30s`, or plain positive
/// integer seconds) into milliseconds. Rejects zero and invalid units.
pub(super) fn parse_duration_ms(raw: &str) -> std::result::Result<u64, String> {
    parse_duration(raw, "timeout")
}

fn parse_duration(raw: &str, what: &str) -> std::result::Result<u64, String> {
    if raw.is_empty() {
        return Err(format!("{what} cannot be empty."));
    }
    // Never echo tokens containing `=` (for example a mispositioned `KEY=SECRET` or `-e=SECRET`).
    let invalid = || {
        if raw.contains('=') {
            format!("invalid {what} (use e.g. 500ms, 30s, 10m, 1h, 1m30s).")
        } else {
            format!("{raw} is not a valid {what} (use e.g. 500ms, 30s, 10m, 1h, 1m30s).")
        }
    };
    let too_large = || {
        if raw.contains('=') {
            format!("{what} is too large.")
        } else {
            format!("{raw} is too large for a {what}.")
        }
    };
    if raw.bytes().all(|byte| byte.is_ascii_digit()) {
        let secs: u64 = raw.parse().map_err(|_| too_large())?;
        if secs == 0 {
            return Err(format!("{what} must be greater than zero."));
        }
        return secs.checked_mul(1_000).ok_or_else(too_large);
    }
    let mut rest = raw;
    let mut total_ms: u64 = 0;
    while !rest.is_empty() {
        let digits_len = rest.bytes().take_while(u8::is_ascii_digit).count();
        if digits_len == 0 {
            return Err(invalid());
        }
        let (digits, after_digits) = rest.split_at(digits_len);
        let value: u64 = digits.parse().map_err(|_| too_large())?;
        let (unit_ms, consumed): (u64, usize) = if after_digits.starts_with("ms") {
            (1, 2)
        } else if after_digits.starts_with('s') {
            (1_000, 1)
        } else if after_digits.starts_with('m') {
            (60_000, 1)
        } else if after_digits.starts_with('h') {
            (3_600_000, 1)
        } else {
            return Err(invalid());
        };
        let part_ms = value.checked_mul(unit_ms).ok_or_else(too_large)?;
        total_ms = total_ms.checked_add(part_ms).ok_or_else(too_large)?;
        rest = &after_digits[consumed..];
    }
    if total_ms == 0 {
        return Err(format!("{what} must be greater than zero."));
    }
    Ok(total_ms)
}

pub(super) fn run(
    context: &Context,
    request: &ExecRequest<'_>,
    out: &mut dyn Write,
) -> std::result::Result<u8, Problem> {
    let options = ExecOptions { begun: Some(Instant::now()), wait: request.wait, ..ExecOptions::default() };
    let machine = match find(context, request.machine) {
        Ok(machine) => machine,
        Err(error) => return report_early_failure(error.to_string(), request.json, out),
    };
    let vm_name = if machine.name.is_empty() { machine.id.clone() } else { machine.name.clone() };
    let _signals = SignalRelay::start(options.cancel.clone());
    let find = |machine| connector_for(context.clone(), machine, options.cancel.clone());
    let connector = way_to(context, machine, options.wait, find);
    let stdin = if request.stdin {
        match dup_stdin_reader(io::stdin()) {
            Ok(fd) => StdinSource::Fd(fd),
            Err(error) => {
                return report_early_failure(
                    format!("Could not read standard input: {error}."),
                    request.json,
                    out,
                );
            }
        }
    } else {
        StdinSource::None
    };
    if request.json {
        return finish_open(
            connector.as_ref(),
            request.to_open(),
            stdin,
            ExecMode::Json { out, limit: DEFAULT_JSON_STREAM_LIMIT },
            &options,
            &vm_name,
        );
    }
    let stdout = match dup_live_writer(io::stdout()) {
        Ok(writer) => writer,
        Err(error) => return report_early_failure(error.to_string(), false, out),
    };
    let stderr = match dup_live_writer(io::stderr()) {
        Ok(writer) => writer,
        Err(error) => return report_early_failure(error.to_string(), false, out),
    };
    let mut diagnostics = match dup_bounded_writer(io::stderr(), DIAGNOSTIC_WRITE_TIMEOUT) {
        Ok(writer) => writer,
        Err(error) => return report_early_failure(error.to_string(), false, out),
    };
    finish_open(
        connector.as_ref(),
        request.to_open(),
        stdin,
        ExecMode::Live { stdout, stderr, diagnostics: &mut diagnostics },
        &options,
        &vm_name,
    )
}

/// The way that `find` gives now, or for whoever waits the one it gives before each try.
pub(super) fn way_to<'a>(
    context: &'a Context,
    machine: Machine,
    wait: Option<Duration>,
    find: impl Fn(Machine) -> Box<dyn GuestConnector> + 'a,
) -> Box<dyn GuestConnector + 'a> {
    match wait {
        Some(_) => Box::new(AwaitedConnector::new(context, machine, find)),
        None => find(machine),
    }
}

pub(super) fn connector_for(
    context: Context,
    machine: Machine,
    cancel: Arc<AtomicBool>,
) -> Box<dyn GuestConnector> {
    let fallback = fallback_connector(context.clone(), machine.clone(), cancel.clone());
    if agent_sock::leads_to_agent(&context, &machine) {
        let primary = AgentSockConnector::new(context, machine).with_cancel(cancel);
        return Box::new(AgentOrFallback::new(primary, fallback));
    }
    fallback
}

fn fallback_connector(
    context: Context,
    machine: Machine,
    cancel: Arc<AtomicBool>,
) -> Box<dyn GuestConnector> {
    match machine.kind {
        Kind::Windows => Box::new(TcpExecConnector::new(context, machine).with_cancel(cancel)),
        Kind::Linux => Box::new(SshExecConnector::new(context, machine).with_cancel(cancel)),
        Kind::Plain => Box::new(NoAgentConnector { context, machine, cancel }),
    }
}

const NO_AGENT: &str = "No guest agent is available for this machine.";
/// Of one that has the port for it, which says nothing about how far the guest is or what is installed there.
const NO_AGENT_YET: &str = "The guest's agent isn't there yet. It answers once the guest has started, if \
     Guesthouse's agent is installed there.";

/// For a guest that only has an agent if its user put one there, while that doesn't answer.
struct NoAgentConnector {
    context: Context,
    machine: Machine,
    cancel: Arc<AtomicBool>,
}

impl GuestConnector for NoAgentConnector {
    fn connect(&self) -> std::result::Result<Box<dyn GuestStream>, ConnectError> {
        if self.cancel.load(Ordering::Acquire) {
            return Err(ConnectError { error: ExecError::Cancelled, message: "Nothing was started.".into() });
        }
        let found = status(&self.context, &self.machine);
        if found.slot.filter(|_| found.state == State::Running).is_none() {
            return Err(ConnectError {
                error: ExecError::VmNotRunning,
                message: not_running_message(&self.machine.name, found.state),
            });
        }
        let message = if self.machine.own_linux_gpu() { NO_AGENT_YET } else { NO_AGENT };
        Err(ConnectError { error: ExecError::AgentUnreachable, message: message.into() })
    }

    fn connect_unprivileged(&self) -> std::result::Result<Box<dyn GuestStream>, ConnectError> {
        self.connect()
    }
}

#[cfg(test)]
pub(super) fn execute(
    connector: &dyn GuestConnector,
    request: &ExecRequest<'_>,
    mode: ExecMode<'_>,
    options: &ExecOptions,
) -> std::result::Result<u8, Problem> {
    execute_with_stdin(connector, request, StdinSource::None, mode, options)
}

#[cfg(test)]
pub(super) fn execute_with_stdin(
    connector: &dyn GuestConnector,
    request: &ExecRequest<'_>,
    stdin: StdinSource,
    mode: ExecMode<'_>,
    options: &ExecOptions,
) -> std::result::Result<u8, Problem> {
    finish_open(connector, request.to_open(), stdin, mode, options, request.machine)
}

#[cfg(test)]
pub(super) fn execute_with_env(
    connector: &dyn GuestConnector,
    request: &ExecRequest<'_>,
    mode: ExecMode<'_>,
    options: &ExecOptions,
    lookup: impl FnMut(&str) -> std::result::Result<String, std::env::VarError>,
) -> std::result::Result<u8, Problem> {
    finish_open(connector, request.to_open_with(lookup), StdinSource::None, mode, options, request.machine)
}

fn finish_open(
    connector: &dyn GuestConnector,
    open: std::result::Result<ExecOpen, String>,
    stdin: StdinSource,
    mode: ExecMode<'_>,
    options: &ExecOptions,
    vm_name: &str,
) -> std::result::Result<u8, Problem> {
    let open = match open {
        Ok(open) => open,
        Err(message) => {
            let result = ExecResult::failed(ExecError::StartFailed, message);
            return match mode {
                ExecMode::Live { diagnostics, .. } => Ok(finish_live(&result, diagnostics)),
                ExecMode::Json { out, .. } => finish_json(&result, out),
            };
        }
    };
    match mode {
        ExecMode::Live { stdout, stderr, diagnostics } => {
            let mut result =
                run_exec_with_stdin(connector, open, stdin, Output::Live { stdout, stderr }, options);
            mark_guest_events(&mut result, vm_name);
            Ok(finish_live(&result, diagnostics))
        }
        ExecMode::Json { out, limit } => {
            let mut result = run_exec_with_stdin(connector, open, stdin, Output::Kept { limit }, options);
            mark_guest_events(&mut result, vm_name);
            finish_json(&result, out)
        }
    }
}

fn report_early_failure(
    message: String,
    json: bool,
    out: &mut dyn Write,
) -> std::result::Result<u8, Problem> {
    let result = ExecResult::failed(ExecError::StartFailed, message);
    if json {
        return finish_json(&result, out);
    }
    if let Ok(mut diagnostics) = dup_bounded_writer(io::stderr(), DIAGNOSTIC_WRITE_TIMEOUT) {
        return Ok(finish_live(&result, &mut diagnostics));
    }
    Ok(map_cli_exit_code(&result).0)
}

pub(super) fn finish_live(result: &ExecResult, diagnostics: &mut dyn Write) -> u8 {
    use std::fmt::Write as _;

    let (code, hidden) = map_cli_exit_code(result);
    let message = result.message.as_deref().filter(|text| !text.is_empty());
    let mut lines = String::new();
    if let Some(error) = result.error() {
        match message {
            Some(message) => {
                let safe = guesthouse_basics::text::shown(message, true);
                let _ = writeln!(lines, "guesthouse-vm: {error}: {safe}");
            }
            None => {
                let _ = writeln!(lines, "guesthouse-vm: {error}");
            }
        }
    } else {
        if let Some(real_code) = hidden {
            let _ = writeln!(lines, "guesthouse-vm: guest exited with code {real_code}");
        } else if code == CLI_OTHER_EXIT_CODE {
            lines.push_str("guesthouse-vm: guest exited without an exit code\n");
        }
        if let Some(message) = message {
            let safe = guesthouse_basics::text::shown(message, true);
            let _ = writeln!(lines, "guesthouse-vm: {safe}");
        }
    }
    if let Some(lens) = lens_line(result) {
        let _ = writeln!(lines, "guesthouse-vm: Lens: {lens}");
    }
    if !lines.is_empty() {
        let _ = diagnostics.write_all(lines.as_bytes());
    }
    code
}

fn finish_json(result: &ExecResult, out: &mut dyn Write) -> std::result::Result<u8, Problem> {
    let (code, _) = map_cli_exit_code(result);
    let json = serde_json::to_string(result)
        .map_err(|error| Failure(format!("Could not format result as JSON: {error}")))?;
    writeln!(out, "{json}")?;
    out.flush()?;
    Ok(code)
}

/// Duplicates an OS stream descriptor into an independent `File` marked `CLOEXEC`, so `LiveOutput`'s
/// writer thread writes raw bytes directly and never holds `io::Stdout` locked at process exit.
fn dup_live_writer(stream: impl AsFd) -> io::Result<LiveWriter> {
    let owned = fcntl_dupfd_cloexec(&stream, 0).map_err(io::Error::from)?;
    Ok(Box::new(File::from(owned)))
}

/// Duplicates standard input into an independent `OwnedFd` marked `CLOEXEC` so the stdin pump can
/// poll it alongside a wakeup pipe, join cleanly on drop, and never hold `io::Stdin`'s global lock.
fn dup_stdin_reader(stream: impl AsFd) -> io::Result<OwnedFd> {
    fcntl_dupfd_cloexec(&stream, 0).map_err(io::Error::from)
}

pub(super) fn dup_bounded_writer(stream: impl AsFd, budget: Duration) -> io::Result<BoundedFdWriter> {
    let owned = fcntl_dupfd_cloexec(&stream, 0).map_err(io::Error::from)?;
    Ok(BoundedFdWriter::new(owned, budget))
}

/// Restores a file description's status flags (notably `O_NONBLOCK`) on drop so a bounded
/// diagnostic write never leaves a shared terminal or pipe non-blocking.
struct NonBlockingGuard<'a> {
    fd: &'a OwnedFd,
    previous: OFlags,
}

impl<'a> NonBlockingGuard<'a> {
    fn enter(fd: &'a OwnedFd) -> io::Result<Self> {
        let previous = fcntl_getfl(fd).map_err(io::Error::from)?;
        if !previous.contains(OFlags::NONBLOCK) {
            fcntl_setfl(fd, previous | OFlags::NONBLOCK).map_err(io::Error::from)?;
        }
        Ok(Self { fd, previous })
    }
}

impl Drop for NonBlockingGuard<'_> {
    fn drop(&mut self) {
        if !self.previous.contains(OFlags::NONBLOCK) {
            let _ = fcntl_setfl(self.fd, self.previous);
        }
    }
}

/// Writes final CLI diagnostics within a bounded time budget, dropping them rather than hanging if
/// stderr is backed by a full, unread pipe.
pub(super) struct BoundedFdWriter {
    fd: OwnedFd,
    budget: Duration,
    abandoned: bool,
}

impl BoundedFdWriter {
    pub(super) fn new(fd: OwnedFd, budget: Duration) -> Self {
        Self { fd, budget, abandoned: false }
    }
}

impl Write for BoundedFdWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if self.abandoned || self.budget.is_zero() {
            return Err(ErrorKind::TimedOut.into());
        }
        let _guard = NonBlockingGuard::enter(&self.fd)?;
        let started = Instant::now();
        let deadline = started + self.budget;
        let mut polled_ready = false;
        loop {
            match rustix::io::write(&self.fd, buf) {
                Ok(0) => {
                    self.abandoned = true;
                    return Ok(0);
                }
                Ok(written) => {
                    self.budget = self.budget.saturating_sub(started.elapsed());
                    return Ok(written);
                }
                Err(Errno::INTR) => {
                    if Instant::now() >= deadline {
                        self.abandoned = true;
                        self.budget = Duration::ZERO;
                        return Err(ErrorKind::TimedOut.into());
                    }
                }
                Err(Errno::AGAIN) => {
                    let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                        self.abandoned = true;
                        self.budget = Duration::ZERO;
                        return Err(ErrorKind::TimedOut.into());
                    };
                    if remaining.is_zero() {
                        self.abandoned = true;
                        self.budget = Duration::ZERO;
                        return Err(ErrorKind::TimedOut.into());
                    }
                    if polled_ready {
                        thread::sleep(remaining.min(DIAGNOSTIC_RETRY_PAUSE));
                        polled_ready = false;
                        continue;
                    }
                    let clamped = remaining.min(MAX_POLL_SLICE);
                    let ts = Timespec {
                        tv_sec: clamped.as_secs() as i64,
                        tv_nsec: i64::from(clamped.subsec_nanos()),
                    };
                    let mut fds = [PollFd::new(&self.fd, PollFlags::OUT)];
                    match poll(&mut fds, Some(&ts)) {
                        Ok(0) => {
                            self.abandoned = true;
                            self.budget = Duration::ZERO;
                            return Err(ErrorKind::TimedOut.into());
                        }
                        Ok(_) => {
                            let revents = fds[0].revents();
                            if revents.intersects(PollFlags::ERR | PollFlags::HUP | PollFlags::NVAL) {
                                self.abandoned = true;
                                return Err(ErrorKind::BrokenPipe.into());
                            }
                            polled_ready = true;
                        }
                        Err(Errno::INTR) => {}
                        Err(errno) => {
                            self.abandoned = true;
                            return Err(io::Error::from(errno));
                        }
                    }
                }
                Err(errno) => {
                    self.abandoned = true;
                    return Err(io::Error::from(errno));
                }
            }
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Relays `SIGINT`/`SIGTERM` flags from `guesthouse_relay::signal` into `ExecOptions::cancel`.
pub(super) struct SignalRelay {
    done: Arc<AtomicBool>,
    thread: Option<thread::JoinHandle<()>>,
}

impl SignalRelay {
    pub(super) fn start(cancel: Arc<AtomicBool>) -> Self {
        if guesthouse_relay::signal::asked_to_end() {
            cancel.store(true, Ordering::Release);
            return Self { done: Arc::new(AtomicBool::new(true)), thread: None };
        }
        let done = Arc::new(AtomicBool::new(false));
        let stop = done.clone();
        let thread = thread::Builder::new()
            .name("exec-signal".into())
            .spawn(move || {
                while !stop.load(Ordering::Acquire) {
                    if guesthouse_relay::signal::asked_to_end() {
                        cancel.store(true, Ordering::Release);
                        return;
                    }
                    thread::park_timeout(SIGNAL_POLL);
                }
            })
            .ok();
        Self { done, thread }
    }
}

impl Drop for SignalRelay {
    fn drop(&mut self) {
        self.done.store(true, Ordering::Release);
        if let Some(handle) = self.thread.take() {
            handle.thread().unpark();
            let _ = handle.join();
        }
    }
}
