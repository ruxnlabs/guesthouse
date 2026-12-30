// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Mac host integration for `shared/recipes` (`guesthouse-recipes-core`): locating shipped and
//! user recipes, fitting hardware limits, persisting chosen recipes, and running recipe steps
//! inside a running guest over `agent-v2.sock` v2 (falling back to detached legacy execution
//! only when `agent-v2.sock` is absent).

pub use guesthouse_recipes_core::{
    CHOSEN_FILE, Chosen, Entry, Fitted, Guest, Limits, Listing, OUTCOME_FILE, Outcome, Recipe, Source, Usual,
    find, fit, lean, origin_and_outcome, origin_text, read_chosen, read_outcome, summary, what_it_will_run,
    write_chosen, write_outcome,
};

mod legacy;
#[cfg(test)]
mod tests;

use crate::guest_exec::agent_sock::AgentV2Status;
use crate::guest_exec::{self, AgentSockConnector, CpOptions, ExecOptions, Output};
use crate::store::{self, Machine};
use guesthouse_guest_exec::{ExecError, ExecOpen};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Default per-step timeout when a recipe omits `step_minutes`, matching Linux (`60` minutes).
pub(crate) const DEFAULT_RECIPE_STEP_MINUTES: u32 = 60;
/// Maximum allowed `step_minutes` value, matching `shared/recipes/src/format.rs`.
const MAX_RECIPE_STEP_MINUTES: u32 = 24 * 60;
const RECIPE_OUTPUT_LIMIT: usize = 32 * 1024;
const CLEANUP_TIMEOUT: Duration = Duration::from_secs(10);
const UTF8_BOM: &[u8] = b"\xEF\xBB\xBF";

/// Converts a recipe's optional `step_minutes` into a clamped per-step [`Duration`].
pub(crate) fn step_timeout(step_minutes: Option<u32>) -> Duration {
    let minutes = step_minutes.unwrap_or(DEFAULT_RECIPE_STEP_MINUTES).clamp(1, MAX_RECIPE_STEP_MINUTES);
    Duration::from_secs(u64::from(minutes) * 60)
}

/// Folder holding recipes shipped with Guesthouse on macOS.
pub fn shipped_folder() -> PathBuf {
    if let Some(env) = crate::environment::development("GUESTHOUSE_RECIPES_DIR") {
        let p = PathBuf::from(env);
        if p.is_dir() {
            return p;
        }
    }
    if let Ok(exe) = std::env::current_exe().and_then(std::fs::canonicalize) {
        if let Some(contents) = exe.parent().and_then(Path::parent) {
            let bundled = contents.join("Resources").join("recipes");
            if bundled.is_dir() {
                return bundled;
            }
        }
        if let Some(dir) = exe.parent() {
            let sibling = dir.join("recipes");
            if sibling.is_dir() {
                return sibling;
            }
        }
    }
    if !crate::environment::isolated() {
        let app = PathBuf::from("/Applications/Guesthouse.app/Contents/Resources/recipes");
        if app.is_dir() {
            return app;
        }
    }
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../recipes")
}

/// User-owned recipes folder beside `Machines` (`~/Library/Application Support/Guesthouse/Recipes`).
pub fn yours_folder(machines: &Path) -> PathBuf {
    machines.with_file_name("Recipes")
}

/// Lists all shipped and user recipes.
pub fn list_all(machines: &Path) -> Listing {
    guesthouse_recipes_core::list(&shipped_folder(), &yours_folder(machines))
}

/// Lists shipped and user recipes that apply to `guest`.
pub fn list_for_guest(machines: &Path, guest: Guest) -> Listing {
    let mut listing = list_all(machines);
    listing.entries.retain(|e| e.recipe.guest == guest);
    listing
}

/// Finds a recipe by key, filename stem, or display name for `guest`.
pub fn find_for_guest(machines: &Path, guest: Guest, wanted: &str) -> Result<Entry, String> {
    find(list_for_guest(machines, guest), wanted).map_err(|e| e.to_string())
}

/// Maps a Mac machine kind (`"windows"` / `"linux"`) to a recipe `Guest` when supported.
pub fn recipe_guest_for_kind(kind: &str) -> Option<Guest> {
    match kind {
        crate::launch::WINDOWS => Some(Guest::Windows),
        crate::launch::LINUX | "ubuntu" => Some(Guest::Ubuntu),
        _ => None,
    }
}

/// Converts a shelf `Entry` into the persisted `Chosen` record written to `recipe.json`.
pub fn chosen_from_entry(entry: &Entry) -> Chosen {
    Chosen { source: entry.source, file: entry.file.display().to_string(), recipe: entry.recipe.clone() }
}

/// Persists `entry` as `recipe.json` inside `machine_folder`.
pub fn record_entry(machine_folder: &Path, entry: &Entry) -> Result<(), String> {
    write_chosen(machine_folder, &chosen_from_entry(entry)).map_err(|e| e.to_string())
}

/// Runs a machine's chosen recipe steps over `agent-v2.sock` when available, falling back to
/// `guest_channel::exec` (with detached polling above 300 s) strictly when `agent-v2.sock` is absent.
pub fn run_for_machine(machines: &Path, machine: &Machine) -> Result<Outcome, String> {
    run_for_machine_with_poll(machines, machine, legacy::DEFAULT_POLL_INTERVAL)
}

pub(super) fn run_for_machine_with_poll(
    machines: &Path,
    machine: &Machine,
    poll_interval: Duration,
) -> Result<Outcome, String> {
    let folder = Path::new(&machine.folder);
    let chosen =
        read_chosen(folder).ok_or_else(|| format!("{} does not have a recipe configured.", machine.name))?;
    if chosen.recipe.steps.is_empty() {
        write_outcome(folder, &Outcome::Done).map_err(|e| e.to_string())?;
        return Ok(Outcome::Done);
    }
    let timeout = step_timeout(chosen.recipe.steps.step_minutes);
    let use_v2 = match guest_exec::agent_sock::probe(machines, machine) {
        AgentV2Status::Ready => true,
        AgentV2Status::Absent => false,
        AgentV2Status::NotRunning => return Err(format!("{} is not running.", machine.name)),
        AgentV2Status::Paused => return Err(format!("{} is paused.", machine.name)),
        AgentV2Status::Refused(why) => return Err(why),
    };
    let socket = crate::guest_channel::socket_path(machines, &machine.id);

    if !chosen.recipe.steps.packages.is_empty() {
        match chosen.recipe.guest {
            Guest::Ubuntu => {
                let step = format!("Install {}", chosen.recipe.steps.packages.join(", "));
                let pkgs: Vec<String> = chosen.recipe.steps.packages.iter().map(|p| shell_quote(p)).collect();
                let cmd = format!(
                    "export DEBIAN_FRONTEND=noninteractive; apt-get update -qq && apt-get install -y {}",
                    pkgs.join(" ")
                );
                let res = if use_v2 {
                    run_step_v2(machines, machine, "/bin/sh", vec!["-c".into(), cmd], timeout)
                } else {
                    legacy::run_ubuntu(&socket, &cmd, timeout, poll_interval)
                };
                if let Err(why) = res {
                    let outcome = Outcome::Failed { step, why };
                    let _ = write_outcome(folder, &outcome);
                    return Ok(outcome);
                }
            }
            Guest::Windows => {
                for pkg in &chosen.recipe.steps.packages {
                    let step = format!("Install {pkg}");
                    let args = vec![
                        "install".into(),
                        "--id".into(),
                        pkg.clone(),
                        "--accept-package-agreements".into(),
                        "--accept-source-agreements".into(),
                        "--silent".into(),
                    ];
                    let res = if use_v2 {
                        run_step_v2(machines, machine, "winget", args, timeout)
                    } else {
                        legacy::run_windows_winget(&socket, &args, timeout, poll_interval)
                    };
                    if let Err(why) = res {
                        let outcome = Outcome::Failed { step, why };
                        let _ = write_outcome(folder, &outcome);
                        return Ok(outcome);
                    }
                }
            }
        }
    }

    if let Some(script) = chosen.recipe.steps.script.as_deref().filter(|s| !s.trim().is_empty()) {
        let step = format!("Run {}", chosen.recipe.guest.script_name());
        let res = if use_v2 {
            match chosen.recipe.guest {
                Guest::Ubuntu => {
                    run_step_v2(machines, machine, "/bin/bash", vec!["-c".into(), script.to_owned()], timeout)
                }
                Guest::Windows => run_step_v2_windows_script(machines, machine, script, timeout),
            }
        } else {
            match chosen.recipe.guest {
                Guest::Ubuntu => legacy::run_ubuntu(&socket, script, timeout, poll_interval),
                Guest::Windows => legacy::run_windows_script(&socket, script, timeout, poll_interval),
            }
        };
        if let Err(why) = res {
            let outcome = Outcome::Failed { step, why };
            let _ = write_outcome(folder, &outcome);
            return Ok(outcome);
        }
    }

    write_outcome(folder, &Outcome::Done).map_err(|e| e.to_string())?;
    Ok(Outcome::Done)
}

fn run_step_v2(
    machines: &Path,
    machine: &Machine,
    command: &str,
    args: Vec<String>,
    timeout: Duration,
) -> Result<(), String> {
    let connector = AgentSockConnector::new(machines.to_path_buf(), store::find(machines, &machine.id)?);
    let timeout_ms = u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX);
    let open = ExecOpen {
        command: command.to_owned(),
        args,
        cwd: None,
        env: Vec::new(),
        admin: true,
        unprivileged: false,
        desktop: false,
        stdin: false,
        timeout_ms: Some(timeout_ms),
        lens: None,
    };
    let res = guest_exec::run_exec(
        &connector,
        open,
        Output::Kept { limit: RECIPE_OUTPUT_LIMIT },
        &ExecOptions::default(),
    );
    if res.error() == Some(ExecError::Timeout) {
        return Err("Step timed out.".into());
    }
    if let Some(error) = res.error() {
        let detail = res.message.as_deref().map(str::trim).filter(|s| !s.is_empty());
        return Err(detail.map_or_else(|| error.to_string(), str::to_owned));
    }
    let Some(code) = res.exit_code() else {
        return Err("The guest ended the step without an exit code.".into());
    };
    if code != 0 {
        let detail = res.stderr.trim();
        return Err(if detail.is_empty() {
            format!("Exited with status {code}.")
        } else {
            detail.to_owned()
        });
    }
    Ok(())
}

/// Uploads a Windows recipe script encoded as UTF-8 with BOM via `cp_in`, executes it with
/// explicit PowerShell `-File` semantics matching `guest/windows/recipe-run.ps1`, and performs
/// bounded best-effort removal of the staged `.ps1` file regardless of outcome.
fn run_step_v2_windows_script(
    machines: &Path,
    machine: &Machine,
    script: &str,
    timeout: Duration,
) -> Result<(), String> {
    let connector = AgentSockConnector::new(machines.to_path_buf(), store::find(machines, &machine.id)?);
    let mut staged = tempfile::NamedTempFile::new().map_err(|e| format!("Could not stage script: {e}"))?;
    staged.write_all(UTF8_BOM).map_err(|e| format!("Could not write UTF-8 BOM: {e}"))?;
    staged.write_all(script.as_bytes()).map_err(|e| format!("Could not write staged script: {e}"))?;
    staged.flush().map_err(|e| format!("Could not flush staged script: {e}"))?;
    let local_path = staged.path().to_str().ok_or_else(|| "Staged script path is not UTF-8.".to_owned())?;
    let remote_ps1 = format!("C:\\Windows\\Temp\\gh-recipe-{}.ps1", legacy::random_hex());
    let cp_res = guest_exec::run_cp_put(&connector, local_path, &remote_ps1, &CpOptions::default());
    drop(staged);
    if let Some(error) = cp_res.error {
        let detail = cp_res.message.as_deref().map(str::trim).filter(|s| !s.is_empty());
        return Err(detail.map_or_else(|| error.to_string(), str::to_owned));
    }
    let result = run_step_v2(
        machines,
        machine,
        "powershell.exe",
        vec![
            "-NoProfile".into(),
            "-NonInteractive".into(),
            "-ExecutionPolicy".into(),
            "Bypass".into(),
            "-File".into(),
            remote_ps1.clone(),
        ],
        timeout,
    );
    let cleanup = format!(
        "Remove-Item -LiteralPath {} -Force -ErrorAction SilentlyContinue",
        legacy::ps_quote(&remote_ps1)
    );
    let _ = run_step_v2(
        machines,
        machine,
        "powershell.exe",
        vec!["-NoProfile".into(), "-NonInteractive".into(), "-Command".into(), cleanup],
        CLEANUP_TIMEOUT,
    );
    result
}

fn shell_quote(arg: &str) -> String {
    if !arg.is_empty() && arg.chars().all(|c| c.is_ascii_alphanumeric() || "/._-=:,@+".contains(c)) {
        arg.to_owned()
    } else {
        format!("'{}'", arg.replace('\'', "'\"'\"'"))
    }
}
