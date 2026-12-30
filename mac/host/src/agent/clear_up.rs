// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Clearing up after a run whose VMM is gone.
//!
//! The next run uses the same run folder and may be another process's to start (`guesthouse-vm`
//! beside the app's agent). So this holds the machine's folder lock, which a start waits for. If a
//! start was faster the folder is that run's already: then only the processes this run is known to
//! have are ended, and no file is touched.

use super::{Agent, PID_FILE, bus_helpers, lock, webdav};
use crate::state::{Ending, Event, Stage, Status};
use crate::{guest_files, input_ring, launch, snapshots, store, throwaway};
use std::fs;
use std::path::Path;

/// Called under the machine lock both before a start and after a stop. A VMM from
/// an earlier release may have left any of these in the same run folder.
pub(super) fn remove_bus_files(run_dir: &Path) {
    let files = [
        input_ring::BUS_INPUT_SHM_FILE,
        input_ring::BUS_INPUT_WAKE_FILE,
        input_ring::LEGACY_BUS_INPUT_SHM_FILE,
        input_ring::LEGACY_BUS_INPUT_WAKE_FILE,
        launch::INPUT_RING_FILE,
        launch::INPUT_WAKE_FILE,
        launch::INPUT_SOCKET_FILE,
        "qmp.sock",
        "remote.sock",
    ];
    for name in
        files.into_iter().chain(guest_files::BUS_STREAM_FILES).chain(guest_files::LEGACY_BUS_STREAM_FILES)
    {
        let _ = fs::remove_file(run_dir.join(name));
    }
}

impl Agent {
    /// Clears up after `run` and says how it ended. What a throwaway machine wrote goes with the
    /// run, but a guest that restarts still needs it.
    pub(super) fn run_ended(
        &self,
        id: &str,
        run: u64,
        run_dir: &Path,
        ending: Ending,
        end_own: impl FnOnce(),
    ) {
        let going = lock(&self.shared.slots)
            .get(id)
            .is_some_and(|slot| matches!(slot.status(), Status::ShuttingDown { .. }));
        let goes_on = ending.restarts && !going;
        self.clear_up(id, run, run_dir, goes_on, end_own);
        let status = self.apply(id, Some(run), Event::Exited(ending));
        if goes_on && matches!(status, Status::Stopped | Status::Failed { .. }) {
            self.clear_throwaway(id);
        }
    }

    /// Clears what a throwaway machine kept for a start after a restart that did not come.
    pub(super) fn clear_throwaway(&self, id: &str) {
        let machines = &self.shared.config.machines;
        if let Some(_held) = snapshots::wait_ended(machines, id) {
            let run_dir = store::run_folder(machines, id);
            throwaway::cleanup_after_stop(machines, id, &run_dir, self.may_go_unstarted(id));
        }
    }

    /// Whether a machine with the mark to delete itself goes though it did not come up. Not one whose
    /// Throwaway is off: an older version left the mark there, and it may hold work.
    fn may_go_unstarted(&self, id: &str) -> bool {
        !store::find(&self.shared.config.machines, id).is_ok_and(|machine| !machine.throwaway)
    }

    /// Whether the VMM of `run` ended before the machine was up. Also said of a run whose slot a newer
    /// start has by now, as it cannot be told any more.
    fn never_up(&self, id: &str, run: u64) -> bool {
        lock(&self.shared.slots).get(id).is_some_and(|slot| {
            slot.run != run
                || matches!(slot.status(), Status::Starting | Status::Failed { stage: Stage::Start, .. })
        })
    }

    /// Ends what `run` of machine `id` still has and clears its run folder, but for a throwaway's
    /// copies when it `goes_on`. `end_own` ends the processes no slot keeps. The lock is let go on
    /// return, so the machine can start again.
    pub(super) fn clear_up(&self, id: &str, run: u64, run_dir: &Path, goes_on: bool, end_own: impl FnOnce()) {
        let machines = &self.shared.config.machines;
        // With the lock first: a helper takes its socket along as it ends, and it must not be the one
        // of a start that comes in between.
        let held = snapshots::wait_ended(machines, id);
        end_own();
        let Some(_held) = held else {
            self.end_tracked(id, run, run_dir);
            return;
        };
        remove_bus_files(run_dir);
        for file in [
            PID_FILE,
            "camera.sock",
            crate::vmm::NATIVE_CONTROL_SOCKET,
            crate::vmm::NATIVE_PID_FILE,
            crate::vmm::BACKEND_MARKER_FILE,
            "serial.sock",
            bus_helpers::AGENT_GUEST_SOCK,
            bus_helpers::AGENT_V2_SOCKET_NAME,
            // The next run begins with its own size.
            crate::screen_size::LEFT_FILE,
        ] {
            let _ = fs::remove_file(run_dir.join(file));
        }
        self.share_stop(id);
        let _ = fs::remove_file(run_dir.join(super::share::RMHOST_LOCK_FILE));
        super::lens::remove_pause_stamp(run_dir);
        self.stop_vdec(id, run_dir);
        bus_helpers::stop_leftovers(run_dir);
        webdav::stop_leftover(run_dir);
        self.stop_host(id);
        self.stop_tpm(run_dir);
        if !goes_on {
            crate::rest::remove_note(run_dir);
            crate::usb::kept::clear(run_dir);
            let goes = !self.never_up(id, run) || self.may_go_unstarted(id);
            throwaway::cleanup_after_stop(machines, id, run_dir, goes);
        }
    }

    /// Ends the processes the slot has of `run`, unless a newer run has the slot.
    fn end_tracked(&self, id: &str, run: u64, run_dir: &Path) {
        if lock(&self.shared.slots).get(id).is_some_and(|slot| slot.run == run) {
            self.share_stop(id);
            self.end_vdec(id, run_dir);
            self.stop_host(id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::pause;
    use std::os::unix::net::UnixListener;

    #[test]
    fn clear_up_removes_native_and_legacy_run_files_but_keeps_the_vmm_log() {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let machines = dir.path().join("Machines");
        let folder = machines.join("m");
        let run_dir = store::run_folder(&machines, "m");
        fs::create_dir_all(&folder).unwrap();
        fs::create_dir_all(&run_dir).unwrap();
        let agent = Agent::new(pause::tests::config(machines));

        let removed = [
            PID_FILE,
            "camera.sock",
            crate::vmm::NATIVE_CONTROL_SOCKET,
            crate::vmm::NATIVE_PID_FILE,
            crate::vmm::BACKEND_MARKER_FILE,
            "serial.sock",
            "agent-v2g.sock",
            "agent-v2.sock",
            "guesthouse-input.shm",
            "guesthouse-input.wake",
            "guesthouse-stream.shm",
            "guesthouse-stream.wake",
            "guesthouse-drop-space.wake",
            "kosm-input.shm",
            "kosm-input.wake",
            "kosm-stream.shm",
            "kosm-stream.wake",
            "kosm-drop-space.wake",
            crate::screen_size::LEFT_FILE,
            "qmp.sock",
            "input.sock",
            "remote.sock",
            "input.ring",
            "input.wake",
        ];
        for name in removed {
            if name.ends_with(".sock") {
                drop(UnixListener::bind(run_dir.join(name)).unwrap());
            } else {
                fs::write(run_dir.join(name), b"leftover").unwrap();
            }
        }
        let log = run_dir.join(crate::vmm::NATIVE_LOG_FILE);
        fs::write(&log, b"guesthouse-vmm: exited\n").unwrap();
        let pause_stamp = run_dir.join(super::super::lens::LENS_PAUSE_STAMP_FILE);
        fs::write(&pause_stamp, b"12345\n").unwrap();
        let lens_log = run_dir.join(guesthouse_helper_mac::lens_log::LENS_EVENTS_FILE);
        fs::write(&lens_log, b"{\"kind\":\"vm.pause\"}\n").unwrap();

        agent.clear_up("m", 1, &run_dir, false, || {});

        for name in removed {
            assert!(!run_dir.join(name).exists(), "{name} should be removed by clear_up");
        }
        assert!(!pause_stamp.exists(), "lens-pause.ts should be removed by clear_up");
        assert_eq!(fs::read(&log).unwrap(), b"guesthouse-vmm: exited\n");
        assert_eq!(fs::read(&lens_log).unwrap(), b"{\"kind\":\"vm.pause\"}\n");
    }
}
