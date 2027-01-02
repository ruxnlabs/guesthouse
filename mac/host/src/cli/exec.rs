// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! `guesthouse-vm exec`: runs one command in a running guest strictly over `agent-v2.sock`.

use crate::cli::{Problem, find_machine};
use crate::guest_exec::{
    AgentSockConnector, ExecOptions, LiveWriter, Output, StdinSource, lens_line, run_exec_with_lens,
};
use crate::store;
use guesthouse_basics::text::shown;
use guesthouse_guest_exec::lens::LensDepth;
use guesthouse_guest_exec::result::{CLI_OTHER_EXIT_CODE, DEFAULT_JSON_STREAM_LIMIT};
use guesthouse_guest_exec::{ExecError, ExecOpen, ExecResult, LensMode, LensOpen, map_cli_exit_code};
use guesthouse_lens_capture::{MAX_PDB_PATHS, validate_pdb_path};
use std::fs::File;
use std::io::{self, ErrorKind, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::Path;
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
const LENS_DEPTH: &str = "--lens-depth";
const LENS_PDB_PATH: &str = "--lens-pdb-path";
const JSON: &str = "--json";
const SEPARATOR: &str = "--";
const SIGNAL_POLL: Duration = Duration::from_millis(10);
pub(super) const DIAGNOSTIC_WRITE_TIMEOUT: Duration = Duration::from_millis(200);
const DIAGNOSTIC_RETRY_PAUSE: Duration = Duration::from_millis(5);

/// Parsed `guesthouse-vm exec` arguments.
#[derive(Clone, PartialEq, Eq)]
pub struct ExecRequest {
    pub machine: String,
    pub command: String,
    pub args: Vec<String>,
    pub cwd: Option<String>,
    pub env: Vec<(String, String)>,
    pub admin: bool,
    pub desktop: bool,
    pub stdin: bool,
    pub lens: Option<LensMode>,
    pub lens_depth: Option<LensDepth>,
    pub lens_pdb_paths: Vec<String>,
    pub json: bool,
    pub timeout_ms: Option<u64>,
}

impl std::fmt::Debug for ExecRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let env: Vec<(&str, &str)> = self.env.iter().map(|(k, _)| (k.as_str(), "<redacted>")).collect();
        f.debug_struct("ExecRequest")
            .field("machine", &self.machine)
            .field("command", &self.command)
            .field("args", &self.args)
            .field("cwd", &self.cwd)
            .field("env", &env)
            .field("admin", &self.admin)
            .field("desktop", &self.desktop)
            .field("stdin", &self.stdin)
            .field("lens", &self.lens)
            .field("lens_depth", &self.lens_depth)
            .field("lens_pdb_paths", &format_args!("<{} redacted>", self.lens_pdb_paths.len()))
            .field("json", &self.json)
            .field("timeout_ms", &self.timeout_ms)
            .finish()
    }
}

impl ExecRequest {
    pub(crate) fn to_open(&self) -> ExecOpen {
        let lens = match self.lens {
            None | Some(LensMode::Off) => None,
            Some(mode) => Some(LensOpen {
                mode,
                pdb_paths: self.lens_pdb_paths.clone(),
                depth: self.lens_depth,
                ..LensOpen::default()
            }),
        };
        ExecOpen {
            command: self.command.clone(),
            args: self.args.clone(),
            cwd: self.cwd.clone(),
            env: self.env.clone(),
            admin: self.admin,
            unprivileged: false,
            desktop: self.desktop,
            stdin: false,
            timeout_ms: self.timeout_ms,
            lens,
        }
    }
}

/// Returns `true` when `arguments` targets the `exec` subcommand.
pub fn is_exec(arguments: &[String]) -> bool {
    arguments.first().map(String::as_str) == Some("exec")
}

/// Returns `true` when `arguments` is a valid `exec` invocation requesting `--json`.
pub fn wants_json(arguments: &[String]) -> bool {
    let Some((command, rest)) = arguments.split_first() else {
        return false;
    };
    command == "exec" && parse(rest).is_ok_and(|request| request.json)
}

/// Parses `exec` arguments, preserving `--` separation, repeatable `--env`, and verbatim args.
/// Never echoes `--env` values in parse errors.
pub(crate) fn parse(rest: &[String]) -> Result<ExecRequest, Problem> {
    let mut machine: Option<&str> = None;
    let mut extra_before_sep = false;
    let mut timeout_ms: Option<u64> = None;
    let mut cwd: Option<&str> = None;
    let mut env: Vec<(String, String)> = Vec::new();
    let mut admin = false;
    let mut desktop = false;
    let mut stdin = false;
    let mut lens: Option<LensMode> = None;
    let mut lens_depth: Option<LensDepth> = None;
    let mut lens_pdb_paths: Vec<String> = Vec::new();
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
                    return Err(Problem::Usage("Give --lens only once.".into()));
                }
                let (mode, words) =
                    read_lens(rest.get(index + 1), machine.is_some()).map_err(Problem::Usage)?;
                lens = Some(mode);
                index += words;
            }
            LENS_DEPTH => {
                if lens_depth.is_some() {
                    return Err(Problem::Usage("Give --lens-depth only once.".into()));
                }
                let raw = take_value(rest, &mut index, LENS_DEPTH, "light or deep")?;
                lens_depth = Some(match raw {
                    "light" => LensDepth::Light,
                    "deep" => LensDepth::Deep,
                    _ => return Err(Problem::Usage("--lens-depth takes light or deep.".into())),
                });
            }
            LENS_PDB_PATH => {
                if lens_pdb_paths.len() >= MAX_PDB_PATHS {
                    return Err(Problem::Usage(format!(
                        "Give --lens-pdb-path at most {MAX_PDB_PATHS} times."
                    )));
                }
                let raw = take_value(rest, &mut index, LENS_PDB_PATH, "a Windows PDB path")?;
                let validated = validate_pdb_path(raw)
                    .map_err(|error| Problem::Usage(format!("--lens-pdb-path: {error}.")))?;
                lens_pdb_paths.push(validated);
            }
            JSON => {
                json = true;
                index += 1;
            }
            TIMEOUT => {
                if timeout_ms.is_some() {
                    return Err(Problem::Usage("Give --timeout only once.".into()));
                }
                let raw = take_value(rest, &mut index, TIMEOUT, "a duration")?;
                timeout_ms = Some(parse_duration_ms(raw).map_err(Problem::Usage)?);
            }
            CWD => {
                if cwd.is_some() {
                    return Err(Problem::Usage("Give --cwd only once.".into()));
                }
                let raw = take_value(rest, &mut index, CWD, "a directory")?;
                if raw.is_empty() {
                    return Err(Problem::Usage("--cwd cannot be empty.".into()));
                }
                cwd = Some(raw);
            }
            ENV => {
                let raw = take_value(rest, &mut index, ENV, "KEY=VALUE")?;
                let Some((key, value)) = raw.split_once('=') else {
                    return Err(Problem::Usage("--env must be KEY=VALUE.".into()));
                };
                if key.is_empty() {
                    return Err(Problem::Usage("--env key cannot be empty.".into()));
                }
                env.push((key.to_owned(), value.to_owned()));
            }
            other if other.starts_with('-') => {
                let option = other.split_once('=').map_or(other, |(name, _)| name);
                let message = match option {
                    ENV => "exec takes --env KEY=VALUE, not --env=...".to_owned(),
                    TIMEOUT => "exec takes --timeout DURATION, not --timeout=...".to_owned(),
                    CWD => "exec takes --cwd DIR, not --cwd=...".to_owned(),
                    LENS => "exec takes --lens or --lens auto|on|off, not --lens=...".to_owned(),
                    LENS_DEPTH => "exec takes --lens-depth light|deep, not --lens-depth=...".to_owned(),
                    LENS_PDB_PATH => "exec takes --lens-pdb-path PATH, not --lens-pdb-path=...".to_owned(),
                    ADMIN | DESKTOP | STDIN | JSON if other.contains('=') => {
                        format!("{option} takes no value.")
                    }
                    _ => format!("exec has no option {option}."),
                };
                return Err(Problem::Usage(message));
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
        return Err(Problem::Usage("exec needs -- before the command to run.".into()));
    };
    if extra_before_sep {
        return Err(Problem::Usage("exec takes only one machine before --.".into()));
    }
    let Some(machine) = machine else {
        return Err(Problem::Usage("exec needs a machine.".into()));
    };
    let Some((command, args)) = command_words.split_first() else {
        return Err(Problem::Usage("exec needs a command after --.".into()));
    };
    if command.is_empty() {
        return Err(Problem::Usage("exec needs a non-empty command after --.".into()));
    }
    if admin && desktop {
        return Err(Problem::Usage("--admin and --desktop cannot be combined.".into()));
    }
    if !lens_pdb_paths.is_empty() {
        if lens == Some(LensMode::Off) {
            return Err(Problem::Usage("--lens-pdb-path cannot be combined with --lens off.".into()));
        }
        lens.get_or_insert(LensMode::Auto);
    }
    if lens_depth.is_some() {
        if lens == Some(LensMode::Off) {
            return Err(Problem::Usage("--lens-depth cannot be combined with --lens off.".into()));
        }
        lens.get_or_insert(LensMode::Auto);
    }

    Ok(ExecRequest {
        machine: machine.to_owned(),
        command: command.clone(),
        args: args.to_vec(),
        cwd: cwd.map(str::to_owned),
        env,
        admin,
        desktop,
        stdin,
        lens,
        lens_depth,
        lens_pdb_paths,
        json,
        timeout_ms,
    })
}

fn read_lens(next: Option<&String>, has_machine: bool) -> Result<(LensMode, usize), String> {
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
) -> Result<&'a str, Problem> {
    let Some(value) = rest.get(*index + 1).map(String::as_str) else {
        return Err(Problem::Usage(format!("{option} needs {what}.")));
    };
    if value.starts_with("--") {
        return Err(Problem::Usage(format!("{option} needs {what}.")));
    }
    *index += 2;
    Ok(value)
}

/// Parses durations (`500ms`, `30s`, `10m`, `1h`, `1m30s`, or plain positive integer seconds).
pub(super) fn parse_duration_ms(raw: &str) -> Result<u64, String> {
    if raw.is_empty() {
        return Err("timeout cannot be empty.".into());
    }
    let invalid = || {
        if raw.contains('=') {
            "invalid timeout (use e.g. 500ms, 30s, 10m, 1h, 1m30s).".to_owned()
        } else {
            format!("{raw} is not a valid timeout (use e.g. 500ms, 30s, 10m, 1h, 1m30s).")
        }
    };
    let too_large = || {
        if raw.contains('=') {
            "timeout is too large.".to_owned()
        } else {
            format!("{raw} is too large for a timeout.")
        }
    };
    if raw.bytes().all(|byte| byte.is_ascii_digit()) {
        let secs: u64 = raw.parse().map_err(|_| too_large())?;
        if secs == 0 {
            return Err("timeout must be greater than zero.".into());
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
        return Err("timeout must be greater than zero.".into());
    }
    Ok(total_ms)
}

pub(super) fn run(
    machines: &Path,
    request: &ExecRequest,
    out: &mut dyn Write,
    err: &mut dyn Write,
    live_stdio: bool,
) -> Result<u8, Problem> {
    let machine = match find_machine(machines, &request.machine) {
        Ok(machine) => machine,
        Err(error) => return report_early_failure(error.to_string(), request.json, live_stdio, out, err),
    };
    let vm_name = if machine.name.is_empty() { machine.id.clone() } else { machine.name.clone() };
    let stdin = if request.stdin {
        match dup_cloexec(&io::stdin()) {
            Ok(fd) => StdinSource::Reader(Box::new(File::from(fd))),
            Err(error) => {
                return report_early_failure(
                    format!("Could not duplicate stdin: {error}."),
                    request.json,
                    live_stdio,
                    out,
                    err,
                );
            }
        }
    } else {
        StdinSource::None
    };
    let options = ExecOptions::default();
    let _signals = SignalRelay::start(options.cancel.clone());
    let run_dir = store::run_folder(machines, &machine.id);
    let from = (&*run_dir, &*vm_name);
    let connector =
        AgentSockConnector::new(machines.to_path_buf(), machine).with_cancel(options.cancel.clone());
    if request.json {
        let result = run_exec_with_lens(
            &connector,
            request.to_open(),
            stdin,
            Output::Kept { limit: DEFAULT_JSON_STREAM_LIMIT },
            &options,
            from,
        );
        return finish_json(&result, out);
    }
    if live_stdio {
        let stdout = match dup_live_writer(&io::stdout()) {
            Ok(writer) => writer,
            Err(error) => return report_early_failure(error.to_string(), false, true, out, err),
        };
        let stderr = match dup_live_writer(&io::stderr()) {
            Ok(writer) => writer,
            Err(error) => return report_early_failure(error.to_string(), false, true, out, err),
        };
        let mut diagnostics = match dup_bounded_writer(&io::stderr(), DIAGNOSTIC_WRITE_TIMEOUT) {
            Ok(writer) => writer,
            Err(error) => return report_early_failure(error.to_string(), false, true, out, err),
        };
        let result = run_exec_with_lens(
            &connector,
            request.to_open(),
            stdin,
            Output::Live { stdout, stderr },
            &options,
            from,
        );
        return Ok(finish_live(&result, &mut diagnostics));
    }
    let result = run_exec_with_lens(
        &connector,
        request.to_open(),
        stdin,
        Output::Kept { limit: DEFAULT_JSON_STREAM_LIMIT },
        &options,
        from,
    );
    if !result.stdout.is_empty() {
        out.write_all(result.stdout.as_bytes())?;
        out.flush()?;
    }
    if !result.stderr.is_empty() {
        err.write_all(result.stderr.as_bytes())?;
        err.flush()?;
    }
    Ok(finish_live(&result, err))
}

fn report_early_failure(
    message: String,
    json: bool,
    live_stdio: bool,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<u8, Problem> {
    let result = ExecResult::failed(ExecError::StartFailed, message);
    if json {
        return finish_json(&result, out);
    }
    if live_stdio {
        if let Ok(mut diagnostics) = dup_bounded_writer(&io::stderr(), DIAGNOSTIC_WRITE_TIMEOUT) {
            return Ok(finish_live(&result, &mut diagnostics));
        }
        return Ok(map_cli_exit_code(&result).0);
    }
    Ok(finish_live(&result, err))
}

pub(super) fn finish_live(result: &ExecResult, diagnostics: &mut dyn Write) -> u8 {
    use std::fmt::Write as _;

    let (code, hidden) = map_cli_exit_code(result);
    let message = result.message.as_deref().filter(|text| !text.is_empty());
    let mut lines = String::new();
    if let Some(error) = result.error() {
        match message {
            Some(message) => {
                let safe = shown(message, true);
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
            let safe = shown(message, true);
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

pub(super) fn finish_json(result: &ExecResult, out: &mut dyn Write) -> Result<u8, Problem> {
    let (code, _) = map_cli_exit_code(result);
    let json = serde_json::to_string(result)
        .map_err(|error| Problem::Failed(format!("Could not format result as JSON: {error}")))?;
    writeln!(out, "{json}")?;
    out.flush()?;
    Ok(code)
}

fn dup_cloexec(stream: &impl AsRawFd) -> io::Result<OwnedFd> {
    // SAFETY: `F_DUPFD_CLOEXEC` duplicates an open fd with CLOEXEC set.
    let raw = unsafe { libc::fcntl(stream.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) };
    if raw < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `raw` is a newly acquired, unique open file descriptor.
    Ok(unsafe { OwnedFd::from_raw_fd(raw) })
}

fn dup_live_writer(stream: &impl AsRawFd) -> io::Result<LiveWriter> {
    Ok(Box::new(File::from(dup_cloexec(stream)?)))
}

pub(super) fn dup_bounded_writer(stream: &impl AsRawFd, budget: Duration) -> io::Result<BoundedFdWriter> {
    Ok(BoundedFdWriter::new(dup_cloexec(stream)?, budget))
}

struct NonBlockingGuard<'a> {
    fd: &'a OwnedFd,
    previous: libc::c_int,
}

impl<'a> NonBlockingGuard<'a> {
    fn enter(fd: &'a OwnedFd) -> io::Result<Self> {
        // SAFETY: `F_GETFL` reads descriptor status flags.
        let previous = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GETFL) };
        if previous < 0 {
            return Err(io::Error::last_os_error());
        }
        if (previous & libc::O_NONBLOCK) == 0 {
            // SAFETY: `F_SETFL` enables O_NONBLOCK on a valid open fd.
            if unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFL, previous | libc::O_NONBLOCK) } < 0 {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(Self { fd, previous })
    }
}

impl Drop for NonBlockingGuard<'_> {
    fn drop(&mut self) {
        if (self.previous & libc::O_NONBLOCK) == 0 {
            // SAFETY: restores original status flags on the still-live fd.
            unsafe {
                libc::fcntl(self.fd.as_raw_fd(), libc::F_SETFL, self.previous);
            }
        }
    }
}

/// Writes diagnostics within a bounded timeout so an unread stderr pipe never stalls exit.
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
            // SAFETY: `buf` is valid for `buf.len()` bytes and `self.fd` is open.
            let n = unsafe { libc::write(self.fd.as_raw_fd(), buf.as_ptr().cast(), buf.len()) };
            if n == 0 {
                self.abandoned = true;
                return Ok(0);
            }
            if n > 0 {
                self.budget = self.budget.saturating_sub(started.elapsed());
                return Ok(n as usize);
            }
            let err = io::Error::last_os_error();
            match err.kind() {
                ErrorKind::Interrupted => {
                    if Instant::now() >= deadline {
                        self.abandoned = true;
                        self.budget = Duration::ZERO;
                        return Err(ErrorKind::TimedOut.into());
                    }
                }
                ErrorKind::WouldBlock => {
                    let Some(remaining) =
                        deadline.checked_duration_since(Instant::now()).filter(|d| !d.is_zero())
                    else {
                        self.abandoned = true;
                        self.budget = Duration::ZERO;
                        return Err(ErrorKind::TimedOut.into());
                    };
                    if polled_ready {
                        thread::sleep(remaining.min(DIAGNOSTIC_RETRY_PAUSE));
                        polled_ready = false;
                        continue;
                    }
                    let timeout_ms =
                        i32::try_from(remaining.as_millis().min(i32::MAX as u128)).unwrap_or(i32::MAX);
                    let mut pfd = libc::pollfd { fd: self.fd.as_raw_fd(), events: libc::POLLOUT, revents: 0 };
                    // SAFETY: `pfd` points to one valid `pollfd` for the duration of `poll`.
                    let rc = unsafe { libc::poll(&raw mut pfd, 1, timeout_ms) };
                    if rc == 0 {
                        self.abandoned = true;
                        self.budget = Duration::ZERO;
                        return Err(ErrorKind::TimedOut.into());
                    }
                    if rc > 0 {
                        if (pfd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL)) != 0 {
                            self.abandoned = true;
                            return Err(ErrorKind::BrokenPipe.into());
                        }
                        polled_ready = true;
                    } else if io::Error::last_os_error().kind() != ErrorKind::Interrupted {
                        self.abandoned = true;
                        return Err(io::Error::last_os_error());
                    }
                }
                _ => {
                    self.abandoned = true;
                    return Err(err);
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

#[cfg(test)]
#[path = "exec_lens_tests.rs"]
mod lens_tests;
