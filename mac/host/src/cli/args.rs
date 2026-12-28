// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Command-line argument parser for `guesthouse-vm`.

use crate::cli::{Problem, cp, exec};
use crate::extra_disks::DiskController;
use crate::network::Protocol;

/// Parsed `guesthouse-vm` subcommand and options.
#[derive(Debug, PartialEq, Eq)]
pub enum Command {
    Help,
    List {
        json: bool,
    },
    Status {
        machine: String,
        json: bool,
    },
    McpScreen(String),
    McpAgent(String),
    McpFolder {
        machine: String,
        action: McpFolderAction,
        json: bool,
    },
    Start {
        machine: String,
        wait: bool,
        json: bool,
    },
    Stop {
        machine: String,
        json: bool,
    },
    Pause {
        machine: String,
        json: bool,
    },
    Continue {
        machine: String,
        json: bool,
    },
    Off {
        machine: String,
        json: bool,
    },
    Ssh {
        machine: String,
        user: Option<String>,
        port: Option<u16>,
        command: Vec<String>,
        force_tty: bool,
    },
    Exec(exec::ExecRequest),
    Cp(cp::CpRequest),
    Screen(String),
    App {
        machine: String,
        program: String,
        start_menu: bool,
        json: bool,
    },
    Log {
        machine: String,
        lines: usize,
    },
    ShowCommand(String),
    New {
        name: String,
        options: NewOptions,
        json: bool,
    },
    Remove {
        machine: String,
        yes: bool,
        json: bool,
    },
    Duplicate {
        machine: String,
        name: Option<String>,
        throwaway: bool,
        delete_when_stopped: bool,
        json: bool,
    },
    Export {
        machine: String,
        file: String,
        json: bool,
    },
    Import {
        file: String,
        name: Option<String>,
        json: bool,
    },
    Snapshots {
        machine: String,
        json: bool,
    },
    TakeSnapshot {
        machine: String,
        name: String,
        json: bool,
    },
    GoBack {
        machine: String,
        snapshot: Option<String>,
        yes: bool,
        json: bool,
    },
    DeleteSnapshot {
        machine: String,
        snapshot: String,
        yes: bool,
        json: bool,
    },
    Show {
        machine: String,
        json: bool,
    },
    Set {
        machine: String,
        key: String,
        value: String,
        json: bool,
    },
    Forward {
        machine: String,
        action: ForwardAction,
        json: bool,
    },
    Disk {
        machine: String,
        action: DiskAction,
        json: bool,
    },
    Idle {
        machine: String,
        minutes: Option<u64>,
        json: bool,
    },
    Recipes {
        json: bool,
    },
    RunRecipe {
        machine: String,
        json: bool,
    },
    Lean {
        machine: String,
        json: bool,
    },
    ScanAll {
        machine: String,
        json: bool,
    },
    Usb {
        action: UsbAction,
        json: bool,
    },
    Telemetry {
        json: bool,
    },
    CheckUpdate {
        nightly: bool,
        json: bool,
    },
}

#[derive(Debug, PartialEq, Eq)]
pub enum McpFolderAction {
    List,
    Add { name: String, path: String, mode: String },
    Remove { name: String },
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct NewOptions {
    pub kind: Option<String>,
    pub disk_path: Option<String>,
    pub iso: Option<String>,
    pub disk_gb: Option<u64>,
    pub disk_folder: Option<String>,
    pub cores: Option<u32>,
    pub memory_mb: Option<u64>,
    pub user: Option<String>,
    pub remote_desktop: Option<bool>,
    pub ssh: Option<bool>,
    pub lean: Option<bool>,
    pub set_up_for: Option<String>,
    pub skip_scanning: Option<bool>,
    pub yes: bool,
    pub code: Option<String>,
    pub vars: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum ForwardAction {
    List,
    Auto,
    Add { protocol: Protocol, host: u16, guest: u16 },
    Remove { protocol: Protocol, host: u16, guest: u16 },
}

#[derive(Debug, PartialEq, Eq)]
pub enum DiskAction {
    List,
    Controller { index: usize, controller: DiskController },
    Add { size_gb: u64, folder: Option<String>, label: Option<String> },
    Attach { path: String, read_only: bool, label: Option<String> },
    Grow { size_gb: u64 },
    Remove { index: usize, delete_file: bool },
}

#[derive(Debug, PartialEq, Eq)]
pub enum UsbAction {
    List { machine: Option<String> },
    Attach { machine: String, device_id: String },
    Detach { machine: String, device_id: String },
    RuleList { machine: String },
    RuleAdd { machine: String, vid_pid: String, serial: Option<String>, label: Option<String> },
    RuleRemove { machine: String, vid_pid: String, serial: Option<String> },
    Disks,
    AttachDisk { machine: String, disk: String, unmount: bool, read_only: bool },
}

fn usage_err(msg: impl Into<String>) -> Problem {
    Problem::Usage(msg.into())
}

fn need<'a>(args: &'a [String], i: usize, what: &str) -> Result<&'a str, Problem> {
    args.get(i).map(String::as_str).ok_or_else(|| usage_err(format!("Missing {what}.")))
}

fn parse_bool_word(word: &str) -> Result<bool, Problem> {
    match word.to_ascii_lowercase().as_str() {
        "on" | "true" | "yes" | "1" => Ok(true),
        "off" | "false" | "no" | "0" => Ok(false),
        _ => Err(usage_err(format!("Expected on or off, got `{word}`."))),
    }
}

fn parse_protocol(word: &str) -> Result<Protocol, Problem> {
    match word.to_ascii_lowercase().as_str() {
        "tcp" => Ok(Protocol::Tcp),
        "udp" => Ok(Protocol::Udp),
        _ => Err(usage_err(format!("Expected tcp or udp, got `{word}`."))),
    }
}

fn parse_u64(word: &str, what: &str) -> Result<u64, Problem> {
    word.parse().map_err(|_| usage_err(format!("Invalid {what}: `{word}`.")))
}

fn parse_u32(word: &str, what: &str) -> Result<u32, Problem> {
    word.parse().map_err(|_| usage_err(format!("Invalid {what}: `{word}`.")))
}

fn parse_u16(word: &str, what: &str) -> Result<u16, Problem> {
    word.parse().map_err(|_| usage_err(format!("Invalid {what}: `{word}`.")))
}

/// Extracts `--json` anywhere before `--`, rejecting `--json=...` and preventing valued options
/// from swallowing `--json` as their value.
fn take_json(
    rest: &[String],
    valued_flags: &[&str],
    switches: &[&str],
) -> Result<(bool, Vec<String>), Problem> {
    let mut json = false;
    let mut out = Vec::with_capacity(rest.len());
    let mut i = 0;
    while i < rest.len() {
        let arg = rest[i].as_str();
        if arg == "--" {
            out.extend(rest[i..].iter().cloned());
            break;
        }
        if arg == "--json" {
            json = true;
            i += 1;
            continue;
        }
        if arg.starts_with("--json=") {
            return Err(usage_err("--json takes no value."));
        }
        if valued_flags.contains(&arg) {
            let next = rest.get(i + 1).ok_or_else(|| usage_err(format!("Missing value for `{arg}`.")))?;
            let next_str = next.as_str();
            if next_str == "--json"
                || next_str.starts_with("--json=")
                || valued_flags.contains(&next_str)
                || switches.contains(&next_str)
            {
                return Err(usage_err(format!("Missing value for `{arg}`.")));
            }
            out.push(rest[i].clone());
            out.push(next.clone());
            i += 2;
            continue;
        }
        out.push(rest[i].clone());
        i += 1;
    }
    Ok((json, out))
}

fn reject_json(cmd: &str, rest: &[String]) -> Result<(), Problem> {
    if rest.iter().take_while(|a| a.as_str() != "--").any(|a| a == "--json" || a.starts_with("--json=")) {
        return Err(usage_err(format!("`{cmd}` does not accept `--json`.")));
    }
    Ok(())
}

fn reject_json_all(cmd: &str, rest: &[String]) -> Result<(), Problem> {
    if rest.iter().any(|a| a == "--json" || a.starts_with("--json=")) {
        return Err(usage_err(format!("`{cmd}` does not accept `--json`.")));
    }
    Ok(())
}

/// Parses CLI arguments (without program name `argv[0]`).
pub fn parse(args: &[String]) -> Result<Command, Problem> {
    let Some(cmd) = args.first().map(String::as_str) else {
        return Ok(Command::Help);
    };
    let rest = &args[1..];
    match cmd {
        "-h" | "--help" | "help" => {
            reject_json_all(cmd, rest)?;
            Ok(Command::Help)
        }
        "list" | "ls" => {
            let (json, tail) = take_json(rest, &[], &[])?;
            ensure_consumed(&tail, 0)?;
            Ok(Command::List { json })
        }
        "mcp-screen" => {
            reject_json(cmd, rest)?;
            one_arg(rest, "machine", Command::McpScreen)
        }
        "mcp-agent" => {
            reject_json(cmd, rest)?;
            one_arg(rest, "machine", Command::McpAgent)
        }
        "mcp-folder" => {
            let (json, tail) = take_json(rest, &[], &[])?;
            parse_mcp_folder(&tail, json)
        }
        "status" => {
            let (json, tail) = take_json(rest, &[], &[])?;
            let machine = need(&tail, 0, "machine")?.to_owned();
            ensure_consumed(&tail, 1)?;
            Ok(Command::Status { machine, json })
        }
        "show" => {
            let (json, tail) = take_json(rest, &[], &[])?;
            let machine = need(&tail, 0, "machine")?.to_owned();
            ensure_consumed(&tail, 1)?;
            Ok(Command::Show { machine, json })
        }
        "command" => {
            reject_json(cmd, rest)?;
            one_arg(rest, "machine", Command::ShowCommand)
        }
        "stop" => {
            let (json, tail) = take_json(rest, &[], &[])?;
            let machine = need(&tail, 0, "machine")?.to_owned();
            ensure_consumed(&tail, 1)?;
            Ok(Command::Stop { machine, json })
        }
        "pause" => {
            let (json, tail) = take_json(rest, &[], &[])?;
            let machine = need(&tail, 0, "machine")?.to_owned();
            ensure_consumed(&tail, 1)?;
            Ok(Command::Pause { machine, json })
        }
        "continue" => {
            let (json, tail) = take_json(rest, &[], &[])?;
            let machine = need(&tail, 0, "machine")?.to_owned();
            ensure_consumed(&tail, 1)?;
            Ok(Command::Continue { machine, json })
        }
        "off" => {
            let (json, tail) = take_json(rest, &[], &[])?;
            let machine = need(&tail, 0, "machine")?.to_owned();
            ensure_consumed(&tail, 1)?;
            Ok(Command::Off { machine, json })
        }
        "screen" => {
            reject_json(cmd, rest)?;
            one_arg(rest, "machine", Command::Screen)
        }
        "ssh" => parse_ssh(rest, false, cmd),
        "shell" => parse_ssh(rest, true, cmd),
        "exec" => exec::parse(rest).map(Command::Exec),
        "cp" => cp::parse(rest).map(Command::Cp),
        "app" => {
            let (json, tail) = take_json(rest, &[], &["--start-menu"])?;
            parse_app(&tail, json)
        }
        "snapshots" => {
            let (json, tail) = take_json(rest, &[], &[])?;
            let machine = need(&tail, 0, "machine")?.to_owned();
            ensure_consumed(&tail, 1)?;
            Ok(Command::Snapshots { machine, json })
        }
        "recipes" => {
            let (json, tail) = take_json(rest, &[], &[])?;
            ensure_consumed(&tail, 0)?;
            Ok(Command::Recipes { json })
        }
        "recipe" => {
            let (json, tail) = take_json(rest, &[], &[])?;
            let machine = need(&tail, 0, "machine")?.to_owned();
            ensure_consumed(&tail, 1)?;
            Ok(Command::RunRecipe { machine, json })
        }
        "lean" => {
            let (json, tail) = take_json(rest, &[], &[])?;
            let machine = need(&tail, 0, "machine")?.to_owned();
            ensure_consumed(&tail, 1)?;
            Ok(Command::Lean { machine, json })
        }
        "scan-all" => {
            let (json, tail) = take_json(rest, &[], &[])?;
            let machine = need(&tail, 0, "machine")?.to_owned();
            ensure_consumed(&tail, 1)?;
            Ok(Command::ScanAll { machine, json })
        }
        "share" | "telemetry" => {
            let (json, tail) = take_json(rest, &[], &[])?;
            ensure_consumed(&tail, 0)?;
            Ok(Command::Telemetry { json })
        }
        "start" => {
            let (json, tail) = take_json(rest, &[], &["--no-wait"])?;
            parse_start(&tail, json)
        }
        "log" => {
            reject_json(cmd, rest)?;
            parse_log(rest)
        }
        "new" => {
            let (json, tail) = take_json(
                rest,
                &[
                    "--kind",
                    "--disk-image",
                    "--iso",
                    "--disk",
                    "--disk-folder",
                    "--cores",
                    "--ram",
                    "--user",
                    "--remote-desktop",
                    "--ssh",
                    "--lean",
                    "--set-up-for",
                    "--skip-scanning",
                    "--code",
                    "--vars",
                ],
                &["--yes"],
            )?;
            parse_new(&tail, json)
        }
        "remove" | "rm" => {
            let (json, tail) = take_json(rest, &[], &["--yes"])?;
            parse_remove(&tail, json)
        }
        "duplicate" => {
            let (json, tail) = take_json(rest, &["--name"], &["--throwaway", "--delete-when-stopped"])?;
            parse_duplicate(&tail, json)
        }
        "export" => {
            let (json, tail) = take_json(rest, &[], &[])?;
            let machine = need(&tail, 0, "machine")?.to_owned();
            let file = need(&tail, 1, "output file")?.to_owned();
            ensure_consumed(&tail, 2)?;
            Ok(Command::Export { machine, file, json })
        }
        "import" => {
            let (json, tail) = take_json(rest, &["--name"], &[])?;
            parse_import(&tail, json)
        }
        "take-snapshot" => {
            let (json, tail) = take_json(rest, &[], &[])?;
            let machine = need(&tail, 0, "machine")?.to_owned();
            let name = need(&tail, 1, "snapshot name")?.to_owned();
            ensure_consumed(&tail, 2)?;
            Ok(Command::TakeSnapshot { machine, name, json })
        }
        "go-back" => {
            let (json, tail) = take_json(rest, &[], &["--yes"])?;
            parse_go_back(&tail, json)
        }
        "delete-snapshot" => {
            let (json, tail) = take_json(rest, &[], &["--yes"])?;
            parse_delete_snapshot(&tail, json)
        }
        "set" => {
            let (json, tail) = take_json(rest, &[], &[])?;
            let machine = need(&tail, 0, "machine")?.to_owned();
            let key = need(&tail, 1, "setting name")?.to_owned();
            let value = need(&tail, 2, "setting value")?.to_owned();
            ensure_consumed(&tail, 3)?;
            Ok(Command::Set { machine, key, value, json })
        }
        "forward" => {
            let (json, tail) = take_json(rest, &[], &[])?;
            parse_forward(&tail, json)
        }
        "disk" => {
            let (json, tail) = take_json(rest, &["--folder", "--label"], &["--read-only", "--delete"])?;
            parse_disk(&tail, json)
        }
        "idle" => {
            let (json, tail) = take_json(rest, &["--minutes"], &[])?;
            parse_idle(&tail, json)
        }
        "usb" => {
            let (json, tail) = take_json(rest, &["--serial", "--label"], &["--unmount", "--read-only"])?;
            parse_usb(&tail, json)
        }
        "check-update" => {
            let (json, tail) = take_json(rest, &[], &["--nightly"])?;
            parse_check_update(&tail, json)
        }
        other => Err(usage_err(format!("Unknown command `{other}`."))),
    }
}

fn ensure_consumed(rest: &[String], used: usize) -> Result<(), Problem> {
    if let Some(extra) = rest.get(used) {
        return Err(usage_err(format!("Unexpected argument `{extra}`.")));
    }
    Ok(())
}

fn one_arg(rest: &[String], what: &str, make: fn(String) -> Command) -> Result<Command, Problem> {
    let val = need(rest, 0, what)?.to_owned();
    ensure_consumed(rest, 1)?;
    Ok(make(val))
}

fn parse_mcp_folder(rest: &[String], json: bool) -> Result<Command, Problem> {
    let machine = need(rest, 0, "machine")?.to_owned();
    let verb = need(rest, 1, "list, add, or remove")?;
    let action = match verb {
        "list" => {
            ensure_consumed(rest, 2)?;
            McpFolderAction::List
        }
        "add" => {
            let name = need(rest, 2, "folder name")?.to_owned();
            let path = need(rest, 3, "folder path")?.to_owned();
            let mode = need(rest, 4, "mode (read, write, or read-write)")?.to_owned();
            ensure_consumed(rest, 5)?;
            McpFolderAction::Add { name, path, mode }
        }
        "remove" => {
            let name = need(rest, 2, "folder name")?.to_owned();
            ensure_consumed(rest, 3)?;
            McpFolderAction::Remove { name }
        }
        other => return Err(usage_err(format!("Expected list, add, or remove, got `{other}`."))),
    };
    Ok(Command::McpFolder { machine, action, json })
}

fn parse_start(rest: &[String], json: bool) -> Result<Command, Problem> {
    let machine = need(rest, 0, "machine")?.to_owned();
    let mut wait = true;
    for flag in &rest[1..] {
        if flag == "--no-wait" {
            wait = false;
        } else {
            return Err(usage_err(format!("Unexpected flag `{flag}` for start.")));
        }
    }
    Ok(Command::Start { machine, wait, json })
}

fn parse_log(rest: &[String]) -> Result<Command, Problem> {
    let machine = need(rest, 0, "machine")?.to_owned();
    let mut lines = 40usize;
    let mut i = 1;
    while i < rest.len() {
        if rest[i] == "--lines" {
            let n = need(rest, i + 1, "line count")?;
            lines = parse_u64(n, "line count")? as usize;
            i += 2;
        } else {
            return Err(usage_err(format!("Unexpected argument `{}` for log.", rest[i])));
        }
    }
    Ok(Command::Log { machine, lines })
}

fn parse_remove(rest: &[String], json: bool) -> Result<Command, Problem> {
    let machine = need(rest, 0, "machine")?.to_owned();
    let mut yes = false;
    for flag in &rest[1..] {
        if flag == "--yes" || flag == "-y" {
            yes = true;
        } else {
            return Err(usage_err(format!("Unexpected argument `{flag}` for remove.")));
        }
    }
    Ok(Command::Remove { machine, yes, json })
}

fn parse_duplicate(rest: &[String], json: bool) -> Result<Command, Problem> {
    let machine = need(rest, 0, "machine")?.to_owned();
    let mut name = None;
    let mut throwaway = false;
    let mut delete_when_stopped = false;
    let mut i = 1;
    while i < rest.len() {
        match rest[i].as_str() {
            "--name" => {
                name = Some(need(rest, i + 1, "copy name")?.to_owned());
                i += 2;
            }
            "--throwaway" => {
                throwaway = true;
                i += 1;
            }
            "--delete-when-stopped" => {
                delete_when_stopped = true;
                i += 1;
            }
            other => return Err(usage_err(format!("Unexpected argument `{other}` for duplicate."))),
        }
    }
    if delete_when_stopped && !throwaway {
        return Err(usage_err("--delete-when-stopped requires --throwaway."));
    }
    Ok(Command::Duplicate { machine, name, throwaway, delete_when_stopped, json })
}

fn parse_import(rest: &[String], json: bool) -> Result<Command, Problem> {
    let file = need(rest, 0, "archive file")?.to_owned();
    let mut name = None;
    let mut i = 1;
    while i < rest.len() {
        if rest[i] == "--name" {
            name = Some(need(rest, i + 1, "machine name")?.to_owned());
            i += 2;
        } else {
            return Err(usage_err(format!("Unexpected argument `{}` for import.", rest[i])));
        }
    }
    Ok(Command::Import { file, name, json })
}

fn parse_go_back(rest: &[String], json: bool) -> Result<Command, Problem> {
    let machine = need(rest, 0, "machine")?.to_owned();
    let mut snapshot = None;
    let mut yes = false;
    for arg in &rest[1..] {
        if arg == "--yes" || arg == "-y" {
            yes = true;
        } else if snapshot.is_none() && !arg.starts_with('-') {
            snapshot = Some(arg.clone());
        } else {
            return Err(usage_err(format!("Unexpected argument `{arg}` for go-back.")));
        }
    }
    Ok(Command::GoBack { machine, snapshot, yes, json })
}

fn parse_delete_snapshot(rest: &[String], json: bool) -> Result<Command, Problem> {
    let machine = need(rest, 0, "machine")?.to_owned();
    let snapshot = need(rest, 1, "snapshot")?.to_owned();
    let mut yes = false;
    for flag in &rest[2..] {
        if flag == "--yes" || flag == "-y" {
            yes = true;
        } else {
            return Err(usage_err(format!("Unexpected argument `{flag}` for delete-snapshot.")));
        }
    }
    Ok(Command::DeleteSnapshot { machine, snapshot, yes, json })
}

fn parse_forward(rest: &[String], json: bool) -> Result<Command, Problem> {
    let machine = need(rest, 0, "machine")?.to_owned();
    let verb = need(rest, 1, "list, auto, add, or remove")?;
    let action = match verb {
        "list" => {
            ensure_consumed(rest, 2)?;
            ForwardAction::List
        }
        "auto" => {
            ensure_consumed(rest, 2)?;
            ForwardAction::Auto
        }
        "add" | "remove" => {
            let protocol = parse_protocol(need(rest, 2, "tcp or udp")?)?;
            let host = parse_u16(need(rest, 3, "host port")?, "host port")?;
            let guest = parse_u16(need(rest, 4, "guest port")?, "guest port")?;
            ensure_consumed(rest, 5)?;
            if verb == "add" {
                ForwardAction::Add { protocol, host, guest }
            } else {
                ForwardAction::Remove { protocol, host, guest }
            }
        }
        other => return Err(usage_err(format!("Expected list, auto, add, or remove, got `{other}`."))),
    };
    Ok(Command::Forward { machine, action, json })
}

fn parse_ssh(rest: &[String], force_tty: bool, cmd: &str) -> Result<Command, Problem> {
    let machine = need(rest, 0, "machine")?;
    if machine == "--json" || machine.starts_with("--json=") {
        return Err(usage_err(format!("`{cmd}` does not accept `--json`.")));
    }
    let machine = machine.to_owned();
    let mut user = None;
    let mut port = None;
    let mut command = Vec::new();
    let mut i = 1;
    while i < rest.len() {
        match rest[i].as_str() {
            "--" => {
                command.extend(rest[i + 1..].iter().cloned());
                break;
            }
            "--json" => {
                return Err(usage_err(format!("`{cmd}` does not accept `--json`.")));
            }
            other if other.starts_with("--json=") => {
                return Err(usage_err(format!("`{cmd}` does not accept `--json`.")));
            }
            "--user" | "-u" => {
                let value = need(rest, i + 1, "username")?;
                if value == "--json" || value.starts_with("--json=") {
                    return Err(usage_err(format!("`{cmd}` does not accept `--json`.")));
                }
                user = Some(value.to_owned());
                i += 2;
            }
            "--port" | "-p" => {
                let value = need(rest, i + 1, "SSH host port")?;
                if value == "--json" || value.starts_with("--json=") {
                    return Err(usage_err(format!("`{cmd}` does not accept `--json`.")));
                }
                port = Some(parse_u16(value, "SSH port")?);
                i += 2;
            }
            other if other.starts_with('-') => {
                return Err(usage_err(format!(
                    "Unexpected flag `{other}` for ssh/shell (use `--` before remote args)."
                )));
            }
            _ => {
                command.extend(rest[i..].iter().cloned());
                break;
            }
        }
    }
    Ok(Command::Ssh { machine, user, port, command, force_tty })
}

fn parse_app(rest: &[String], json: bool) -> Result<Command, Problem> {
    let machine = need(rest, 0, "machine")?.to_owned();
    let mut program = None;
    let mut start_menu = false;
    for arg in &rest[1..] {
        if arg == "--start-menu" {
            start_menu = true;
        } else if program.is_none() && !arg.starts_with('-') {
            program = Some(arg.clone());
        } else {
            return Err(usage_err(format!("Unexpected argument `{arg}` for app.")));
        }
    }
    let program = program.ok_or_else(|| usage_err("Missing program for app."))?;
    Ok(Command::App { machine, program, start_menu, json })
}

fn parse_disk(rest: &[String], json: bool) -> Result<Command, Problem> {
    let machine = need(rest, 0, "machine")?.to_owned();
    let sub = need(rest, 1, "disk subcommand")?;
    let args = &rest[2..];
    let action = match sub {
        "list" => {
            ensure_consumed(args, 0)?;
            DiskAction::List
        }
        "add" => {
            let size_gb = parse_u64(need(args, 0, "size in GiB")?, "disk size")?;
            let (mut folder, mut label, mut i) = (None, None, 1);
            while i < args.len() {
                match args[i].as_str() {
                    "--folder" => {
                        folder = Some(need(args, i + 1, "folder path")?.to_owned());
                        i += 2;
                    }
                    "--label" => {
                        label = Some(need(args, i + 1, "label")?.to_owned());
                        i += 2;
                    }
                    other => return Err(usage_err(format!("Unexpected argument `{other}` for disk add."))),
                }
            }
            DiskAction::Add { size_gb, folder, label }
        }
        "attach" => {
            let path = need(args, 0, "disk image path")?.to_owned();
            let (mut read_only, mut label, mut i) = (false, None, 1);
            while i < args.len() {
                match args[i].as_str() {
                    "--read-only" => {
                        read_only = true;
                        i += 1;
                    }
                    "--label" => {
                        label = Some(need(args, i + 1, "label")?.to_owned());
                        i += 2;
                    }
                    other => {
                        return Err(usage_err(format!("Unexpected argument `{other}` for disk attach.")));
                    }
                }
            }
            DiskAction::Attach { path, read_only, label }
        }
        "grow" => {
            let size_gb = parse_u64(need(args, 0, "new size in GiB")?, "disk size")?;
            ensure_consumed(args, 1)?;
            DiskAction::Grow { size_gb }
        }
        "remove" | "controller" => {
            let pos = parse_u64(need(args, 0, "extra disk number (1-based)")?, "disk number")?;
            if pos == 0 {
                return Err(usage_err("Extra disk numbers start at 1 (see `disk MACHINE list`)."));
            }
            if sub == "controller" {
                let name = need(args, 1, "controller")?;
                ensure_consumed(args, 2)?;
                let controller = serde_json::from_value(name.into())
                    .map_err(|_| usage_err("Expected nvme, virtio-blk or virtio-blk-iothread."))?;
                return Ok(Command::Disk {
                    machine,
                    action: DiskAction::Controller { index: (pos - 1) as usize, controller },
                    json,
                });
            }
            let mut delete_file = false;
            for flag in &args[1..] {
                if flag == "--delete" {
                    delete_file = true;
                } else {
                    return Err(usage_err(format!("Unexpected argument `{flag}` for disk remove.")));
                }
            }
            DiskAction::Remove { index: (pos - 1) as usize, delete_file }
        }
        other => return Err(usage_err(format!("Unknown disk command `{other}`."))),
    };
    Ok(Command::Disk { machine, action, json })
}

fn parse_idle(rest: &[String], json: bool) -> Result<Command, Problem> {
    let machine = need(rest, 0, "machine")?.to_owned();
    let mut minutes = None;
    let mut i = 1;
    while i < rest.len() {
        if rest[i] == "--minutes" {
            minutes = Some(parse_u64(need(rest, i + 1, "minutes")?, "minutes")?);
            i += 2;
        } else {
            return Err(usage_err(format!("Unexpected argument `{}` for idle.", rest[i])));
        }
    }
    Ok(Command::Idle { machine, minutes, json })
}

fn parse_usb(rest: &[String], json: bool) -> Result<Command, Problem> {
    let sub = need(rest, 0, "list, attach, detach, rule, disks, or attach-disk")?;
    let args = &rest[1..];
    let action = match sub {
        "list" => {
            let machine = args.first().cloned();
            if args.len() > 1 {
                return Err(usage_err(format!("Unexpected argument `{}` for usb list.", args[1])));
            }
            UsbAction::List { machine }
        }
        "attach" => {
            let machine = need(args, 0, "machine")?.to_owned();
            let device_id = need(args, 1, "USB device id")?.to_owned();
            ensure_consumed(args, 2)?;
            UsbAction::Attach { machine, device_id }
        }
        "detach" => {
            let machine = need(args, 0, "machine")?.to_owned();
            let device_id = need(args, 1, "USB device id")?.to_owned();
            ensure_consumed(args, 2)?;
            UsbAction::Detach { machine, device_id }
        }
        "rule" => parse_usb_rule(args)?,
        "disks" => {
            ensure_consumed(args, 0)?;
            UsbAction::Disks
        }
        "attach-disk" => {
            let machine = need(args, 0, "machine")?.to_owned();
            let disk = need(args, 1, "disk node (e.g. disk4)")?.to_owned();
            let mut unmount = false;
            let mut read_only = false;
            for flag in &args[2..] {
                match flag.as_str() {
                    "--unmount" => unmount = true,
                    "--read-only" => read_only = true,
                    other => return Err(usage_err(format!("Unknown flag `{other}` for usb attach-disk."))),
                }
            }
            UsbAction::AttachDisk { machine, disk, unmount, read_only }
        }
        other => return Err(usage_err(format!("Unknown usb subcommand `{other}`."))),
    };
    Ok(Command::Usb { action, json })
}

fn parse_usb_rule(args: &[String]) -> Result<UsbAction, Problem> {
    let sub = need(args, 0, "list, add, or remove")?;
    let tail = &args[1..];
    match sub {
        "list" => {
            let machine = need(tail, 0, "machine")?.to_owned();
            ensure_consumed(tail, 1)?;
            Ok(UsbAction::RuleList { machine })
        }
        "add" => {
            let machine = need(tail, 0, "machine")?.to_owned();
            let vid_pid = need(tail, 1, "VID:PID")?.to_owned();
            let mut serial = None;
            let mut label = None;
            let mut i = 2;
            while i < tail.len() {
                match tail[i].as_str() {
                    "--serial" => {
                        serial = Some(need(tail, i + 1, "serial")?.to_owned());
                        i += 2;
                    }
                    "--label" => {
                        label = Some(need(tail, i + 1, "label")?.to_owned());
                        i += 2;
                    }
                    other => return Err(usage_err(format!("Unknown flag `{other}` for usb rule add."))),
                }
            }
            Ok(UsbAction::RuleAdd { machine, vid_pid, serial, label })
        }
        "remove" => {
            let machine = need(tail, 0, "machine")?.to_owned();
            let vid_pid = need(tail, 1, "VID:PID")?.to_owned();
            let mut serial = None;
            let mut i = 2;
            while i < tail.len() {
                match tail[i].as_str() {
                    "--serial" => {
                        serial = Some(need(tail, i + 1, "serial")?.to_owned());
                        i += 2;
                    }
                    other => return Err(usage_err(format!("Unknown flag `{other}` for usb rule remove."))),
                }
            }
            Ok(UsbAction::RuleRemove { machine, vid_pid, serial })
        }
        other => Err(usage_err(format!("Unknown usb rule subcommand `{other}`."))),
    }
}

fn parse_check_update(rest: &[String], json: bool) -> Result<Command, Problem> {
    let mut nightly = false;
    for flag in rest {
        if flag == "--nightly" {
            nightly = true;
        } else {
            return Err(usage_err(format!("Unexpected flag `{flag}` for check-update.")));
        }
    }
    Ok(Command::CheckUpdate { nightly, json })
}

fn parse_new(rest: &[String], json: bool) -> Result<Command, Problem> {
    let name = need(rest, 0, "machine name")?.to_owned();
    let mut opts = NewOptions::default();
    let mut i = 1;
    while i < rest.len() {
        match rest[i].as_str() {
            "--kind" => {
                opts.kind = Some(need(rest, i + 1, "kind")?.to_owned());
                i += 2;
            }
            "--disk-image" => {
                opts.disk_path = Some(need(rest, i + 1, "disk image path")?.to_owned());
                i += 2;
            }
            "--iso" => {
                opts.iso = Some(need(rest, i + 1, "ISO path")?.to_owned());
                i += 2;
            }
            "--disk" => {
                opts.disk_gb = Some(parse_u64(need(rest, i + 1, "disk GiB")?, "disk size")?);
                i += 2;
            }
            "--disk-folder" => {
                opts.disk_folder = Some(need(rest, i + 1, "disk folder")?.to_owned());
                i += 2;
            }
            "--cores" => {
                opts.cores = Some(parse_u32(need(rest, i + 1, "cores")?, "cores")?);
                i += 2;
            }
            "--ram" => {
                let gib = parse_u64(need(rest, i + 1, "RAM GiB")?, "RAM size")?;
                opts.memory_mb = Some(gib.saturating_mul(1024));
                i += 2;
            }
            "--user" => {
                opts.user = Some(need(rest, i + 1, "username")?.to_owned());
                i += 2;
            }
            "--remote-desktop" => {
                opts.remote_desktop = Some(parse_bool_word(need(rest, i + 1, "on or off")?)?);
                i += 2;
            }
            "--ssh" => {
                opts.ssh = Some(parse_bool_word(need(rest, i + 1, "on or off")?)?);
                i += 2;
            }
            "--lean" => {
                opts.lean = Some(parse_bool_word(need(rest, i + 1, "on or off")?)?);
                i += 2;
            }
            "--set-up-for" => {
                opts.set_up_for = Some(need(rest, i + 1, "recipe name")?.to_owned());
                i += 2;
            }
            "--skip-scanning" => {
                opts.skip_scanning = Some(parse_bool_word(need(rest, i + 1, "on or off")?)?);
                i += 2;
            }
            "--yes" | "-y" => {
                opts.yes = true;
                i += 1;
            }
            "--code" => {
                opts.code = Some(need(rest, i + 1, "UEFI code fd")?.to_owned());
                i += 2;
            }
            "--vars" => {
                opts.vars = Some(need(rest, i + 1, "UEFI vars fd")?.to_owned());
                i += 2;
            }
            other => return Err(usage_err(format!("Unknown flag `{other}` for new."))),
        }
    }
    Ok(Command::New { name, options: opts, json })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(words: &[&str]) -> Vec<String> {
        words.iter().map(|w| (*w).to_owned()).collect()
    }

    #[test]
    fn parses_lifecycle_and_snapshot_commands() {
        assert_eq!(parse(&[]).unwrap(), Command::Help);
        assert_eq!(parse(&s(&["list"])).unwrap(), Command::List { json: false });
        assert_eq!(parse(&s(&["list", "--json"])).unwrap(), Command::List { json: true });
        assert_eq!(parse(&s(&["mcp-screen", "win11"])).unwrap(), Command::McpScreen("win11".into()));
        assert_eq!(parse(&s(&["mcp-agent", "win11"])).unwrap(), Command::McpAgent("win11".into()));
        assert_eq!(
            parse(&s(&["mcp-folder", "win11", "add", "proj", "/work/proj", "read-write", "--json"])).unwrap(),
            Command::McpFolder {
                machine: "win11".into(),
                action: McpFolderAction::Add {
                    name: "proj".into(),
                    path: "/work/proj".into(),
                    mode: "read-write".into(),
                },
                json: true,
            }
        );
        assert_eq!(
            parse(&s(&["start", "win11", "--no-wait"])).unwrap(),
            Command::Start { machine: "win11".into(), wait: false, json: false }
        );
        assert_eq!(
            parse(&s(&["log", "win11", "--lines", "100"])).unwrap(),
            Command::Log { machine: "win11".into(), lines: 100 }
        );
        assert_eq!(
            parse(&s(&["go-back", "win11", "clean", "--yes"])).unwrap(),
            Command::GoBack {
                machine: "win11".into(),
                snapshot: Some("clean".into()),
                yes: true,
                json: false,
            }
        );
        assert_eq!(
            parse(&s(&["go-back", "win11"])).unwrap(),
            Command::GoBack { machine: "win11".into(), snapshot: None, yes: false, json: false }
        );
    }

    #[test]
    fn parses_exec_cp_and_rejects_json_on_exceptions_and_valued_flags() {
        assert_eq!(
            parse(&s(&[
                "exec",
                "vm",
                "--timeout",
                "2m",
                "--cwd",
                "/tmp",
                "--env",
                "A=1",
                "--admin",
                "--json",
                "--",
                "ls",
                "-la",
            ]))
            .unwrap(),
            Command::Exec(exec::ExecRequest {
                machine: "vm".into(),
                command: "ls".into(),
                args: s(&["-la"]),
                cwd: Some("/tmp".into()),
                env: vec![("A".into(), "1".into())],
                admin: true,
                json: true,
                timeout_ms: Some(120_000),
            })
        );
        assert!(parse(&s(&["exec", "vm", "ls"])).is_err());
        assert!(parse(&s(&["exec", "vm", "--env", "SECRET_ONLY", "--", "id"])).is_err());
        let env_err = parse(&s(&["exec", "vm", "--env=TOKEN=supersecret", "--", "id"])).unwrap_err();
        assert!(!env_err.to_string().contains("supersecret"));

        assert_eq!(
            parse(&s(&["cp", "vm:/tmp/a", "/tmp/b", "--json"])).unwrap(),
            Command::Cp(cp::CpRequest {
                direction: cp::CpDirection::Get {
                    vm: "vm".into(),
                    remote_src: "/tmp/a".into(),
                    local_dst: "/tmp/b".into(),
                },
                json: true,
            })
        );
        assert!(parse(&s(&["cp", "-r", "vm:/tmp/a", "/tmp/b"])).is_err());

        for cmd in ["help", "command", "log", "ssh", "shell", "screen", "mcp-screen", "mcp-agent"] {
            assert!(parse(&s(&[cmd, "vm", "--json"])).is_err(), "{cmd} must reject --json");
        }
        assert!(parse(&s(&["duplicate", "vm", "--name", "--json"])).is_err());
        assert!(parse(&s(&["disk", "vm", "add", "10", "--folder", "--json"])).is_err());
    }

    #[test]
    fn parses_new_set_forward_disk_usb_and_rejects_bad_flags() {
        let cmd = parse(&s(&[
            "new",
            "lab",
            "--disk-image",
            "/tmp/a.img",
            "--cores",
            "6",
            "--ram",
            "8",
            "--code",
            "/tmp/code.fd",
            "--vars",
            "/tmp/vars.fd",
            "--json",
        ]))
        .unwrap();
        assert!(matches!(cmd, Command::New { name, json: true, .. } if name == "lab"));

        assert_eq!(
            parse(&s(&["forward", "vm", "add", "tcp", "2222", "22"])).unwrap(),
            Command::Forward {
                machine: "vm".into(),
                action: ForwardAction::Add { protocol: Protocol::Tcp, host: 2222, guest: 22 },
                json: false,
            }
        );
        assert_eq!(
            parse(&s(&["disk", "vm", "add", "64", "--folder", "/Volumes/SSD"])).unwrap(),
            Command::Disk {
                machine: "vm".into(),
                action: DiskAction::Add { size_gb: 64, folder: Some("/Volumes/SSD".into()), label: None },
                json: false,
            }
        );
        assert_eq!(
            parse(&s(&["usb", "attach", "vm", "046d:c52b@14100000"])).unwrap(),
            Command::Usb {
                action: UsbAction::Attach { machine: "vm".into(), device_id: "046d:c52b@14100000".into() },
                json: false,
            }
        );
        assert_eq!(
            parse(&s(&["usb", "rule", "add", "vm", "1050:0407", "--serial", "SN1", "--label", "Key"]))
                .unwrap(),
            Command::Usb {
                action: UsbAction::RuleAdd {
                    machine: "vm".into(),
                    vid_pid: "1050:0407".into(),
                    serial: Some("SN1".into()),
                    label: Some("Key".into()),
                },
                json: false,
            }
        );
        assert!(parse(&s(&["duplicate", "vm", "--delete-when-stopped"])).is_err());
        assert!(parse(&s(&["bogus"])).is_err());
    }

    #[test]
    fn parses_pause_continue_ssh_shell_screen_app_and_forward_list_auto() {
        assert_eq!(
            parse(&s(&["pause", "vm"])).unwrap(),
            Command::Pause { machine: "vm".into(), json: false }
        );
        assert_eq!(
            parse(&s(&["continue", "vm", "--json"])).unwrap(),
            Command::Continue { machine: "vm".into(), json: true }
        );
        assert_eq!(parse(&s(&["screen", "vm"])).unwrap(), Command::Screen("vm".into()));
        assert_eq!(
            parse(&s(&["app", "vm", "notepad.exe"])).unwrap(),
            Command::App {
                machine: "vm".into(),
                program: "notepad.exe".into(),
                start_menu: false,
                json: false
            }
        );
        assert_eq!(
            parse(&s(&["ssh", "vm", "--user", "dev", "--port", "2222", "--", "uname", "-a"])).unwrap(),
            Command::Ssh {
                machine: "vm".into(),
                user: Some("dev".into()),
                port: Some(2222),
                command: s(&["uname", "-a"]),
                force_tty: false,
            }
        );
        assert_eq!(
            parse(&s(&["shell", "vm"])).unwrap(),
            Command::Ssh { machine: "vm".into(), user: None, port: None, command: vec![], force_tty: true }
        );
        assert_eq!(
            parse(&s(&["forward", "vm", "list"])).unwrap(),
            Command::Forward { machine: "vm".into(), action: ForwardAction::List, json: false }
        );
        assert_eq!(
            parse(&s(&["forward", "vm", "auto"])).unwrap(),
            Command::Forward { machine: "vm".into(), action: ForwardAction::Auto, json: false }
        );
    }
}
