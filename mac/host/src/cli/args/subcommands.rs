// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Subcommand parsers for `guesthouse-vm`.

use super::{
    Command, DiskAction, ForwardAction, McpFolderAction, NewOptions, UsbAction, need, parse_bool_word,
    parse_protocol, parse_u16, parse_u32, parse_u64, usage_err,
};
use crate::cli::Problem;

const SSH_OPTION_FLAGS: [&str; 5] = ["--user", "-u", "--port", "-p", "--"];

pub(super) fn ensure_consumed(rest: &[String], used: usize) -> Result<(), Problem> {
    if let Some(extra) = rest.get(used) {
        return Err(usage_err(format!("Unexpected argument `{extra}`.")));
    }
    Ok(())
}

pub(super) fn one_arg(rest: &[String], what: &str, make: fn(String) -> Command) -> Result<Command, Problem> {
    let val = need(rest, 0, what)?.to_owned();
    ensure_consumed(rest, 1)?;
    Ok(make(val))
}

pub(super) fn parse_mcp_folder(rest: &[String], json: bool) -> Result<Command, Problem> {
    let machine = need(rest, 0, "machine")?.to_owned();
    let verb = need(rest, 1, "list, add, or remove")?;
    let action = match verb {
        "list" => {
            ensure_consumed(rest, 2)?;
            McpFolderAction::List
        }
        "add" => {
            let mut hidden = false;
            let mut positional = Vec::with_capacity(3);
            for arg in &rest[2..] {
                match arg.as_str() {
                    "--hidden" => hidden = true,
                    other if other.starts_with("--hidden=") => {
                        return Err(usage_err("--hidden takes no value."));
                    }
                    other if other.starts_with("--") => {
                        return Err(usage_err(format!("Unknown flag `{other}` for mcp-folder add.")));
                    }
                    _ => positional.push(arg.clone()),
                }
            }
            let name = need(&positional, 0, "folder name")?.to_owned();
            let path = need(&positional, 1, "folder path")?.to_owned();
            let mode = need(&positional, 2, "mode (read, write, or read-write)")?.to_owned();
            ensure_consumed(&positional, 3)?;
            McpFolderAction::Add { name, path, mode, hidden }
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

pub(super) fn parse_start(rest: &[String], json: bool) -> Result<Command, Problem> {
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

pub(super) fn parse_log(rest: &[String]) -> Result<Command, Problem> {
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

pub(super) fn parse_remove(rest: &[String], json: bool) -> Result<Command, Problem> {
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

pub(super) fn parse_duplicate(rest: &[String], json: bool) -> Result<Command, Problem> {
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

pub(super) fn parse_import(rest: &[String], json: bool) -> Result<Command, Problem> {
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

pub(super) fn parse_go_back(rest: &[String], json: bool) -> Result<Command, Problem> {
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

pub(super) fn parse_delete_snapshot(rest: &[String], json: bool) -> Result<Command, Problem> {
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

pub(super) fn parse_forward(rest: &[String], json: bool) -> Result<Command, Problem> {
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

pub(super) fn parse_ssh(rest: &[String], force_tty: bool, cmd: &str) -> Result<Command, Problem> {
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
            flag @ ("--user" | "-u") => {
                let value = need(rest, i + 1, "username")?;
                if value == "--json" || value.starts_with("--json=") {
                    return Err(usage_err(format!("`{cmd}` does not accept `--json`.")));
                }
                if SSH_OPTION_FLAGS.contains(&value) {
                    return Err(usage_err(format!("Missing value for `{flag}`.")));
                }
                user = Some(value.to_owned());
                i += 2;
            }
            flag @ ("--port" | "-p") => {
                let value = need(rest, i + 1, "SSH host port")?;
                if value == "--json" || value.starts_with("--json=") {
                    return Err(usage_err(format!("`{cmd}` does not accept `--json`.")));
                }
                if SSH_OPTION_FLAGS.contains(&value) {
                    return Err(usage_err(format!("Missing value for `{flag}`.")));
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

pub(super) fn parse_app(rest: &[String], json: bool) -> Result<Command, Problem> {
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

pub(super) fn parse_disk(rest: &[String], json: bool) -> Result<Command, Problem> {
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

pub(super) fn parse_idle(rest: &[String], json: bool) -> Result<Command, Problem> {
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

pub(super) fn parse_usb(rest: &[String], json: bool) -> Result<Command, Problem> {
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

pub(super) fn parse_check_update(rest: &[String], json: bool) -> Result<Command, Problem> {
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

pub(super) fn parse_new(rest: &[String], json: bool) -> Result<Command, Problem> {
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
