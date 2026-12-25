// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Mac host integration for `shared/recipes` (`guesthouse-recipes-core`): locating shipped and
//! user recipes, fitting hardware limits, persisting chosen recipes, and running recipe steps
//! inside a running guest over `guest_channel::exec`.

pub use guesthouse_recipes_core::{
    CHOSEN_FILE, Chosen, Entry, Fitted, Guest, Limits, Listing, OUTCOME_FILE, Outcome, Recipe, Source, Usual,
    find, fit, lean, origin_and_outcome, origin_text, read_chosen, read_outcome, summary, what_it_will_run,
    write_chosen, write_outcome,
};

use crate::guest_channel::{self, ExecRequest};
use crate::store::{self, Machine};
use crate::vmm;
use std::path::{Path, PathBuf};
use std::time::Duration;

const RECIPE_STEP_TIMEOUT: Duration = Duration::from_secs(300);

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
                if let Err(why) = run_step(&socket, cmd) {
                    let outcome = Outcome::Failed { step, why };
                    let _ = write_outcome(folder, &outcome);
                    return Ok(outcome);
                }
            }
            Guest::Windows => {
                for pkg in &chosen.recipe.steps.packages {
                    let step = format!("Install {pkg}");
                    let req = ExecRequest {
                        argv: vec![
                            "winget".into(),
                            "install".into(),
                            "--id".into(),
                            pkg.clone(),
                            "--accept-package-agreements".into(),
                            "--accept-source-agreements".into(),
                            "--silent".into(),
                        ],
                        command: None,
                        cwd: None,
                        timeout: RECIPE_STEP_TIMEOUT,
                    };
                    if let Err(why) = run_step_req(&socket, &req) {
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
        if let Err(why) = run_step(&socket, script.to_owned()) {
            let outcome = Outcome::Failed { step, why };
            let _ = write_outcome(folder, &outcome);
            return Ok(outcome);
        }
    }

    write_outcome(folder, &Outcome::Done).map_err(|e| e.to_string())?;
    Ok(Outcome::Done)
}

fn run_step(socket: &Path, command: String) -> Result<(), String> {
    let req =
        ExecRequest { argv: Vec::new(), command: Some(command), cwd: None, timeout: RECIPE_STEP_TIMEOUT };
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
}
