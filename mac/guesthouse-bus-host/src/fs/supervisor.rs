// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Out-of-process `FsdSupervisor` hosting `guesthouse-fsd` spawning/respawning,
//! host-private `CtrlShmRegion`, and filesystem notifications via FSEvents or inotify.

mod event_loop;
use self::event_loop::SupervisorLoop;

#[cfg(target_os = "macos")]
use super::child::FsdLauncher;
use super::child::{FsdChild, FsdProcess, FsdSpawnSpec, resolve_spawn_spec};
use super::limiter::{RestartDecision, RestartLimiter};
use super::shm::{
    CtrlShmRegion, GHFS_CTRL_FD, GHFS_DB_FLAG_FULL_INVAL, GHFS_MAX_CACHE_MS, canonicalize_share_path,
    move_fd_above,
};
use super::supervisor_proto::{
    RESPAWN_REASON_CRASH, RESPAWN_REASON_RESET, RecvMsgOutcome, SUP_MSG_BYTES, SUP_REQ_HELLO,
    SUP_REQ_NOTIFY_ACK, SUP_REQ_RESPAWN, SendMsgOutcome, SupRepMsg, SupReqMsg, recv_msg_with_fds,
    reject_symlink_socket_path, send_msg_with_fds, set_sock_nosigpipe, validate_pshm_fd,
};
use super::watcher::{FsEventWatcher, InvalEvent, InvalQueue};
use crate::FsConfig;
use crate::os_poll::{AcceptListener, Poller};
use crate::shm::{PipePair, UnixStreamListener, is_peer_eof};
use guesthouse_bus_proto::{GH_BUS_BAR4_FS_SIZE, GH_FS_INVAL_PATH_MAX, GH_FS_INVAL_RING};
use std::collections::VecDeque;
use std::io;
use std::os::fd::{AsRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering, fence};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const TAG_STOP: usize = 1;
const TAG_LISTENER: usize = 2;
const TAG_INVAL: usize = 3;
const TAG_CLIENT: usize = 4;
const TAG_CLIENT_WR: usize = 5;

const SUP_TX_QUEUE_CAP: usize = 256;
const MAX_NOTIFY_ACK_DELTA: u32 = 1024;

/// Configuration for an out-of-process [`FsdSupervisor`].
#[derive(Clone, Debug)]
pub struct FsdSupervisorConfig {
    /// Path for the `0600` Unix stream control socket (e.g. `<run_dir>/fsd-sup.sock`).
    pub socket_path: PathBuf,
    /// Shared folder configuration (`share_path`, `fsd_bin`, `writable`, `project`, `noflush`,
    /// `quarantine`, `cache_ms`, `tag`).
    pub fs: FsConfig,
}

/// Pre-bound out-of-process `FsdSupervisor` ready to enter Landlock/seccomp/Seatbelt while
/// still single-threaded before calling [`Self::start`] or [`Self::start_single_session`].
pub struct BoundFsdSupervisor {
    socket_path: PathBuf,
    stop_pipe: Arc<PipePair>,
    spawn_count: Arc<AtomicU64>,
    current_fsd_pid: Arc<AtomicI32>,
    vmm_connected: Arc<AtomicBool>,
    finished: Arc<AtomicBool>,
    fatal_ctrunc: Arc<AtomicBool>,
    #[cfg(test)]
    active_ctrl_shm: Arc<Mutex<Option<Arc<CtrlShmRegion>>>>,
    loop_state: SupervisorLoop,
}

impl BoundFsdSupervisor {
    /// Validates `cfg.socket_path`, canonicalizes `cfg.fs.share_path`, resolves the
    /// `guesthouse-fsd` spawn specification, and binds the `0600` Unix stream listener
    /// with **zero background threads spawned**.
    pub fn bind(cfg: FsdSupervisorConfig) -> io::Result<Self> {
        reject_symlink_socket_path(&cfg.socket_path, true)?;

        let cache_ms = cfg.fs.cache_ms.min(GHFS_MAX_CACHE_MS);
        let canonical_share = if cfg.fs.share_path.as_os_str().is_empty() {
            None
        } else {
            // A Linux launcher that supplied a share must not silently get a dry
            // session if the confined supervisor can no longer open that directory.
            #[cfg(target_os = "linux")]
            {
                Some(canonicalize_share_path(&cfg.fs.share_path)?)
            }
            #[cfg(target_os = "macos")]
            {
                canonicalize_share_path(&cfg.fs.share_path).ok()
            }
        };
        let spawn_spec = resolve_spawn_spec(&cfg.fs, canonical_share.as_deref(), cache_ms)?;

        let listener = UnixStreamListener::bind(cfg.socket_path.clone())?;
        let _ = set_sock_nosigpipe(listener.as_raw_fd());

        let stop_pipe = Arc::new(PipePair::new()?);
        let inval_pipe = Arc::new(PipePair::new()?);
        let inval_queue = Arc::new(Mutex::new(InvalQueue::default()));
        let spawn_count = Arc::new(AtomicU64::new(0));
        let current_fsd_pid = Arc::new(AtomicI32::new(0));
        let vmm_connected = Arc::new(AtomicBool::new(false));
        let finished = Arc::new(AtomicBool::new(false));
        let fatal_ctrunc = Arc::new(AtomicBool::new(false));
        #[cfg(test)]
        let active_ctrl_shm = Arc::new(Mutex::new(None));

        let kq = Poller::new()?;
        kq.add_read(stop_pipe.read_fd(), TAG_STOP)?;
        let listener = AcceptListener::register(listener, &kq, TAG_LISTENER)?;
        kq.add_read(inval_pipe.read_fd(), TAG_INVAL)?;

        let loop_state = SupervisorLoop {
            kq,
            listener,
            stop_pipe: Arc::clone(&stop_pipe),
            inval_pipe,
            inval_queue,
            canonical_share,
            project: cfg.fs.project,
            spawn_spec,
            #[cfg(target_os = "macos")]
            launcher: None,
            spawn_count: Arc::clone(&spawn_count),
            current_fsd_pid: Arc::clone(&current_fsd_pid),
            vmm_connected: Arc::clone(&vmm_connected),
            fatal_ctrunc: Arc::clone(&fatal_ctrunc),
            #[cfg(test)]
            active_ctrl_shm: Arc::clone(&active_ctrl_shm),
            limiter: RestartLimiter::new(),
            exit_on_session_end: false,
            should_exit: false,
            active: None,
            inval_batch: Vec::with_capacity(64),
        };

        Ok(Self {
            socket_path: cfg.socket_path,
            stop_pipe,
            spawn_count,
            current_fsd_pid,
            vmm_connected,
            finished,
            fatal_ctrunc,
            #[cfg(test)]
            active_ctrl_shm,
            loop_state,
        })
    }

    /// Path of the bound supervisor Unix control socket.
    #[inline]
    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    /// Canonicalized shared folder path, if valid and present.
    #[inline]
    pub fn canonical_share_path(&self) -> Option<&Path> {
        self.loop_state.canonical_share.as_deref()
    }

    /// Forks a pre-Seatbelt fixed-spec `guesthouse-fsd` launcher child while still single-threaded
    /// so `fs-supervisor` can enter Seatbelt with zero `process-fork` or `process-exec` rules.
    #[cfg(target_os = "macos")]
    pub fn detach_launcher(&mut self) -> io::Result<()> {
        if self.loop_state.launcher.is_none()
            && let Some(spec) = self.loop_state.spawn_spec.clone()
        {
            self.loop_state.launcher = Some(FsdLauncher::fork_for_spec(spec)?);
        }
        Ok(())
    }

    /// Returns a thread-safe closure that wakes and stops the supervisor cleanly.
    pub fn stop_notifier(&self) -> impl Fn() + Send + Sync + 'static {
        let pipe = Arc::clone(&self.stop_pipe);
        move || pipe.kick()
    }

    /// Spawns the background supervisor thread keeping the listener active across sessions.
    pub fn start(self) -> io::Result<FsdSupervisor> {
        self.start_inner(false)
    }

    /// Spawns the background supervisor thread with single-session exit enabled.
    pub fn start_single_session(self) -> io::Result<FsdSupervisor> {
        self.start_inner(true)
    }

    fn start_inner(mut self, exit_on_session_end: bool) -> io::Result<FsdSupervisor> {
        self.loop_state.exit_on_session_end = exit_on_session_end;
        let loop_state = self.loop_state;
        let worker_finished = Arc::clone(&self.finished);
        let worker = thread::Builder::new().name("gh-fs-sup".to_owned()).spawn(move || {
            loop_state.run();
            worker_finished.store(true, Ordering::Release);
        })?;

        Ok(FsdSupervisor {
            socket_path: self.socket_path,
            stop_pipe: self.stop_pipe,
            spawn_count: self.spawn_count,
            current_fsd_pid: self.current_fsd_pid,
            vmm_connected: self.vmm_connected,
            finished: self.finished,
            fatal_ctrunc: self.fatal_ctrunc,
            #[cfg(test)]
            active_ctrl_shm: self.active_ctrl_shm,
            worker: Some(worker),
        })
    }
}

/// Out-of-process `guesthouse-fsd` & `FSEvents` supervisor running in an unconfined host
/// process (e.g. `guesthouse-agent`) while `guesthouse-vmm` runs inside strict Seatbelt.
pub struct FsdSupervisor {
    socket_path: PathBuf,
    stop_pipe: Arc<PipePair>,
    spawn_count: Arc<AtomicU64>,
    current_fsd_pid: Arc<AtomicI32>,
    vmm_connected: Arc<AtomicBool>,
    finished: Arc<AtomicBool>,
    fatal_ctrunc: Arc<AtomicBool>,
    #[cfg(test)]
    active_ctrl_shm: Arc<Mutex<Option<Arc<CtrlShmRegion>>>>,
    worker: Option<JoinHandle<()>>,
}

impl FsdSupervisor {
    /// Starts the supervisor thread, binds its race-free `0600` Unix stream listener on
    /// `cfg.socket_path`, and prepares the `guesthouse-fsd` spawn specification.
    ///
    /// Keeps accepting new VMM sessions after a disconnect until dropped (use
    /// [`Self::start_single_session`] for one-VM helper processes that should exit as soon
    /// as their authenticated VMM session disconnects).
    pub fn start(cfg: FsdSupervisorConfig) -> io::Result<Self> {
        Self::start_inner(cfg, false)
    }

    /// Starts the supervisor with single-session exit enabled: as soon as an authenticated
    /// VMM session (that completed `HELLO`) disconnects, or if `MSG_CTRUNC` occurs, the
    /// supervisor loop terminates immediately, reaps `guesthouse-fsd`, and unlinks
    /// `cfg.socket_path`. On Linux the launcher can supply the canonical share
    /// and explicit fsd executable before restricting filesystem access.
    pub fn start_single_session(cfg: FsdSupervisorConfig) -> io::Result<Self> {
        Self::start_inner(cfg, true)
    }

    fn start_inner(cfg: FsdSupervisorConfig, exit_on_session_end: bool) -> io::Result<Self> {
        BoundFsdSupervisor::bind(cfg)?.start_inner(exit_on_session_end)
    }

    /// Returns a thread-safe closure that wakes and stops the supervisor cleanly.
    pub fn stop_notifier(&self) -> impl Fn() + Send + Sync + 'static {
        let pipe = Arc::clone(&self.stop_pipe);
        move || pipe.kick()
    }

    /// Returns a flag that stays `true` while an authenticated VMM session is connected.
    pub fn vmm_connected_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.vmm_connected)
    }

    /// Blocks until the supervisor thread exits (via `stop_notifier`, single-session
    /// disconnect, or fatal `MSG_CTRUNC`). Returns `Err(InvalidData)` if terminated by
    /// `MSG_CTRUNC`.
    pub fn wait(mut self) -> io::Result<()> {
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
        if self.fatal_ctrunc.load(Ordering::Acquire) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "SCM_RIGHTS MSG_CTRUNC: terminating fs-supervisor",
            ));
        }
        Ok(())
    }

    /// Returns `true` once the supervisor loop has exited and unlinked its control socket.
    #[inline]
    pub fn is_finished(&self) -> bool {
        self.finished.load(Ordering::Acquire)
    }

    /// Returns `true` if the supervisor terminated because a peer triggered `MSG_CTRUNC`.
    #[inline]
    pub fn exited_due_to_ctrunc(&self) -> bool {
        self.fatal_ctrunc.load(Ordering::Acquire)
    }

    /// Path of the bound supervisor Unix control socket.
    #[inline]
    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    /// Total number of `guesthouse-fsd` children spawned by this supervisor.
    #[inline]
    pub fn spawn_count(&self) -> u64 {
        self.spawn_count.load(Ordering::Acquire)
    }

    /// PID of the currently running `guesthouse-fsd` child (`0` when none is running).
    #[inline]
    pub fn current_fsd_pid(&self) -> i32 {
        self.current_fsd_pid.load(Ordering::Acquire)
    }

    #[cfg(test)]
    pub(super) fn ctrl_shm_notify_consumed(&self) -> u64 {
        self.active_ctrl_shm
            .lock()
            .ok()
            .and_then(|g| g.as_ref().map(|c| c.hdr().notify_consumed.load(Ordering::Acquire)))
            .unwrap_or(0)
    }

    #[cfg(test)]
    pub(super) fn ctrl_shm_host_epoch(&self) -> u64 {
        self.active_ctrl_shm
            .lock()
            .ok()
            .and_then(|g| g.as_ref().map(|c| c.hdr().host_epoch.load(Ordering::Acquire)))
            .unwrap_or(0)
    }
}

impl Drop for FsdSupervisor {
    fn drop(&mut self) {
        self.stop_pipe.kick();
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}
