// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! `guesthouse-vm`: headless CLI for managing Guesthouse machines on macOS.

pub mod args;
pub mod cp;
pub mod exec;
mod interact;
mod json_out;
pub mod lens_tool;
mod mcp_agent;
mod mcp_files;
mod mcp_folder;
mod mcp_screen;
mod ops;
mod settings;
mod stdin_base64;
mod xpc;

use crate::launch;
use crate::store::{self, Machine};
use crate::{telemetry, updates};
use args::{Command, parse};
use json_out::Output;
use serde_json::json;
use std::fmt;
use std::fs;
use std::io::{self, Write};
use std::path::Path;

const DEFAULT_LOG_LINES: usize = 40;

pub const USAGE: &str = "usage: guesthouse-vm COMMAND [ARGS]

  list [--json]              list machines and current run states
  status MACHINE [--json]    detailed state of one machine
  start MACHINE [--no-wait] [--json]
                             start a machine via the agent or detached
  stop MACHINE [--json]      ask guest to shut down and wait
  pause MACHINE [--json]     pause a running machine
  continue MACHINE [--json]  resume a paused machine
  off MACHINE [--json]       power off (VMM quit + SIGTERM fallback)
  ssh MACHINE [--user U] [--port P] [-- ARGS...]
                             connect to a running machine over SSH (auto-forwards port 22)
  shell MACHINE [--user U] [--port P] [-- ARGS...]
                             open an interactive shell in a running machine over SSH
  exec MACHINE [--timeout DUR] [--cwd DIR] [--env K=V]... [--admin|--desktop] [--stdin]
       [--lens [auto|on|off]] [--lens-depth light|deep] [--lens-pdb-path PATH]... [--json] -- CMD [ARGS...]
                             run a command in a running guest over agent-v2.sock. --desktop runs in a
                             Linux guest's active desktop session. --lens watches why the command
                             crashed, hung or drew slowly (with Windows .pdb names from
                             --lens-pdb-path); --lens-depth deep adds per-frame station timings and
                             per-pass GPU time
  lens compare BEFORE.json... --with AFTER.json... [--min-change PCT] [--json]
                             compare two sets of exec --lens --json runs statistically
  lens image-diff REFERENCE.png ACTUAL.png [--tolerance N] [--ignore X,Y,W,H]... [--out DIFF.png] [--force] [--json]
                             compare two PNGs perceptually (8/16-bit, alpha reported separately)
  lens picture MACHINE OUT.png [--force] [--json]
                             save the current screen of a running machine as a PNG
  cp [-r|--recursive] SRC DST [--json]  copy a file or folder to or from a running guest (MACHINE:PATH <-> local)
  screen MACHINE             open or focus the screen viewer for a running machine
  app MACHINE PROGRAM [--start-menu] [--json]
                             open a program in a running guest
  log MACHINE [--lines N]    print VMM log tail
  command MACHINE            print the VMM command line
  new NAME --disk-image IMG --code CODE --vars VARS [--cores N] [--ram GIB]
                             [--disk-folder PATH] [--kind windows|linux]
                             [--set-up-for RECIPE] [--skip-scanning on|off] [--yes] [--json]
  recipes [--json]           list available shipped and user recipes
  recipe MACHINE [--json]    run a machine's chosen recipe on a running guest
  remove MACHINE --yes [--json]
                             delete a stopped machine folder
  duplicate MACHINE [--name NAME] [--throwaway [--delete-when-stopped]] [--json]
  export MACHINE FILE [--json]
                             export a stopped machine to .guesthouse archive
  import FILE [--name NAME] [--json]
                             import a .guesthouse archive

  snapshots MACHINE [--json] list snapshots
  take-snapshot MACHINE NAME [--json]
                             take a new snapshot
  go-back MACHINE [SNAP] --yes [--json]
                             restore a snapshot (default: latest auto-snapshot)
  delete-snapshot MACHINE SNAP --yes [--json]

  show MACHINE [--json]      show saved settings
  allow-mcp                  (via set MACHINE allow-mcp on|off)
  mcp-screen MACHINE         local stdio screenshot & input handler for ruxn-mcp
  mcp-agent MACHINE          local stdio single-request exec/cp handler for ruxn-mcp
  mcp-folder MACHINE list|add NAME PATH read|write|read-write [--hidden]|remove NAME [--json]
                             manage host folders allowlisted for ruxn-mcp copies
  set MACHINE KEY VALUE [--json]
                             cores, ram, network, bridge, mac, sound, start-with-pc,
                             auto-snapshot, throwaway, share, share-read-only,
                             share-virtiofs, share-project-files, share-cache-ms,
                             system-disk-virtio, vmm, tpm, secure-boot,
                             remote-desktop, ssh, allow-mcp, allow-mcp-exec,
                             allow-mcp-admin, mcp-cp-max-mib, disk-flush, pause-on-sleep,
                             lens-events
  set MACHINE tso on|off|auto
  set MACHINE nested on|off|default
  set MACHINE pause-on-sleep on|off
  set MACHINE lens-events on|off
                             from its next start, keep the Mac's graphics log always on
                             (exec --lens turns host telemetry on by need without it)
  set MACHINE on-close default|keep|pause|shutdown
  set MACHINE clipboard-to-guest off|command|automatic
  set MACHINE KEY on|off     clipboard, clipboard-to-mac, clipboard-plain-text,
                             clipboard-files-to-guest, clipboard-files-to-mac,
                             clipboard-drag-to-guest, clipboard-drag-to-mac
  set MACHINE disk-flush full|fsync|none
  forward MACHINE list|auto|add|remove [tcp|udp HOST GUEST] [--json]
  disk MACHINE list|add GIB [--folder PATH]|attach PATH|grow GIB|remove N [--delete] [--json]
  disk MACHINE controller N nvme|virtio-blk|virtio-blk-iothread [--json]

  idle MACHINE [--json]      check guest CPU and session activity
  lean MACHINE [--json]      apply Lean Windows debloat to a running guest
  scan-all MACHINE [--json]  clear Defender folder exclusions
  usb list [MACHINE] [--json]
  usb attach|detach MACHINE ID [--json]
  telemetry [--json]         show host memory and the guest RAM each running VM holds
  check-update [--nightly] [--json]

MACHINE may be a machine ID or name (case-insensitive).

Exit codes: 0 success, 1 failure/confirmation required, 2 usage error;
exec/cp also return 0..=122 (pass-through), 123 (other), 124 (timeout),
125 (not running/unreachable), 130 (cancelled).";

/// CLI error distinguishing argument syntax problems (exit 2) from operational failures (exit 1).
#[derive(Debug, PartialEq, Eq)]
pub enum Problem {
    Usage(String),
    Failed(String),
}

impl fmt::Display for Problem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Problem::Usage(msg) => write!(f, "{msg}\n\n{USAGE}"),
            Problem::Failed(msg) => f.write_str(&guesthouse_basics::text::shown(msg, true)),
        }
    }
}

impl From<io::Error> for Problem {
    fn from(error: io::Error) -> Self {
        Problem::Failed(error.to_string())
    }
}

/// Full CLI entrypoint returning the process exit code (installing signal handlers for exec/cp/mcp-agent).
pub fn run_cli(machines: &Path, argv: &[String]) -> u8 {
    let mut stdout = io::stdout();
    let mut stderr = io::stderr();
    run_cli_with_io(machines, argv, &mut stdout, &mut stderr, true)
}

/// Reports a startup error (e.g. unset `HOME`) honoring `--json` and `mcp-agent` framing.
pub fn report_missing_machines_folder(argv: &[String], out: &mut dyn Write, err: &mut dyn Write) -> u8 {
    let message = "No machines folder found (HOME is unset).";
    if exec::wants_json(argv) {
        let result =
            guesthouse_guest_exec::ExecResult::failed(guesthouse_guest_exec::ExecError::StartFailed, message);
        if let Ok(json) = serde_json::to_string(&result) {
            let _ = writeln!(out, "{json}");
            let _ = out.flush();
        }
        return guesthouse_guest_exec::ExecError::StartFailed.cli_exit_code();
    }
    if exec::is_exec(argv) {
        cp::write_bounded_stderr(&format!("guesthouse-vm: start_failed: {message}"));
        return guesthouse_guest_exec::ExecError::StartFailed.cli_exit_code();
    }
    if cp::is_cp(argv) {
        return cp::report_context_error(argv, message.to_owned(), out);
    }
    if matches!(parse(argv), Ok(Command::McpAgent(_))) {
        return mcp_agent::report_context_error(out);
    }
    if matches!(argv.first().map(String::as_str), Some("lens")) {
        match parse(argv) {
            Ok(Command::Lens(req)) if !req.needs_machines_folder() => {
                return match lens_tool::run(None, &req, out, err) {
                    Ok(code) => code,
                    Err(problem) => {
                        let _ = writeln!(err, "{problem}");
                        guesthouse_guest_exec::result::CLI_FAILED
                    }
                };
            }
            Err(problem @ Problem::Usage(_)) => {
                let _ = writeln!(err, "{problem}");
                return 2;
            }
            _ => {}
        }
    }
    if wants_json_generic(argv) {
        let _ = writeln!(
            out,
            "{}",
            guesthouse_basics::json_text::compact(&json!({ "error": "failed", "message": message }))
        );
        let _ = out.flush();
    }
    let _ = writeln!(err, "{message}");
    1
}

/// Testable CLI entrypoint writing stdout to `out` and diagnostics to `err`, returning exit code.
pub fn run_cli_with_io(
    machines: &Path,
    argv: &[String],
    out: &mut dyn Write,
    err: &mut dyn Write,
    live_stdio: bool,
) -> u8 {
    let is_agent_cmd = exec::is_exec(argv) || cp::is_cp(argv);
    let is_lens_offline =
        matches!(argv, [a, b, ..] if a == "lens" && matches!(b.as_str(), "compare" | "image-diff"));
    if is_agent_cmd || matches!(argv.first().map(String::as_str), Some("mcp-agent")) {
        let _ = guesthouse_relay::signal::watch_for_end();
    }
    match run_with_exit(machines, argv, out, err, live_stdio) {
        Ok(code) => code,
        Err(problem @ Problem::Usage(_)) => {
            if is_agent_cmd && live_stdio {
                cp::write_bounded_stderr(&problem.to_string());
            } else {
                let _ = writeln!(err, "{problem}");
            }
            2
        }
        Err(problem) => {
            if is_agent_cmd {
                if live_stdio {
                    cp::write_bounded_stderr(&problem.to_string());
                } else {
                    let _ = writeln!(err, "{problem}");
                }
                guesthouse_guest_exec::ExecError::StartFailed.cli_exit_code()
            } else if is_lens_offline {
                let _ = writeln!(err, "{problem}");
                guesthouse_guest_exec::result::CLI_FAILED
            } else {
                let _ = writeln!(err, "{problem}");
                1
            }
        }
    }
}

/// Backwards-compatible wrapper used by existing unit tests.
pub fn run(machines: &Path, argv: &[String], out: &mut dyn Write) -> Result<(), Problem> {
    let mut err = io::sink();
    match run_with_exit(machines, argv, out, &mut err, false)? {
        0 => Ok(()),
        code => Err(Problem::Failed(format!("Command exited with status {code}."))),
    }
}

fn wants_json_generic(argv: &[String]) -> bool {
    match parse(argv) {
        Ok(cmd) => command_wants_json(&cmd),
        Err(_) => false,
    }
}

fn command_wants_json(cmd: &Command) -> bool {
    match cmd {
        Command::List { json }
        | Command::Status { json, .. }
        | Command::McpFolder { json, .. }
        | Command::Start { json, .. }
        | Command::Stop { json, .. }
        | Command::Pause { json, .. }
        | Command::Continue { json, .. }
        | Command::Off { json, .. }
        | Command::App { json, .. }
        | Command::New { json, .. }
        | Command::Remove { json, .. }
        | Command::Duplicate { json, .. }
        | Command::Export { json, .. }
        | Command::Import { json, .. }
        | Command::Snapshots { json, .. }
        | Command::TakeSnapshot { json, .. }
        | Command::GoBack { json, .. }
        | Command::DeleteSnapshot { json, .. }
        | Command::Show { json, .. }
        | Command::Set { json, .. }
        | Command::Forward { json, .. }
        | Command::Disk { json, .. }
        | Command::Idle { json, .. }
        | Command::Recipes { json }
        | Command::RunRecipe { json, .. }
        | Command::Lean { json, .. }
        | Command::ScanAll { json, .. }
        | Command::Usb { json, .. }
        | Command::Telemetry { json }
        | Command::CheckUpdate { json, .. } => *json,
        Command::Exec(req) => req.json,
        Command::Cp(req) => req.json,
        Command::Lens(req) => req.wants_json(),
        Command::Help
        | Command::McpScreen(_)
        | Command::McpAgent(_)
        | Command::Ssh { .. }
        | Command::Screen(_)
        | Command::Log { .. }
        | Command::ShowCommand(_) => false,
    }
}

/// Dispatches a `guesthouse-vm` invocation and returns the exit code.
pub fn run_with_exit(
    machines: &Path,
    argv: &[String],
    out: &mut dyn Write,
    err: &mut dyn Write,
    live_stdio: bool,
) -> Result<u8, Problem> {
    let command = parse(argv)?;
    match &command {
        Command::Exec(req) => return exec::run(machines, req, out, err, live_stdio),
        Command::Cp(req) => return cp::run(machines, req, out, err, live_stdio),
        Command::Lens(req) => return lens_tool::run(Some(machines), req, out, err),
        Command::McpAgent(name) => {
            mcp_agent::run(machines, name, out)?;
            return Ok(0);
        }
        _ => {}
    }
    let is_json = command_wants_json(&command);
    let mut sink = Output::new(is_json, out, err);
    let res = dispatch(machines, command, &mut sink);
    if let Err(Problem::Failed(ref message)) = res {
        sink.emit_failure_if_needed(message);
    }
    res.map(|()| 0)
}

fn dispatch(machines: &Path, command: Command, out: &mut Output<'_>) -> Result<(), Problem> {
    match command {
        Command::Exec(_) | Command::Cp(_) | Command::Lens(_) | Command::McpAgent(_) => {
            unreachable!("handled above")
        }
        Command::Help => writeln!(out.stdout(), "{USAGE}")?,
        Command::List { .. } => list_machines(machines, out)?,
        Command::McpScreen(name) => mcp_screen::run(machines, &find_machine(machines, &name)?)?,
        Command::McpFolder { machine, action, .. } => {
            let m = find_machine(machines, &machine)?;
            mcp_folder::run(machines, m, &action, out)?;
        }
        Command::Status { machine, .. } => show_status(machines, &find_machine(machines, &machine)?, out)?,
        Command::Start { machine, wait, .. } => {
            ops::start(machines, &find_machine(machines, &machine)?, wait, out)?
        }
        Command::Stop { machine, .. } => ops::stop(machines, &find_machine(machines, &machine)?, false, out)?,
        Command::Pause { machine, .. } => interact::pause(machines, &find_machine(machines, &machine)?, out)?,
        Command::Continue { machine, .. } => {
            interact::cont(machines, &find_machine(machines, &machine)?, out)?
        }
        Command::Off { machine, .. } => ops::stop(machines, &find_machine(machines, &machine)?, true, out)?,
        Command::Ssh { machine, user, port, command, force_tty } => {
            interact::ssh_cmd(
                machines,
                &find_machine(machines, &machine)?,
                user.as_deref(),
                port,
                force_tty,
                &command,
            )?;
        }
        Command::Screen(name) => {
            interact::screen_cmd(machines, &find_machine(machines, &name)?, out.stdout())?
        }
        Command::App { machine, program, start_menu, .. } => {
            interact::app_cmd(machines, &find_machine(machines, &machine)?, &program, start_menu, out)?;
        }
        Command::Log { machine, lines } => {
            show_log(machines, &find_machine(machines, &machine)?, lines, out.stdout())?
        }
        Command::ShowCommand(name) => show_command(machines, &find_machine(machines, &name)?, out.stdout())?,
        Command::New { name, options, .. } => settings::new_machine(machines, &name, &options, out)?,
        Command::Remove { machine, yes, .. } => {
            ops::remove(machines, &find_machine(machines, &machine)?, yes, out)?
        }
        Command::Duplicate { machine, name, throwaway, delete_when_stopped, .. } => {
            let m = find_machine(machines, &machine)?;
            ops::duplicate_machine(machines, &m, name.as_deref(), throwaway, delete_when_stopped, out)?;
        }
        Command::Export { machine, file, .. } => {
            ops::export_machine(machines, &find_machine(machines, &machine)?, &file, out)?
        }
        Command::Import { file, name, .. } => ops::import_machine(machines, &file, name.as_deref(), out)?,
        Command::Snapshots { machine, .. } => {
            ops::list_snapshots(machines, &find_machine(machines, &machine)?, out)?
        }
        Command::TakeSnapshot { machine, name, .. } => {
            ops::take_snapshot(machines, &find_machine(machines, &machine)?, &name, out)?;
        }
        Command::GoBack { machine, snapshot, yes, .. } => {
            ops::go_back(machines, &find_machine(machines, &machine)?, snapshot.as_deref(), yes, out)?;
        }
        Command::DeleteSnapshot { machine, snapshot, yes, .. } => {
            ops::delete_snapshot(machines, &find_machine(machines, &machine)?, &snapshot, yes, out)?;
        }
        Command::Show { machine, .. } => settings::show(&find_machine(machines, &machine)?, out)?,
        Command::Set { machine, key, value, .. } => {
            settings::set(machines, &find_machine(machines, &machine)?, &key, &value, out)?;
        }
        Command::Forward { machine, action, .. } => {
            settings::forward(machines, &find_machine(machines, &machine)?, &action, out)?;
        }
        Command::Disk { machine, action, .. } => {
            settings::disk(machines, &find_machine(machines, &machine)?, &action, out)?;
        }
        Command::Idle { machine, minutes, .. } => {
            ops::idle_check(machines, &find_machine(machines, &machine)?, minutes, out)?;
        }
        Command::Recipes { .. } => settings::list_recipes(machines, out)?,
        Command::RunRecipe { machine, .. } => {
            settings::run_recipe(machines, &find_machine(machines, &machine)?, out)?
        }
        Command::Lean { machine, .. } => ops::lean_apply(machines, &find_machine(machines, &machine)?, out)?,
        Command::ScanAll { machine, .. } => ops::scan_all(machines, &find_machine(machines, &machine)?, out)?,
        Command::Usb { action, .. } => ops::usb_cmd(machines, &action, out)?,
        Command::Telemetry { .. } => telemetry_cmd(machines, out)?,
        Command::CheckUpdate { nightly, .. } => check_update(nightly, out)?,
    }
    Ok(())
}

/// Finds a machine by exact ID or case-insensitive name.
pub(crate) fn find_machine(machines: &Path, name_or_id: &str) -> Result<Machine, Problem> {
    let listing = store::list(machines).map_err(|e| Problem::Failed(e.to_string()))?;
    if let Some(pos) = listing.machines.iter().position(|m| m.id == name_or_id) {
        return Ok(listing.machines.into_iter().nth(pos).expect("position valid"));
    }
    let matches: Vec<usize> = listing
        .machines
        .iter()
        .enumerate()
        .filter_map(|(i, m)| m.name.eq_ignore_ascii_case(name_or_id).then_some(i))
        .collect();
    match matches.len() {
        1 => Ok(listing.machines.into_iter().nth(matches[0]).expect("index valid")),
        0 => Err(Problem::Failed(format!("No machine named `{name_or_id}`."))),
        _ => Err(Problem::Failed(format!("Multiple machines match `{name_or_id}`; pass the machine ID."))),
    }
}

fn remote_view_json(machines: &Path, m: &Machine) -> Option<serde_json::Value> {
    if !m.remote_view {
        return None;
    }
    let run_dir = store::run_folder(machines, &m.id);
    let live = crate::process::read_file(&run_dir.join(crate::remote::PID_FILE))
        .is_some_and(|pid| crate::process::is_running(&pid));
    let (mut port, mut address, mut fingerprint) = (m.remote_port, None::<String>, None::<String>);
    if live && let Ok(log) = fs::read_to_string(run_dir.join(crate::remote::LOG_FILE)) {
        for line in log.lines().rev() {
            if let Some(crate::remote::LogEvent::Listening {
                port: listening_port, fingerprint: fp, ..
            }) = crate::remote::parse_line(line)
            {
                port = Some(listening_port);
                address = guesthouse_relay::lan_address().map(|ip| ip.to_string());
                fingerprint = Some(fp);
                break;
            }
        }
    }
    Some(json!({
        "port": port,
        "address": address,
        "fingerprint": fingerprint,
    }))
}

fn list_machines(machines: &Path, out: &mut Output<'_>) -> Result<(), Problem> {
    let listing = store::list(machines).map_err(|e| Problem::Failed(e.to_string()))?;
    if out.is_json() {
        let items: Vec<serde_json::Value> = listing
            .machines
            .iter()
            .map(|m| {
                let state = ops::status_state_label(machines, m);
                let remote = remote_view_json(machines, m);
                json!({
                    "id": m.id,
                    "name": m.name,
                    "os": m.kind,
                    "running": state.state.eq_ignore_ascii_case("running"),
                    "paused": state.state.eq_ignore_ascii_case("paused"),
                    "state": state.state,
                    "allow_mcp": m.allow_mcp,
                    "allow_mcp_exec": m.allow_mcp_exec,
                    "allow_mcp_admin": m.allow_mcp_admin,
                    "mcp_cp_max_mib": m.effective_mcp_cp_max_mib(),
                    "mcp_folders": mcp_folder::without_paths(m),
                    "remote_view": remote,
                })
            })
            .collect();
        return out.write_json(&serde_json::Value::Array(items));
    }
    if listing.machines.is_empty() {
        writeln!(out.stdout(), "No machines yet.")?;
        return Ok(());
    }
    for m in &listing.machines {
        let state = ops::status_state_label(machines, m);
        writeln!(out.stdout(), "{:<24} {:<16} {:<10} {}", m.name, m.id, m.kind, state.state)?;
    }
    for skipped in &listing.skipped {
        writeln!(out.stdout(), "Skipped {}: {}", skipped.folder, skipped.reason)?;
    }
    Ok(())
}

fn show_status(machines: &Path, machine: &Machine, out: &mut Output<'_>) -> Result<(), Problem> {
    let st = ops::status_state_label(machines, machine);
    let dns = crate::local_dns::machine_hostname(&machine.name);
    if out.is_json() {
        return out.write_json(&json!({
            "id": machine.id,
            "name": machine.name,
            "kind": machine.kind,
            "state": st.state,
            "running": st.state.eq_ignore_ascii_case("running"),
            "paused": st.state.eq_ignore_ascii_case("paused"),
            "folder": machine.folder,
            "disk": machine.disk,
            "cores": machine.cores,
            "memory_mb": machine.memory_mb,
            "local_dns": dns,
        }));
    }
    writeln!(out.stdout(), "Name:     {}", machine.name)?;
    writeln!(out.stdout(), "ID:       {}", machine.id)?;
    writeln!(out.stdout(), "Kind:     {}", machine.kind)?;
    writeln!(out.stdout(), "State:    {}", st.state)?;
    writeln!(out.stdout(), "Folder:   {}", machine.folder)?;
    writeln!(out.stdout(), "Disk:     {}", machine.disk)?;
    writeln!(out.stdout(), "Cores:    {}", machine.cores)?;
    writeln!(out.stdout(), "RAM:      {} MiB", machine.memory_mb)?;
    writeln!(out.stdout(), "LocalDNS: {dns}")?;
    Ok(())
}

fn show_log(machines: &Path, machine: &Machine, lines: usize, out: &mut dyn Write) -> Result<(), Problem> {
    let run_dir = store::run_folder(machines, &machine.id);
    let log_path = run_dir.join(crate::vmm::NATIVE_LOG_FILE);
    writeln!(out, "Log: {}", log_path.display())?;
    let Ok(contents) = fs::read_to_string(&log_path) else {
        writeln!(out, "(no log written yet)")?;
        return Ok(());
    };
    let collected: Vec<&str> = contents.lines().collect();
    let keep = if lines == 0 { DEFAULT_LOG_LINES } else { lines };
    let start = collected.len().saturating_sub(keep);
    for line in &collected[start..] {
        writeln!(out, "{line}")?;
    }
    Ok(())
}

fn shell_quote(arg: &str) -> String {
    if !arg.is_empty() && arg.chars().all(|c| c.is_ascii_alphanumeric() || "/._-=:,@+".contains(c)) {
        arg.to_owned()
    } else {
        format!("'{}'", arg.replace('\'', "'\"'\"'"))
    }
}

fn find_share_program() -> Option<std::path::PathBuf> {
    let exe_dir = std::env::current_exe().ok().and_then(|p| p.parent().map(Path::to_path_buf));
    if crate::environment::isolated() {
        let local = exe_dir?.join(guesthouse_share_core::SHARE_PROGRAM);
        return local.is_file().then_some(local);
    }
    for candidate in [
        exe_dir.map(|d| d.join(guesthouse_share_core::SHARE_PROGRAM)),
        Some(
            std::path::PathBuf::from("/Applications/Guesthouse.app/Contents/MacOS")
                .join(guesthouse_share_core::SHARE_PROGRAM),
        ),
        Some(
            std::path::PathBuf::from("/Applications/Guesthouse.app/Contents/Helpers")
                .join(guesthouse_share_core::SHARE_PROGRAM),
        ),
    ]
    .into_iter()
    .flatten()
    {
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    let bundled = std::path::PathBuf::from("/Applications/Guesthouse.app/Contents/MacOS")
        .join(guesthouse_share_core::SHARE_PROGRAM);
    let places = crate::tools::Places::on_this_mac(crate::tools::Tool::Share, None, Some(bundled), false);
    crate::tools::locate(crate::tools::Tool::Share, &places).ok().map(|f| f.path)
}

fn populate_share_for_command(
    machines: &Path,
    machine: &Machine,
    launch: &mut launch::Launch,
) -> Result<(), Problem> {
    if launch.shared_folder.is_some() {
        return Ok(());
    }
    let Some(folder) = machine.shared_folder.as_deref().filter(|p| !p.is_empty()) else {
        return Ok(());
    };
    let all = store::list(machines)
        .map(|listing| listing.machines)
        .map_err(|e| Problem::Failed(format!("Cannot check machine disks before sharing: {e}")))?;
    if let Some(problem) = crate::share::share_problem(machines.parent(), &all, folder) {
        return Err(Problem::Failed(problem));
    }
    let way = match launch.kind.as_str() {
        launch::LINUX => {
            let cache_ms = if machine.shared_folder_virtiofs {
                machine.shared_folder_virtiofs_cache_ms
            } else {
                store::DEFAULT_VIRTIOFS_CACHE_MS
            };
            launch::ShareWay::VirtioFs {
                project_files: machine.shared_folder_project_files,
                cache_ms,
                iothread: true,
            }
        }
        _ if machine.shared_folder_virtiofs => {
            return Err(Problem::Failed("VirtIO-FS requires a Linux guest.".into()));
        }
        launch::WINDOWS => {
            let Some(program) = find_share_program() else { return Ok(()) };
            let Ok(key) = crate::share::share_key(Path::new(&machine.folder)) else { return Ok(()) };
            launch::ShareWay::WebDav { program, key, socket: false, folders: vec![] }
        }
        _ => return Ok(()),
    };
    let is_virtiofs = matches!(way, launch::ShareWay::VirtioFs { .. });
    launch.shared_folder = Some(launch::SharedFolder {
        path: if is_virtiofs {
            machine.virtiofs_path_or_resolve(folder).map_err(Problem::Failed)?
        } else {
            folder.into()
        },
        read_only: machine.shared_folder_read_only,
        quarantine: machine.share_quarantine,
        way,
    });
    if is_virtiofs {
        launch.bus_services.fs = true;
    }
    Ok(())
}

fn show_command(machines: &Path, machine: &Machine, out: &mut dyn Write) -> Result<(), Problem> {
    let mut launch = machine
        .launch
        .clone()
        .ok_or_else(|| Problem::Failed(format!("{} has no launch configuration.", machine.name)))?;
    populate_share_for_command(machines, machine, &mut launch)?;
    let args = crate::vmm::native::command_args(
        &launch,
        &launch.run_dir,
        launch.bus_fs_bin.as_deref(),
        launch.bus_services,
    );
    if machine.require_confinement && !args.windows(2).any(|w| w == ["--require-sandbox", "1"]) {
        return Err(Problem::Failed(
            "This machine requires hypervisor confinement (require_confinement=true) and needs \
             agent-managed helpers; start it with `guesthouse-vm start` instead."
                .into(),
        ));
    }
    let quoted: Vec<String> = args.into_iter().map(|a| shell_quote(&a)).collect();
    writeln!(out, "{} \\", crate::vmm::NATIVE_VMM_BINARY)?;
    for (idx, arg) in quoted.iter().enumerate() {
        let suffix = if idx + 1 == quoted.len() { "" } else { " \\" };
        writeln!(out, "  {arg}{suffix}")?;
    }
    Ok(())
}

fn telemetry_cmd(machines: &Path, out: &mut Output<'_>) -> Result<(), Problem> {
    let snap = telemetry::collect(machines).map_err(Problem::Failed)?;
    if out.is_json() {
        let machines_json: Vec<serde_json::Value> = snap
            .machines
            .iter()
            .map(|m| {
                json!({
                    "id": m.id,
                    "name": m.name,
                    "kind": m.kind,
                    "running": m.running,
                    "allocated_memory_mb": m.allocated_memory_mb,
                    "guest_ram_resident_bytes": m.guest_ram_resident_bytes,
                    "resident_memory_bytes": m.resident_memory_bytes,
                    "phys_footprint_bytes": m.phys_footprint_bytes,
                    "graphics_memory_bytes": m.graphics_memory_bytes,
                    "frames_published": m.frames_published,
                })
            })
            .collect();
        return out.write_json(&json!({
            "host_cpu_count": snap.host_cpu_count,
            "host_total_memory_bytes": snap.host_total_memory_bytes,
            "host_available_memory_bytes": snap.host_available_memory_bytes,
            "total_guest_allocated_mb": snap.total_guest_allocated_mb,
            "total_guest_resident_bytes": snap.total_guest_resident_bytes,
            "machines": machines_json,
        }));
    }
    write_telemetry(&snap, out.stdout())?;
    Ok(())
}

fn write_telemetry(snap: &telemetry::TelemetrySnapshot, out: &mut dyn Write) -> io::Result<()> {
    let gib = |b: u64| b as f64 / (1024.0 * 1024.0 * 1024.0);
    writeln!(
        out,
        "Host: {} CPUs, {:.1} / {:.1} GiB available",
        snap.host_cpu_count,
        gib(snap.host_available_memory_bytes),
        gib(snap.host_total_memory_bytes)
    )?;
    let running: Vec<_> = snap.machines.iter().filter(|m| m.running).collect();
    let read: Vec<u64> = running.iter().filter_map(|m| m.guest_ram_resident_bytes).collect();
    write!(out, "VMs:  {} MiB allocated", snap.total_guest_allocated_mb)?;
    if !read.is_empty() || running.is_empty() {
        write!(out, ", {:.2} GiB guest RAM resident", gib(read.iter().sum()))?;
    }
    match running.len() - read.len() {
        0 => writeln!(out)?,
        unread => writeln!(out, ", guest RAM of {unread} not read")?,
    }
    let mut has_process_line = false;
    for m in &snap.machines {
        let state = if m.running { "running" } else { "off" };
        write!(out, "  {:<24} {:<8} {} MiB", m.name, state, m.allocated_memory_mb)?;
        match m.guest_ram_resident_bytes {
            Some(bytes) => write!(out, "  {:.2} GiB guest RAM resident", gib(bytes))?,
            None if m.running => write!(out, "  guest RAM not read")?,
            None => {}
        }
        writeln!(out)?;
        let process: Vec<String> =
            [(m.resident_memory_bytes, "VMM RSS"), (m.phys_footprint_bytes, "VMM footprint")]
                .into_iter()
                .filter_map(|(bytes, label)| Some(format!("{:.2} GiB {label}*", gib(bytes?))))
                .collect();
        if !process.is_empty() {
            writeln!(out, "  {:<24} process: {}", "", process.join(", "))?;
            has_process_line = true;
        }
    }
    if has_process_line {
        writeln!(
            out,
            "* macOS can count guest RAM twice here, so more than a VM is set to have is not by itself a leak."
        )?;
    }
    Ok(())
}

fn running_version() -> String {
    let plist = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent()?.parent().map(|contents| contents.join("Info.plist")))
        .filter(|plist| plist.is_file());
    plist
        .and_then(|plist| {
            let out = crate::environment::Child::Tool
                .command("/usr/libexec/PlistBuddy")
                .args(["-c", "Print :CFBundleShortVersionString"])
                .arg(plist)
                .output()
                .ok()?;
            let version = String::from_utf8_lossy(&out.stdout).trim().to_owned();
            (out.status.success() && !version.is_empty()).then_some(version)
        })
        .unwrap_or_else(|| env!("CARGO_PKG_VERSION").to_owned())
}

fn check_update(nightly: bool, out: &mut Output<'_>) -> Result<(), Problem> {
    let version = running_version();
    let nightly = nightly || updates::is_nightly_version(&version);
    let json_text = updates::check(&version, nightly);
    let parsed: serde_json::Value =
        serde_json::from_str(&json_text).map_err(|e| Problem::Failed(e.to_string()))?;
    if out.is_json() {
        return out.write_json(&json!({
            "current_version": version,
            "nightly": nightly,
            "state": parsed["state"],
            "version": parsed["version"],
            "where": parsed["where"],
        }));
    }
    match parsed["state"].as_str() {
        Some("newer") => writeln!(
            out.stdout(),
            "Update available: {} ({})",
            parsed["version"].as_str().unwrap_or(""),
            parsed["where"].as_str().unwrap_or(updates::WEBSITE)
        )?,
        Some("latest") => writeln!(out.stdout(), "Guesthouse {version} is up to date.")?,
        _ => writeln!(out.stdout(), "Could not determine whether a newer version is available.")?,
    }
    Ok(())
}

#[cfg(test)]
mod mcp_lens_tests;
#[cfg(test)]
mod mcp_stdin_folder_tests;
#[cfg(test)]
mod mcp_tests;
#[cfg(test)]
mod tests;
