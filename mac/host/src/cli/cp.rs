// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! `guesthouse-vm cp`: copies a file or folder to or from a running guest strictly over `agent-v2.sock`.

use crate::cli::exec::{DIAGNOSTIC_WRITE_TIMEOUT, SignalRelay, dup_bounded_writer};
use crate::cli::{Problem, find_machine};
use crate::guest_exec::{
    AgentSockConnector, CpOptions, run_cp_dir_get, run_cp_dir_put, run_cp_get, run_cp_put,
};
use guesthouse_basics::text::shown;
use guesthouse_guest_exec::paths::{CpEndpoint, parse_cp_args};
use guesthouse_guest_exec::{CpResult, ExecError};
use std::io::{self, Write};
use std::path::Path;

const JSON: &str = "--json";
const RECURSIVE: &str = "--recursive";
const SEPARATOR: &str = "--";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CpDirection {
    Get { vm: String, remote_src: String, local_dst: String },
    Put { vm: String, local_src: String, remote_dst: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CpRequest {
    pub direction: CpDirection,
    pub recursive: bool,
    pub json: bool,
}

impl CpRequest {
    pub(super) fn machine(&self) -> &str {
        match &self.direction {
            CpDirection::Get { vm, .. } | CpDirection::Put { vm, .. } => vm,
        }
    }
}

pub fn is_cp(arguments: &[String]) -> bool {
    arguments.first().map(String::as_str) == Some("cp")
}

pub fn wants_json(arguments: &[String]) -> bool {
    let Some((command, rest)) = arguments.split_first() else {
        return false;
    };
    command == "cp" && parse(rest).is_ok_and(|request| request.json)
}

pub fn write_bounded_stderr(message: &str) {
    let safe = shown(message, true);
    let mut line = String::with_capacity(safe.len() + 1);
    line.push_str(&safe);
    if !line.ends_with('\n') {
        line.push('\n');
    }
    if let Ok(mut diagnostics) = dup_bounded_writer(&io::stderr(), DIAGNOSTIC_WRITE_TIMEOUT) {
        let _ = diagnostics.write_all(line.as_bytes());
    }
}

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
    if let Ok(mut diagnostics) = dup_bounded_writer(&io::stderr(), DIAGNOSTIC_WRITE_TIMEOUT) {
        return finish_text(&result, &mut diagnostics);
    }
    cp_exit_code(&result)
}

/// Parses `guesthouse-vm cp [-r|-R|--recursive] <src> <dst> [--json]`.
pub(super) fn parse(rest: &[String]) -> Result<CpRequest, Problem> {
    let mut json = false;
    let mut recursive = false;
    let mut words: Vec<&str> = Vec::new();
    let mut after_sep = false;

    for arg in rest {
        let word = arg.as_str();
        if !after_sep {
            if word == SEPARATOR {
                after_sep = true;
                continue;
            }
            if word == JSON {
                json = true;
                continue;
            }
            if matches!(word, "-r" | "-R" | RECURSIVE) {
                recursive = true;
                continue;
            }
            if word.starts_with('-') {
                let option = word.split_once('=').map_or(word, |(name, _)| name);
                let message = match option {
                    JSON if word.contains('=') => "--json takes no value.".to_owned(),
                    RECURSIVE if word.contains('=') => "--recursive takes no value.".to_owned(),
                    "-r" | "-R" if word.contains('=') => format!("{option} takes no value."),
                    _ => format!("cp has no option {option}."),
                };
                return Err(Problem::Usage(message));
            }
        }
        words.push(word);
    }

    let [src, dst] = words.as_slice() else {
        return Err(Problem::Usage(
            if words.len() < 2 {
                "cp needs a source and a destination."
            } else {
                "cp takes only a source and a destination."
            }
            .into(),
        ));
    };

    let direction = match parse_cp_args(src, dst).map_err(|e| Problem::Usage(e.to_string()))? {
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

    Ok(CpRequest { direction, recursive, json })
}

pub(super) fn run(
    machines: &Path,
    request: &CpRequest,
    out: &mut dyn Write,
    err: &mut dyn Write,
    live_stderr: bool,
) -> Result<u8, Problem> {
    let machine = match find_machine(machines, request.machine()) {
        Ok(machine) => machine,
        Err(error) => return report_early_failure(error.to_string(), request.json, live_stderr, out, err),
    };
    let options = CpOptions::default();
    let _signals = SignalRelay::start(options.cancel.clone());
    let connector =
        AgentSockConnector::new(machines.to_path_buf(), machine).with_cancel(options.cancel.clone());
    let result = match (&request.direction, request.recursive) {
        (CpDirection::Get { remote_src, local_dst, .. }, false) => {
            run_cp_get(&connector, remote_src, local_dst, &options)
        }
        (CpDirection::Put { local_src, remote_dst, .. }, false) => {
            run_cp_put(&connector, local_src, remote_dst, &options)
        }
        (CpDirection::Get { remote_src, local_dst, .. }, true) => {
            run_cp_dir_get(&connector, remote_src, local_dst, &options)
        }
        (CpDirection::Put { local_src, remote_dst, .. }, true) => {
            run_cp_dir_put(&connector, local_src, remote_dst, &options)
        }
    };
    if request.json {
        return finish_json(&result, out);
    }
    if live_stderr {
        if let Ok(mut diagnostics) = dup_bounded_writer(&io::stderr(), DIAGNOSTIC_WRITE_TIMEOUT) {
            return Ok(finish_text(&result, &mut diagnostics));
        }
        return Ok(cp_exit_code(&result));
    }
    Ok(finish_text(&result, err))
}

pub(super) fn cp_exit_code(result: &CpResult) -> u8 {
    result.error.map_or(0, ExecError::cli_exit_code)
}

fn report_early_failure(
    message: String,
    json: bool,
    live_stderr: bool,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<u8, Problem> {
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
    if live_stderr {
        if let Ok(mut diagnostics) = dup_bounded_writer(&io::stderr(), DIAGNOSTIC_WRITE_TIMEOUT) {
            return Ok(finish_text(&result, &mut diagnostics));
        }
        return Ok(cp_exit_code(&result));
    }
    Ok(finish_text(&result, err))
}

fn finish_text(result: &CpResult, diagnostics: &mut dyn Write) -> u8 {
    use std::fmt::Write as _;

    let code = cp_exit_code(result);
    let message = result.message.as_deref().filter(|text| !text.is_empty());
    let mut lines = String::new();
    if let Some(error) = result.error {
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
        let noun = if result.files == 1 { "file" } else { "files" };
        let _ = writeln!(lines, "Copied {} {noun} ({} bytes).", result.files, result.bytes);
        if let Some(message) = message {
            let safe = shown(message, true);
            let _ = writeln!(lines, "guesthouse-vm: {safe}");
        }
    }
    for skipped in &result.skipped {
        let safe = shown(skipped, true);
        let _ = writeln!(lines, "guesthouse-vm: skipped: {safe}");
    }
    if !lines.is_empty() {
        let _ = diagnostics.write_all(lines.as_bytes());
    }
    code
}

fn finish_json(result: &CpResult, out: &mut dyn Write) -> Result<u8, Problem> {
    let code = cp_exit_code(result);
    let json = serde_json::to_string(result)
        .map_err(|error| Problem::Failed(format!("Could not format result as JSON: {error}")))?;
    writeln!(out, "{json}")?;
    out.flush()?;
    Ok(code)
}
