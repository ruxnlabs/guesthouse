// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Command-line argument parser for `guesthouse-vm`.

use crate::cli::{Problem, cp, exec, lens_tool};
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
    Lens(lens_tool::LensCommand),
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
    Add { name: String, path: String, mode: String, hidden: bool },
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

mod subcommands;
use subcommands::{
    ensure_consumed, one_arg, parse_app, parse_check_update, parse_delete_snapshot, parse_disk,
    parse_duplicate, parse_forward, parse_go_back, parse_idle, parse_import, parse_log, parse_mcp_folder,
    parse_new, parse_remove, parse_ssh, parse_start, parse_usb,
};

#[cfg(test)]
mod tests;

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
            if next_str == "--"
                || next_str == "--json"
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
            let (json, tail) = take_json(rest, &[], &["--hidden"])?;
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
        "lens" => lens_tool::parse(rest).map(Command::Lens),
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
                &["--yes", "-y"],
            )?;
            parse_new(&tail, json)
        }
        "remove" | "rm" => {
            let (json, tail) = take_json(rest, &[], &["--yes", "-y"])?;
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
            let (json, tail) = take_json(rest, &[], &["--yes", "-y"])?;
            parse_go_back(&tail, json)
        }
        "delete-snapshot" => {
            let (json, tail) = take_json(rest, &[], &["--yes", "-y"])?;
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
