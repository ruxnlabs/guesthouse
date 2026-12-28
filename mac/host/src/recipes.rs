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
use crate::guest_exec::{self, AgentSockConnector, ExecOptions, Output};
use crate::store::{self, Machine};
use crate::vmm;
use guesthouse_guest_exec::{ExecError, ExecOpen};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Default per-step timeout when a recipe omits `step_minutes`, matching Linux (`60` minutes).
pub(crate) const DEFAULT_RECIPE_STEP_MINUTES: u32 = 60;
/// Maximum allowed `step_minutes` value, matching `shared/recipes/src/format.rs`.
const MAX_RECIPE_STEP_MINUTES: u32 = 24 * 60;
const RECIPE_OUTPUT_LIMIT: usize = 32 * 1024;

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
    let folder = Path::new(&machine.folder);
    let chosen =
        read_chosen(folder).ok_or_else(|| format!("{} does not have a recipe configured.", machine.name))?;
    if chosen.recipe.steps.is_empty() {
        write_outcome(folder, &Outcome::Done).map_err(|e| e.to_string())?;
        return Ok(Outcome::Done);
    }
    let run_dir = store::run_folder(machines, &machine.id);
    if vmm::live_pid(&run_dir).is_none() {
        return Err(format!("{} is not running.", machine.name));
    }
    let timeout = step_timeout(chosen.recipe.steps.step_minutes);
    let use_v2 = guest_exec::agent_sock::is_ready(machines, machine);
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
                    run_step(&socket, cmd, timeout)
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
                    run_step_v2(machines, machine, "/bin/sh", vec!["-c".into(), script.to_owned()], timeout)
                }
                Guest::Windows => run_step_v2(
                    machines,
                    machine,
                    "powershell.exe",
                    vec![
                        "-NoProfile".into(),
                        "-NonInteractive".into(),
                        "-ExecutionPolicy".into(),
                        "Bypass".into(),
                        "-Command".into(),
                        script.to_owned(),
                    ],
                    timeout,
                ),
            }
        } else {
            run_step(&socket, script.to_owned(), timeout)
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
    let code = res.exit_code().unwrap_or(0);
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

fn run_step(socket: &Path, command: String, timeout: Duration) -> Result<(), String> {
    let req = ExecRequest { argv: Vec::new(), command: Some(command), cwd: None, timeout };
    run_step_req(socket, &req)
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
                cmds.push(v["command"].as_str().unwrap().to_owned());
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
                assert_eq!(req.timeout_ms, Some(900_000));
            }
            other => panic!("expected Exec, got {other:?}"),
        }
    }
}
