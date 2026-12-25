// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Out-of-process `NetHelper` server hosting the entire Guesthouse-Net user-mode NAT stack
//! (`smoltcp`, BSD sockets, `EgressPolicy`, DNS proxy, `hostfwd`, `guestfwd`) so
//! `guesthouse-vmm` runs with zero host network syscalls inside strict Seatbelt.
//!
//! Supports the pre-sandbox bind split required by `plans::net_helper`:
//! 1. [`BoundNetHelper::bind`] binds `<run_dir>/net-sup.sock` (`0600`, race-free staging
//!    + rename) before entering Seatbelt.
//! 2. [`BoundNetHelper::run`] enters the event loop inside Seatbelt, accepts one VMM
//!    session, validates and maps the 16 MiB shared memory slab, runs `NetEngine`,
//!    relays doorbell/RESET/PING control traffic, and tears down cleanly on VMM EOF or
//!    `SIGTERM`/stop signal.
//!
//! [`NetHelperServer`] wraps `BoundNetHelper` on a background thread for tests and
//! in-process hosting.

use super::bridged::{BridgedBackend, BridgedNetEngine, ExitKick};
use super::dns_watch::DnsWatchReceiver;
use super::fwd_ctl::{NetEngineCmd, bind_ctl_listener, serve_ctl_peer};
use super::helper_proto::{
    NET_HELLO_F_TCP_TX_CSUM, NET_REQ_HELLO, NET_REQ_PING, NET_REQ_RESET, NET_SUP_MAX_FDS, NET_SUP_MSG_BYTES,
    NetHelperRep, NetHelperReq, RecvMsgOutcome, recv_msg_with_fds, reject_symlink_socket_path,
    send_frame_timeout, set_sock_nosigpipe, validate_hello_fds,
};
use super::helper_server::{HelperSharedState, IrqPipeSender};
pub use super::helper_server::{NetHelperConfig, NetHelperServer, NetHelperStopHandle};
use super::nat::{NetEngine, NetEnvironment, NetStats, PreboundHostFwds};
use super::reach::Reach;
use super::ring::{MappedNetShm, NetRingSet};
#[cfg(target_os = "linux")]
use super::tap::TapBridgedBackend;
#[cfg(target_os = "macos")]
use super::vmnet::VmnetBridgedBackend;
use crate::os_poll::Poller;
use crate::shm::{
    Doorbell, PipePair, UnixStreamListener, drain_pipe_fd, is_peer_eof, set_cloexec, set_nonblock,
    set_nosigpipe,
};
use crate::{ClockOffsetHandler, HostCallbacks, NetConfig, RaiseMsixHandler};
use guesthouse_bus_proto::{
    GH_BUS_BAR4_NET_SIZE, GH_NET_DEFAULT_MTU, GH_NET_MAX_DOORBELL_QUEUES, GH_NET_MAX_MTU, GH_NET_MAX_QUEUES,
    GH_NET_MIN_MTU, net_arena_size_for_queues, net_rx_queue, net_tx_queue,
};
use smoltcp::wire::EthernetAddress;
use std::io;
use std::os::fd::{AsRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const TAG_STOP: usize = 1;
const TAG_LISTENER: usize = 2;
const TAG_SIGNAL: usize = 3;
const TAG_CLIENT: usize = 4;
const TAG_ENGINE_EXIT: usize = 5;
const TAG_CTL_LISTENER: usize = 6;
const TAG_DB_BASE: usize = 16; // 16..24 map to queue_id 0..8

const PRE_HELLO_TIMEOUT: Duration = Duration::from_secs(5);
const REPLY_TIMEOUT: Duration = Duration::from_secs(2);

/// Pre-bound out-of-process Guesthouse-Net helper ready to enter Seatbelt before calling [`Self::run`].
pub struct BoundNetHelper {
    socket_path: PathBuf,
    ctl_socket_path: Option<PathBuf>,
    cfg: NetHelperConfig,
    listener: UnixStreamListener,
    ctl_listener: Option<UnixStreamListener>,
    environment: NetEnvironment,
    prebound_hostfwds: PreboundHostFwds,
    prebound_bridged: Option<Box<dyn BridgedBackend>>,
    bound_hostfwd_ports: Vec<(u16, bool)>,
    kq: Poller,
    stop_pipe: Arc<PipePair>,
    pub(super) shared: Arc<HelperSharedState>,
}

impl BoundNetHelper {
    /// Validates `cfg.socket_path` (rejecting symlinks and non-sockets), binds a `0600`
    /// Unix stream listener using race-free staging + `chmod 0600` + `listen` + atomic rename,
    /// and pre-binds all configured TCP/UDP `cfg.net.host_fwds` listeners on `127.0.0.1` (or
    /// opens a vmnet or TAP interface when `cfg.bridge_interface` is `Some`).
    ///
    /// Call this **before** entering `plans::net_helper` / `plans::net_helper_with_policy` Seatbelt.
    pub fn bind(cfg: NetHelperConfig) -> io::Result<Self> {
        Self::bind_with_ctl(cfg, None)
    }

    /// Same as [`Self::bind`], also pre-binding an optional host-only dynamic port-forward
    /// control socket (`<run_dir>/net-ctl.sock`) before Seatbelt entry.
    pub fn bind_with_ctl(cfg: NetHelperConfig, ctl_socket_path: Option<PathBuf>) -> io::Result<Self> {
        let bridged = match cfg.bridge_interface.as_deref() {
            #[cfg(target_os = "linux")]
            Some(ifname) => Some(Box::new(TapBridgedBackend::open_interface(ifname, Self::tap_mtu(&cfg))?)
                as Box<dyn BridgedBackend>),
            #[cfg(target_os = "macos")]
            Some(ifname) => Some(Box::new(VmnetBridgedBackend::open(ifname)?) as Box<dyn BridgedBackend>),
            None => None,
        };
        Self::bind_inner(cfg, bridged, Reach::Anywhere, ctl_socket_path)
    }

    /// [`Self::bind`] for a NAT whose guest may not go just anywhere. A bridge hands the guest's
    /// frames on as they are and a loopback mapping leads to every service of the host, so neither
    /// goes with it.
    pub fn bind_with_reach(cfg: NetHelperConfig, reach: Reach) -> io::Result<Self> {
        Self::bind_with_reach_and_ctl(cfg, reach, None)
    }

    /// Same as [`Self::bind_with_reach`], also pre-binding an optional host-only dynamic
    /// port-forward control socket (`<run_dir>/net-ctl.sock`) before Seatbelt entry.
    pub fn bind_with_reach_and_ctl(
        cfg: NetHelperConfig,
        reach: Reach,
        ctl_socket_path: Option<PathBuf>,
    ) -> io::Result<Self> {
        if reach != Reach::Anywhere && (cfg.bridge_interface.is_some() || cfg.net.host_loopback) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "a guest's reach can't be limited on a bridge or with host loopback",
            ));
        }
        if reach == Reach::Anywhere {
            Self::bind_with_ctl(cfg, ctl_socket_path)
        } else {
            Self::bind_inner(cfg, None, reach, ctl_socket_path)
        }
    }

    #[cfg(target_os = "linux")]
    fn tap_mtu(cfg: &NetHelperConfig) -> usize {
        (match cfg.net.mtu {
            0 => GH_NET_DEFAULT_MTU,
            mtu => mtu.clamp(GH_NET_MIN_MTU, GH_NET_MAX_MTU),
        }) as usize
    }

    /// Adopt a TAP already attached to a Linux bridge by the launcher.
    /// The descriptor takes precedence over the interface name in the config.
    #[cfg(target_os = "linux")]
    pub fn bind_with_tap(cfg: NetHelperConfig, tap_fd: OwnedFd) -> io::Result<Self> {
        let tap = TapBridgedBackend::from_raw_fd(tap_fd, Self::tap_mtu(&cfg))?;
        Self::bind_with_bridged(cfg, Box::new(tap))
    }

    /// Bind with an already initialized layer-2 packet backend.
    pub fn bind_with_bridged(cfg: NetHelperConfig, backend: Box<dyn BridgedBackend>) -> io::Result<Self> {
        Self::bind_inner(cfg, Some(backend), Reach::Anywhere, None)
    }

    fn bind_inner(
        cfg: NetHelperConfig,
        prebound_bridged: Option<Box<dyn BridgedBackend>>,
        reach: Reach,
        ctl_socket_path: Option<PathBuf>,
    ) -> io::Result<Self> {
        reject_symlink_socket_path(&cfg.socket_path, true)?;

        let listener = UnixStreamListener::bind(cfg.socket_path.clone())?;
        set_sock_nosigpipe(listener.as_raw_fd())?;
        let ctl_listener = match ctl_socket_path.as_deref() {
            Some(path) if prebound_bridged.is_none() => Some(bind_ctl_listener(path)?),
            _ => None,
        };
        let ctl_socket_path = ctl_listener.as_ref().and(ctl_socket_path);

        // Pre-bind ALL configured TCP and UDP hostfwd sockets BEFORE Seatbelt entry so
        // `net-helper` can enforce `(deny network-bind)` inside the kernel.
        let prebound_hostfwds = if prebound_bridged.is_some() {
            PreboundHostFwds::bind(&[])?
        } else {
            PreboundHostFwds::bind(&cfg.net.host_fwds)?
        };
        let bound_hostfwd_ports = prebound_hostfwds.bound_ports().to_vec();

        let stop_pipe = Arc::new(PipePair::new()?);
        let kq = Poller::new()?;
        kq.add_read(stop_pipe.read_fd(), TAG_STOP)?;
        kq.add_read(listener.as_raw_fd(), TAG_LISTENER)?;
        if let Some(ref ctl) = ctl_listener {
            kq.add_read(ctl.as_raw_fd(), TAG_CTL_LISTENER)?;
        }
        #[cfg(target_os = "macos")]
        {
            let _ = kq.add_signal(libc::SIGTERM, TAG_SIGNAL);
            let _ = kq.add_signal(libc::SIGINT, TAG_SIGNAL);
        }

        let shared = Arc::new(HelperSharedState::default());
        if let Ok(mut guard) = shared.bound_hostfwd_ports.lock() {
            *guard = bound_hostfwd_ports.clone();
        }

        Ok(Self {
            socket_path: cfg.socket_path.clone(),
            ctl_socket_path,
            cfg,
            listener,
            ctl_listener,
            environment: NetEnvironment::for_helper(reach, prebound_bridged.is_some())?,
            prebound_hostfwds,
            prebound_bridged,
            bound_hostfwd_ports,
            kq,
            stop_pipe,
            shared,
        })
    }

    /// Path of the bound `net-ctl.sock` dynamic-forward socket, if enabled.
    #[inline]
    pub fn ctl_socket_path(&self) -> Option<&Path> {
        self.ctl_socket_path.as_deref()
    }

    /// Returns `true` when this helper is configured for bridged networking.
    #[inline]
    pub fn is_bridged(&self) -> bool {
        self.prebound_bridged.is_some()
    }

    /// Path of the bound `net-sup.sock` Unix stream socket.
    #[inline]
    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    /// Whether a DNS resolver captured at bind time uses a loopback address.
    pub fn uses_loopback_dns(&self) -> bool {
        self.environment.uses_loopback_dns()
    }

    /// Returns whether host loopback egress is permitted by this helper's trusted config.
    #[inline]
    pub fn host_loopback(&self) -> bool {
        self.cfg.net.host_loopback
    }

    /// Returns the `(host_port, is_udp)` tuples for all pre-bound `hostfwd` sockets,
    /// available immediately after [`Self::bind`] (before Seatbelt entry or VMM `HELLO`).
    #[inline]
    pub fn bound_hostfwd_ports(&self) -> Vec<(u16, bool)> {
        self.bound_hostfwd_ports.clone()
    }

    /// Keeps the TCP forwards for the rest of the process, whatever becomes of the thread that serves them. The
    /// app gives the agent's token to whoever answers there while the process lives.
    pub fn with_forwards_until_exit(self) -> io::Result<Self> {
        std::mem::forget(self.prebound_hostfwds.tcp_listeners()?);
        Ok(self)
    }

    /// Attaches a non-blocking pipe or Unix socket receiving live DNS / split-DNS snapshots.
    pub fn with_dns_watch(mut self, read_fd: OwnedFd) -> io::Result<Self> {
        let rx = DnsWatchReceiver::from_pipe_fd(read_fd)?;
        self.environment.attach_dns_watch(rx);
        Ok(self)
    }

    /// Connects to an unsandboxed launcher's live DNS watcher Unix socket before Seatbelt entry.
    pub fn with_dns_watch_sock(mut self, sock_path: &Path) -> io::Result<Self> {
        let rx = DnsWatchReceiver::connect_unix_sock(sock_path)?;
        self.environment.attach_dns_watch(rx);
        Ok(self)
    }

    /// Ends the engine's thread of a session behind the helper's back.
    #[cfg(test)]
    pub(crate) fn end_engine_fn(&self) -> impl Fn() + use<> {
        let shared = Arc::clone(&self.shared);
        move || shared.engine_stop.lock().unwrap().as_ref().expect("a session").kick()
    }

    /// The host has no thread left for an engine.
    #[cfg(test)]
    pub(crate) fn without_threads(self) -> Self {
        self.shared.no_thread.store(true, Ordering::Release);
        self
    }

    /// Returns a cloneable handle that wakes and stops [`Self::run`].
    #[inline]
    pub fn stop_handle(&self) -> NetHelperStopHandle {
        NetHelperStopHandle { stop_pipe: Arc::clone(&self.stop_pipe) }
    }

    /// Returns a closure reporting whether an authenticated VMM session is currently connected.
    pub fn is_vmm_connected_fn(&self) -> impl Fn() -> bool + Send + Sync + 'static {
        let shared = Arc::clone(&self.shared);
        move || shared.active_connected.load(Ordering::Acquire)
    }

    /// Runs the helper event loop until the active VMM session disconnects after `HELLO`,
    /// `SIGTERM`/`SIGINT` arrives (when ignored/blocked by the host process), or
    /// [`NetHelperStopHandle::stop`] is called.
    pub fn run(self) -> io::Result<()> {
        self.run_inner(true)
    }

    pub(super) fn run_inner(self, exit_on_session_eof: bool) -> io::Result<()> {
        let loop_state = HelperLoop {
            cfg: self.cfg,
            listener: self.listener,
            ctl_listener: self.ctl_listener,
            environment: self.environment,
            prebound_hostfwds: Some(self.prebound_hostfwds),
            prebound_bridged: self.prebound_bridged,
            kq: self.kq,
            stop_pipe: self.stop_pipe,
            shared: self.shared,
            exit_on_session_eof,
            active: None,
        };
        loop_state.run()
    }
}

// ---------------------------------------------------------------------------
// Internal Helper Event Loop & Active VMM Session
// ---------------------------------------------------------------------------

enum EngineExit {
    Nat(PreboundHostFwds),
    Bridged(Box<dyn BridgedBackend>),
}

struct ActiveNetSession {
    sock: OwnedFd,
    rx_buf: [u8; NET_SUP_MSG_BYTES],
    rx_used: usize,
    rx_fds: Vec<OwnedFd>,
    hello_done: bool,
    hello_deadline: Instant,
    db_rd_fds: [Option<OwnedFd>; GH_NET_MAX_DOORBELL_QUEUES as usize],
    engine_doorbells: Option<Arc<[Option<Doorbell>; GH_NET_MAX_DOORBELL_QUEUES as usize]>>,
    engine_stop: Option<Arc<PipePair>>,
    engine_stop_flag: Option<Arc<AtomicBool>>,
    engine_exit: Option<Arc<PipePair>>,
    engine_fwd_tx: Option<std::sync::mpsc::Sender<NetEngineCmd>>,
    engine_fwd_pipe: Option<Arc<PipePair>>,
    reset_flag: Option<Arc<AtomicBool>>,
    engine_worker: Option<JoinHandle<EngineExit>>,
}

impl ActiveNetSession {
    fn new_pending(sock: OwnedFd) -> Self {
        Self {
            sock,
            rx_buf: [0u8; NET_SUP_MSG_BYTES],
            rx_used: 0,
            rx_fds: Vec::new(),
            hello_done: false,
            hello_deadline: Instant::now() + PRE_HELLO_TIMEOUT,
            db_rd_fds: [const { None }; GH_NET_MAX_DOORBELL_QUEUES as usize],
            engine_doorbells: None,
            engine_stop: None,
            engine_stop_flag: None,
            engine_exit: None,
            engine_fwd_tx: None,
            engine_fwd_pipe: None,
            reset_flag: None,
            engine_worker: None,
        }
    }
}

struct HelperLoop {
    cfg: NetHelperConfig,
    listener: UnixStreamListener,
    ctl_listener: Option<UnixStreamListener>,
    environment: NetEnvironment,
    prebound_hostfwds: Option<PreboundHostFwds>,
    prebound_bridged: Option<Box<dyn BridgedBackend>>,
    kq: Poller,
    stop_pipe: Arc<PipePair>,
    shared: Arc<HelperSharedState>,
    exit_on_session_eof: bool,
    active: Option<ActiveNetSession>,
}

impl HelperLoop {
    fn run(mut self) -> io::Result<()> {
        let mut events = [crate::os_poll::Event::default(); 16];

        loop {
            let timeout = self.pre_hello_wait_timeout();
            let n = self.kq.wait(&mut events, timeout)?;

            if n == 0 {
                // Pre-HELLO deadline expired for an idle peer: disconnect without exiting.
                if self.active.as_ref().is_some_and(|s| !s.hello_done && Instant::now() >= s.hello_deadline) {
                    let _ = self.teardown_active_session();
                }
                continue;
            }

            let mut should_stop = false;
            for ev in &events[..n] {
                let tag = ev.tag;
                match tag {
                    TAG_STOP => {
                        self.stop_pipe.drain();
                        should_stop = true;
                        break;
                    }
                    TAG_SIGNAL => {
                        should_stop = true;
                        break;
                    }
                    TAG_LISTENER => self.accept_clients(),
                    TAG_CTL_LISTENER => self.accept_ctl_peers(),
                    TAG_CLIENT => {
                        let is_cur = self
                            .active
                            .as_ref()
                            .is_some_and(|s| s.sock.as_raw_fd() as libc::uintptr_t == ev.ident);
                        if is_cur && self.read_client_requests() {
                            should_stop = true;
                            break;
                        }
                    }
                    TAG_ENGINE_EXIT => {
                        let is_cur = self.active.as_ref().is_some_and(|s| {
                            s.engine_exit.as_ref().is_some_and(|p| p.read_fd() as libc::uintptr_t == ev.ident)
                        });
                        if is_cur {
                            let was_hello = self.teardown_active_session();
                            if was_hello && self.exit_on_session_eof {
                                should_stop = true;
                                break;
                            }
                        }
                    }
                    t if (TAG_DB_BASE..TAG_DB_BASE + GH_NET_MAX_DOORBELL_QUEUES as usize).contains(&t) => {
                        let q = t - TAG_DB_BASE;
                        if self.relay_doorbell(q, ev.ident) {
                            should_stop = true;
                            break;
                        }
                    }
                    _ => {}
                }
            }

            if should_stop {
                break;
            }
        }

        let _ = self.teardown_active_session();
        Ok(())
    }

    fn pre_hello_wait_timeout(&self) -> Option<Duration> {
        let sess = self.active.as_ref()?;
        if sess.hello_done {
            return None;
        }
        Some(sess.hello_deadline.saturating_duration_since(Instant::now()))
    }

    fn accept_ctl_peers(&mut self) {
        let Some(ref ctl) = self.ctl_listener else {
            return;
        };
        while let Ok(Some(peer_fd)) = ctl.accept_nonblocking() {
            let engine_tx = self
                .active
                .as_ref()
                .and_then(|s| Some((s.engine_fwd_tx.as_ref()?, s.engine_fwd_pipe.as_deref()?)));
            serve_ctl_peer(
                peer_fd,
                engine_tx,
                self.prebound_hostfwds.as_mut(),
                &self.shared.bound_hostfwd_ports,
            );
        }
    }

    fn accept_clients(&mut self) {
        while let Ok(Some(peer_fd)) = self.listener.accept_nonblocking() {
            // Drop already-closed readiness probes immediately so they never occupy `self.active`
            // ahead of a real VMM connection queued in the same accept backlog.
            if is_peer_eof(peer_fd.as_raw_fd()) {
                drop(peer_fd);
                continue;
            }
            if self.active.as_ref().is_some_and(|s| !s.hello_done && is_peer_eof(s.sock.as_raw_fd())) {
                let _ = self.teardown_active_session();
            }
            if self.active.is_some() {
                // Strictly one active VMM client at a time: reject additional peers.
                drop(peer_fd);
                continue;
            }
            if set_sock_nosigpipe(peer_fd.as_raw_fd()).is_err()
                || self.kq.add_read(peer_fd.as_raw_fd(), TAG_CLIENT).is_err()
            {
                drop(peer_fd);
                continue;
            }
            self.active = Some(ActiveNetSession::new_pending(peer_fd));
        }
    }

    /// Reads and dispatches all ready control frames. Returns `true` if the server loop
    /// itself should exit (`exit_on_session_eof` after a post-`HELLO` disconnect).
    fn read_client_requests(&mut self) -> bool {
        loop {
            let Some(ref mut sess) = self.active else {
                return false;
            };
            let max_fds = if sess.hello_done { 0 } else { NET_SUP_MAX_FDS };
            let remaining_fds = max_fds.saturating_sub(sess.rx_fds.len());
            let dst = &mut sess.rx_buf[sess.rx_used..];
            match recv_msg_with_fds(sess.sock.as_raw_fd(), dst, remaining_fds) {
                Ok(RecvMsgOutcome::WouldBlock) => return false,
                Ok(RecvMsgOutcome::FatalCtrunc) => {
                    eprintln!(
                        "guesthouse-bus-helper net-helper: fatal MSG_CTRUNC on control socket; terminating helper cleanly"
                    );
                    let _ = self.teardown_active_session();
                    return true;
                }
                Ok(RecvMsgOutcome::Eof) | Err(_) => {
                    let was_hello = self.teardown_active_session();
                    return was_hello && self.exit_on_session_eof;
                }
                Ok(RecvMsgOutcome::Data { bytes, fds }) => {
                    sess.rx_used += bytes;
                    sess.rx_fds.extend(fds);
                    if sess.rx_fds.len() > max_fds {
                        let was_hello = self.teardown_active_session();
                        return was_hello && self.exit_on_session_eof;
                    }
                    if sess.rx_used == NET_SUP_MSG_BYTES {
                        let req = NetHelperReq::from_bytes(&sess.rx_buf);
                        let req_fds = std::mem::take(&mut sess.rx_fds);
                        sess.rx_used = 0;
                        if !self.handle_client_req(req, req_fds) {
                            let was_hello = self.teardown_active_session();
                            return was_hello && self.exit_on_session_eof;
                        }
                    }
                }
            }
        }
    }

    fn handle_client_req(&mut self, req: NetHelperReq, req_fds: Vec<OwnedFd>) -> bool {
        let Some(sock_fd) = self.active.as_ref().map(|s| s.sock.as_raw_fd()) else {
            return false;
        };
        if !req.has_valid_header() {
            let _ = send_frame_timeout(
                sock_fd,
                &NetHelperRep::err(req.op, 0, libc::EINVAL).to_bytes(),
                &[],
                REPLY_TIMEOUT,
            );
            return false;
        }
        match req.op {
            NET_REQ_HELLO => self.handle_hello(req, req_fds),
            NET_REQ_RESET => {
                if !req_fds.is_empty() {
                    let _ = send_frame_timeout(
                        sock_fd,
                        &NetHelperRep::err(NET_REQ_RESET, req.seq_or_shm_size, libc::EINVAL).to_bytes(),
                        &[],
                        REPLY_TIMEOUT,
                    );
                    return false;
                }
                self.handle_reset(req.seq_or_shm_size)
            }
            NET_REQ_PING => {
                if !req_fds.is_empty() {
                    let _ = send_frame_timeout(
                        sock_fd,
                        &NetHelperRep::err(NET_REQ_PING, req.seq_or_shm_size, libc::EINVAL).to_bytes(),
                        &[],
                        REPLY_TIMEOUT,
                    );
                    return false;
                }
                self.handle_ping(req.seq_or_shm_size)
            }
            other => {
                let _ = send_frame_timeout(
                    sock_fd,
                    &NetHelperRep::err(other, req.seq_or_shm_size, libc::ENOSYS).to_bytes(),
                    &[],
                    REPLY_TIMEOUT,
                );
                false
            }
        }
    }

    fn handle_hello(&mut self, req: NetHelperReq, req_fds: Vec<OwnedFd>) -> bool {
        let Some(ref mut sess) = self.active else {
            return false;
        };
        let sock_fd = sess.sock.as_raw_fd();
        let send_err = |code: i32| {
            let _ = send_frame_timeout(
                sock_fd,
                &NetHelperRep::err(NET_REQ_HELLO, 0, code).to_bytes(),
                &[],
                REPLY_TIMEOUT,
            );
        };

        let max_allowed_mtu = self
            .prebound_bridged
            .as_ref()
            .map_or(GH_NET_MAX_MTU, |backend| backend.mtu().clamp(GH_NET_MIN_MTU, GH_NET_MAX_MTU));
        let mtu_valid = req.mtu == 0 || (GH_NET_MIN_MTU..=max_allowed_mtu).contains(&req.mtu);
        let queues_valid = (1..=(GH_NET_MAX_QUEUES as u16)).contains(&req.num_queues);
        let expected_fds = 2 + 2 * usize::from(req.num_queues);
        if sess.hello_done
            || !queues_valid
            || !mtu_valid
            || req.host_loopback > 1
            || (req.flags & !NET_HELLO_F_TCP_TX_CSUM) != 0
            || req.pad != [0, 0]
            || req.seq_or_shm_size != GH_BUS_BAR4_NET_SIZE
            || req_fds.len() != expected_fds
        {
            send_err(libc::EINVAL);
            return false;
        }

        if validate_hello_fds(&req_fds, GH_BUS_BAR4_NET_SIZE).is_err() {
            send_err(libc::EINVAL);
            return false;
        }

        let Some(arena_size) = net_arena_size_for_queues(req.num_queues) else {
            send_err(libc::EINVAL);
            return false;
        };

        let mut iter = req_fds.into_iter();
        let shm_fd = iter.next().expect("shm fd");
        let irq_wr_fd = iter.next().expect("irq wr fd");
        if set_cloexec(irq_wr_fd.as_raw_fd()).is_err()
            || set_nonblock(irq_wr_fd.as_raw_fd()).is_err()
            || set_nosigpipe(irq_wr_fd.as_raw_fd()).is_err()
        {
            send_err(libc::EINVAL);
            return false;
        }

        let mapped_shm = match MappedNetShm::map_fd(shm_fd, GH_BUS_BAR4_NET_SIZE as usize) {
            Ok(m) => Arc::new(m),
            Err(err) => {
                send_err(err.raw_os_error().unwrap_or(libc::ENOMEM));
                return false;
            }
        };

        let nq = u32::from(req.num_queues);
        let mut engine_db_arr: [Option<Doorbell>; GH_NET_MAX_DOORBELL_QUEUES as usize] =
            [const { None }; GH_NET_MAX_DOORBELL_QUEUES as usize];
        #[cfg(target_os = "macos")]
        let mut db_rd_arr: [Option<OwnedFd>; GH_NET_MAX_DOORBELL_QUEUES as usize] =
            [const { None }; GH_NET_MAX_DOORBELL_QUEUES as usize];
        #[cfg(target_os = "linux")]
        let db_rd_arr = [const { None::<OwnedFd> }; GH_NET_MAX_DOORBELL_QUEUES as usize];

        let queues = (0..nq).map(net_tx_queue).chain((0..nq).map(net_rx_queue));
        for (queue, fd) in queues.zip(iter) {
            let q = queue.expect("valid doorbell queue") as usize;
            if set_cloexec(fd.as_raw_fd()).is_err() || set_nonblock(fd.as_raw_fd()).is_err() {
                send_err(libc::EINVAL);
                return false;
            }
            // Linux can poll the VMM/KVM eventfd in the engine itself. A Darwin
            // pipe needs a relay so the control loop can monitor its EOF.
            #[cfg(target_os = "linux")]
            {
                engine_db_arr[q] = Some(Doorbell(fd));
            }
            #[cfg(target_os = "macos")]
            {
                match Doorbell::new() {
                    Ok(p) => engine_db_arr[q] = Some(p),
                    Err(err) => {
                        send_err(err.raw_os_error().unwrap_or(libc::EMFILE));
                        return false;
                    }
                }
                db_rd_arr[q] = Some(fd);
            }
        }

        let engine_doorbells = Arc::new(engine_db_arr);
        let (engine_stop, engine_exit) = match (PipePair::new(), PipePair::new()) {
            (Ok(stop), Ok(exit)) => (Arc::new(stop), Arc::new(exit)),
            (Err(err), _) | (_, Err(err)) => {
                send_err(err.raw_os_error().unwrap_or(libc::EMFILE));
                return false;
            }
        };
        if let Err(err) = self.kq.add_read(engine_exit.read_fd(), TAG_ENGINE_EXIT) {
            send_err(err.raw_os_error().unwrap_or(libc::EIO));
            return false;
        }
        // Taken off the poller with the session, also if that doesn't come about.
        sess.engine_exit = Some(Arc::clone(&engine_exit));
        let engine_stop_flag = Arc::new(AtomicBool::new(false));
        let reset_flag = Arc::new(AtomicBool::new(false));
        let stats = Arc::new(NetStats::default());

        let irq_sender = Arc::new(IrqPipeSender { fd: irq_wr_fd, num_queues: req.num_queues });
        let callbacks = Arc::new(HostCallbacks {
            raise_msix: RaiseMsixHandler::Rust(Arc::new(move |vec| irq_sender.send_vector(vec))),
            clock_offset: ClockOffsetHandler::None,
        });

        let rings = NetRingSet::from_mapped(mapped_shm, callbacks, req.num_queues, arena_size);

        // Enforce trusted launcher config: host_fwds & guest_fwds come solely from `self.cfg.net`,
        // and VMM can never relax `host_loopback = false` to `true`.
        let mut effective_cfg = self.cfg.net.clone();
        effective_cfg.host_loopback = self.cfg.net.host_loopback && (req.host_loopback != 0);

        let mtu = if req.mtu != 0 {
            req.mtu
        } else if self.cfg.net.mtu != 0 {
            self.cfg.net.mtu.clamp(GH_NET_MIN_MTU, GH_NET_MAX_MTU)
        } else {
            GH_NET_DEFAULT_MTU
        };
        let mac_bytes = if req.mac != [0; 6] {
            req.mac
        } else if self.cfg.net.mac != [0; 6] {
            self.cfg.net.mac
        } else {
            NetConfig::default().mac
        };

        let mut engine_fwd_ctl = None;
        let (name, run): (_, Box<dyn FnOnce() -> EngineExit + Send>) =
            if let Some(backend) = self.prebound_bridged.take() {
                let bridged_mtu =
                    if req.mtu != 0 { req.mtu } else { backend.mtu().clamp(GH_NET_MIN_MTU, GH_NET_MAX_MTU) };
                let engine = match BridgedNetEngine::new(
                    rings,
                    Arc::clone(&engine_doorbells),
                    Arc::clone(&engine_stop),
                    Arc::clone(&engine_stop_flag),
                    Arc::clone(&reset_flag),
                    Arc::clone(&stats),
                    backend,
                    bridged_mtu,
                ) {
                    Ok(e) => e,
                    Err((returned, err)) => {
                        self.prebound_bridged = Some(returned);
                        send_err(err.raw_os_error().unwrap_or(libc::EIO));
                        return false;
                    }
                };
                for (q, slot) in db_rd_arr.iter().enumerate() {
                    if let Some(fd) = slot
                        && let Err(err) = self.kq.add_read(fd.as_raw_fd(), TAG_DB_BASE + q)
                    {
                        for prev in db_rd_arr[..q].iter().flatten() {
                            self.kq.delete_read(prev.as_raw_fd());
                        }
                        self.prebound_bridged = Some(engine.into_backend());
                        send_err(err.raw_os_error().unwrap_or(libc::EIO));
                        return false;
                    }
                }
                ("gh-net-bridged", Box::new(move || EngineExit::Bridged(engine.run())))
            } else {
                let Some(prebound) = self.prebound_hostfwds.take() else {
                    send_err(libc::EBUSY);
                    return false;
                };

                let tcp_tx_csum = (req.flags & NET_HELLO_F_TCP_TX_CSUM) != 0;
                let prepared = match NetEngine::prepare_with_prebound(
                    &effective_cfg,
                    mtu,
                    EthernetAddress(mac_bytes),
                    rings,
                    Arc::clone(&engine_doorbells),
                    Arc::clone(&engine_stop),
                    Arc::clone(&reset_flag),
                    Arc::clone(&stats),
                    prebound,
                    self.environment.clone(),
                    tcp_tx_csum,
                ) {
                    Ok(p) => p,
                    Err((returned, err)) => {
                        self.prebound_hostfwds = Some(returned);
                        send_err(err.raw_os_error().unwrap_or(libc::EIO));
                        return false;
                    }
                };

                for (q, slot) in db_rd_arr.iter().enumerate() {
                    if let Some(fd) = slot
                        && let Err(err) = self.kq.add_read(fd.as_raw_fd(), TAG_DB_BASE + q)
                    {
                        for prev in db_rd_arr[..q].iter().flatten() {
                            self.kq.delete_read(prev.as_raw_fd());
                        }
                        self.prebound_hostfwds = Some(prepared.engine.into_prebound());
                        send_err(err.raw_os_error().unwrap_or(libc::EIO));
                        return false;
                    }
                }

                let mut engine = prepared.engine;
                if self.ctl_listener.is_some() {
                    let Ok(fwd_pipe) = PipePair::new().map(Arc::new) else {
                        self.prebound_hostfwds = Some(engine.into_prebound());
                        send_err(libc::EMFILE);
                        return false;
                    };
                    let (fwd_tx, fwd_rx) = std::sync::mpsc::channel();
                    if let Err(err) = engine.attach_fwd_ctl(fwd_rx, Arc::clone(&fwd_pipe)) {
                        self.prebound_hostfwds = Some(engine.into_prebound());
                        send_err(err.raw_os_error().unwrap_or(libc::EIO));
                        return false;
                    }
                    engine_fwd_ctl = Some((fwd_tx, fwd_pipe));
                }
                if let Ok(mut guard) = self.shared.bound_hostfwd_ports.lock() {
                    *guard = prepared.bound_hostfwd_ports;
                }
                ("gh-net-io", Box::new(move || EngineExit::Nat(engine.run())))
            };
        let thread = thread::Builder::new().name(name.to_owned());
        #[cfg(test)]
        let thread = match self.shared.no_thread.load(Ordering::Acquire) {
            true => thread.stack_size(1 << 60),
            false => thread,
        };
        let worker = match thread.spawn(move || {
            let _exit = ExitKick(engine_exit);
            run()
        }) {
            Ok(h) => h,
            Err(err) => {
                for fd in db_rd_arr.iter().flatten() {
                    self.kq.delete_read(fd.as_raw_fd());
                }
                send_err(err.raw_os_error().unwrap_or(libc::EAGAIN));
                // The forwards went with the engine, so the helper ends, as with a session that has begun.
                sess.hello_done = true;
                return false;
            }
        };
        if let Ok(mut guard) = self.shared.active_stats.lock() {
            *guard = Some(stats);
        }
        self.shared.active_connected.store(true, Ordering::Release);

        sess.db_rd_fds = db_rd_arr;
        sess.engine_doorbells = Some(engine_doorbells);
        #[cfg(test)]
        self.shared.engine_stop.lock().unwrap().replace(Arc::clone(&engine_stop));
        sess.engine_stop = Some(engine_stop);
        sess.engine_stop_flag = Some(engine_stop_flag);
        if let Some((tx, pipe)) = engine_fwd_ctl {
            sess.engine_fwd_tx = Some(tx);
            sess.engine_fwd_pipe = Some(pipe);
        }
        sess.reset_flag = Some(reset_flag);
        sess.engine_worker = Some(worker);
        sess.hello_done = true;

        let ok_rep = NetHelperRep::ok(NET_REQ_HELLO, 0, u64::from(req.num_queues)).to_bytes();
        send_frame_timeout(sock_fd, &ok_rep, &[], REPLY_TIMEOUT).is_ok()
    }

    fn handle_reset(&mut self, seq: u64) -> bool {
        let Some(ref sess) = self.active else {
            return false;
        };
        let sock_fd = sess.sock.as_raw_fd();
        if !sess.hello_done {
            let _ = send_frame_timeout(
                sock_fd,
                &NetHelperRep::err(NET_REQ_RESET, seq, libc::EINVAL).to_bytes(),
                &[],
                REPLY_TIMEOUT,
            );
            return false;
        }
        if let Some(ref flag) = sess.reset_flag {
            flag.store(true, Ordering::Release);
        }
        if let Some(ref dbs) = sess.engine_doorbells
            && let Some(Some(db0)) = dbs.first()
        {
            db0.kick();
        }
        self.shared.reset_count.fetch_add(1, Ordering::AcqRel);
        send_frame_timeout(sock_fd, &NetHelperRep::ok(NET_REQ_RESET, seq, 0).to_bytes(), &[], REPLY_TIMEOUT)
            .is_ok()
    }

    fn handle_ping(&mut self, seq: u64) -> bool {
        let Some(ref sess) = self.active else {
            return false;
        };
        let sock_fd = sess.sock.as_raw_fd();
        let aux = u64::from(sess.hello_done);
        send_frame_timeout(sock_fd, &NetHelperRep::ok(NET_REQ_PING, seq, aux).to_bytes(), &[], REPLY_TIMEOUT)
            .is_ok()
    }

    /// Relays a VMM doorbell pipe wakeup into `NetEngine`'s internal `PipePair`.
    /// Returns `true` if VMM closed the doorbell pipe and the server loop should exit.
    fn relay_doorbell(&mut self, q: usize, ev_ident: libc::uintptr_t) -> bool {
        let saw_eof = {
            let Some(ref sess) = self.active else {
                return false;
            };
            let Some(Some(rd_fd)) = sess.db_rd_fds.get(q) else {
                return false;
            };
            if rd_fd.as_raw_fd() as libc::uintptr_t != ev_ident {
                return false;
            }
            let (_, eof) = drain_pipe_fd(rd_fd.as_raw_fd());
            if !eof
                && let Some(ref dbs) = sess.engine_doorbells
                && let Some(Some(pipe)) = dbs.get(q)
            {
                pipe.kick();
            }
            eof
        };

        if saw_eof {
            let was_hello = self.teardown_active_session();
            return was_hello && self.exit_on_session_eof;
        }
        false
    }

    fn teardown_active_session(&mut self) -> bool {
        let Some(mut sess) = self.active.take() else {
            return false;
        };
        let was_hello = sess.hello_done;
        self.kq.delete_read(sess.sock.as_raw_fd());
        if let Some(ref exit_pipe) = sess.engine_exit {
            self.kq.delete_read(exit_pipe.read_fd());
        }
        for fd in sess.db_rd_fds.iter().flatten() {
            self.kq.delete_read(fd.as_raw_fd());
        }
        if let Some(ref stop_flag) = sess.engine_stop_flag {
            stop_flag.store(true, Ordering::Release);
        }
        if let Some(ref stop) = sess.engine_stop {
            stop.kick();
        }
        if let Some(worker) = sess.engine_worker.take()
            && let Ok(reclaimed) = worker.join()
        {
            match reclaimed {
                EngineExit::Nat(prebound) => self.prebound_hostfwds = Some(prebound),
                EngineExit::Bridged(backend) => self.prebound_bridged = Some(backend),
            }
        }
        self.shared.active_connected.store(false, Ordering::Release);
        if let Ok(mut guard) = self.shared.active_stats.lock() {
            *guard = None;
        }
        drop(sess);
        was_hello
    }
}
