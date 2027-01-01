// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Adopting and watching machines whose VMM outlived a previous agent or was started externally.

use super::{Agent, PID_FILE, bus_helpers, ending, id_of, lock, pause, webdav};
use crate::process::{self, Pid};
use crate::snapshots;
use crate::state::Status;
use std::fs;
use std::path::Path;
use std::thread;

/// Whether the native VMM in `run_dir` has written its own `vmm.pid` matching `pid`, meaning it
/// has finished connecting to its helpers and no longer depends on a transient launcher.
fn has_ready_vmm_pid(run_dir: &Path, pid: &Pid) -> bool {
    let own = fs::read_to_string(run_dir.join(crate::vmm::NATIVE_PID_FILE)).unwrap_or_default();
    own.trim() == pid.pid.to_string()
}

struct AdoptedRun {
    run: u64,
    ticket: u64,
}

impl Agent {
    /// Finds a live VMM by matching the pid and start time in `machine.pid`, or by checking
    /// a standalone VMM's `vmm.pid` and confirming that `vmm.sock` answers.
    pub(super) fn adopt_running(&self) {
        let Some(run_root) = self.shared.config.machines.parent().map(|dir| dir.join("Run")) else {
            return;
        };
        let Ok(entries) = fs::read_dir(&run_root) else {
            return;
        };
        for entry in entries.flatten() {
            let run_dir = entry.path();
            if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                continue;
            }
            let id = id_of(&run_dir);
            let Some(pid) = crate::vmm::live_pid(&run_dir) else {
                // Without the lock it is being started or cleared up, and none of it is left over.
                if let Some(_held) = snapshots::lock_ended(&self.shared.config.machines, &id) {
                    let _ = fs::remove_file(run_dir.join(PID_FILE));
                    // A graphics process left without its VMM is of no use to anyone.
                    self.end_leftover_host(&id, &run_dir);
                    self.end_leftover_vdec(&id, &run_dir);
                    self.stop_tpm(&run_dir);
                    bus_helpers::stop_leftovers(&run_dir);
                    webdav::stop_leftover(&run_dir);
                    crate::rest::remove_note(&run_dir);
                    crate::usb::kept::clear(&run_dir);
                }
                continue;
            };
            eprintln!("guesthouse-agent: {id}: found running again, pid {}", pid.pid);
            let mut found = ending::Found::now(&run_dir);
            // Read now: once the VMM is gone, these files may name the next run's.
            let mut helpers = bus_helpers::named(&run_dir);
            helpers.extend(webdav::named(&run_dir));
            let status = pause::found(&id, &crate::vmm::control_socket_for_run_dir(&run_dir));
            if status.is_some() {
                found.observe_pid(&run_dir, &pid);
            }
            let pause_stamp = (status == Some(Status::Paused))
                .then(|| self.read_pause_stamp_if_enabled(&id, &run_dir))
                .flatten();
            let Some(lens_binding) = self.bind_adopted_lens_for_pid(&id, &run_dir, &pid) else {
                continue;
            };
            let adopted = {
                let mut slots = lock(&self.shared.slots);
                let slot = slots.entry(id.clone()).or_default();
                super::lens::reset_lens(slot, true);
                super::lens::set_adopted_file_binding(slot, lens_binding);
                slot.run += 1;
                slot.status = Some(status.clone().unwrap_or(Status::Unresponsive));
                slot.pid = Some(pid.clone());
                slot.adopted = Some(found);
                slot.for_apps = crate::rest::read_note(&run_dir, &id);
                // An agent that is not signed may know a graphics process from requests only, and
                // none names one when the guest restarts: it goes on with the one the machine has.
                let host = super::guard::started_program(&run_dir);
                slot.started.pvg_host = crate::tools::requested(self.shared.config.signed, host);
                if status == Some(Status::Paused) {
                    super::lens::mark_adopted_paused(slot, pause_stamp);
                }
                AdoptedRun { run: slot.run, ticket: slot.ticket }
            };
            self.finish_adopted(&id, adopted, &pid, &run_dir, status.as_ref(), helpers);
        }
    }

    /// Scans `Run/` for machines started outside this agent (for example via a detached
    /// `guesthouse-vm start` or standalone `guesthouse-vmm`) and adopts them live, broadcasting
    /// a `StateChange` to subscribers. Idempotent and safe to call from `list` and periodic ticks.
    pub(crate) fn adopt_external(&self) {
        if self.shared.for_one_start {
            return;
        }
        let Some(run_root) = self.shared.config.machines.parent().map(|dir| dir.join("Run")) else {
            return;
        };
        let Ok(entries) = fs::read_dir(&run_root) else {
            return;
        };
        for entry in entries.flatten() {
            let run_dir = entry.path();
            if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                continue;
            }
            let id = id_of(&run_dir);
            if lock(&self.shared.slots)
                .get(&id)
                .is_some_and(|slot| slot.status().is_alive() || slot.install.is_running())
            {
                continue;
            }
            let Some(pid) = crate::vmm::live_pid(&run_dir) else {
                continue;
            };
            // Avoid racing a mid-boot external launcher: wait until either the control socket
            // answers or the VMM has written its own matching `vmm.pid` (meaning its helpers are up).
            let status = pause::query_status(&crate::vmm::control_socket_for_run_dir(&run_dir));
            if status.is_none() && !has_ready_vmm_pid(&run_dir, &pid) {
                continue;
            }
            let mut found = ending::Found::now(&run_dir);
            let mut helpers = bus_helpers::named(&run_dir);
            helpers.extend(webdav::named(&run_dir));
            if status.is_some() {
                found.observe_pid(&run_dir, &pid);
            }
            let pause_stamp = (status == Some(Status::Paused))
                .then(|| self.read_pause_stamp_if_enabled(&id, &run_dir))
                .flatten();
            let Some(lens_binding) = self.bind_adopted_lens_for_pid(&id, &run_dir, &pid) else {
                continue;
            };
            let adopted = {
                let mut slots = lock(&self.shared.slots);
                if slots.get(&id).is_some_and(|slot| slot.status().is_alive() || slot.install.is_running()) {
                    None
                } else {
                    let slot = slots.entry(id.clone()).or_default();
                    super::lens::reset_lens(slot, true);
                    super::lens::set_adopted_file_binding(slot, lens_binding);
                    slot.run += 1;
                    slot.pid = Some(pid.clone());
                    slot.adopted = Some(found);
                    slot.for_apps = crate::rest::read_note(&run_dir, &id);
                    let host = super::guard::started_program(&run_dir);
                    slot.started.pvg_host = crate::tools::requested(self.shared.config.signed, host);
                    if status == Some(Status::Paused) {
                        super::lens::mark_adopted_paused(slot, pause_stamp);
                    }
                    let new_status = status.clone().unwrap_or(Status::Unresponsive);
                    self.set(&id, slot, new_status);
                    Some(AdoptedRun { run: slot.run, ticket: slot.ticket })
                }
            };
            let Some(adopted) = adopted else { continue };
            eprintln!("guesthouse-agent: {id}: adopted externally started machine, pid {}", pid.pid);
            self.finish_adopted(&id, adopted, &pid, &run_dir, status.as_ref(), helpers);
        }
    }

    /// Binds an adopted run's Lens log inode when enabled, then revalidates the exact VMM `Pid`
    /// (including start time) so a replacement run started in between discards the stale adoption.
    fn bind_adopted_lens_for_pid(
        &self,
        id: &str,
        run_dir: &Path,
        expected_pid: &Pid,
    ) -> Option<super::lens::FileBinding> {
        if !self.lens_always_on_in(id, run_dir) {
            return Some(super::lens::FileBinding::Unbound);
        }
        let binding = super::lens::bind_adopted_file_id(id, run_dir);
        (crate::vmm::live_pid(run_dir).as_ref() == Some(expected_pid)).then_some(binding)
    }

    fn finish_adopted(
        &self,
        id: &str,
        adopted: AdoptedRun,
        pid: &Pid,
        run_dir: &Path,
        status: Option<&Status>,
        helpers: Vec<Pid>,
    ) {
        self.adopt_host(id, adopted.run, run_dir);
        self.adopt_vdec(id, run_dir);
        self.adopt_share(id, run_dir);
        if status.is_none() {
            self.recheck_adopted(id, adopted.run, adopted.ticket);
        } else if status == Some(&Status::Running) {
            self.share_adopted(id, adopted.run);
        }
        let agent = self.clone();
        let id = id.to_owned();
        let pid = pid.clone();
        let run_dir = run_dir.to_path_buf();
        thread::spawn(move || agent.watch_found(&id, adopted.run, &pid, &run_dir, &helpers));
    }

    /// An adopted VMM has no wait status for this agent. Watch its pid and use the files
    /// it leaves behind to diagnose its exit (`ending::Found`).
    fn watch_found(&self, id: &str, run: u64, pid: &Pid, run_dir: &Path, helpers: &[Pid]) {
        process::wait_for_exit(pid);
        let end_helpers = || {
            for helper in helpers {
                process::terminate(helper);
            }
        };
        let found = lock(&self.shared.slots)
            .get_mut(id)
            .filter(|slot| slot.run == run)
            .and_then(|slot| slot.adopted.take());
        let Some(found) = found else { return end_helpers() };
        let mut ending = found.ending(run_dir);
        if ending.restarts && self.shared.for_one_start {
            // The app's agent starts it again, with a throwaway's disk as it is.
            self.clear_up(id, run, run_dir, true, end_helpers);
            ending.restarts = false;
            self.apply(id, Some(run), crate::state::Event::Exited(ending));
            return;
        }
        self.run_ended(id, run, run_dir, ending, end_helpers);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::pause::tests::config;
    use serde_json::Value;
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixListener;
    use std::sync::mpsc;
    use std::time::Duration;

    const WAIT: Duration = Duration::from_secs(5);
    const QUIET: Duration = Duration::from_millis(200);

    fn spawn_status_sock(run_dir: &Path, running: bool) {
        let listener = UnixListener::bind(run_dir.join(crate::vmm::NATIVE_CONTROL_SOCKET)).unwrap();
        thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { return };
                let mut line = String::new();
                if BufReader::new(stream.try_clone().unwrap()).read_line(&mut line).unwrap_or(0) == 0 {
                    continue;
                }
                let _ = writeln!(stream, r#"{{"ok":true,"running":{running}}}"#);
            }
        });
    }

    #[test]
    fn adopt_external_skips_mid_boot_machine_until_helpers_or_socket_ready() {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let machines = dir.path().join("Machines");
        let agent = Agent::new(config(machines.clone()));
        let (tx, rx) = mpsc::channel();
        let _sub = agent.subscribe(tx);

        // Simulate a detached `guesthouse-vm start` that has written `machine.pid` but whose VMM
        // has not opened `vmm.sock` or written `vmm.pid` yet.
        let run = crate::store::run_folder(&machines, "ext-boot");
        fs::create_dir_all(&run).unwrap();
        let me = process::identify(std::process::id() as i32).unwrap();
        process::write_file(&run.join(PID_FILE), &me).unwrap();

        agent.adopt_external();
        assert!(rx.recv_timeout(QUIET).is_err());
        assert!(agent.list().iter().all(|m| m.machine != "ext-boot"));

        // Once `vmm.sock` comes up and answers status, `adopt_external` adopts it and broadcasts.
        spawn_status_sock(&run, true);
        agent.adopt_external();
        let line = rx.recv_timeout(WAIT).unwrap();
        let evt: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(evt["event"], "state");
        assert_eq!(evt["machine"], "ext-boot");
        assert_eq!(evt["state"], "running");
        assert_eq!(
            agent.list().into_iter().find(|m| m.machine == "ext-boot").map(|m| m.state),
            Some("running".to_owned())
        );
    }

    #[test]
    fn adopt_external_is_idempotent_and_agent_list_triggers_it() {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let machines = dir.path().join("Machines");
        let agent = Agent::new(config(machines.clone()));
        let (tx, rx) = mpsc::channel();
        let _sub = agent.subscribe(tx);

        let run = crate::store::run_folder(&machines, "ext-vm");
        fs::create_dir_all(&run).unwrap();
        let me = process::identify(std::process::id() as i32).unwrap();
        process::write_file(&run.join(PID_FILE), &me).unwrap();
        fs::write(run.join(crate::vmm::NATIVE_PID_FILE), format!("{}\n", me.pid)).unwrap();
        spawn_status_sock(&run, true);

        // `Agent::list()` triggers live external adoption and broadcasts one StateChange.
        let listed = agent.list();
        assert_eq!(
            listed.into_iter().find(|m| m.machine == "ext-vm").map(|m| m.state),
            Some("running".to_owned())
        );
        let first_evt: Value = serde_json::from_str(&rx.recv_timeout(WAIT).unwrap()).unwrap();
        assert_eq!(first_evt["machine"], "ext-vm");
        assert_eq!(first_evt["state"], "running");
        let run_num = lock(&agent.shared.slots)["ext-vm"].run;

        // Repeated calls are idempotent: run counter does not advance and no duplicate event fires.
        agent.adopt_external();
        let _ = agent.list();
        assert_eq!(lock(&agent.shared.slots)["ext-vm"].run, run_num);
        assert!(rx.recv_timeout(QUIET).is_err());
        assert!(!agent.is_idle());
    }

    #[test]
    fn adopt_external_respects_for_one_start_isolation() {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let machines = dir.path().join("Machines");
        let agent = Agent::for_one_start(config(machines.clone()));

        let run = crate::store::run_folder(&machines, "other-vm");
        fs::create_dir_all(&run).unwrap();
        let me = process::identify(std::process::id() as i32).unwrap();
        process::write_file(&run.join(PID_FILE), &me).unwrap();
        spawn_status_sock(&run, true);

        agent.adopt_external();
        assert!(!lock(&agent.shared.slots).contains_key("other-vm"));
    }

    #[test]
    fn bind_adopted_lens_discards_stale_adoption_when_vmm_pid_changes() {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let machines = dir.path().join("Machines");
        let agent = Agent::new(config(machines.clone()));
        agent.set_lens_enabled_for_test("ext-pid", true);

        let run = crate::store::run_folder(&machines, "ext-pid");
        fs::create_dir_all(&run).unwrap();
        let me = process::identify(std::process::id() as i32).unwrap();
        process::write_file(&run.join(PID_FILE), &me).unwrap();

        // Matching live PID binds the run's inode cleanly.
        assert!(matches!(
            agent.bind_adopted_lens_for_pid("ext-pid", &run, &me),
            Some(super::super::lens::FileBinding::Bound(_))
        ));

        // If a replacement VMM wrote a different PID (or start time), stale adoption is discarded.
        let mut other = std::process::Command::new("/bin/sleep").arg("10").spawn().unwrap();
        let replacement = process::identify(other.id() as i32).unwrap();
        process::write_file(&run.join(PID_FILE), &replacement).unwrap();
        let result = agent.bind_adopted_lens_for_pid("ext-pid", &run, &me);
        let _ = other.kill();
        let _ = other.wait();
        assert!(result.is_none(), "expected stale adoption to be discarded, got {result:?}");
    }
}
