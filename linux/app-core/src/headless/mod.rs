//! `guesthouse-vm`: the machines from a terminal, with no window. It does what the app's buttons do, by
//! the same calls, so a machine started here is the app's to stop and the other way round.

mod app;
mod apps_page;
mod args;
mod awaited;
mod backend;
mod change;
mod copies;
pub mod cp;
mod disks;
mod drive;
pub mod exec;
mod host_ram;
mod idle;
mod json_out;
mod make;
mod mcp_agent;
mod mcp_down;
mod mcp_files;
mod mcp_folder;
mod mcp_forwarded;
pub(crate) mod mcp_frames;
mod mcp_guest;
mod mcp_pair;
mod mcp_pointer;
mod mcp_run;
mod mcp_screen;
mod mcp_tries;
mod open;
mod pause;
mod pci;
mod pick;
mod plain;
mod plugins;
mod programs;
mod recipes;
mod setup;
mod share;
mod show;
mod snapshots;
mod standalone;
mod steps;
#[cfg(test)]
mod tests;
mod windows;

use crate::context::Context;
use crate::failure::{Failure, Result};
use crate::log::read_log;
use crate::machine::{Kind, Machine, load_all};
use crate::network::{self, InUse};
use crate::network_settings::network_in_use;
use crate::setup::checks::machine_gpu_warning;
use crate::slots;
use crate::tasks::{State, Status, launch_if, status, status_after, still_working};
use args::{Command, Parsed, parse};
use json_out::{Output, non_empty};
use pick::find;
use serde_json::{Value, json};
use std::fmt;
use std::io::{self, Write};
use std::time::Duration;
use steps::Steps;

pub use apps_page::look;
pub use open::{
    Opened, Opening, StartViewer, ViewerProcess, open_program, open_staged, runs, turn_on, wait_screen_closed,
};

/// How often a running task is looked at.
const POLL: Duration = Duration::from_millis(300);
const LOG_LINES: usize = 40;

pub const USAGE: &str = "usage: guesthouse-vm COMMAND [MACHINE]

  list [--json]              each machine and what it is doing
  plugins list [MACHINE] [--json]
                             the plugins on this PC, and with a machine, whether each is on for it
                             and how it runs
  plugins install ZIP_OR_FOLDER
                             install or replace a plugin from a ZIP or folder
  plugins enable MACHINE PLUGIN [--yes --sha256 HASH]
                             turn a plugin on for a machine. It says what the plugin asks for and
                             the SHA-256 of its folder, and goes ahead only with --yes and that
                             SHA-256. A running machine starts it at once
  plugins disable MACHINE PLUGIN
                             turn it off for the machine, which ends it if the machine runs
  plugins set MACHINE PLUGIN KEY VALUE
                             set one of a plugin's settings, for the machine or for every machine
                             as the setting says. A running machine's plugin is told at once
  plugins remove PLUGIN [--yes]
                             take one of your plugins off every machine and delete it
  plugins logs MACHINE PLUGIN
                             where the plugin's program writes on a machine, and the end of it
  status MACHINE             one machine in full
  start MACHINE [--no-wait]  start it, saying each step until it is ready
  stop MACHINE               ask the guest to shut down, and wait for it
  off MACHINE [--lease LEASE]
                             cut the power, as Force Off does. With --lease only of the copy that
                             has that lease
  pause MACHINE              hold a running machine where it is. The video memory of a Windows machine
                             moves into this PC's RAM meanwhile, if there is room
  continue MACHINE           let a paused machine go on
  log MACHINE                where the log is, and the end of it
  command MACHINE            what would start it beside your own QEMU or libvirt, printed
  exec MACHINE [--timeout DUR] [--cwd DIR] [--env K|K=V]... [--admin|--desktop]
       [--stdin] [--lens [auto|on|off]] [--lens-pdb-path PATH]... [--wait [DUR]] [--json]
       -- CMD [ARGS...]
                             run a command in a running guest without a shell, streaming its output
                             or returning one JSON object with --json. --stdin streams standard input
                             to the command (without it, the command gets immediate EOF). Pass --env K
                             to take the value from this environment (use this for secrets). --desktop
                             runs it as a program of the user's desktop, and --wait waits for the
                             agent of a machine that is starting, for 2 minutes at most unless told.
                             --lens has a Windows guest say why the command crashed, hung or drew
                             slowly, with names from the .pdb files that --lens-pdb-path names
  cp [-r|-R|--recursive] SRC DST [--wait [DUR]] [--json]
                             copy one file, or with -r a directory tree over agent.sock v2, to or
                             from a running guest (MACHINE:PATH on one side, a path on this PC on
                             the other), or return one JSON object with --json
  snapshots MACHINE          its snapshots, and which ones Guesthouse took by itself
  take-snapshot MACHINE NAME keep its disk and firmware settings as they are now, by that name
  go-back MACHINE [SNAPSHOT] [--yes]
                             back to a snapshot, by its name or its tag, or with none after a
                             start that failed, back to the one taken before it
  delete-snapshot MACHINE SNAPSHOT [--yes]
                             delete a snapshot, by its name or its tag
  idle MACHINE [--minutes N] read how busy a running machine is, and say if it would count as
                             idle. It changes nothing
  windows MACHINE [--json]   the app windows of a running Windows guest that has app-windows on, a
                             line each, or with --json the helper's own layout. If the helper in the
                             guest is not running, it is started for the look and ended after
  app MACHINE PROGRAM [--start-menu]
                             start a program in a running Windows guest that has app-windows on, by
                             its path or name in the guest, such as C:\\Windows\\notepad.exe, or with
                             --start-menu by the id of a Start menu program from apps. The helper is
                             started if it is not running, and left running. guesthouse --app
                             MACHINE PROGRAM does this and the rest in one step: it starts the
                             machine if it is off and opens the window viewer
  apps MACHINE               the Start menu programs of a running Windows guest that has app-windows
                             on. Store apps such as Notepad and Calculator are not in it, and are
                             started by name or path
  launcher MACHINE list|add PROGRAM|remove PROGRAM
                             the machine's programs in this desktop's menu, one entry each, which
                             start with guesthouse --app. add takes a Start menu id or name, or a
                             program's path or name. The entries go when the machine is removed
  allow-mcp                  (via set MACHINE allow-mcp on|off)
  mcp-screen MACHINE         local stdio screenshot & input handler for ruxn-mcp
  mcp-agent MACHINE          runs one command or copies one file for ruxn-mcp, as far as the
                             machine's settings allow: a line of JSON on its input asks, and a line
                             of JSON answers. Closing its input cancels what still runs
  mcp-folder MACHINE list|add NAME PATH read|write|read-write [--hidden]|remove NAME [--json]
                             the folders of this PC that ruxn-mcp may copy files from (read) or to
                             (write) for a machine. It is told their names, never their paths.
                             Hidden names (starting with .) are refused unless --hidden is given
  mcp-pair MACHINE [SECONDS] open pairing for a machine whose remote view is on, for ruxn-mcp: a
                             line of JSON for each change, and accept, decline or close on its
                             input. It stays until the pairing is over
  share                      how each card with a running machine is shared, as the library
                             page shows it. It changes nothing
  host-ram [desktop|server]  how much RAM this PC keeps from its machines: a quarter with at least
                             6 GiB as a desktop, which it is until told otherwise, or a tenth with
                             at least 3 GiB as a server that only runs machines. With no word it
                             says which it is

  new NAME --iso PATH [--kind windows|ubuntu|plain] [--disk GIB] [--disk-folder PATH]
                             [--cores N] [--ram GIB] [--user NAME] [--amd-card PCI]
                             [--amd-driver PATH] [--intel-driver PATH]
                             [--remote-desktop on|off] [--ssh on|off]
                             [--set-up-for RECIPE [--yes]] [--lean on|off]
                             [--skip-scanning on|off] [--windows-server-index INDEX]
                             [--backend native|qemu]
                             --windows-server-index opts into experimental GPU-PV for a specific
                             x64 Windows Server 2025 Desktop Experience image (Standard or Datacenter).
                             Use media that installs without a product key. GPU support is unverified.
                             --backend native creates a raw disk for guesthouse-vmm.
                             Windows normally installs on QEMU and switches without copying the disk.
                             On x86-64 set GUESTHOUSE_VMM_WINDOWS_INSTALL=direct for an experimental
                             native install with the Hyper-V network card. Older Guesthouse versions
                             can't read this machine's settings, even after a switch to QEMU.
                             On x86-64, Ubuntu Server installs and starts on the chosen backend.
                             Choose it when making the machine. QEMU uses BIOS, native uses UEFI.
  new NAME --kind macos [--disk GIB] [--cores N] [--ram GIB]
  new NAME --kind android [--iso IMAGE] [--play on|off] [--disk GIB] [--cores N] [--ram GIB]
  install MACHINE [--no-wait]
                             run the install of a Windows or Ubuntu machine
  remove MACHINE [--yes] [--lease LEASE]
                             delete it, or forget it if its disk is elsewhere. With --lease only
                             the copy that has that lease
  recipes                    the recipes a machine can be set up for
  recipe MACHINE [--no-wait] run a machine's recipe steps again, in the running guest
  duplicate MACHINE [--name NAME] [--throwaway [--delete-when-stopped] [--lease new|LEASE]]
                             [--no-wait]
                             a copy of a machine that is off, with its own disk.
                             A throwaway starts clean each time, and one made with
                             --delete-when-stopped is deleted once it has run and stopped.
                             --lease is for a program that makes a copy for itself: off, remove and
                             set of cores, ram and vram take the lease, and do nothing once somebody
                             has the copy to keep
  refresh-clean MACHINE      for a throwaway that is off: start it once with its changes kept, so
                             the start brings NVIDIA's driver in it up to this PC's, shut it down,
                             and make that its clean state. If that fails, the old one stays
  export MACHINE FILE [--no-wait]
                             the machine in one file, for Guesthouse on another PC
  import FILE [--name NAME]  a machine from such a file
  lean MACHINE [--no-wait]   take out again what lean Windows takes out, in the running guest
  scan-all MACHINE [--no-wait]
                             have Defender scan the folders it was told to leave out again

  show MACHINE               its settings
  set MACHINE SETTING VALUE  cores, ram, profile, vram, screen, refresh, network, passt, bridge,
                             only-through, dns, sound, microphone, share, window-speed, dlss,
                             start-unjailed, remote-desktop, ssh,
                             app-windows, remote-view, stream-clocks, auto-snapshot,
                             start-snapshots, share-read-only, iso, throwaway, vendor-id,
                             backing-files, allow-mcp, allow-mcp-exec, allow-mcp-admin,
                             mcp-cp-max-mib, virtio-net, netvsp, virtio-disk, backend, on-close,
                             pause-on-sleep, idle-action, idle-minutes, system-drive
                             ram takes a size in GiB or auto for installed Windows guests. profile
                             sets cores, RAM and pinning together: light, balanced or gaming.
                             allow-mcp-exec lets ruxn-mcp run commands in the guest and
                             allow-mcp-admin lets them ask for administrator rights, both only with
                             allow-mcp on. mcp-cp-max-mib is the largest file it may copy, from 1 to
                             512 MiB, or default for 64.
                             only-through is an interface's name, such as wg0, or off. dns is an
                             IPv4 address, or auto. iso is an ISO path, or none. stream-clocks holds
                             an NVIDIA card's memory clock up during remote view: on or off.
                             start-snapshots takes off or a count of pre-start snapshots to keep.
                             backing-files records the backing chain of a hand-built qcow2 disk, or
                             none. vendor-id takes retry: a Windows machine kept on Microsoft's
                             vendor ID has its card maker's tried again at the next start. on-close
                             is what happens to the machine when its window or the app closes:
                             default, keep, pause or shutdown. pause-on-sleep on pauses it while this
                             PC sleeps, if the app is open. idle-action is what happens to a Windows
                             machine nobody has used for idle-minutes (5 to 1440): off, pause or
                             shutdown. system-drive has a Windows machine that is off start from a
                             whole drive of this PC, by its name in /dev/disk/by-id or a path to it,
                             or none for its image. virtio-net retry clears a failed virtio-net move
                             on Windows so the next QEMU start tries again. netvsp on uses the
                             Hyper-V network card and Hyper-V settings on the native backend
                             (x86-64, for Windows or a plain Windows VM without GPU-PV). virtio-disk
                             off has a Windows machine's next start move its disk from virtio to
                             NVMe, which a change of its backend needs. set MACHINE backend
                             native|qemu also accepts --keep-old
  backend MACHINE [native|qemu [--keep-old]]
                             show the backend and disk format, or switch a stopped machine.
                             Raw disks stay in place with all changes. Use --keep-old to keep
                             independent disks from before the switch. Required for qcow2 to native.
  old-disk MACHINE [go-back|forget] [--yes]
                             what a machine keeps from before its last change of backend: say it, go
                             back to it, or forget it. Its disks stay, for you to delete
  forward MACHINE add|remove tcp|udp HOST GUEST
                             a port on this PC that reaches a port in the guest
  disk MACHINE list|add GIB [--folder PATH]|attach PATH|grow PATH GIB|remove PATH [--delete]
                             extra virtual disks of a machine that is off, in its main disk's format
  pci list [MACHINE]|add MACHINE BDF|remove MACHINE BDF|setup BDF
                             inspect host PCI devices, attach or detach VFIO passthrough devices on
                             a QEMU machine that is off, or print the host sudo setup commands

  setup [--driver PATH] [--card PCI]
                             the first-run setup for GPU machines

MACHINE is a machine's id, or its name in any case.";

/// Why a command did not happen. A mistake in the words typed is told apart, as it ends with the usage.
#[derive(Debug, PartialEq, Eq)]
pub enum Problem {
    Usage(String),
    Failed(Failure),
    /// The machine doesn't have the lease the command was for, or is gone. Told apart, as whoever has the
    /// lease can forget it then, and has to try again after any other failure.
    LeaseEnded(Failure),
}

/// What `guesthouse-vm` ends with for [`Problem::LeaseEnded`].
pub const LEASE_ENDED_CODE: u8 = 3;

impl fmt::Display for Problem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Usage(text) => f.write_str(text),
            Self::Failed(failure) | Self::LeaseEnded(failure) => {
                f.write_str(&guesthouse_basics::text::shown(&failure.to_string(), true))
            }
        }
    }
}

impl From<Failure> for Problem {
    fn from(failure: Failure) -> Self {
        Self::Failed(failure)
    }
}

impl From<io::Error> for Problem {
    fn from(error: io::Error) -> Self {
        Self::Failed(error.into())
    }
}

/// Help text adjusted for active environment opt-ins, shared across `help`, empty calls and usage
/// mistakes so every path reports the same options and requirements.
pub(super) fn usage() -> String {
    if crate::qcow2::enabled() {
        USAGE.replace("Required for qcow2 to native.", "Native qcow2 needs an isolated qemu-storage-daemon.")
    } else {
        USAGE.to_owned()
    }
}

/// Runs the full CLI entry point for `guesthouse-vm`, including signal setup, process context
/// loading, and bounded sanitized stderr diagnostics for `cp`.
pub fn run_cli(arguments: &[String]) -> u8 {
    let mut stdout = io::stdout();
    run_cli_with_out(arguments, &mut stdout)
}

/// Same as [`run_cli`], directing stdout writes into `out` so tests can inspect exact stdout
/// bytes while exercising the real process context and bounded stderr paths.
pub fn run_cli_with_out(arguments: &[String], out: &mut dyn Write) -> u8 {
    if matches!(arguments.first().map(String::as_str), Some("exec" | "cp" | "mcp-agent")) {
        let _ = guesthouse_relay::signal::watch_for_end();
    }
    let context = match Context::from_process() {
        Ok(context) => context,
        Err(error) => {
            if exec::wants_json(arguments) {
                let result = guesthouse_guest_exec::ExecResult::failed(
                    guesthouse_guest_exec::ExecError::StartFailed,
                    error.to_string(),
                );
                if let Ok(json) = serde_json::to_string(&result) {
                    let _ = writeln!(out, "{json}");
                    let _ = out.flush();
                }
                return guesthouse_guest_exec::ExecError::StartFailed.cli_exit_code();
            }
            if cp::is_cp(arguments) {
                return cp::report_context_error(arguments, error.to_string(), out);
            }
            if matches!(parse(arguments), Ok(Parsed { command: Command::McpAgent(_), .. })) {
                return mcp_agent::report_context_error(out);
            }
            eprintln!("{error}");
            return 1;
        }
    };
    context.keep_private();
    match run_with_exit(&context, arguments, out) {
        Ok(code) => code,
        Err(problem @ Problem::Usage(_)) => {
            if cp::is_cp(arguments) {
                cp::write_bounded_stderr(&problem.to_string());
            } else {
                eprintln!("{problem}");
            }
            2
        }
        Err(problem @ Problem::LeaseEnded(_)) => {
            eprintln!("{problem}");
            LEASE_ENDED_CODE
        }
        Err(problem) => {
            if cp::is_cp(arguments) {
                cp::write_bounded_stderr(&problem.to_string());
                guesthouse_guest_exec::ExecError::StartFailed.cli_exit_code()
            } else {
                eprintln!("{problem}");
                1
            }
        }
    }
}

/// Runs what the words ask, writing what a person should read to `out`.
pub fn run(context: &Context, arguments: &[String], out: &mut dyn Write) -> std::result::Result<(), Problem> {
    match run_with_exit(context, arguments, out)? {
        0 => Ok(()),
        code => Err(Problem::Failed(Failure(format!("Command exited with status {code}.")))),
    }
}

/// Runs what the words ask and returns the process exit code to report to the caller.
pub fn run_with_exit(
    context: &Context,
    arguments: &[String],
    out: &mut dyn Write,
) -> std::result::Result<u8, Problem> {
    let mut err = io::stderr();
    run_io(context, arguments, out, &mut err)
}

/// Runs `arguments` with explicit stdout and stderr sinks (used by [`run_with_exit`] and tests). The four
/// that are handled first write what they answer themselves, failures included.
pub(super) fn run_io(
    context: &Context,
    arguments: &[String],
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> std::result::Result<u8, Problem> {
    let parsed = parse(arguments)?;
    match parsed.command {
        // `exec` bypasses `Plain`: live output streams raw bytes and `--json` writes raw JSON.
        Command::Exec(request) => exec::run(context, &request, out),
        // `cp` bypasses `Plain`: `--json` writes raw JSON and text mode sanitizes its own output.
        Command::Cp(request) => cp::run(context, &request, out),
        // `mcp-agent` bypasses `Plain`: its answer is one raw line of JSON.
        Command::McpAgent(name) => mcp_agent::run(context, name, out).map(|()| 0),
        Command::McpFolder { name, change } => {
            let machine = find(context, name)?;
            mcp_folder::run(context, machine, &change, parsed.json, &mut plain::Plain(out))?;
            Ok(0)
        }
        command => {
            let mut output = Output::new(parsed.json, out, err);
            let leased = command.leased();
            let Err(failure) = dispatch(context, command, &mut output) else { return Ok(0) };
            // It can have ended while the command was at it, and never comes back.
            if let Some((id, lease)) = leased
                && matches!(crate::lease::find(context, id, lease), Ok(None))
            {
                // Such as that it stays, as a file of it is elsewhere.
                let failure = if failure == crate::lease::ended(id) {
                    failure
                } else {
                    Failure(format!("{failure} {id} does not have that lease any more."))
                };
                output.emit_lease_ended(&context.paths.machines, &failure);
                return Err(Problem::LeaseEnded(failure));
            }
            output.emit_failure_if_needed(&failure);
            Err(Problem::Failed(failure))
        }
    }
}

fn dispatch(context: &Context, command: Command<'_>, out: &mut Output<'_>) -> Result<()> {
    match command {
        Command::Exec(_) | Command::Cp(_) | Command::McpAgent(_) | Command::McpFolder { .. } => {
            unreachable!("handled in run_io")
        }
        Command::Help => writeln!(out.plain(), "{}", usage())?,
        Command::Plugins(change) => plugins::run(context, &change, out)?,
        Command::List => list(context, out)?,
        Command::Share => share::run(context, out)?,
        Command::HostRam(word) => host_ram::run(context, word, out)?,
        Command::McpScreen(name) => mcp_screen::run(context, &find(context, name)?)?,
        Command::McpPair { machine, seconds } => mcp_pair::run(context, &find(context, machine)?, seconds)?,
        Command::Status(name) => show_status(context, &find(context, name)?, out)?,
        Command::Show(name) => show::show(context, &find(context, name)?, out)?,
        Command::Start { name, wait } => start(context, &find(context, name)?, wait, out)?,
        Command::Install { name, wait } => make::install(context, &find(context, name)?, wait, out)?,
        Command::Recipes => recipes::show_all(context, out)?,
        Command::RunRecipe { name, wait } => recipes::run_again(context, &find(context, name)?, wait, out)?,
        Command::Lean { name, wait } => recipes::lean_again(context, &find(context, name)?, wait, out)?,
        Command::ScanAll { name, wait } => recipes::scan_all(context, &find(context, name)?, wait, out)?,
        Command::Stop(name) => stop(context, &find(context, name)?, "stop", out)?,
        Command::Pause(name) => pause::pause(context, &find(context, name)?, out)?,
        Command::Continue(name) => pause::go_on(context, &find(context, name)?, out, false)?,
        Command::RefreshClean(name) => snapshots::refresh_clean(context, &find(context, name)?, out)?,
        Command::Off { name, lease: None } => stop(context, &find(context, name)?, "force", out)?,
        Command::Off { name, lease: Some(lease) } => copies::off(context, name, lease, out)?,
        Command::Log(name) => show_log(context, &find(context, name)?, &mut out.plain())?,
        Command::Idle { name, minutes } => idle::run(context, &find(context, name)?, minutes, out)?,
        Command::Windows(name) => windows::run(context, &find(context, name)?, out)?,
        Command::App { name, program, start_menu } => {
            app::run(context, &find(context, name)?, program, start_menu, out)?
        }
        Command::Apps(name) => programs::apps(context, &find(context, name)?, out)?,
        Command::Launcher { name, action, program } => {
            programs::launcher(context, &find(context, name)?, action, program, out)?
        }
        Command::Standalone(name) => standalone::command(context, &find(context, name)?, &mut out.plain())?,
        Command::New { name, options } => make::new_machine(context, name, &options, out)?,
        Command::Set { name, key, value, lease } => {
            let machine = copies::found(context, name, lease)?;
            change::set(context, machine, key, value, lease, out)?
        }
        Command::Forward { name, change } => change::forward(context, find(context, name)?, &change, out)?,
        Command::Disk { name, change } => disks::run(context, find(context, name)?, &change, out)?,
        Command::Pci(change) => pci::run(context, &change, out)?,
        Command::Setup { driver, card } => setup::setup(context, driver, card, out)?,
        Command::Remove { name, yes, lease } => {
            make::remove(context, &copies::found(context, name, lease)?, yes, lease, out)?
        }
        Command::Snapshots(name) => snapshots::list(context, &find(context, name)?, out)?,
        Command::GoBack { name, snapshot: None, yes } => {
            snapshots::go_back(context, &find(context, name)?, yes, out)?
        }
        Command::GoBack { name, snapshot: Some(snapshot), yes } => {
            snapshots::go_back_to(context, &find(context, name)?, snapshot, yes, out)?
        }
        Command::TakeSnapshot { name, snapshot } => {
            snapshots::take(context, &find(context, name)?, snapshot, out)?
        }
        Command::DeleteSnapshot { name, snapshot, yes } => {
            snapshots::delete(context, &find(context, name)?, snapshot, yes, out)?
        }
        Command::Backend { name, to, keep_old } => {
            let machine = find(context, name)?;
            match to {
                Some(to) => backend::set(context, &machine, to, keep_old, out)?,
                None => backend::show(context, &machine, out)?,
            }
        }
        Command::OldDisk { name, change, yes } => {
            backend::old(context, &find(context, name)?, change, yes, out)?
        }
        Command::Duplicate { name, copy, throwaway, delete, lease, wait } => {
            let source = find(context, name)?;
            let copy = copies::Copy { name: copy, throwaway, delete, lease };
            copies::duplicate(context, &source, copy, wait, out)?
        }
        Command::Export { name, file, wait } => {
            copies::export(context, &find(context, name)?, file, wait, out)?
        }
        Command::Import { file, name } => copies::import(context, file, name, out)?,
    }
    Ok(())
}

pub(super) fn kind_word(kind: Kind) -> &'static str {
    match kind {
        Kind::Windows => "windows",
        Kind::Plain => "plain",
        Kind::Linux => "linux",
    }
}

/// The state as the app's row opens its subtitle, with the step while there is one.
fn state_text(found: &Status) -> String {
    if found.step.is_empty() {
        found.state.name().to_owned()
    } else {
        format!("{}: {}", found.state.name(), found.step)
    }
}

fn list(context: &Context, out: &mut Output<'_>) -> Result<()> {
    crate::duplicate::sweep_abandoned(context);
    // A program that reads the list shows nobody what is said beside it.
    let finished = crate::throwaway::delete_finished(context, !out.is_json());
    let mut notes = out.progress();
    for id in finished.deleted {
        writeln!(notes, "{id} had run and stopped, and was deleted, as it was made to be.")?;
    }
    for said in finished.stay {
        writeln!(notes, "{said}")?;
    }
    let (machines, unreadable) = load_all(context);
    for machine in &machines {
        pause::reconcile_machine(context, machine);
    }
    if out.is_json() {
        for problem in unreadable {
            writeln!(out.progress(), "{problem}")?;
        }
        let items: Vec<Value> = machines
            .iter()
            .map(|machine| {
                let st = status(context, machine);
                let remote = crate::remote_view::allowed(context, machine).then(|| {
                    let info = crate::remote_view::info(context, machine);
                    // Where a device reaches it, for whoever makes a link to hand to a person.
                    let (address, fingerprint) = crate::remote_view::reach(context, machine).unzip();
                    json!({
                        "port": info.port,
                        "address": address.flatten().map(|address| address.to_string()),
                        "fingerprint": fingerprint.flatten(),
                    })
                });
                json!({
                    "id": machine.id,
                    "name": machine.name,
                    "os": kind_word(machine.kind),
                    "running": st.state == State::Running,
                    "paused": st.state == State::Paused,
                    "allow_mcp": machine.allow_mcp,
                    "allow_mcp_exec": machine.allow_mcp_exec,
                    "allow_mcp_admin": machine.allow_mcp_admin,
                    "mcp_cp_max_mib": machine.effective_mcp_cp_max_mib(),
                    "mcp_folders": mcp_folder::without_paths(machine),
                    "remote_view": remote,
                })
            })
            .collect();
        return out.write_json(&Value::Array(items));
    }
    let mut plain = out.plain();
    let rows: Vec<[String; 4]> = machines
        .iter()
        .map(|machine| {
            let state = state_text(&status(context, machine));
            [machine.name.clone(), machine.id.clone(), kind_word(machine.kind).to_owned(), state]
        })
        .collect();
    let width = |column: usize| rows.iter().map(|row| row[column].chars().count()).max().unwrap_or(0);
    let (names, ids, kinds) = (width(0), width(1), width(2));
    for [name, id, kind, state] in &rows {
        writeln!(plain, "{name:names$}  {id:ids$}  {kind:kinds$}  {state}")?;
    }
    if machines.is_empty() && unreadable.is_empty() {
        writeln!(plain, "There are no machines yet. They are made in the app.")?;
    }
    for problem in unreadable {
        writeln!(plain, "{problem}")?;
    }
    Ok(())
}

fn show_status(context: &Context, machine: &Machine, out: &mut Output<'_>) -> Result<()> {
    pause::reconcile_machine(context, machine);
    let found = status(context, machine);
    // A machine held to one interface that has gone still runs, with no network.
    let in_use = found.slot.and_then(|_| network_in_use(context, machine));
    if out.is_json() {
        let restore_point = found
            .restore_point
            .as_ref()
            .map(|point| json!({"tag": point.tag, "name": point.name, "automatic": point.automatic}));
        return out.write_json(&json!({
            "id": machine.id,
            "name": machine.name,
            "kind": kind_word(machine.kind),
            "state": found.state,
            "step": non_empty(&found.step),
            "busy": found.busy,
            "action": non_empty(&found.action),
            "slot": found.slot,
            "error": non_empty(&found.error),
            "display_problem": non_empty(&found.display_problem),
            "identity_note": non_empty(&found.identity_note),
            "jail_note": non_empty(&found.jail_note),
            "card_note": non_empty(&found.card_note),
            "guest_gpu": non_empty(&found.guest_gpu),
            "network_cut": in_use == Some(InUse::Cut),
            "restore_point": restore_point,
        }));
    }
    let mut plain = out.plain();
    writeln!(plain, "Name:  {}", machine.name)?;
    writeln!(plain, "Id:    {}", machine.id)?;
    writeln!(plain, "Kind:  {}", kind_word(machine.kind))?;
    writeln!(plain, "State: {}", state_text(&found))?;
    if let Some(slot) = found.slot {
        writeln!(plain, "Slot:  {slot}")?;
    }
    let notes = [
        &found.error,
        &found.display_problem,
        &found.identity_note,
        &found.jail_note,
        &found.card_note,
        &found.guest_gpu,
    ];
    for note in notes.into_iter().filter(|note| !note.is_empty()) {
        writeln!(plain, "{note}")?;
    }
    if let Some(point) = &found.restore_point {
        writeln!(plain, "{}", snapshots::offer(machine, point))?;
    }
    if in_use.is_some() {
        writeln!(plain, "{}", network::in_use_text(in_use))?;
    }
    Ok(())
}

/// Says each step of the task as the log gets it, until `ended` says it has. A step that comes and goes
/// between two looks is in the log, so it is said all the same.
fn follow(
    context: &Context,
    steps: &mut Steps,
    out: &mut dyn Write,
    mut ended: impl FnMut() -> bool,
) -> Result<()> {
    loop {
        let done = ended();
        for step in steps.new_steps() {
            writeln!(out, "{step}")?;
        }
        if done {
            return Ok(());
        }
        context.clock.sleep(POLL);
    }
}

/// Starts the task and, unless told not to, follows it to its end.
fn run_task(
    context: &Context,
    machine: &Machine,
    action: &str,
    wait: bool,
    out: &mut Output<'_>,
) -> Result<Option<Status>> {
    run_task_with(context, machine, action, &[], wait, out)
}

/// The same, for an action that takes arguments.
fn run_task_with(
    context: &Context,
    machine: &Machine,
    action: &str,
    arguments: &[String],
    wait: bool,
    out: &mut Output<'_>,
) -> Result<Option<Status>> {
    run_task_if(context, machine, action, arguments, wait, out, || true)
}

/// The same, if `still` says so once no other task can begin before this one.
fn run_task_if(
    context: &Context,
    machine: &Machine,
    action: &str,
    arguments: &[String],
    wait: bool,
    out: &mut Output<'_>,
    still: impl Fn() -> bool,
) -> Result<Option<Status>> {
    let mut steps = Steps::from_end(context, action);
    let (slot, mut task) = launch_if(context, action, machine, arguments, None, None, still)?;
    if !wait {
        return Ok(None);
    }
    // A start can go on watching the desktop once it has said it's done.
    let pid = task.id();
    let ended = || !matches!(task.try_wait(), Ok(None)) || !still_working(context, pid);
    let mut progress = out.progress();
    follow(context, &mut steps, &mut progress, ended)?;
    Ok(Some(status_after(context, machine, slot)))
}

/// Starts a short task (`recipe`, `lean`, `scan-all`) that exits once its work finishes, and
/// goes by its own exit status, as the slot can be another task's by the time it is read.
fn run_short_task(
    context: &Context,
    machine: &Machine,
    action: &str,
    wait: bool,
    out: &mut Output<'_>,
) -> Result<Option<Status>> {
    let mut steps = Steps::from_end(context, action);
    let (slot, mut task) = launch_if(context, action, machine, &[], None, None, || true)?;
    if !wait {
        return Ok(None);
    }
    let mut exit = None;
    let mut progress = out.progress();
    follow(context, &mut steps, &mut progress, || match task.try_wait() {
        Ok(Some(status)) => {
            exit = Some(status);
            true
        }
        Ok(None) => false,
        Err(_) => true,
    })?;
    let exit = match exit {
        Some(status) => status,
        None => task.wait()?,
    };
    let record = crate::tasks::read_task(context, Some(slot));
    let mut found = status_after(context, machine, slot);
    if record.action != action || record.failed == exit.success() {
        found.error.clear();
    }
    found.failed = !exit.success();
    Ok(Some(found))
}

/// What a task that ended without a word of its own still owes the person who waited for it.
fn follow_up(found: &Status, said_nothing: String) -> Failure {
    Failure(if found.error.is_empty() { said_nothing } else { found.error.clone() })
}

fn start(context: &Context, machine: &Machine, wait: bool, out: &mut Output<'_>) -> Result<()> {
    let name = &machine.name;
    if machine.installing {
        let text = format!("The install of {name} did not finish. Start Over in the app runs it again.");
        return Err(Failure(text));
    }
    let before = status(context, machine);
    match before.state {
        State::Running => {
            if out.is_json() {
                return out.write_json(&json!({
                    "id": machine.id,
                    "name": name,
                    "state": State::Running,
                    "slot": before.slot,
                    "already_running": true,
                    "waited": wait,
                    "warning": Value::Null,
                    "note": Value::Null,
                }));
            }
            return Ok(writeln!(out.plain(), "{name} is already running.")?);
        }
        State::Paused => return Err(Failure(format!("{name} is paused. continue lets it go on."))),
        State::Off => {}
        // Once QEMU is gone, let `launch` wait briefly for a finishing `stop`/`force`/`clean_up`
        // task rather than rejecting immediately.
        State::Stopping if before.qemu.is_none() && !context.second_instance() => {}
        _ => {
            return Err(Failure(format!("{name} is {}.", before.state.name().to_lowercase())));
        }
    }
    let warning = machine_gpu_warning(context, machine);
    if let Some(warning) = &warning {
        writeln!(out.progress(), "Note: {warning}")?;
    }
    let Some(found) = run_task(context, machine, "start", wait, out)? else {
        if out.is_json() {
            return out.write_json(&json!({
                "id": machine.id,
                "name": name,
                "state": State::Starting,
                "slot": Value::Null,
                "already_running": false,
                "waited": false,
                "warning": warning,
                "note": Value::Null,
            }));
        }
        return Ok(writeln!(out.plain(), "Starting {name}. status shows how far it is.")?);
    };
    if found.state != State::Running {
        let log = context.paths.log_file();
        let mut failure =
            follow_up(&found, format!("{name} did not start. The log has more: {}", log.display()));
        if let Some(point) = &found.restore_point {
            failure.0 = format!("{} {}", failure.0, snapshots::offer(machine, point));
        }
        return Err(failure);
    }
    if !found.error.is_empty() {
        writeln!(out.progress(), "Note: {}", found.error)?;
    }
    if out.is_json() {
        return out.write_json(&json!({
            "id": machine.id,
            "name": name,
            "state": found.state,
            "slot": found.slot,
            "already_running": false,
            "waited": true,
            "warning": warning,
            "note": non_empty(&found.error),
        }));
    }
    Ok(writeln!(out.plain(), "{name} is running.")?)
}

/// `stop` asks the guest, and `force` cuts the power. Both leave the machine off.
fn stop(context: &Context, machine: &Machine, action: &str, out: &mut Output<'_>) -> Result<()> {
    stop_with(context, machine, action, &[], out, || true)
}

/// The same, with more words for its task, and as [`run_task_if`] does it.
fn stop_with(
    context: &Context,
    machine: &Machine,
    action: &str,
    arguments: &[String],
    out: &mut Output<'_>,
    still: impl Fn() -> bool,
) -> Result<()> {
    let name = &machine.name;
    let forced = action == "force";
    let before = status(context, machine);
    // What the stop before this one left still holds its slot and the VM's memory.
    if before.state == State::Off
        && let Some(slot) = crate::vm_host::slot_of_gpu_daemon(context, machine)
    {
        let last = status_after(context, machine, slot);
        if last.failed {
            return Err(follow_up(&last, format!("The GPU daemon of {name} has not ended.")));
        }
    }
    match (before.state, action) {
        (State::Off, _) => {
            let note = if action == "force" {
                crate::qcow2::force_close_leftovers(context, machine)?
            } else {
                crate::qcow2::close_leftovers(context, machine)?;
                None
            };
            if let Some(note) = &note {
                writeln!(out.progress(), "Note: {note}")?;
            }
            // A different instance has its own notes. Do not promise that its VM is off.
            if crate::qcow2::uses_helper(machine) {
                let disk = std::path::Path::new(&machine.disk);
                crate::disk_image::hold::hold_within(disk, Duration::ZERO).map_err(|why| {
                    why.failure(
                        disk,
                        "Another instance or program still has this disk open. Stop it there first.",
                    )
                })?;
            }
            if out.is_json() {
                return out.write_json(&json!({
                    "id": machine.id,
                    "name": name,
                    "state": State::Off,
                    "forced": forced,
                    "already_off": true,
                    "note": note,
                }));
            }
            return Ok(writeln!(out.plain(), "{name} is already off.")?);
        }
        // A paused machine is let go first, so its guest hears the shutdown.
        (State::Running | State::Paused, _) | (_, "force") => {}
        _ => {
            let text = format!("{name} is {}. off turns it off now.", before.state.name().to_lowercase());
            return Err(Failure(text));
        }
    }
    let found = run_task_if(context, machine, action, arguments, true, out, still)?.unwrap_or_default();
    if found.state != State::Off {
        return Err(follow_up(&found, format!("{name} is still running.")));
    }
    if found.failed {
        return Err(follow_up(&found, format!("{name} is off, but something went wrong. log has more.")));
    }
    if !found.error.is_empty() {
        writeln!(out.progress(), "Note: {}", found.error)?;
    }
    if out.is_json() {
        return out.write_json(&json!({
            "id": machine.id,
            "name": name,
            "state": State::Off,
            "forced": forced,
            "already_off": false,
            "note": non_empty(&found.error),
        }));
    }
    Ok(writeln!(out.plain(), "{name} is off.")?)
}

fn show_log(context: &Context, machine: &Machine, out: &mut dyn Write) -> Result<()> {
    writeln!(out, "Log: {}", context.paths.log_file().display())?;
    if let Some(slot) = status(context, machine).slot {
        let folder = context.run_folder(Some(slots::number(slot)));
        writeln!(out, "Run folder: {}", folder.display())?;
    }
    let text = read_log(context);
    if text.is_empty() {
        return Ok(writeln!(out, "The log is empty.")?);
    }
    writeln!(out, "The log has every machine's lines. The end of it:\n")?;
    let lines: Vec<&str> = text.lines().collect();
    for line in &lines[lines.len().saturating_sub(LOG_LINES)..] {
        writeln!(out, "{line}")?;
    }
    Ok(())
}
