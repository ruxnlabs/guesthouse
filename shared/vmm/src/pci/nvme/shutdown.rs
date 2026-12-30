// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Asynchronous NVMe controller shutdown notification (`CC.SHN`) flush worker.
//!
//! `CC.SHN` must never block a guest vCPU thread on slow or full host storage. A single lazy
//! worker thread per controller drains pending writes and flushes the backend, advancing
//! `CSTS.SHST` from `OCCURRING` to `COMPLETE` only once the flush finishes (and latching
//! `CSTS.CFS` on error).

use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use guesthouse_basics::awake::Patience;

use super::regs::{
    CC_EN, CC_SHN_MASK, CC_SHN_SHIFT, CSTS_CFS, CSTS_SHST_COMPLETE, CSTS_SHST_MASK, CSTS_SHST_OCCURRING,
};
use super::{NvmeCore, NvmePci};

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(super) struct ShutdownTicket {
    pub(super) seq: u64,
    pub(super) reset_epoch: u64,
}

#[derive(Default)]
struct WorkerState {
    pending: Option<ShutdownTicket>,
    running: bool,
    closing: bool,
    handle: Option<JoinHandle<()>>,
}

/// Coordinates at most one lazy `nvme-<serial>-shn` worker thread per controller.
#[derive(Default)]
pub(super) struct ShutdownFlush {
    state: Mutex<WorkerState>,
    cv_work: Condvar,
    cv_idle: Condvar,
}

impl ShutdownFlush {
    pub(super) fn request(&self, core: &Arc<NvmeCore>, ticket: ShutdownTicket) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.closing {
            return;
        }
        st.pending = Some(ticket);
        if st.handle.is_none() {
            let worker_core = Arc::clone(core);
            let name = format!("nvme-{}-shn", core.serial);
            match thread::Builder::new().name(name).spawn(move || worker_core.shutdown_worker_loop()) {
                Ok(handle) => st.handle = Some(handle),
                Err(err) => {
                    // Never fake `CSTS.SHST = COMPLETE` without flushing if the host is out of threads.
                    st.pending = None;
                    let idle = !st.running;
                    drop(st);
                    if idle {
                        self.cv_idle.notify_all();
                    }
                    eprintln!("guesthouse-vmm: no thread for NVMe shutdown flush on {}: {err}", core.serial);
                    core.run_shutdown_flush(ticket);
                    return;
                }
            }
        }
        self.cv_work.notify_one();
    }

    pub(super) fn cancel_pending(&self) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.pending = None;
        if !st.running {
            self.cv_idle.notify_all();
        }
    }

    pub(super) fn reset_for_start(&self) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.closing = false;
        st.pending = None;
        if !st.running {
            self.cv_idle.notify_all();
        }
    }

    pub(super) fn is_idle(&self) -> bool {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.pending.is_none() && !st.running
    }

    pub(super) fn wait_idle(&self, timeout: Duration) -> bool {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let st = Patience::new(timeout).wait_on(&self.cv_idle, st, |st| st.pending.is_some() || st.running);
        st.pending.is_none() && !st.running
    }

    pub(super) fn stop_and_join(&self) {
        let handle = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.closing = true;
            st.pending = None;
            self.cv_work.notify_all();
            st.handle.take()
        };
        if let Some(handle) = handle {
            let _ = handle.join();
        }
        self.cv_idle.notify_all();
    }

    #[cfg(test)]
    pub(super) fn worker_thread_id(&self) -> Option<thread::ThreadId> {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).handle.as_ref().map(|h| h.thread().id())
    }
}

impl NvmeCore {
    fn shutdown_worker_loop(self: Arc<Self>) {
        loop {
            let ticket = {
                let mut st = self.shutdown_flush.state.lock().unwrap_or_else(|e| e.into_inner());
                loop {
                    if st.closing {
                        st.running = false;
                        self.shutdown_flush.cv_idle.notify_all();
                        return;
                    }
                    if let Some(ticket) = st.pending.take() {
                        st.running = true;
                        break ticket;
                    }
                    if st.running {
                        st.running = false;
                        self.shutdown_flush.cv_idle.notify_all();
                    }
                    st = self.shutdown_flush.cv_work.wait(st).unwrap_or_else(|e| e.into_inner());
                }
            };
            self.run_shutdown_flush(ticket);
        }
    }

    fn is_shutdown_current(&self, ticket: ShutdownTicket) -> bool {
        let st = self.ctrl.lock().unwrap_or_else(|e| e.into_inner());
        st.reset_epoch == ticket.reset_epoch && st.shutdown_active == Some(ticket.seq)
    }

    fn run_shutdown_flush(&self, ticket: ShutdownTicket) {
        if !self.is_shutdown_current(ticket) {
            return;
        }
        // Wait for any concurrent `ADM_DELETE_IO_SQ` to finish joining its worker before sampling
        // the live SQ table, without holding `admin_lock` across disk I/O or flush.
        let snap = {
            let _admin = self.admin_lock.lock().unwrap_or_else(|e| e.into_inner());
            self.doorbell_snap.load()
        };
        for sq in snap.io_sqs.iter().flatten() {
            sq.wake.direct_writes.wait();
        }
        self.io_pool.wait_pending_writes();

        if !self.is_shutdown_current(ticket) {
            return;
        }

        let flushed = self.backend.flush();
        // The backend itself remembers that not all is saved, and says so again when the machine ends.
        if let Err(err) = &flushed {
            eprintln!("guesthouse-vmm: NVMe shutdown flush failed for {}: {err}", self.serial);
        }

        let mut st = self.ctrl.lock().unwrap_or_else(|e| e.into_inner());
        if st.reset_epoch != ticket.reset_epoch {
            return;
        }
        if flushed.is_err() {
            st.csts |= CSTS_CFS;
        }
        if st.shutdown_active == Some(ticket.seq) {
            // SHN has no completion entry. End the driver's SHST poll even on failure; `CSTS_CFS`
            // above distinguishes a failed flush until controller reset.
            st.csts = (st.csts & !CSTS_SHST_MASK) | CSTS_SHST_COMPLETE;
            st.shutdown_active = None;
        }
    }
}

impl NvmePci {
    pub(super) fn write_cc(&self, new_cc: u32) {
        let _life = self.core.lifecycle();

        let (shutdown_ticket, do_clear_shst, do_enable, do_reset) = {
            let mut st = self.core.ctrl.lock().unwrap_or_else(|e| e.into_inner());
            let old_cc = st.cc;
            st.cc = new_cc;

            let old_shn = (old_cc >> CC_SHN_SHIFT) & CC_SHN_MASK;
            let new_shn = (new_cc >> CC_SHN_SHIFT) & CC_SHN_MASK;
            let old_en = (old_cc & CC_EN) != 0;
            let new_en = (new_cc & CC_EN) != 0;
            let do_enable = new_en && !old_en;
            let do_reset = !new_en && old_en;

            let shutdown_ticket = if !do_reset && !do_enable && new_shn != 0 && new_shn != old_shn {
                st.shutdown_gen = st.shutdown_gen.wrapping_add(1);
                let ticket = ShutdownTicket { seq: st.shutdown_gen, reset_epoch: st.reset_epoch };
                st.shutdown_active = Some(ticket.seq);
                st.csts = (st.csts & !CSTS_SHST_MASK) | CSTS_SHST_OCCURRING;
                Some(ticket)
            } else {
                None
            };
            let do_clear_shst = !do_reset && !do_enable && new_shn == 0 && old_shn != 0;
            if do_clear_shst {
                st.shutdown_active = None;
                st.csts &= !CSTS_SHST_MASK;
            }
            if do_reset || do_enable {
                st.reset_epoch = st.reset_epoch.wrapping_add(1);
                st.shutdown_active = None;
            }

            (shutdown_ticket, do_clear_shst, do_enable, do_reset)
        };

        if let Some(ticket) = shutdown_ticket {
            self.core.shutdown_flush.request(&self.core, ticket);
            return;
        }
        if do_clear_shst {
            self.core.shutdown_flush.cancel_pending();
            return;
        }
        if !do_reset && !do_enable {
            return;
        }

        self.core.shutdown_flush.cancel_pending();
        if do_reset {
            self.core.stop_admin_worker();
        }

        let _admin = self.core.admin_lock.lock().unwrap_or_else(|e| e.into_inner());

        if do_reset {
            self.core.end_queues_locked(false);
            return;
        }

        if do_enable {
            self.start_controller_locked(new_cc);
        }
    }
}
