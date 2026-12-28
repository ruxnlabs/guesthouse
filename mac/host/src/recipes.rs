// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Mac host integration for `shared/recipes` (`guesthouse-recipes-core`): locating shipped and
//! user recipes, fitting hardware limits, persisting chosen recipes, and running recipe steps
//! inside a running guest over `agent-v2.sock` v2 (falling back to `guest_channel::exec` when the
//! v2 broker socket is not present).

pub use guesthouse_recipes_core::{
    CHOSEN_FILE, Chosen, Entry, Fitted, Guest, Limits, Listing, OUTCOME_FILE, Outcome, Recipe, Source, Usual,
    find, fit, lean, origin_and_outcome, origin_text, read_chosen, read_outcome, summary, what_it_will_run,
    write_chosen, write_outcome,
};

use crate::guest_channel::{self, ExecRequest};
use crate::guest_exec::agent_sock::AgentV2Status;
use crate::guest_exec::{self, AgentSockConnector, CpOptions, ExecOptions, Output};
use crate::store::{self, Machine};
use guesthouse_guest_exec::{ExecError, ExecOpen};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Default per-step timeout when a recipe omits `step_minutes`, matching Linux (`60` minutes).
pub(crate) const DEFAULT_RECIPE_STEP_MINUTES: u32 = 60;
/// Maximum allowed `step_minutes` value, matching `shared/recipes/src/format.rs`.
const MAX_RECIPE_STEP_MINUTES: u32 = 24 * 60;
const RECIPE_OUTPUT_LIMIT: usize = 32 * 1024;
const LEGACY_CONTROL_TIMEOUT: Duration = Duration::from_secs(30);
const LEGACY_POLL_INTERVAL: Duration = Duration::from_secs(2);
const LEGACY_MAX_WIN_B64_BYTES: usize = 28 * 1024;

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
        let app_recipes = PathBuf::from("/Applications/Guesthouse.app/Contents/Resources/recipes");
        if app_recipes.is_dir() {
            return app_recipes;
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

/// Records `entry` as the chosen recipe for the machine in `machine_folder`.
pub fn record_entry(machine_folder: &Path, entry: &Entry) -> Result<(), String> {
    write_chosen(machine_folder, &chosen_from_entry(entry)).map_err(|e| e.to_string())
}

/// Runs the chosen recipe's steps in a running machine over `guest_channel::exec` and persists
/// the resulting [`Outcome`] to `recipe-result.json`.
pub fn run_for_machine(machines: &Path, machine: &Machine) -> Result<Outcome, String> {
    run_for_machine_with_poll(machines, machine, LEGACY_POLL_INTERVAL)
}

fn run_for_machine_with_poll(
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
    let socket = guest_channel::socket_path(machines, &machine.id);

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
                    run_step_legacy_ubuntu(&socket, &cmd, timeout, poll_interval)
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
                    } else if timeout > guest_channel::MAX_EXEC_TIMEOUT {
                        let ps_cmd = format!(
                            "& winget {}",
                            args.iter().map(|a| ps_quote(a)).collect::<Vec<_>>().join(" ")
                        );
                        run_step_legacy_windows(&socket, &ps_cmd, timeout, poll_interval)
                    } else {
                        let mut argv = Vec::with_capacity(args.len() + 1);
                        argv.push("winget".into());
                        argv.extend(args);
                        let req = ExecRequest { argv, command: None, cwd: None, timeout };
                        run_step_req(&socket, &req)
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
                Guest::Ubuntu => run_step_legacy_ubuntu(&socket, script, timeout, poll_interval),
                Guest::Windows => run_step_legacy_windows(&socket, script, timeout, poll_interval),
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
        timeout_ms: Some(timeout_ms),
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

/// Uploads a Windows recipe script via `cp_in` and executes it with `-Command` invoking `& $path`,
/// avoiding Win32's 32,767-character command-line limit for scripts up to 32 KiB.
fn run_step_v2_windows_script(
    machines: &Path,
    machine: &Machine,
    script: &str,
    timeout: Duration,
) -> Result<(), String> {
    let connector = AgentSockConnector::new(machines.to_path_buf(), store::find(machines, &machine.id)?);
    let mut staged = tempfile::NamedTempFile::new().map_err(|e| format!("Could not stage script: {e}"))?;
    staged.write_all(script.as_bytes()).map_err(|e| format!("Could not write staged script: {e}"))?;
    staged.flush().map_err(|e| format!("Could not flush staged script: {e}"))?;
    let local_path = staged.path().to_str().ok_or_else(|| "Staged script path is not UTF-8.".to_owned())?;
    let remote_ps1 = format!("C:\\Windows\\Temp\\gh-recipe-{}.ps1", random_hex());
    let cp_res = guest_exec::run_cp_put(&connector, local_path, &remote_ps1, &CpOptions::default());
    drop(staged);
    if let Some(error) = cp_res.error {
        let detail = cp_res.message.as_deref().map(str::trim).filter(|s| !s.is_empty());
        return Err(detail.map_or_else(|| error.to_string(), str::to_owned));
    }
    let wrapper = format!(
        "$global:LASTEXITCODE = 0; $s = {}; $rc = 0; \
         try {{ & $s; $rc = $global:LASTEXITCODE; if ($rc -eq 0 -and -not $?) {{ $rc = 1 }} }} \
         catch {{ Write-Error $_; $rc = 1 }} \
         finally {{ Remove-Item -LiteralPath $s -Force -ErrorAction SilentlyContinue }}; \
         exit $rc",
        ps_quote(&remote_ps1)
    );
    run_step_v2(
        machines,
        machine,
        "powershell.exe",
        vec![
            "-NoProfile".into(),
            "-NonInteractive".into(),
            "-ExecutionPolicy".into(),
            "Bypass".into(),
            "-Command".into(),
            wrapper,
        ],
        timeout,
    )
}

fn run_step_legacy_ubuntu(
    socket: &Path,
    script: &str,
    timeout: Duration,
    poll_interval: Duration,
) -> Result<(), String> {
    if timeout <= guest_channel::MAX_EXEC_TIMEOUT {
        let req = ExecRequest {
            argv: vec!["/bin/bash".into(), "-c".into(), script.to_owned()],
            command: None,
            cwd: None,
            timeout,
        };
        return run_step_req(socket, &req);
    }
    let dir = format!("/tmp/gh-recipe-{}", random_hex());
    let b64 = encode_base64(script.as_bytes());
    let start_cmd = format!(
        "set -e; d={dir}; mkdir -m 700 \"$d\"; printf '%s' '{b64}' | base64 -d > \"$d/step.sh\"; \
         nohup setsid /bin/sh -c '/bin/bash \"$1/step.sh\"; echo $? > \"$1/rc\"' _ \"$d\" \
         </dev/null >\"$d/out\" 2>\"$d/err\" & echo $! > \"$d/pid\"",
    );
    let started = guest_channel::exec(
        socket,
        &ExecRequest {
            argv: Vec::new(),
            command: Some(start_cmd),
            cwd: None,
            timeout: LEGACY_CONTROL_TIMEOUT,
        },
    )?;
    if started.timed_out {
        return Err("Step timed out.".into());
    }
    if started.exit_code != 0 {
        let detail = started.stderr.trim();
        return Err(if detail.is_empty() {
            format!("Exited with status {}.", started.exit_code)
        } else {
            detail.to_owned()
        });
    }
    let poll_cmd = format!(
        "d={dir}; \
         if [ -f \"$d/rc\" ]; then \
           rc=$(cat \"$d/rc\"); err=$(tail -c 4096 \"$d/err\" 2>/dev/null || true); \
           rm -rf \"$d\"; printf 'DONE:%s\\n%s' \"$rc\" \"$err\"; \
         elif [ -f \"$d/pid\" ] && kill -0 \"$(cat \"$d/pid\")\" 2>/dev/null; then \
           printf 'RUNNING'; \
         else \
           err=$(tail -c 4096 \"$d/err\" 2>/dev/null || true); \
           rm -rf \"$d\"; printf 'GONE\\n%s' \"$err\"; \
         fi"
    );
    let kill_cmd = format!(
        "d={dir}; \
         if [ -f \"$d/pid\" ]; then \
           p=$(cat \"$d/pid\"); \
           kill -TERM \"-$p\" 2>/dev/null || kill -TERM \"$p\" 2>/dev/null || true; \
           sleep 1; \
           kill -KILL \"-$p\" 2>/dev/null || kill -KILL \"$p\" 2>/dev/null || true; \
         fi; rm -rf \"$d\""
    );
    poll_detached_step(socket, &poll_cmd, &kill_cmd, timeout, poll_interval)
}

fn run_step_legacy_windows(
    socket: &Path,
    script: &str,
    timeout: Duration,
    poll_interval: Duration,
) -> Result<(), String> {
    if timeout <= guest_channel::MAX_EXEC_TIMEOUT {
        let req = ExecRequest { argv: Vec::new(), command: Some(script.to_owned()), cwd: None, timeout };
        return run_step_req(socket, &req);
    }
    let b64 = encode_base64(script.as_bytes());
    if b64.len() > LEGACY_MAX_WIN_B64_BYTES {
        return Err("Windows recipe script is too large for the legacy guest agent detached runner.".into());
    }
    let dir = format!("C:\\Windows\\Temp\\gh-recipe-{}", random_hex());
    let start_cmd = format!(
        "$d = {dir_q}; New-Item -ItemType Directory -Path $d -Force | Out-Null; \
         [IO.File]::WriteAllBytes(\"$d\\step.ps1\", [Convert]::FromBase64String('{b64}')); \
         $run = \"$global:LASTEXITCODE = 0; $rc = 0; try {{ & '$d\\step.ps1'; $rc = $global:LASTEXITCODE; if ($rc -eq 0 -and -not $?) {{ $rc = 1 }} }} catch {{ $_ | Out-File -FilePath '$d\\err.txt' -Encoding UTF8; $rc = 1 }} finally {{ Set-Content -Path '$d\\rc.txt' -Value $rc -Encoding ASCII }}\"; \
         $enc = [Convert]::ToBase64String([Text.Encoding]::Unicode.GetBytes($run)); \
         $p = Start-Process -FilePath 'powershell.exe' -ArgumentList @('-NoProfile','-NonInteractive','-ExecutionPolicy','Bypass','-EncodedCommand',$enc) -WindowStyle Hidden -PassThru -RedirectStandardError \"$d\\stderr.txt\"; \
         Set-Content -Path \"$d\\pid.txt\" -Value $p.Id -Encoding ASCII",
        dir_q = ps_quote(&dir)
    );
    let started = guest_channel::exec(
        socket,
        &ExecRequest {
            argv: Vec::new(),
            command: Some(start_cmd),
            cwd: None,
            timeout: LEGACY_CONTROL_TIMEOUT,
        },
    )?;
    if started.timed_out {
        return Err("Step timed out.".into());
    }
    if started.exit_code != 0 {
        let detail = started.stderr.trim();
        return Err(if detail.is_empty() {
            format!("Exited with status {}.", started.exit_code)
        } else {
            detail.to_owned()
        });
    }
    let poll_cmd = format!(
        "$d = {dir_q}; \
         if (Test-Path \"$d\\rc.txt\") {{ \
           $rc = (Get-Content \"$d\\rc.txt\" -Raw).Trim(); \
           $err = if (Test-Path \"$d\\stderr.txt\") {{ Get-Content \"$d\\stderr.txt\" -Raw }} else {{ '' }}; \
           if (-not $err -and (Test-Path \"$d\\err.txt\")) {{ $err = Get-Content \"$d\\err.txt\" -Raw }}; \
           Remove-Item -LiteralPath $d -Recurse -Force -ErrorAction SilentlyContinue; \
           Write-Output \"DONE:$rc`n$err\" \
         }} elseif ((Test-Path \"$d\\pid.txt\") -and (Get-Process -Id ([int](Get-Content \"$d\\pid.txt\" -Raw).Trim()) -ErrorAction SilentlyContinue)) {{ \
           Write-Output 'RUNNING' \
         }} else {{ \
           $err = if (Test-Path \"$d\\stderr.txt\") {{ Get-Content \"$d\\stderr.txt\" -Raw }} else {{ '' }}; \
           Remove-Item -LiteralPath $d -Recurse -Force -ErrorAction SilentlyContinue; \
           Write-Output \"GONE`n$err\" \
         }}",
        dir_q = ps_quote(&dir)
    );
    let kill_cmd = format!(
        "$d = {dir_q}; \
         if (Test-Path \"$d\\pid.txt\") {{ \
           $pidVal = [int](Get-Content \"$d\\pid.txt\" -Raw).Trim(); \
           Start-Process -FilePath 'taskkill.exe' -ArgumentList @('/T','/F','/PID',$pidVal) -Wait -WindowStyle Hidden -ErrorAction SilentlyContinue \
         }}; \
         Remove-Item -LiteralPath $d -Recurse -Force -ErrorAction SilentlyContinue",
        dir_q = ps_quote(&dir)
    );
    poll_detached_step(socket, &poll_cmd, &kill_cmd, timeout, poll_interval)
}

fn poll_detached_step(
    socket: &Path,
    poll_cmd: &str,
    kill_cmd: &str,
    timeout: Duration,
    poll_interval: Duration,
) -> Result<(), String> {
    let deadline = Instant::now() + timeout;
    loop {
        if Instant::now() >= deadline {
            let _ = guest_channel::exec(
                socket,
                &ExecRequest {
                    argv: Vec::new(),
                    command: Some(kill_cmd.to_owned()),
                    cwd: None,
                    timeout: LEGACY_CONTROL_TIMEOUT,
                },
            );
            return Err("Step timed out.".into());
        }
        let poll = guest_channel::exec(
            socket,
            &ExecRequest {
                argv: Vec::new(),
                command: Some(poll_cmd.to_owned()),
                cwd: None,
                timeout: LEGACY_CONTROL_TIMEOUT,
            },
        )?;
        let out = poll.stdout.trim_start();
        if let Some(rest) = out.strip_prefix("DONE:") {
            let (rc_text, err_text) = rest.split_once('\n').unwrap_or((rest, ""));
            let code: i64 = rc_text
                .trim()
                .parse()
                .map_err(|_| "The guest ended the step without an exit code.".to_owned())?;
            if code != 0 {
                let detail = err_text.trim();
                return Err(if detail.is_empty() {
                    format!("Exited with status {code}.")
                } else {
                    detail.to_owned()
                });
            }
            return Ok(());
        }
        if let Some(err_text) = out.strip_prefix("GONE") {
            let detail = err_text.trim();
            return Err(if detail.is_empty() {
                "The guest step exited unexpectedly without reporting status.".into()
            } else {
                detail.to_owned()
            });
        }
        if poll.exit_code != 0 && out.is_empty() {
            let detail = poll.stderr.trim();
            return Err(if detail.is_empty() {
                format!("Exited with status {}.", poll.exit_code)
            } else {
                detail.to_owned()
            });
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if !remaining.is_zero() {
            std::thread::sleep(remaining.min(poll_interval));
        }
    }
}

fn run_step_req(socket: &Path, req: &ExecRequest) -> Result<(), String> {
    let res = guest_channel::exec(socket, req)?;
    if res.timed_out {
        return Err("Step timed out.".into());
    }
    if res.exit_code != 0 {
        let detail = res.stderr.trim();
        return Err(if detail.is_empty() {
            format!("Exited with status {}.", res.exit_code)
        } else {
            detail.to_owned()
        });
    }
    Ok(())
}

fn ps_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

fn random_hex() -> String {
    let mut bytes = [0u8; 8];
    // SAFETY: `arc4random_buf` fills the provided byte buffer with cryptographic randomness.
    unsafe { libc::arc4random_buf(bytes.as_mut_ptr().cast(), bytes.len()) };
    let mut out = String::with_capacity(16);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(out, "{b:02x}");
    }
    out
}

fn encode_base64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = if chunk.len() > 1 { u32::from(chunk[1]) } else { 0 };
        let b2 = if chunk.len() > 2 { u32::from(chunk[2]) } else { 0 };
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 { TABLE[((n >> 6) & 63) as usize] as char } else { '=' });
        out.push(if chunk.len() > 2 { TABLE[(n & 63) as usize] as char } else { '=' });
    }
    out
}

fn shell_quote(arg: &str) -> String {
    if !arg.is_empty() && arg.chars().all(|c| c.is_ascii_alphanumeric() || "._+-/:@".contains(c)) {
        arg.to_owned()
    } else {
        format!("'{}'", arg.replace('\'', "'\"'\"'"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixListener;
    use std::thread;

    #[test]
    fn lists_shipped_and_user_recipes_and_runs_over_guest_channel() {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let machines = dir.path().join("Machines");
        let yours = yours_folder(&machines);
        fs::create_dir_all(&machines).unwrap();
        fs::create_dir_all(&yours).unwrap();
        fs::write(
            yours.join("dev-tools.toml"),
            r#"
name = "Dev Tools"
description = "Git and ripgrep"
guest = "ubuntu"

[settings]
cores = 4
ram_gib = 8
disk_gib = 64

[steps]
step_minutes = 5
packages = ["git", "ripgrep"]
script = "echo ready"
"#,
        )
        .unwrap();

        let ubuntu = list_for_guest(&machines, Guest::Ubuntu);
        assert!(ubuntu.entries.iter().any(|e| e.key == "yours/dev-tools"));
        let entry = find_for_guest(&machines, Guest::Ubuntu, "dev-tools").unwrap();
        assert_eq!(entry.source, Source::Yours);

        let vm_dir = machines.join("ubu");
        let run_dir = store::run_folder(&machines, "ubu");
        fs::create_dir_all(&vm_dir).unwrap();
        fs::create_dir_all(&run_dir).unwrap();
        fs::write(
            vm_dir.join(store::MACHINE_FILE),
            r#"{"name":"Ubu","kind":"linux","cores":2,"memory_mb":2048,"disk":"disk.img"}"#,
        )
        .unwrap();
        record_entry(&vm_dir, &entry).unwrap();
        assert_eq!(read_outcome(&vm_dir), Outcome::Pending);

        let me = crate::process::identify(std::process::id() as i32).unwrap();
        crate::process::write_file(&run_dir.join(crate::agent::PID_FILE), &me).unwrap();
        let sock = guest_channel::socket_path(&machines, "ubu");
        let listener = UnixListener::bind(&sock).unwrap();
        let srv = thread::spawn(move || {
            let mut cmds = Vec::new();
            for stream in listener.incoming().take(2) {
                let mut s = stream.unwrap();
                let mut line = String::new();
                BufReader::new(s.try_clone().unwrap()).read_line(&mut line).unwrap();
                let v: serde_json::Value = serde_json::from_str(&line).unwrap();
                assert_eq!(v["op"], "exec");
                let cmd = v["command"]
                    .as_str()
                    .map(str::to_owned)
                    .unwrap_or_else(|| v["argv"][2].as_str().unwrap().to_owned());
                if v.get("argv").is_some() {
                    assert_eq!(v["argv"][0], "/bin/bash");
                    assert_eq!(v["argv"][1], "-c");
                }
                cmds.push(cmd);
                writeln!(s, r#"{{"ok":true,"exit_code":0,"stdout":"","stderr":"","timed_out":false}}"#)
                    .unwrap();
            }
            cmds
        });

        let machine = store::find(&machines, "ubu").unwrap();
        let outcome = run_for_machine(&machines, &machine).unwrap();
        assert_eq!(outcome, Outcome::Done);
        assert_eq!(read_outcome(&vm_dir), Outcome::Done);
        let ran = srv.join().unwrap();
        assert_eq!(ran.len(), 2);
        assert!(ran[0].contains("apt-get install -y git ripgrep"));
        assert_eq!(ran[1], "echo ready");
    }

    #[test]
    fn windows_multi_package_recipe_runs_each_winget_package_separately_without_and_and() {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let machines = dir.path().join("Machines");
        let yours = yours_folder(&machines);
        fs::create_dir_all(&machines).unwrap();
        fs::create_dir_all(&yours).unwrap();
        fs::write(
            yours.join("win-dev.toml"),
            r#"
name = "Win Dev"
description = "Git and 7zip"
guest = "windows"

[steps]
step_minutes = 5
packages = ["Git.Git", "7zip.7zip"]
"#,
        )
        .unwrap();

        let entry = find_for_guest(&machines, Guest::Windows, "win-dev").unwrap();
        let vm_dir = machines.join("win");
        let run_dir = store::run_folder(&machines, "win");
        fs::create_dir_all(&vm_dir).unwrap();
        fs::create_dir_all(&run_dir).unwrap();
        fs::write(
            vm_dir.join(store::MACHINE_FILE),
            r#"{"name":"Win","kind":"windows","cores":4,"memory_mb":4096,"disk":"disk.img"}"#,
        )
        .unwrap();
        record_entry(&vm_dir, &entry).unwrap();

        let me = crate::process::identify(std::process::id() as i32).unwrap();
        crate::process::write_file(&run_dir.join(crate::agent::PID_FILE), &me).unwrap();
        let sock = guest_channel::socket_path(&machines, "win");
        let listener = UnixListener::bind(&sock).unwrap();
        let srv = thread::spawn(move || {
            let mut reqs = Vec::new();
            for stream in listener.incoming().take(2) {
                let mut s = stream.unwrap();
                let mut line = String::new();
                BufReader::new(s.try_clone().unwrap()).read_line(&mut line).unwrap();
                let v: serde_json::Value = serde_json::from_str(&line).unwrap();
                assert_eq!(v["op"], "exec");
                assert!(v.get("command").is_none() || v["command"].is_null());
                let argv: Vec<String> =
                    v["argv"].as_array().unwrap().iter().map(|x| x.as_str().unwrap().to_owned()).collect();
                assert!(!argv.iter().any(|a| a.contains("&&")));
                reqs.push(argv);
                writeln!(s, r#"{{"ok":true,"exit_code":0,"stdout":"","stderr":"","timed_out":false}}"#)
                    .unwrap();
            }
            reqs
        });

        let machine = store::find(&machines, "win").unwrap();
        let outcome = run_for_machine(&machines, &machine).unwrap();
        assert_eq!(outcome, Outcome::Done);
        let ran = srv.join().unwrap();
        assert_eq!(ran.len(), 2);
        assert_eq!(ran[0][0..4], ["winget", "install", "--id", "Git.Git"]);
        assert_eq!(ran[1][0..4], ["winget", "install", "--id", "7zip.7zip"]);
    }

    #[test]
    fn step_timeout_honors_step_minutes_default_and_bounds() {
        assert_eq!(step_timeout(None), Duration::from_secs(60 * 60));
        assert_eq!(step_timeout(Some(2)), Duration::from_secs(120));
        assert_eq!(step_timeout(Some(15)), Duration::from_secs(900));
        assert_eq!(step_timeout(Some(0)), Duration::from_secs(60));
        assert_eq!(step_timeout(Some(5000)), Duration::from_secs(24 * 60 * 60));
    }

    #[test]
    fn recipe_step_minutes_passed_to_legacy_channel_and_v2_broker() {
        use crate::guest_exec::mock_v2::{MockBroker, MockExecReply, MockOutcome};
        use guesthouse_guest_exec::OpenKind;

        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let machines = dir.path().join("Machines");
        let yours = yours_folder(&machines);
        fs::create_dir_all(&machines).unwrap();
        fs::create_dir_all(&yours).unwrap();
        fs::write(
            yours.join("short.toml"),
            r#"
name = "Short"
description = "2 minute step"
guest = "ubuntu"

[steps]
step_minutes = 2
script = "echo ok"
"#,
        )
        .unwrap();
        fs::write(
            yours.join("long.toml"),
            r#"
name = "Long"
description = "15 minute step"
guest = "ubuntu"

[steps]
step_minutes = 15
script = "echo long"
"#,
        )
        .unwrap();

        let vm_dir = machines.join("ubu");
        let run_dir = store::run_folder(&machines, "ubu");
        fs::create_dir_all(&vm_dir).unwrap();
        fs::create_dir_all(&run_dir).unwrap();
        fs::write(
            vm_dir.join(store::MACHINE_FILE),
            r#"{"name":"Ubu","kind":"linux","cores":2,"memory_mb":2048,"disk":"disk.img"}"#,
        )
        .unwrap();
        let me = crate::process::identify(std::process::id() as i32).unwrap();
        crate::process::write_file(&run_dir.join(crate::agent::PID_FILE), &me).unwrap();

        // Legacy fallback receives 120_000 ms for step_minutes = 2.
        let short_entry = find_for_guest(&machines, Guest::Ubuntu, "short").unwrap();
        record_entry(&vm_dir, &short_entry).unwrap();
        let sock = guest_channel::socket_path(&machines, "ubu");
        let listener = UnixListener::bind(&sock).unwrap();
        let srv = thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut line = String::new();
            BufReader::new(s.try_clone().unwrap()).read_line(&mut line).unwrap();
            let v: serde_json::Value = serde_json::from_str(&line).unwrap();
            writeln!(s, r#"{{"ok":true,"exit_code":0,"stdout":"","stderr":"","timed_out":false}}"#).unwrap();
            v["timeout_ms"].as_u64().unwrap()
        });
        let machine = store::find(&machines, "ubu").unwrap();
        assert_eq!(run_for_machine(&machines, &machine).unwrap(), Outcome::Done);
        assert_eq!(srv.join().unwrap(), 120_000);

        // v2 broker receives full 900_000 ms (> 300 s!) and admin: true for step_minutes = 15.
        let long_entry = find_for_guest(&machines, Guest::Ubuntu, "long").unwrap();
        record_entry(&vm_dir, &long_entry).unwrap();
        let v2_sock = run_dir.join(guest_exec::AGENT_V2_SOCKET_NAME);
        let broker = MockBroker::start(&v2_sock, 2, |open| match open {
            OpenKind::Exec(req) if req.args.iter().any(|a| a.contains("long")) => {
                MockOutcome::Exec(MockExecReply::Script {
                    stdout: b"".to_vec(),
                    stderr: b"".to_vec(),
                    exit_code: Some(0),
                    error: None,
                    message: None,
                    duration_ms: 10,
                    delay: Duration::ZERO,
                })
            }
            _ => MockOutcome::Exec(MockExecReply::Script {
                stdout: b"".to_vec(),
                stderr: b"".to_vec(),
                exit_code: None,
                error: Some(ExecError::Timeout),
                message: Some("timed out".into()),
                duration_ms: 900_000,
                delay: Duration::ZERO,
            }),
        });
        assert_eq!(run_for_machine(&machines, &machine).unwrap(), Outcome::Done);
        record_entry(&vm_dir, &short_entry).unwrap();
        let failed = run_for_machine(&machines, &machine).unwrap();
        assert!(
            matches!(failed, Outcome::Failed { ref why, .. } if why == "Step timed out."),
            "unexpected outcome: {failed:?}"
        );
        let recorded = broker.recorded.clone();
        broker.join();
        let seen = recorded.lock().unwrap();
        match &seen[0] {
            OpenKind::Exec(req) => {
                assert!(req.admin);
                assert_eq!(req.command, "/bin/bash");
                assert_eq!(req.args.first().map(String::as_str), Some("-c"));
                assert_eq!(req.timeout_ms, Some(900_000));
            }
            other => panic!("expected Exec, got {other:?}"),
        }
    }

    #[test]
    fn recipes_refuse_paused_or_symlink_v2_and_missing_exit_code_and_run_legacy_detached() {
        use crate::guest_exec::mock_v2::{MockBroker, MockExecReply, MockOutcome};
        use guesthouse_guest_exec::OpenKind;
        use std::io::{BufRead, BufReader, Write};
        use std::os::unix::fs::symlink;
        use std::os::unix::net::UnixListener;
        use std::thread;

        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let machines = dir.path().join("Machines");
        let yours = yours_folder(&machines);
        fs::create_dir_all(&machines).unwrap();
        fs::create_dir_all(&yours).unwrap();
        fs::write(
            yours.join("long.toml"),
            "name = \"Long\"\ndescription = \"15m\"\nguest = \"ubuntu\"\n[steps]\nstep_minutes = 15\nscript = \"echo [[ ok ]]\"\n",
        )
        .unwrap();
        fs::write(
            yours.join("winlong.toml"),
            format!(
                "name = \"WinLong\"\ndescription = \"Win\"\nguest = \"windows\"\n[steps]\nstep_minutes = 15\nscript = \"Write-Output '{}'\"\n",
                "x".repeat(32_000)
            ),
        )
        .unwrap();

        let vm_dir = machines.join("ubu");
        let run_dir = store::run_folder(&machines, "ubu");
        fs::create_dir_all(&vm_dir).unwrap();
        fs::create_dir_all(&run_dir).unwrap();
        fs::write(
            vm_dir.join(store::MACHINE_FILE),
            r#"{"name":"Ubu","kind":"linux","cores":2,"memory_mb":2048,"disk":"disk.img"}"#,
        )
        .unwrap();
        let me = crate::process::identify(std::process::id() as i32).unwrap();
        crate::process::write_file(&run_dir.join(crate::agent::PID_FILE), &me).unwrap();
        let long_entry = find_for_guest(&machines, Guest::Ubuntu, "long").unwrap();
        record_entry(&vm_dir, &long_entry).unwrap();
        let machine = store::find(&machines, "ubu").unwrap();

        // Symlink agent-v2.sock must refuse instead of falling back to legacy.
        let v2_sock = run_dir.join(guest_exec::AGENT_V2_SOCKET_NAME);
        let dummy = dir.path().join("dummy");
        fs::write(&dummy, b"").unwrap();
        symlink(&dummy, &v2_sock).unwrap();
        let err = run_for_machine(&machines, &machine).unwrap_err();
        assert!(err.contains("symbolic link"), "unexpected err: {err}");
        fs::remove_file(&v2_sock).unwrap();

        // Paused VM must refuse instead of falling back to legacy.
        let vmm_sock = run_dir.join(crate::vmm::NATIVE_CONTROL_SOCKET);
        let vmm_listener = UnixListener::bind(&vmm_sock).unwrap();
        let vmm_srv = thread::spawn(move || {
            let (mut s, _) = vmm_listener.accept().unwrap();
            let mut line = String::new();
            BufReader::new(s.try_clone().unwrap()).read_line(&mut line).unwrap();
            writeln!(s, r#"{{"ok":true,"running":false}}"#).unwrap();
        });
        let err = run_for_machine(&machines, &machine).unwrap_err();
        assert!(err.contains("paused"), "unexpected err: {err}");
        vmm_srv.join().unwrap();
        fs::remove_file(&vmm_sock).unwrap();

        // v2 RESULT with neither error nor exit_code fails instead of reporting Done.
        let broker = MockBroker::start(&v2_sock, 3, |open| match open {
            OpenKind::CpPut(_) => MockOutcome::CpPut { error: None, message: None, report_bytes: None },
            OpenKind::Exec(req) if req.command == "powershell.exe" => {
                MockOutcome::Exec(MockExecReply::Script {
                    stdout: b"".to_vec(),
                    stderr: b"".to_vec(),
                    exit_code: Some(0),
                    error: None,
                    message: None,
                    duration_ms: 5,
                    delay: Duration::ZERO,
                })
            }
            _ => MockOutcome::Exec(MockExecReply::Script {
                stdout: b"".to_vec(),
                stderr: b"".to_vec(),
                exit_code: None,
                error: None,
                message: None,
                duration_ms: 5,
                delay: Duration::ZERO,
            }),
        });
        let outcome = run_for_machine(&machines, &machine).unwrap();
        assert!(
            matches!(outcome, Outcome::Failed { ref why, .. } if why.contains("without an exit code")),
            "unexpected outcome: {outcome:?}"
        );

        // Large Windows script uploads via cp_in and executes via powershell wrapper.
        let win_dir = machines.join("win");
        let win_run = store::run_folder(&machines, "win");
        fs::create_dir_all(&win_dir).unwrap();
        fs::create_dir_all(&win_run).unwrap();
        fs::write(
            win_dir.join(store::MACHINE_FILE),
            r#"{"name":"Win","kind":"windows","cores":2,"memory_mb":2048,"disk":"disk.img"}"#,
        )
        .unwrap();
        crate::process::write_file(&win_run.join(crate::agent::PID_FILE), &me).unwrap();
        let win_entry = find_for_guest(&machines, Guest::Windows, "winlong").unwrap();
        record_entry(&win_dir, &win_entry).unwrap();
        let win_machine = store::find(&machines, "win").unwrap();
        let _ = fs::remove_file(&v2_sock);
        let win_sock = win_run.join(guest_exec::AGENT_V2_SOCKET_NAME);
        let win_broker = MockBroker::start(&win_sock, 2, |open| match open {
            OpenKind::CpPut(_) => MockOutcome::CpPut { error: None, message: None, report_bytes: None },
            OpenKind::Exec(_) => MockOutcome::Exec(MockExecReply::Script {
                stdout: b"".to_vec(),
                stderr: b"".to_vec(),
                exit_code: Some(0),
                error: None,
                message: None,
                duration_ms: 5,
                delay: Duration::ZERO,
            }),
            OpenKind::CpGet(_) => panic!("unexpected cp_get"),
        });
        assert_eq!(run_for_machine(&machines, &win_machine).unwrap(), Outcome::Done);
        let win_uploads = win_broker.received_uploads.clone();
        let win_rec = win_broker.recorded.clone();
        win_broker.join();
        assert_eq!(win_uploads.lock().unwrap().len(), 1);
        assert!(win_uploads.lock().unwrap()[0].0.ends_with(".ps1"));
        assert!(matches!(&win_rec.lock().unwrap()[1], OpenKind::Exec(r) if r.command == "powershell.exe"));
        drop(broker);

        // Legacy detached-and-poll runner completes a 15-minute step (> 300s cap) and times out cleanly.
        let legacy_sock = guest_channel::socket_path(&machines, "ubu");
        let listener = UnixListener::bind(&legacy_sock).unwrap();
        let srv = thread::spawn(move || {
            let mut saw_start = false;
            let mut polls = 0;
            for stream in listener.incoming().take(3) {
                let mut s = stream.unwrap();
                let mut line = String::new();
                BufReader::new(s.try_clone().unwrap()).read_line(&mut line).unwrap();
                let v: serde_json::Value = serde_json::from_str(&line).unwrap();
                let cmd = v["command"].as_str().unwrap_or("");
                if !saw_start {
                    assert!(cmd.contains("nohup setsid") && cmd.contains("/bin/bash"));
                    saw_start = true;
                    writeln!(s, r#"{{"ok":true,"exit_code":0,"stdout":"","stderr":"","timed_out":false}}"#)
                        .unwrap();
                } else {
                    polls += 1;
                    let out = if polls == 1 { "RUNNING" } else { "DONE:0\n" };
                    writeln!(
                        s,
                        r#"{{"ok":true,"exit_code":0,"stdout":"{}","stderr":"","timed_out":false}}"#,
                        out.replace('\n', "\\n")
                    )
                    .unwrap();
                }
            }
            assert_eq!(polls, 2);
        });
        assert_eq!(
            run_for_machine_with_poll(&machines, &machine, Duration::from_millis(5)).unwrap(),
            Outcome::Done
        );
        srv.join().unwrap();

        // Detached timeout sends kill command and reports "Step timed out.".
        let timeout_listener = UnixListener::bind(guest_channel::socket_path(&machines, "ubu"));
        let _ = fs::remove_file(&legacy_sock);
        drop(timeout_listener);
        let timeout_res = poll_detached_step(
            &legacy_sock,
            "echo RUNNING",
            "kill -TERM",
            Duration::ZERO,
            Duration::from_millis(1),
        );
        assert_eq!(timeout_res.unwrap_err(), "Step timed out.");
    }
}
