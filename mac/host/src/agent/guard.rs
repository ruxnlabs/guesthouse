// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! The VMM forwards graphics requests to a separate process, `guesthouse-pvg-host`.
//! The agent starts it first and waits for its socket before starting the VMM.
//!
//! - When the VMM exits, the agent gives pvg-host `HOST_EXIT_WAIT` to exit on its own.
//! - If pvg-host exits first, its keeper child may still hold the VMM's connection at
//!   `host.keep`. The agent starts a replacement with `--resume` so the guest can keep
//!   running. It tries at most `RESTARTS_MOST` times in `RESTART_WINDOW`.
//! - If the graphics process cannot restart, the agent reports its last output line as
//!   the machine's failure reason and stops the VMM.
//! - A new agent can find the graphics process by its pid and start time in `host.pid`
//!   in the run folder. Its output goes to `host.out`.

use super::{Agent, diagnostics, lock};
use crate::launch::{self, Launch};
use crate::process::{self, Pid};
use crate::state::{Ending, Event, Status};
use std::fs;
use std::os::unix::fs::FileTypeExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::thread;
use std::time::{Duration, Instant};

const HOST_PID_FILE: &str = "host.pid";
const HOST_LOG: &str = "host.out";
/// What the graphics process was started with, a line each, the program first: for the start of
/// another in its place, also by an agent that found the machine running.
const HOST_ARGS_FILE: &str = "host.args";
/// The keeper's socket sits beside the one the VMM connects to (pvg-host's `keep::EXTENSION`).
const KEEPER_EXTENSION: &str = "keep";
/// A graphics process that keeps ending is not started for ever.
const RESTARTS_MOST: usize = 3;
const RESTART_WINDOW: Duration = Duration::from_secs(60);
/// How long the graphics process has to open its socket (run.sh waits five seconds).
const SOCKET_WAIT: Duration = Duration::from_secs(5);
/// How long to wait for the graphics process after the VMM exits and after SIGTERM.
const HOST_EXIT_WAIT: Duration = Duration::from_secs(3);
const HOST_TERM_WAIT: Duration = Duration::from_secs(3);
const POLL: Duration = Duration::from_millis(50);

impl Agent {
    /// Locates and checks the graphics process (`guesthouse-pvg-host`).
    pub(super) fn find_graphics_host(&self, pvg_host: Option<&str>) -> Result<PathBuf, String> {
        let host = match pvg_host.filter(|path| !path.is_empty()) {
            Some(path) => PathBuf::from(path),
            None => self
                .shared
                .config
                .pvg_host
                .clone()
                .ok_or("There is no graphics process (guesthouse-pvg-host) to start the machine with.")?,
        };
        if !host.is_file() {
            return Err(format!("The graphics process is not at {}", host.display()));
        }
        Ok(host)
    }

    /// Verifies Kosmodrom support for native `guesthouse-vmm` and locates `kosmfb.rom` beside
    /// any of `search_bins` or `firmware_dir`.
    pub(super) fn settle_kosm_for(
        &self,
        launch: &mut Launch,
        vmm_knows_kosm_only: bool,
        search_bins: &[&Path],
        host: &Path,
    ) -> Result<(), String> {
        if let Some(why) = launch::kosm_cannot_start(vmm_knows_kosm_only, host) {
            return Err(format!("Kosmodrom's graphics device cannot start: {why}."));
        }
        if launch.kosm_rom.is_none() {
            let mut dirs = Vec::new();
            for bin in search_bins {
                dirs.extend(crate::install::steps::firmware_dirs_of(bin));
            }
            dirs.extend(self.shared.config.install.firmware_dir.clone());
            launch.kosm_rom =
                dirs.iter().map(|dir| dir.join(launch::KOSM_ROM_FILE)).find(|rom| rom.is_file());
        }
        Ok(())
    }

    fn apply_lens_env(&self, id: &str, cmd: &mut std::process::Command) {
        super::lens::apply_lens_env_for(cmd, self.lens_enabled_for(id), id);
    }

    /// Starts the graphics process and waits for its socket. If it ends first, the start
    /// fails with the last line it printed.
    pub(super) fn start_host(&self, id: &str, run: u64, launch: &Launch, host: &Path) -> Result<(), String> {
        let run_dir = &launch.run_dir;
        for stale in [
            &launch.host_socket,
            &launch.host_control,
            &run_dir.join(HOST_PID_FILE),
            &run_dir.join(HOST_LOG),
            &run_dir.join(HOST_ARGS_FILE),
        ] {
            let _ = fs::remove_file(stale);
        }
        let log = crate::agent_log::output(&run_dir.join(HOST_LOG), false)
            .map_err(|e| format!("cannot write {HOST_LOG}: {e}"))?;
        let mut cmd = crate::environment::Child::Graphics.command(host);
        cmd.args(launch::host_args(launch))
            .current_dir(run_dir)
            .stdin(Stdio::null())
            .stdout(log.try_clone().map_err(|e| e.to_string())?)
            .stderr(log)
            // Its own process group, so a signal meant for the agent does not reach it.
            .process_group(0);
        self.apply_lens_env(id, &mut cmd);
        let mut child = cmd.spawn().map_err(|e| format!("cannot run {}: {e}", host.display()))?;
        let pid = process::identify(child.id() as i32)
            .unwrap_or(Pid { pid: child.id() as i32, started: "0.000000".into() });
        let _ = process::write_file(&run_dir.join(HOST_PID_FILE), &pid);
        if let Some(slot) = lock(&self.shared.slots).get_mut(id) {
            slot.host = Some(pid);
        }
        let deadline = Instant::now() + SOCKET_WAIT;
        loop {
            if is_socket(&launch.host_socket) {
                break;
            }
            if let Ok(Some(_)) = child.try_wait() {
                let _ = fs::remove_file(run_dir.join(HOST_PID_FILE));
                self.forget_host(id);
                let line = last_line(&run_dir.join(HOST_LOG)).unwrap_or_else(|| "it ended".into());
                return Err(format!("The graphics process stopped before it was ready: {line}"));
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                let _ = fs::remove_file(run_dir.join(HOST_PID_FILE));
                self.forget_host(id);
                return Err("The graphics process did not open its socket in time.".into());
            }
            thread::sleep(POLL);
        }
        let mut started = vec![host.display().to_string()];
        started.extend(launch::host_args(launch));
        let _ = fs::write(run_dir.join(HOST_ARGS_FILE), started.join("\n"));
        // From here its end is news: watched for as long as the machine runs.
        let agent = self.clone();
        let (watch_id, watch_dir) = (id.to_string(), run_dir.clone());
        thread::spawn(move || {
            let _ = child.wait();
            agent.host_ended(&watch_id, run, &watch_dir);
        });
        Ok(())
    }

    fn forget_host(&self, id: &str) {
        if let Some(slot) = lock(&self.shared.slots).get_mut(id) {
            slot.host = None;
        }
    }

    /// If the graphics process exits before the VMM, try to restart it. On failure,
    /// report its last output line and stop the VMM.
    fn host_ended(&self, id: &str, run: u64, run_dir: &Path) {
        let exited_ts = if self.lens_enabled_for(id) { guesthouse_helper_mac::lens_log::now_ns() } else { 0 };
        let (vmm, host) = {
            let mut slots = lock(&self.shared.slots);
            let Some(slot) = slots.get_mut(id).filter(|slot| slot.run == run) else {
                return;
            };
            // Until the VMM starts, the startup path handles failures.
            (slot.pid.clone(), slot.host.take())
        };
        if let Some(host) = host {
            process::remove_file_of(&run_dir.join(HOST_PID_FILE), &host);
        }
        let Some(vmm) = vmm.filter(process::is_running) else {
            return;
        };
        if self.restart_host(id, run, run_dir) {
            self.lens_note_host_exited_at(id, run, exited_ts, false);
            return;
        }
        self.lens_note_host_exited_at(id, run, exited_ts, true);
        let line = last_line(&run_dir.join(HOST_LOG)).unwrap_or_else(|| "it ended".into());
        eprintln!("guesthouse-agent: {id}: the graphics process ended first: {line}");
        // Told with the failure that follows.
        self.note_graphics(id, run, false, |news| {
            news.lost = true;
            news.said = Some(line.clone());
        });
        let mut ending = Ending::new(false, format!("The graphics process ended: {line}"));
        ending.log = Some(run_dir.join(HOST_LOG));
        let status = self.apply(id, Some(run), Event::Exited(ending));
        if matches!(status, Status::Failed { .. }) {
            process::terminate(&vmm);
        }
    }

    /// Starts a replacement graphics process if a keeper holds the VMM's connection.
    /// Returns `false` if the restart fails or the restart limit has been reached.
    fn restart_host(&self, id: &str, run: u64, run_dir: &Path) -> bool {
        let Ok(started) = fs::read_to_string(run_dir.join(HOST_ARGS_FILE)) else {
            return false;
        };
        let mut words = started.lines().map(str::to_owned);
        // A signed agent runs its bundle's own, whatever a file names.
        let named = words.next().map(PathBuf::from);
        let own = if self.shared.config.signed { self.shared.config.pvg_host.clone() } else { named };
        let Some(host) = own else { return false };
        let args: Vec<String> = words.collect();
        let socket = args.iter().position(|arg| arg == "--socket").and_then(|at| args.get(at + 1));
        let Some(keeper) = socket.map(|socket| Path::new(socket).with_extension(KEEPER_EXTENSION)) else {
            return false;
        };
        if !is_socket(&keeper) {
            return false;
        }
        {
            let mut slots = lock(&self.shared.slots);
            let Some(slot) = slots.get_mut(id).filter(|slot| slot.run == run) else {
                return false;
            };
            let now = Instant::now();
            slot.host_restarts.retain(|at| now.duration_since(*at) < RESTART_WINDOW);
            if slot.host_restarts.len() >= RESTARTS_MOST {
                eprintln!(
                    "guesthouse-agent: {id}: the graphics process ended {} times in {} s: not started again",
                    RESTARTS_MOST + 1,
                    RESTART_WINDOW.as_secs()
                );
                return false;
            }
            slot.host_restarts.push(now);
        }
        let line = last_line(&run_dir.join(HOST_LOG)).unwrap_or_else(|| "it ended".into());
        let spawned = crate::agent_log::output(&run_dir.join(HOST_LOG), true).and_then(|log| {
            let mut cmd = crate::environment::Child::Graphics.command(&host);
            cmd.args(&args)
                .arg("--resume")
                .arg(&keeper)
                .current_dir(run_dir)
                .stdin(Stdio::null())
                .stdout(log.try_clone()?)
                .stderr(log)
                .process_group(0);
            self.apply_lens_env(id, &mut cmd);
            cmd.spawn()
        });
        let mut child = match spawned {
            Ok(child) => child,
            Err(error) => {
                eprintln!("guesthouse-agent: {id}: cannot start the graphics process again: {error}");
                return false;
            }
        };
        let pid = process::identify(child.id() as i32)
            .unwrap_or(Pid { pid: child.id() as i32, started: "0.000000".into() });
        let _ = process::write_file(&run_dir.join(HOST_PID_FILE), &pid);
        eprintln!(
            "guesthouse-agent: {id}: the graphics process ended while the machine runs ({line}): another takes its place, pid {}",
            pid.pid
        );
        if let Some(slot) = lock(&self.shared.slots).get_mut(id) {
            slot.host = Some(pid);
        }
        self.note_graphics(id, run, true, |news| {
            news.restarts += 1;
            news.said = Some(line);
        });
        let agent = self.clone();
        let (watch_id, watch_dir) = (id.to_string(), run_dir.to_path_buf());
        thread::spawn(move || {
            let _ = child.wait();
            agent.host_ended(&watch_id, run, &watch_dir);
        });
        true
    }

    /// Give the graphics process time to exit with the VMM before sending SIGTERM, then SIGKILL.
    pub(super) fn stop_host(&self, id: &str) {
        let pid = lock(&self.shared.slots).get_mut(id).and_then(|slot| slot.host.take());
        let Some(pid) = pid else { return };
        end(&pid);
        process::remove_file_of(&self.run_dir_of(id).join(HOST_PID_FILE), &pid);
    }

    fn run_dir_of(&self, id: &str) -> PathBuf {
        crate::store::run_folder(&self.shared.config.machines, id)
    }

    /// End a graphics process found at startup after its VMM has exited.
    pub(super) fn end_leftover_host(&self, id: &str, run_dir: &Path) {
        let file = run_dir.join(HOST_PID_FILE);
        if let Some(pid) = process::read_file(&file)
            && process::is_running(&pid)
        {
            eprintln!("guesthouse-agent: {id}: ending a graphics process left without its VMM");
            end(&pid);
        }
        let _ = fs::remove_file(file);
    }

    /// Finds the graphics process of a machine found running again, and watches it.
    pub(super) fn adopt_host(&self, id: &str, run: u64, run_dir: &Path) {
        let Some(pid) = process::read_file(&run_dir.join(HOST_PID_FILE)) else {
            return;
        };
        if !process::is_running(&pid) {
            let _ = fs::remove_file(run_dir.join(HOST_PID_FILE));
            return;
        }
        if let Some(slot) = lock(&self.shared.slots).get_mut(id) {
            slot.host = Some(pid.clone());
        }
        eprintln!("guesthouse-agent: {id}: found the graphics process again, pid {}", pid.pid);
        let agent = self.clone();
        let (id, dir) = (id.to_string(), run_dir.to_path_buf());
        thread::spawn(move || {
            process::wait_for_exit(&pid);
            agent.host_ended(&id, run, &dir);
        });
    }
}

/// The program of the graphics process started in `run_dir`, if it is still there.
pub(super) fn started_program(run_dir: &Path) -> Option<String> {
    let started = fs::read_to_string(run_dir.join(HOST_ARGS_FILE)).ok()?;
    started.lines().next().filter(|program| Path::new(program).is_file()).map(str::to_owned)
}

/// Gives a process that should be leaving a moment, then asks, then kills.
fn end(pid: &Pid) {
    wait_gone(pid, HOST_EXIT_WAIT);
    if process::is_running(pid) {
        process::terminate(pid);
        wait_gone(pid, HOST_TERM_WAIT);
    }
    if process::is_running(pid) {
        // SAFETY: kill has no memory effects; the pid was checked just above.
        unsafe { libc::kill(pid.pid, libc::SIGKILL) };
    }
}

fn wait_gone(pid: &Pid, limit: Duration) {
    let deadline = Instant::now() + limit;
    while process::is_running(pid) && Instant::now() < deadline {
        thread::sleep(POLL);
    }
}

fn is_socket(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|meta| meta.file_type().is_socket())
}

/// The last line of a file that is not blank, cut to a reasonable length.
fn last_line(path: &Path) -> Option<String> {
    diagnostics::last(path, 0, None, "")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::pause;
    use crate::store;
    use guesthouse_helper_mac::lens_log::LENS_EVENTS_FILE;

    #[test]
    fn a_machine_can_have_its_events_written_by_itself() {
        if crate::environment::lens_events_enabled() {
            return; // It is on for all machines here.
        }
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let machines = dir.path().join("Machines");
        let run_dir = store::run_folder(&machines, "gfx");
        fs::create_dir_all(&run_dir).unwrap();
        let agent = Agent::new(pause::tests::config(machines));
        let is_helper_told = || {
            let mut cmd = std::process::Command::new("/usr/bin/true");
            agent.apply_lens_env("gfx", &mut cmd);
            cmd.get_envs().any(|(name, _)| name == crate::environment::LENS_EVENTS)
        };
        // Started without, and not by what was set since.
        assert!(!agent.settle_lens_for_start("gfx", false));
        assert!(!is_helper_told() && !agent.lens_enabled_in("gfx", &run_dir));

        assert!(agent.settle_lens_for_start("gfx", true));
        assert!(is_helper_told());
        agent.prepare_fresh_lens_log("gfx", &run_dir, true).unwrap();
        {
            let mut slots = lock(&agent.shared.slots);
            let slot = slots.get_mut("gfx").unwrap();
            slot.run = 1;
            slot.status = Some(Status::Running);
            slot.pid = Some(process::identify(std::process::id() as i32).unwrap());
        }
        // The agent's own rows are in the log too, so that a pause is no slow frame there.
        agent.lens_note_paused("gfx", 1);
        agent.flush_lens_for_test("gfx");
        let rows = fs::read_to_string(run_dir.join(LENS_EVENTS_FILE)).unwrap();
        assert!(rows.contains("vm.pause"), "{rows}");

        // An agent that finds the machine running goes by its log.
        let next = Agent::new(pause::tests::config(dir.path().join("Machines")));
        assert!(!next.lens_enabled_for("gfx") && next.lens_enabled_in("gfx", &run_dir));
    }

    #[test]
    fn stale_host_ended_writes_nothing_into_a_replacement_run() {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let machines = dir.path().join("Machines");
        let run_dir = store::run_folder(&machines, "gfx");
        fs::create_dir_all(&run_dir).unwrap();
        let agent = Agent::new(pause::tests::config(machines));
        let me = process::identify(std::process::id() as i32).unwrap();
        {
            let mut slots = lock(&agent.shared.slots);
            let slot = slots.entry("gfx".to_owned()).or_default();
            slot.run = 2;
            slot.status = Some(Status::Running);
            slot.pid = Some(me);
        }
        agent.set_lens_enabled_for_test("gfx", true);

        // Watcher from run 1 finishes only after run 2 has started.
        agent.host_ended("gfx", 1, &run_dir);
        agent.flush_lens_for_test("gfx");
        assert!(!run_dir.join(LENS_EVENTS_FILE).exists());
    }
}
