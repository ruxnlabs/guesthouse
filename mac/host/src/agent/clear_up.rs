// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Clearing up after a run whose VMM is gone.
//!
//! The next run uses the same run folder and may be another process's to start (`guesthouse-vm`
//! beside the app's agent). So this holds the machine's folder lock, which a start waits for. If a
//! start was faster the folder is that run's already: then only the processes this run is known to
//! have are ended, and no file is touched.

use super::{Agent, PID_FILE, kosm_helpers, lock, webdav};
use crate::{guest_files, input_ring, launch, snapshots};
use std::fs;
use std::path::Path;

impl Agent {
    /// Ends what `run` of machine `id` still has and clears its run folder. `end_own` ends the
    /// processes no slot keeps. The lock is let go on return, so the machine can start again.
    pub(super) fn clear_up(&self, id: &str, run: u64, run_dir: &Path, end_own: impl FnOnce()) {
        let machines = &self.shared.config.machines;
        let held = snapshots::lock_ended(machines, id);
        end_own();
        let held = held.or_else(|| {
            self.end_tracked(id, run, run_dir);
            // It may have been a snapshot or another that clears up, and over by now.
            snapshots::lock_ended(machines, id)
        });
        let Some(_held) = held else { return };
        for file in [
            PID_FILE,
            launch::INPUT_RING_FILE,
            launch::INPUT_WAKE_FILE,
            input_ring::KOSM_BUS_INPUT_SHM_FILE,
            input_ring::KOSM_BUS_INPUT_WAKE_FILE,
            guest_files::KOSM_STREAM_SHM_FILE,
            guest_files::KOSM_STREAM_WAKE_FILE,
            guest_files::KOSM_DROP_SPACE_WAKE_FILE,
        ] {
            let _ = fs::remove_file(run_dir.join(file));
        }
        self.share_stop(id);
        self.stop_vdec(id, run_dir);
        kosm_helpers::stop_leftovers(run_dir);
        webdav::stop_leftover(run_dir);
        self.stop_host(id);
        self.stop_tpm(run_dir);
        crate::throwaway::cleanup_after_stop(machines, id, run_dir, true);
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
