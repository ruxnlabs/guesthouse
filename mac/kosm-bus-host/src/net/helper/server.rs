// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Background-thread wrapper around [`BoundNetHelper`] with clean `Drop` teardown.

use super::{BoundNetHelper, HelperSharedState, NetHelperConfig, NetHelperStopHandle};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
#[cfg(test)]
use std::sync::atomic::Ordering;
use std::thread::{self, JoinHandle};

/// Background-thread wrapper around [`BoundNetHelper`] with clean `Drop` teardown.
pub struct NetHelperServer {
    socket_path: PathBuf,
    stop_handle: NetHelperStopHandle,
    shared: Arc<HelperSharedState>,
    worker: Option<JoinHandle<io::Result<()>>>,
}

impl NetHelperServer {
    /// Binds `cfg.socket_path` synchronously and spawns the `"kosm-net-helper"` event loop.
    pub fn start(cfg: NetHelperConfig) -> io::Result<Self> {
        let bound = BoundNetHelper::bind(cfg)?;
        let socket_path = bound.socket_path().to_path_buf();
        let stop_handle = bound.stop_handle();
        let shared = Arc::clone(&bound.shared);

        let worker = thread::Builder::new()
            .name("kosm-net-helper".to_owned())
            .spawn(move || bound.run_inner(false))?;

        Ok(Self { socket_path, stop_handle, shared, worker: Some(worker) })
    }

    /// Path of the bound `net-sup.sock` Unix stream socket.
    #[inline]
    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    /// Returns the `(host_port, is_udp)` tuples bound by `NetEngine` for the active VMM session.
    pub fn bound_hostfwd_ports(&self) -> Vec<(u16, bool)> {
        self.shared.bound_hostfwd_ports.lock().map(|g| g.clone()).unwrap_or_default()
    }

    #[cfg(test)]
    pub(crate) fn blocked_loopback_count(&self) -> u64 {
        self.shared
            .active_stats
            .lock()
            .ok()
            .and_then(|g| g.as_ref().map(|s| s.blocked_loopback.load(Ordering::Acquire)))
            .unwrap_or(0)
    }

    #[cfg(test)]
    pub(crate) fn reset_count(&self) -> u64 {
        self.shared.reset_count.load(Ordering::Acquire)
    }

    #[cfg(test)]
    pub(crate) fn active_client_connected(&self) -> bool {
        self.shared.active_connected.load(Ordering::Acquire)
    }
}

impl Drop for NetHelperServer {
    fn drop(&mut self) {
        self.stop_handle.stop();
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}
