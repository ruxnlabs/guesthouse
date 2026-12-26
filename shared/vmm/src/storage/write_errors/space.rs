// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Keep one write per full disk on its own worker, with the controller's completion and
//! flush ordering still in force. Only an explicit continue grants another attempt.

use super::*;
use std::sync::Condvar;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crate::traits::VmControlTarget;

pub(crate) const FULL: &str = "Free space on the host disk, then continue the machine.";
const FLUSH_FAILED: &str = "The host ran out of space during a disk flush. Earlier writes may be lost. \
    Free space on the host. After continuing, the guest will see disk errors until you shut down the \
    machine completely and start it again. Check the disk before restarting.";
const RETRY_WAIT: Duration = Duration::from_millis(750);

#[derive(Default)]
pub(crate) struct Space {
    state: Mutex<State>,
    // Never release the vCPUs between a concurrent park and its status check.
    transition: Mutex<()>,
    changed: Condvar,
}

#[derive(Default)]
struct State {
    disks: BTreeMap<usize, Disk>,
    parked: bool,
    ending: bool,
    resetting: bool,
    image_flush_failed: bool,
    warned: bool,
}

impl State {
    fn advice(&self) -> &'static str {
        if self.image_flush_failed { FLUSH_FAILED } else { FULL }
    }
}

#[derive(serde::Serialize)]
struct Disk {
    disk: usize,
    serial: String,
    #[serde(skip_serializing_if = "Operation::is_write")]
    operation: Operation,
    #[serde(skip)]
    phase: Phase,
}

#[derive(Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum Operation {
    Write,
    Flush,
}

impl Operation {
    fn is_write(&self) -> bool {
        *self == Self::Write
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Waiting,
    Retry,
    Writing,
    Written,
}

impl Space {
    pub(crate) fn reason(&self) -> Option<serde_json::Value> {
        let st = self.state.lock().unwrap();
        (!st.disks.is_empty()).then(|| {
            let disks: Vec<_> = st.disks.values().collect();
            serde_json::json!({"kind": "disk_full", "disks": disks})
        })
    }

    pub(super) fn image_flush_failed(&self) {
        self.state.lock().unwrap().image_flush_failed = true;
    }

    /// The interrupted flush may be gone from the pause and the last error for its disk
    /// may have changed. Only reopening the image clears the writeback failure.
    pub(crate) fn flush_warning(&self) -> Option<&'static str> {
        self.state.lock().unwrap().image_flush_failed.then_some(FLUSH_FAILED)
    }

    pub(crate) fn held_message(&self) -> Option<&'static str> {
        let st = self.state.lock().unwrap();
        (!st.disks.is_empty()).then(|| st.advice())
    }

    pub(crate) fn end(&self) {
        self.state.lock().unwrap().ending = true;
        self.changed.notify_all();
    }

    /// The reset barrier joins disk workers. Don't start a hold while it owns the machine,
    /// or let a reset invalidate an outstanding write.
    #[cfg(any(target_arch = "x86_64", test))]
    pub(crate) fn reset(&self, begin: bool) -> bool {
        let mut st = self.state.lock().unwrap();
        if begin && !st.disks.is_empty() {
            return false;
        }
        st.resetting = begin;
        true
    }

    /// The machine thread waits for either a completed retry or a failed park. Reserve
    /// the reset under the same lock so no new write can be held in between.
    #[cfg(target_arch = "x86_64")]
    pub(crate) fn wait_to_reset(&self) -> bool {
        let st = self.state.lock().unwrap();
        let mut st = self.changed.wait_while(st, |s| !s.ending && !s.disks.is_empty()).unwrap();
        st.resetting = !st.ending;
        st.resetting
    }

    /// Called only on ENOSPC, with no controller lock needed by the pause barrier.
    pub(super) fn hold(
        &self,
        disk: &Watched,
        operation: Operation,
        mut attempt: impl FnMut() -> io::Result<()>,
    ) -> io::Result<()> {
        let mut st = self.state.lock().unwrap();
        loop {
            if st.ending || st.resetting {
                if st.ending {
                    disk.lost.store(true, Ordering::Release);
                }
                return Err(io::Error::from_raw_os_error(libc::ENOSPC));
            }
            st.warned = false;
            st.disks.insert(
                disk.disk,
                Disk {
                    disk: disk.disk,
                    serial: disk.serial().chars().take(64).collect(),
                    operation,
                    phase: Phase::Waiting,
                },
            );
            self.changed.notify_all();
            st = self
                .changed
                .wait_while(st, |s| {
                    !s.ending && s.disks.get(&disk.disk).is_some_and(|d| d.phase == Phase::Waiting)
                })
                .unwrap();
            if st.ending {
                disk.lost.store(true, Ordering::Release);
                return Err(io::Error::from_raw_os_error(libc::ENOSPC));
            }
            // If parking failed, report the original error. A vCPU doing inline I/O
            // cannot park until its own request has returned.
            let Some(entry) = st.disks.get_mut(&disk.disk) else {
                return Err(io::Error::from_raw_os_error(libc::ENOSPC));
            };
            entry.phase = Phase::Writing;
            drop(st);
            let result = attempt();
            st = self.state.lock().unwrap();
            if !full(&result) {
                st.disks.get_mut(&disk.disk).unwrap().phase = Phase::Written;
                self.changed.notify_all();
                return result;
            }
        }
    }

    pub(crate) fn continue_with<T>(
        &self,
        automatic: bool,
        settle: impl FnOnce() -> Result<(), String>,
        resume: impl FnOnce() -> T,
    ) -> Result<T, String> {
        let _turn = self.transition.lock().unwrap();
        self.retry(automatic, settle)?;
        Ok(resume())
    }

    /// Run on the control worker. Leave room in the two-second RPC for the controller
    /// barriers and reply. A slow attempt stays in flight until it answers.
    fn retry(&self, automatic: bool, settle: impl FnOnce() -> Result<(), String>) -> Result<(), String> {
        let mut st = self.state.lock().unwrap();
        if st.disks.is_empty() {
            return Ok(());
        }
        if automatic || !st.parked || st.ending {
            return Err(st.advice().into());
        }
        for disk in st.disks.values_mut() {
            if disk.phase == Phase::Waiting {
                disk.phase = Phase::Retry;
            }
        }
        self.changed.notify_all();
        let (mut st, _) = self
            .changed
            .wait_timeout_while(st, RETRY_WAIT, |s| {
                !s.ending && s.disks.values().any(|d| matches!(d.phase, Phase::Retry | Phase::Writing))
            })
            .unwrap();
        if st.ending || st.disks.values().any(|d| d.phase != Phase::Written) {
            return Err(st.advice().into());
        }
        if !st.warned && st.disks.values().any(|d| d.operation.is_write()) {
            drop(st);
            // A retried write may still have a controller FUA outstanding. A failed
            // flush alone has no write to settle. The guest must see its error, and
            // the sticky failure would otherwise prevent it from ever running again.
            let settled = settle();
            st = self.state.lock().unwrap();
            if st.ending || st.disks.values().any(|d| d.phase != Phase::Written) {
                return Err(st.advice().into());
            }
            if let Err(why) = settled {
                if st.image_flush_failed {
                    // A second disk may have had a write held at the same time or later.
                    // Its controller got the barrier, but the image will never report
                    // a clean stop again. Only another explicit continue can accept this.
                    st.warned = true;
                    return Err(format!(
                        "{why}. {FLUSH_FAILED} Continue again to let the guest handle the error."
                    ));
                }
                return Err(why);
            }
        }
        st.disks.clear();
        st.parked = false;
        self.changed.notify_all();
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn parked(&self) -> bool {
        self.state.lock().unwrap().parked
    }

    pub(crate) fn watch(self: &Arc<Self>, park: impl Fn() -> bool + Send + 'static) -> io::Result<Watch> {
        let space = self.clone();
        let handle = thread::Builder::new().name("disk-full".into()).spawn(move || space.serve(park))?;
        Ok(Watch(self.clone(), Some(handle)))
    }

    fn serve(&self, park: impl Fn() -> bool) {
        loop {
            let st = self
                .changed
                .wait_while(self.state.lock().unwrap(), |s| !s.ending && (s.disks.is_empty() || s.parked))
                .unwrap();
            if st.ending {
                return;
            }
            drop(st);
            let _turn = self.transition.lock().unwrap();
            let parked = park();
            let mut st = self.state.lock().unwrap();
            if parked {
                st.parked = true;
            } else if !st.ending {
                st.disks.clear();
            }
            self.changed.notify_all();
        }
    }
}

pub(super) fn full(result: &io::Result<()>) -> bool {
    result.as_ref().is_err_and(|e| e.raw_os_error() == Some(libc::ENOSPC))
}

pub(crate) struct Watch(Arc<Space>, Option<JoinHandle<()>>);

impl Drop for Watch {
    fn drop(&mut self) {
        self.0.end();
        if let Some(thread) = self.1.take() {
            let _ = thread.join();
        }
    }
}

impl DiskErrors {
    pub(crate) fn start(&self, target: Arc<dyn VmControlTarget>) -> io::Result<Option<Watch>> {
        let Some(space) = &self.space else { return Ok(None) };
        space
            .watch(move || {
                // The ordinary stop reports that the held disk has not been flushed.
                let _ = target.stop();
                target.status().paused
            })
            .map(Some)
    }

    /// A snapshot must never take a held request for a successful flush.
    pub(crate) fn flush_time(&self) -> Result<Duration, String> {
        if let Some(space) = &self.space {
            let st = space.state.lock().unwrap();
            if st.disks.values().any(|d| d.phase != Phase::Written) {
                return Err(st.advice().into());
            }
            if !st.disks.is_empty() {
                return Ok(RETRY_WAIT);
            }
        }
        Ok(crate::storage::patience::PAUSE_PATIENCE)
    }
}
