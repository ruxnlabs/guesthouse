// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! `guesthouse-vm`: headless CLI for managing Guesthouse machines on macOS.

pub mod args;
mod interact;
mod mcp_screen;
mod ops;
mod settings;

use crate::launch;
use crate::store::{self, Machine};
use crate::{telemetry, updates};
use args::{Command, parse};
use std::fmt;
use std::fs;
use std::io::{self, Write};
use std::path::Path;

const DEFAULT_LOG_LINES: usize = 40;

pub const USAGE: &str = "usage: guesthouse-vm COMMAND [ARGS]

  list [--json]              list machines and current run states
  status MACHINE             detailed state of one machine
  start MACHINE [--no-wait]  start a machine via the agent or detached
  stop MACHINE               ask guest to shut down and wait
  pause MACHINE              pause a running machine
  continue MACHINE           resume a paused machine
  off MACHINE                power off (VMM quit + SIGTERM fallback)
  ssh MACHINE [--user U] [--port P] [-- ARGS...]
                             connect to a running machine over SSH (auto-forwards port 22)
  shell MACHINE [--user U] [--port P] [-- ARGS...]
                             open an interactive shell in a running machine over SSH
  exec MACHINE [--cwd DIR] [--timeout SECS] [--] COMMAND [ARGS...]
                             run a command in a running guest over the guest channel
  screen MACHINE             open or focus the screen viewer for a running machine
  app MACHINE PROGRAM [--start-menu]
                             open a program in a running guest
  log MACHINE [--lines N]    print VMM log tail
  command MACHINE            print the VMM command line
  new NAME --disk-image IMG --code CODE --vars VARS [--cores N] [--ram GIB]
                             [--disk-folder PATH] [--kind windows|linux]
                             [--set-up-for RECIPE] [--skip-scanning on|off] [--yes]
  recipes                    list available shipped and user recipes
  recipe MACHINE             run a machine's chosen recipe on a running guest
  remove MACHINE --yes       delete a stopped machine folder
  duplicate MACHINE [--name NAME] [--throwaway [--delete-when-stopped]]
  export MACHINE FILE        export a stopped machine to .guesthouse archive
  import FILE [--name NAME]  import a .guesthouse archive

  snapshots MACHINE          list snapshots
  take-snapshot MACHINE NAME take a new snapshot
  go-back MACHINE [SNAP] --yes
                             restore a snapshot (default: latest auto-snapshot)
  delete-snapshot MACHINE SNAP --yes

  show MACHINE               show saved settings
  allow-mcp                  (via set MACHINE allow-mcp on|off)
  mcp-screen MACHINE         local stdio screenshot & input handler for ruxn-mcp
  set MACHINE KEY VALUE      cores, ram, network, bridge, mac, sound, start-with-pc,
                             auto-snapshot, throwaway, share, share-read-only,
                             share-virtiofs, share-project-files, share-cache-ms,
                             system-disk-virtio, vmm, tpm, secure-boot,
                             remote-desktop, ssh, allow-mcp, allow-mcp-exec,
                             disk-flush, pause-on-sleep
  set MACHINE tso on|off|auto
                             a Linux or Windows VM's processors in x86's memory
                             ordering, from its next start (auto is off)
  set MACHINE nested on|off|default
                             opt-in nested virtualization for a Linux VM, from its
                             next start (default is off)
  set MACHINE pause-on-sleep on|off
                             pause on Mac sleep and resume on wake (default off)
  set MACHINE on-close default|keep|pause|shutdown
  set MACHINE clipboard-to-guest off|command|automatic (default while sharing is on)
  set MACHINE KEY on|off     clipboard, clipboard-to-mac, clipboard-plain-text,
                             clipboard-files-to-guest, clipboard-files-to-mac,
                             clipboard-drag-to-guest, clipboard-drag-to-mac
  set MACHINE disk-flush full|fsync|none
                             default fsync. none ignores flushes and risks data loss
  forward MACHINE list|auto|add|remove [tcp|udp HOST GUEST]
  disk MACHINE list|add GIB [--folder PATH]|attach PATH|grow GIB|remove N [--delete]
  disk MACHINE controller N nvme|virtio-blk|virtio-blk-iothread
                             stopped Linux guest, extra disk number from disk list

  idle MACHINE               check guest CPU and session activity
  lean MACHINE               apply Lean Windows debloat to a running guest
  scan-all MACHINE           clear Defender folder exclusions
  usb list [MACHINE]         list host USB devices and attachment state
  usb attach|detach MACHINE ID
  telemetry                  show host memory and the guest RAM each running VM holds
  check-update [--nightly]   check for newer Guesthouse releases

For Linux VirtIO-FS, shut down, choose a share, set share-read-only on, then
share-virtiofs on to enable directory-pinned write, project-file, and cache
controls. Legacy Linux shares also run over VirtIO-FS automatically. Only set
share-read-only off to allow changes and deletions in that folder. While shut
down, set share-project-files on|off independently. Turning it on exposes all
dotfiles, including .env and .git, to the guest. With write access the guest
can change Git configuration, hooks, owner permissions and timestamps. Choosing
a folder or turning share-virtiofs off restores Read Only and turns off Project
Files.

MACHINE may be a machine ID or name (case-insensitive).";

/// CLI error distinguishing argument syntax problems from operational failures.
#[derive(Debug, PartialEq, Eq)]
pub enum Problem {
    Usage(String),
    Failed(String),
}

impl fmt::Display for Problem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Problem::Usage(msg) => writeln!(f, "{msg}\n\n{USAGE}"),
            Problem::Failed(msg) => write!(f, "{msg}"),
        }
    }
}

impl From<io::Error> for Problem {
    fn from(error: io::Error) -> Self {
        Problem::Failed(error.to_string())
    }
}

/// Executes a `guesthouse-vm` invocation against `machines`, writing output to `out`.
pub fn run(machines: &Path, argv: &[String], out: &mut dyn Write) -> Result<(), Problem> {
    match parse(argv)? {
        Command::Help => writeln!(out, "{USAGE}")?,
        Command::List { json } => list_machines(machines, json, out)?,
        Command::McpScreen(name) => mcp_screen::run(machines, &find_machine(machines, &name)?)?,
        Command::Status(name) => show_status(machines, &find_machine(machines, &name)?, out)?,
        Command::Start { machine, wait } => {
            ops::start(machines, &find_machine(machines, &machine)?, wait, out)?
        }
        Command::Stop(name) => ops::stop(machines, &find_machine(machines, &name)?, false, out)?,
        Command::Pause(name) => interact::pause(machines, &find_machine(machines, &name)?, out)?,
        Command::Continue(name) => interact::cont(machines, &find_machine(machines, &name)?, out)?,
        Command::Off(name) => ops::stop(machines, &find_machine(machines, &name)?, true, out)?,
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
        Command::Exec { machine, cwd, timeout_secs, argv } => {
            interact::exec_cmd(
                machines,
                &find_machine(machines, &machine)?,
                &argv,
                cwd.as_deref(),
                timeout_secs,
                out,
            )?;
        }
        Command::Screen(name) => interact::screen_cmd(machines, &find_machine(machines, &name)?, out)?,
        Command::App { machine, program, start_menu } => {
            interact::app_cmd(machines, &find_machine(machines, &machine)?, &program, start_menu, out)?;
        }
        Command::Log { machine, lines } => {
            show_log(machines, &find_machine(machines, &machine)?, lines, out)?
        }
        Command::ShowCommand(name) => show_command(machines, &find_machine(machines, &name)?, out)?,
        Command::New { name, options } => settings::new_machine(machines, &name, &options, out)?,
        Command::Remove { machine, yes } => {
            ops::remove(machines, &find_machine(machines, &machine)?, yes, out)?
        }
        Command::Duplicate { machine, name, throwaway, delete_when_stopped } => {
            let m = find_machine(machines, &machine)?;
            ops::duplicate_machine(machines, &m, name.as_deref(), throwaway, delete_when_stopped, out)?;
        }
        Command::Export { machine, file } => {
            ops::export_machine(machines, &find_machine(machines, &machine)?, &file, out)?;
        }
        Command::Import { file, name } => ops::import_machine(machines, &file, name.as_deref(), out)?,
        Command::Snapshots(name) => ops::list_snapshots(machines, &find_machine(machines, &name)?, out)?,
        Command::TakeSnapshot { machine, name } => {
            ops::take_snapshot(machines, &find_machine(machines, &machine)?, &name, out)?;
        }
        Command::GoBack { machine, snapshot, yes } => {
            ops::go_back(machines, &find_machine(machines, &machine)?, snapshot.as_deref(), yes, out)?;
        }
        Command::DeleteSnapshot { machine, snapshot, yes } => {
            ops::delete_snapshot(machines, &find_machine(machines, &machine)?, &snapshot, yes, out)?;
        }
        Command::Show(name) => settings::show(&find_machine(machines, &name)?, out)?,
        Command::Set { machine, key, value } => {
            settings::set(machines, &find_machine(machines, &machine)?, &key, &value, out)?;
        }
        Command::Forward { machine, action } => {
            settings::forward(machines, &find_machine(machines, &machine)?, &action, out)?;
        }
        Command::Disk { machine, action } => {
            settings::disk(machines, &find_machine(machines, &machine)?, &action, out)?;
        }
        Command::Idle { machine, minutes } => {
            ops::idle_check(machines, &find_machine(machines, &machine)?, minutes, out)?;
        }
        Command::Recipes => settings::list_recipes(machines, out)?,
        Command::RunRecipe(name) => settings::run_recipe(machines, &find_machine(machines, &name)?, out)?,
        Command::Lean(name) => ops::lean_apply(machines, &find_machine(machines, &name)?, out)?,
        Command::ScanAll(name) => ops::scan_all(machines, &find_machine(machines, &name)?, out)?,
        Command::Usb(action) => ops::usb_cmd(machines, &action, out)?,
        Command::Telemetry => telemetry_cmd(machines, out)?,
        Command::CheckUpdate { nightly } => check_update(nightly, out)?,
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

fn list_machines(machines: &Path, json: bool, out: &mut dyn Write) -> Result<(), Problem> {
    let listing = store::list(machines).map_err(|e| Problem::Failed(e.to_string()))?;
    if json {
        let items: Vec<serde_json::Value> = listing
            .machines
            .iter()
            .map(|m| {
                let state = ops::status_state_label(machines, m);
                let remote = m.remote_view.then(|| serde_json::json!({ "port": m.remote_port }));
                serde_json::json!({
                    "id": m.id,
                    "name": m.name,
                    "os": m.kind,
                    "running": state.state.eq_ignore_ascii_case("running"),
                    "state": state.state,
                    "allow_mcp": m.allow_mcp,
                    "allow_mcp_exec": m.allow_mcp_exec,
                    "remote_view": remote,
                })
            })
            .collect();
        writeln!(out, "{}", serde_json::to_string(&items).map_err(|e| Problem::Failed(e.to_string()))?)?;
        return Ok(());
    }
    if listing.machines.is_empty() {
        writeln!(out, "No machines yet.")?;
        return Ok(());
    }
    for m in &listing.machines {
        let state = ops::status_state_label(machines, m);
        writeln!(out, "{:<24} {:<16} {:<10} {}", m.name, m.id, m.kind, state.state)?;
    }
    for skipped in &listing.skipped {
        writeln!(out, "Skipped {}: {}", skipped.folder, skipped.reason)?;
    }
    Ok(())
}

fn show_status(machines: &Path, machine: &Machine, out: &mut dyn Write) -> Result<(), Problem> {
    let st = ops::status_state_label(machines, machine);
    writeln!(out, "Name:     {}", machine.name)?;
    writeln!(out, "ID:       {}", machine.id)?;
    writeln!(out, "Kind:     {}", machine.kind)?;
    writeln!(out, "State:    {}", st.state)?;
    writeln!(out, "Folder:   {}", machine.folder)?;
    writeln!(out, "Disk:     {}", machine.disk)?;
    writeln!(out, "Cores:    {}", machine.cores)?;
    writeln!(out, "RAM:      {} MiB", machine.memory_mb)?;
    writeln!(out, "LocalDNS: {}", crate::local_dns::machine_hostname(&machine.name))?;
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
            // Auto-promote legacy Linux 9p configurations to VirtIO-FS, matching the agent.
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
            // A standalone VMM command has no agent to run a socket server.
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
        launch.kosm_bus_services.fs = true;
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
        launch.kosm_fs_bin.as_deref(),
        launch.kosm_bus_services,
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

fn telemetry_cmd(machines: &Path, out: &mut dyn Write) -> Result<(), Problem> {
    let snap = telemetry::collect(machines).map_err(Problem::Failed)?;
    write_telemetry(&snap, out)?;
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

/// The version of the app this program is in (`Contents/Helpers/guesthouse-vm` in `Guesthouse.app`),
/// from its `Info.plist`; this crate's own version when it runs outside an app.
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

fn check_update(nightly: bool, out: &mut dyn Write) -> Result<(), Problem> {
    let version = running_version();
    // A nightly looks for nightlies whether or not --nightly was given, as the app does.
    let nightly = nightly || updates::is_nightly_version(&version);
    let json = updates::check(&version, nightly);
    let parsed: serde_json::Value =
        serde_json::from_str(&json).map_err(|e| Problem::Failed(e.to_string()))?;
    match parsed["state"].as_str() {
        Some("newer") => writeln!(
            out,
            "Update available: {} ({})",
            parsed["version"].as_str().unwrap_or(""),
            parsed["where"].as_str().unwrap_or(updates::WEBSITE)
        )?,
        Some("latest") => writeln!(out, "Guesthouse {version} is up to date.")?,
        _ => writeln!(out, "Could not determine whether a newer version is available.")?,
    }
    Ok(())
}

#[cfg(test)]
mod tests;
