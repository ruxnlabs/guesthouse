// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Adopting and watching machines whose VMM outlived a previous agent.

use super::{Agent, PID_FILE, bus_helpers, ending, id_of, lock, pause, webdav};
use crate::process::{self, Pid};
use crate::snapshots;
use crate::state::Status;
use std::fs;
use std::path::Path;
use std::thread;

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
            let (run, ticket) = {
                let mut slots = lock(&self.shared.slots);
                let slot = slots.entry(id.clone()).or_default();
                slot.run += 1;
                slot.status = Some(status.clone().unwrap_or(Status::Unresponsive));
                slot.pid = Some(pid.clone());
                slot.adopted = Some(found);
                slot.for_apps = crate::rest::read_note(&run_dir, &id);
                // An agent that is not signed may know a graphics process from requests only, and
                // none names one when the guest restarts: it goes on with the one the machine has.
                let host = super::guard::started_program(&run_dir);
                slot.started.pvg_host = crate::tools::requested(self.shared.config.signed, host);
                (slot.run, slot.ticket)
            };
            self.adopt_host(&id, run, &run_dir);
            self.adopt_vdec(&id, &run_dir);
            self.adopt_share(&id, &run_dir);
            if status.is_none() {
                self.recheck_adopted(&id, run, ticket);
            } else if status == Some(Status::Running) {
                self.share_adopted(&id, run);
            }
            let agent = self.clone();
            thread::spawn(move || agent.watch_found(&id, run, &pid, &run_dir, &helpers));
        }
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
