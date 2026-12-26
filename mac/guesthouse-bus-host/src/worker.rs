// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! A service's event loop owns its prepared descriptors even before it has a thread.

use crate::shm::PipePair;
use std::io;
#[cfg(unix)]
use std::sync::Condvar;
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

#[cfg(unix)]
#[derive(Default)]
struct ResetSyncState {
    requested: u64,
    completed: u64,
    stopped: bool,
}

/// Synchronizes a reset request with a service worker so ring headers and
/// worker-private cursors are reinitialized together.
#[cfg(unix)]
#[derive(Default)]
pub(crate) struct ResetSync {
    state: Mutex<ResetSyncState>,
    cvar: Condvar,
}

#[cfg(unix)]
impl ResetSync {
    pub(crate) fn request(&self) -> u64 {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.requested = st.requested.wrapping_add(1);
        st.requested
    }

    pub(crate) fn latest_request(&self) -> u64 {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).requested
    }

    pub(crate) fn complete(&self, seq: u64) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.completed = seq;
        self.cvar.notify_all();
    }

    fn mark_stopped(&self) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.stopped = true;
        self.cvar.notify_all();
    }

    pub(crate) fn wait(&self, seq: u64) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        while !st.stopped && st.completed.wrapping_sub(seq) >= (1u64 << 63) {
            st = self.cvar.wait(st).unwrap_or_else(|e| e.into_inner());
        }
    }
}

/// Held by a worker for as long as it runs, so that a reset doesn't wait for one that has panicked.
#[cfg(unix)]
pub(crate) struct Running(pub(crate) Arc<ResetSync>);

#[cfg(unix)]
impl Drop for Running {
    fn drop(&mut self) {
        self.0.mark_stopped();
    }
}

pub(crate) struct ServiceWorker {
    name: &'static str,
    stop: Arc<PipePair>,
    state: Mutex<State>,
}

enum State {
    Prepared(Box<dyn FnOnce() + Send>),
    Started(JoinHandle<()>),
    Failed,
}

impl ServiceWorker {
    pub(crate) fn new(name: &'static str, stop: Arc<PipePair>, run: impl FnOnce() + Send + 'static) -> Self {
        Self { name, stop, state: Mutex::new(State::Prepared(Box::new(run))) }
    }

    pub(crate) fn start(&self) -> io::Result<()> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        // spawn consumes the closure even on failure. Never report success on a later retry.
        *state = match std::mem::replace(&mut *state, State::Failed) {
            State::Prepared(run) => {
                State::Started(thread::Builder::new().name(self.name.to_owned()).spawn(run)?)
            }
            started @ State::Started(_) => started,
            State::Failed => return Err(io::Error::other(format!("{} failed to start", self.name))),
        };
        Ok(())
    }

    #[cfg(unix)]
    pub(crate) fn started(&self) -> bool {
        matches!(*self.state.lock().unwrap_or_else(|e| e.into_inner()), State::Started(_))
    }
}

impl Drop for ServiceWorker {
    fn drop(&mut self) {
        let state = self.state.get_mut().unwrap_or_else(|e| e.into_inner());
        if let State::Started(handle) = std::mem::replace(state, State::Failed) {
            self.stop.kick();
            let _ = handle.join();
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn a_reset_does_not_wait_for_a_worker_that_panicked() {
        let sync = Arc::new(ResetSync::default());
        let running = Running(Arc::clone(&sync));
        let worker = thread::spawn(move || {
            let _running = running;
            panic!("as a fault in the worker would");
        });
        sync.wait(sync.request());
        assert!(worker.join().is_err());
    }
}
