//! `cp`: copies one file or (with `-r`/`-R`/`--recursive`) a directory tree to or from a running
//! guest (`MACHINE:PATH` on one side, a local path on the other), printing a sanitized
//! summary/error or a single JSON `CpResult` object.

use super::Problem;
use super::args::mistake;
use super::exec::{
    DIAGNOSTIC_WRITE_TIMEOUT, SignalRelay, WAIT, connector_for, dup_bounded_writer, read_wait, way_to,
};
use super::pick::find;
use crate::context::Context;
use crate::failure::Failure;
use crate::guest_exec::{CpOptions, GuestConnector, run_cp_get, run_cp_get_dir, run_cp_put, run_cp_put_dir};
use guesthouse_guest_exec::paths::{CpEndpoint, parse_cp_args};
use guesthouse_guest_exec::{CpResult, ExecError};
use std::io::{self, Write};
use std::time::Duration;

const JSON: &str = "--json";
const RECURSIVE_SHORT: &str = "-r";
const RECURSIVE_SHORT_UPPER: &str = "-R";
const RECURSIVE_LONG: &str = "--recursive";
const SEPARATOR: &str = "--";

#[derive(Debug, PartialEq, Eq)]
pub(super) enum CpDirection {
    Get { vm: String, remote_src: String, local_dst: String },
    Put { vm: String, local_src: String, remote_dst: String },
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct CpRequest {
    pub direction: CpDirection,
    pub recursive: bool,
    pub json: bool,
    /// How long to wait for the machine's agent.
    pub wait: Option<Duration>,
}

impl CpRequest {
    pub(super) fn machine(&self) -> &str {
        match &self.direction {
            CpDirection::Get { vm, .. } | CpDirection::Put { vm, .. } => vm,
        }
    }
}

pub(super) enum CpMode<'a> {
    Text { diagnostics: &'a mut dyn Write },
    Json { out: &'a mut dyn Write },
}

/// Returns `true` when `arguments` invokes the `cp` subcommand.
pub fn is_cp(arguments: &[String]) -> bool {
    arguments.first().map(String::as_str) == Some("cp")
}

/// Returns `true` when `arguments` is a valid `cp` invocation requesting `--json` output.
pub fn wants_json(arguments: &[String]) -> bool {
    let Some((command, rest)) = arguments.split_first() else {
        return false;
    };
    command == "cp" && parse(rest).is_ok_and(|request| request.json)
}

/// Writes a sanitized diagnostic line to stderr using a bounded non-blocking budget so a full,
/// unread stderr pipe can never block CLI exit.
pub fn write_bounded_stderr(message: &str) {
    let safe = guesthouse_basics::text::shown(message, true);
    let mut line = String::with_capacity(safe.len() + 1);
    line.push_str(&safe);
    if !line.ends_with('\n') {
        line.push('\n');
    }
    if let Ok(mut diagnostics) = dup_bounded_writer(io::stderr(), DIAGNOSTIC_WRITE_TIMEOUT) {
        let _ = diagnostics.write_all(line.as_bytes());
    }
}

/// Reports a process-context error (such as an invalid `GUESTHOUSE_SLOT`) for `cp`, emitting
/// JSON to `out` in `--json` mode or a bounded sanitized diagnostic on stderr in text mode, and
/// returning exit code `125` consistently in both modes.
pub fn report_context_error(arguments: &[String], message: String, out: &mut dyn Write) -> u8 {
    let result =
        CpResult { error: Some(ExecError::StartFailed), message: Some(message), ..CpResult::default() };
    if wants_json(arguments) {
        if let Ok(json) = serde_json::to_string(&result) {
            let _ = writeln!(out, "{json}");
            let _ = out.flush();
        }
        return cp_exit_code(&result);
    }
    if let Ok(mut diagnostics) = dup_bounded_writer(io::stderr(), DIAGNOSTIC_WRITE_TIMEOUT) {
        return finish_text(&result, &mut diagnostics);
    }
    cp_exit_code(&result)
}

/// Parses `guesthouse-vm cp [-r|-R|--recursive] <src> <dst> [--wait [DUR]] [--json]`.
pub(super) fn parse(rest: &[String]) -> std::result::Result<CpRequest, Problem> {
    let mut recursive = false;
    let mut json = false;
    let mut words: Vec<&str> = Vec::new();
    let mut wait: Option<Duration> = None;
    let mut after_sep = false;

    let mut args = rest.iter().peekable();
    while let Some(arg) = args.next() {
        let word = arg.as_str();
        if !after_sep {
            if word == SEPARATOR {
                after_sep = true;
                continue;
            }
            if matches!(word, RECURSIVE_SHORT | RECURSIVE_SHORT_UPPER | RECURSIVE_LONG) {
                recursive = true;
                continue;
            }
            if word == JSON {
                json = true;
                continue;
            }
            if word == WAIT {
                if wait.is_some() {
                    return Err(mistake("Give --wait only once."));
                }
                let (given, taken) = read_wait(args.peek().copied(), words.len() == 2).map_err(mistake)?;
                wait = Some(given);
                if taken == 2 {
                    args.next();
                }
                continue;
            }
            if word.starts_with('-') {
                let option = word.split_once('=').map_or(word, |(name, _)| name);
                let message = match option {
                    JSON if word.contains('=') => "--json takes no value.".to_owned(),
                    RECURSIVE_SHORT | RECURSIVE_SHORT_UPPER | RECURSIVE_LONG if word.contains('=') => {
                        format!("{option} takes no value.")
                    }
                    WAIT => "cp takes --wait or --wait DURATION, not --wait=...".to_owned(),
                    _ => format!("cp has no option {option}."),
                };
                return Err(mistake(message));
            }
        }
        words.push(word);
    }

    let [src, dst] = words.as_slice() else {
        return Err(mistake(if words.len() < 2 {
            "cp needs a source and a destination."
        } else {
            "cp takes only a source and a destination."
        }));
    };

    let direction = match parse_cp_args(src, dst).map_err(mistake)? {
        (CpEndpoint::Remote { vm, path }, CpEndpoint::Local(local)) => {
            CpDirection::Get { vm, remote_src: path, local_dst: local }
        }
        (CpEndpoint::Local(local), CpEndpoint::Remote { vm, path }) => {
            CpDirection::Put { vm, local_src: local, remote_dst: path }
        }
        (CpEndpoint::Local(_), CpEndpoint::Local(_))
        | (CpEndpoint::Remote { .. }, CpEndpoint::Remote { .. }) => {
            unreachable!("parse_cp_args guarantees exactly one remote side")
        }
    };

    Ok(CpRequest { direction, recursive, json, wait })
}

pub(super) fn run(
    context: &Context,
    request: &CpRequest,
    out: &mut dyn Write,
) -> std::result::Result<u8, Problem> {
    let machine = match find(context, request.machine()) {
        Ok(machine) => machine,
        Err(error) => return report_early_failure(error.to_string(), request.json, out),
    };
    let options = CpOptions { wait: request.wait, ..CpOptions::default() };
    let _signals = SignalRelay::start(options.cancel.clone());
    let find = |machine| connector_for(context.clone(), machine, options.cancel.clone());
    let connector = way_to(context, machine, options.wait, find);
    if request.json {
        return execute(connector.as_ref(), request, CpMode::Json { out }, &options);
    }
    let mut diagnostics = match dup_bounded_writer(io::stderr(), DIAGNOSTIC_WRITE_TIMEOUT) {
        Ok(writer) => writer,
        Err(error) => return report_early_failure(error.to_string(), false, out),
    };
    execute(connector.as_ref(), request, CpMode::Text { diagnostics: &mut diagnostics }, &options)
}

pub(super) fn execute(
    connector: &dyn GuestConnector,
    request: &CpRequest,
    mode: CpMode<'_>,
    options: &CpOptions,
) -> std::result::Result<u8, Problem> {
    let result = match (&request.direction, request.recursive) {
        (CpDirection::Get { remote_src, local_dst, .. }, false) => {
            run_cp_get(connector, remote_src, local_dst, options)
        }
        (CpDirection::Put { local_src, remote_dst, .. }, false) => {
            run_cp_put(connector, local_src, remote_dst, options)
        }
        (CpDirection::Get { remote_src, local_dst, .. }, true) => {
            run_cp_get_dir(connector, remote_src, local_dst, options)
        }
        (CpDirection::Put { local_src, remote_dst, .. }, true) => {
            run_cp_put_dir(connector, local_src, remote_dst, options)
        }
    };
    match mode {
        CpMode::Text { diagnostics } => Ok(finish_text(&result, diagnostics)),
        CpMode::Json { out } => finish_json(&result, out),
    }
}

pub(super) fn cp_exit_code(result: &CpResult) -> u8 {
    result.error.map_or(0, ExecError::cli_exit_code)
}

fn report_early_failure(
    message: String,
    json: bool,
    out: &mut dyn Write,
) -> std::result::Result<u8, Problem> {
    let result = CpResult {
        error: Some(ExecError::StartFailed),
        message: Some(message),
        files: 0,
        bytes: 0,
        skipped: Vec::new(),
    };
    if json {
        return finish_json(&result, out);
    }
    if let Ok(mut diagnostics) = dup_bounded_writer(io::stderr(), DIAGNOSTIC_WRITE_TIMEOUT) {
        return Ok(finish_text(&result, &mut diagnostics));
    }
    Ok(cp_exit_code(&result))
}

fn finish_text(result: &CpResult, diagnostics: &mut dyn Write) -> u8 {
    use std::fmt::Write as _;

    let code = cp_exit_code(result);
    let message = result.message.as_deref().filter(|text| !text.is_empty());
    let mut lines = String::new();
    if let Some(error) = result.error {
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
        let noun = if result.files == 1 { "file" } else { "files" };
        let _ = writeln!(lines, "Copied {} {noun} ({} bytes).", result.files, result.bytes);
        if let Some(message) = message {
            let safe = guesthouse_basics::text::shown(message, true);
            let _ = writeln!(lines, "guesthouse-vm: {safe}");
        }
    }
    for skipped in &result.skipped {
        let safe = guesthouse_basics::text::shown(skipped, true);
        let _ = writeln!(lines, "guesthouse-vm: skipped: {safe}");
    }
    if !lines.is_empty() {
        let _ = diagnostics.write_all(lines.as_bytes());
    }
    code
}

fn finish_json(result: &CpResult, out: &mut dyn Write) -> std::result::Result<u8, Problem> {
    let code = cp_exit_code(result);
    let json = serde_json::to_string(result)
        .map_err(|error| Failure(format!("Could not format result as JSON: {error}")))?;
    writeln!(out, "{json}")?;
    out.flush()?;
    Ok(code)
}
