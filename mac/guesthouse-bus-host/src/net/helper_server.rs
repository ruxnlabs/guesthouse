// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Configuration, shared state, stop handle, IRQ relay, and background-thread wrapper
//! (`NetHelperServer`) around [`BoundNetHelper`].

use super::helper::BoundNetHelper;
use super::nat::NetStats;
use crate::NetConfig;
use crate::shm::{PipePair, write_wake_byte};
use guesthouse_bus_proto::{GH_BUS_MSIX_NET_RX_BASE, GH_BUS_MSIX_NET_TX_BASE};
use std::io;
use std::os::fd::{AsRawFd, OwnedFd};
use std::path::{Path, PathBuf};
#[cfg(test)]
use std::sync::atomic::Ordering;
use std::sync::atomic::{AtomicBool, AtomicU64};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

/// Configuration for an out-of-process Guesthouse-Net helper (`BoundNetHelper` / `NetHelperServer`).
///
/// `net` (`host_loopback`, `host_fwds`, `guest_fwds`, defaults) is supplied directly by the
/// trusted launcher so a compromised VMM can never bind arbitrary host ports or open
/// arbitrary host Unix sockets.
#[derive(Clone, Debug)]
pub struct NetHelperConfig {
    /// Path for the `0600` Unix stream control socket (e.g. `<run_dir>/net-sup.sock`).
    pub socket_path: PathBuf,
    /// Authoritative Guesthouse-Net policy and forwarding configuration.
    pub net: NetConfig,
    /// Optional macOS vmnet interface or Linux TAP interface name.
    /// When `Some`, bypasses `smoltcp` NAT and relays raw Ethernet frames directly.
    pub bridge_interface: Option<String>,
}

/// Thread-safe handle allowing a caller to stop a running [`BoundNetHelper::run`] cleanly.
#[derive(Clone)]
pub struct NetHelperStopHandle {
    pub(super) stop_pipe: Arc<PipePair>,
}

impl NetHelperStopHandle {
    /// Signals [`BoundNetHelper::run`] to tear down any active session and return `Ok(())`.
    pub fn stop(&self) {
        self.stop_pipe.kick();
    }
}

#[derive(Default)]
pub(super) struct HelperSharedState {
    pub(super) bound_hostfwd_ports: Mutex<Vec<(u16, bool)>>,
    pub(super) active_stats: Mutex<Option<Arc<NetStats>>>,
    pub(super) active_connected: AtomicBool,
    pub(super) reset_count: AtomicU64,
    #[cfg(test)]
    pub(super) engine_stop: Mutex<Option<Arc<PipePair>>>,
    #[cfg(test)]
    pub(super) no_thread: AtomicBool,
}

pub(super) struct IrqPipeSender {
    pub(super) fd: OwnedFd,
    pub(super) num_queues: u16,
}

impl IrqPipeSender {
    pub(super) fn send_vector(&self, vec: u32) {
        let rx_base = u32::from(GH_BUS_MSIX_NET_RX_BASE);
        let tx_base = u32::from(GH_BUS_MSIX_NET_TX_BASE);
        let nq = u32::from(self.num_queues);
        if (rx_base..rx_base + nq).contains(&vec) || (tx_base..tx_base + nq).contains(&vec) {
            write_wake_byte(self.fd.as_raw_fd(), vec as u8);
        }
    }
}

/// Background-thread wrapper around [`BoundNetHelper`] with clean `Drop` teardown.
pub struct NetHelperServer {
    socket_path: PathBuf,
    ctl_socket_path: Option<PathBuf>,
    stop_handle: NetHelperStopHandle,
    shared: Arc<HelperSharedState>,
    worker: Option<JoinHandle<io::Result<()>>>,
}

impl NetHelperServer {
    /// Binds `cfg.socket_path` synchronously and spawns the `"gh-net-helper"` event loop.
    pub fn start(cfg: NetHelperConfig) -> io::Result<Self> {
        Self::start_with_ctl(cfg, None)
    }

    /// Binds `cfg.socket_path` and an optional dynamic-forward control socket `ctl_socket_path`,
    /// then spawns the `"gh-net-helper"` event loop.
    pub fn start_with_ctl(cfg: NetHelperConfig, ctl_socket_path: Option<PathBuf>) -> io::Result<Self> {
        let bound = match ctl_socket_path {
            Some(ref ctl) => BoundNetHelper::bind_with_ctl(cfg, Some(ctl.clone()))?,
            None => BoundNetHelper::bind(cfg)?,
        };
        let socket_path = bound.socket_path().to_path_buf();
        let ctl_socket_path = bound.ctl_socket_path().map(Path::to_path_buf);
        let stop_handle = bound.stop_handle();
        let shared = Arc::clone(&bound.shared);

        let worker =
            thread::Builder::new().name("gh-net-helper".to_owned()).spawn(move || bound.run_inner(false))?;

        Ok(Self { socket_path, ctl_socket_path, stop_handle, shared, worker: Some(worker) })
    }

    /// Path of the bound `net-sup.sock` Unix stream socket.
    #[inline]
    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    /// Path of the bound `net-ctl.sock` Unix stream socket, if configured.
    #[inline]
    pub fn ctl_socket_path(&self) -> Option<&Path> {
        self.ctl_socket_path.as_deref()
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
    pub(crate) fn clock_stopped(&self) -> bool {
        self.shared.active_stats.lock().unwrap().as_ref().unwrap().clock_stopped.load(Ordering::Acquire)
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
