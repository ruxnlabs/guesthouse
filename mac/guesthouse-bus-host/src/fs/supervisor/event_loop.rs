// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
use super::*;

struct QueuedReply {
    msg: SupRepMsg,
    fds: Option<[OwnedFd; 2]>,
}

pub(super) struct ActiveSession {
    sock: OwnedFd,
    rx_buf: [u8; SUP_MSG_BYTES],
    rx_used: usize,
    rx_fds: Vec<OwnedFd>,
    tx_queue: VecDeque<QueuedReply>,
    tx_write_armed: bool,
    hello_done: bool,
    shm_fd: Option<OwnedFd>,
    ctrl_shm: Option<Arc<CtrlShmRegion>>,
    watcher: Option<FsEventWatcher>,
    child: Option<FsdProcess>,
    spawn_epoch: u64,
    inval_prod: u64,
    respawn_at: Option<Instant>,
    pending_overflow_inval: bool,
}

impl ActiveSession {
    fn new(sock: OwnedFd) -> Self {
        Self {
            sock,
            rx_buf: [0u8; SUP_MSG_BYTES],
            rx_used: 0,
            rx_fds: Vec::new(),
            tx_queue: VecDeque::with_capacity(64),
            tx_write_armed: false,
            hello_done: false,
            shm_fd: None,
            ctrl_shm: None,
            watcher: None,
            child: None,
            spawn_epoch: 0,
            inval_prod: 0,
            respawn_at: None,
            pending_overflow_inval: false,
        }
    }
}

pub(super) struct SupervisorLoop {
    pub(super) kq: Poller,
    pub(super) listener: AcceptListener,
    pub(super) stop_pipe: Arc<PipePair>,
    pub(super) inval_pipe: Arc<PipePair>,
    pub(super) inval_queue: Arc<Mutex<InvalQueue>>,
    pub(super) canonical_share: Option<PathBuf>,
    pub(super) project: bool,
    pub(super) spawn_spec: Option<FsdSpawnSpec>,
    #[cfg(target_os = "macos")]
    pub(super) launcher: Option<FsdLauncher>,
    pub(super) spawn_count: Arc<AtomicU64>,
    pub(super) current_fsd_pid: Arc<AtomicI32>,
    pub(super) vmm_connected: Arc<AtomicBool>,
    pub(super) fatal_ctrunc: Arc<AtomicBool>,
    #[cfg(test)]
    pub(super) active_ctrl_shm: Arc<Mutex<Option<Arc<CtrlShmRegion>>>>,
    pub(super) limiter: RestartLimiter,
    pub(super) exit_on_session_end: bool,
    pub(super) should_exit: bool,
    pub(super) active: Option<ActiveSession>,
    pub(super) inval_batch: Vec<InvalEvent>,
}

impl SupervisorLoop {
    pub(super) fn run(mut self) {
        let mut events = [crate::os_poll::Event::default(); 16];

        loop {
            let respawn = self.next_respawn_timeout();
            let wait_budget = self.listener.sync_timeout(&self.kq, respawn);
            if self.should_exit {
                break;
            }

            let n = match self.kq.wait_deadline(&mut events, wait_budget) {
                Ok(n) => n,
                Err(_) => break,
            };

            for ev in &events[..n] {
                match ev.tag {
                    TAG_STOP => {
                        self.stop_pipe.drain();
                        self.should_exit = true;
                        break;
                    }
                    TAG_LISTENER => self.accept_clients(),
                    TAG_INVAL => {
                        self.inval_pipe.drain();
                        self.drain_inval_queue();
                    }
                    TAG_CLIENT => {
                        let is_cur = self
                            .active
                            .as_ref()
                            .is_some_and(|s| s.sock.as_raw_fd() as libc::uintptr_t == ev.ident);
                        if is_cur {
                            self.read_client_requests();
                        }
                    }
                    TAG_CLIENT_WR => {
                        let is_cur = self
                            .active
                            .as_ref()
                            .is_some_and(|s| s.sock.as_raw_fd() as libc::uintptr_t == ev.ident);
                        if is_cur {
                            self.flush_client_tx();
                        }
                    }
                    _ => {}
                }
                if self.should_exit {
                    break;
                }
            }

            if self.should_exit {
                break;
            }
        }

        // Clean shutdown: stop watcher, reap child, drop client, then listener unlinks socket.
        self.teardown_active_session();
    }

    fn next_respawn_timeout(&mut self) -> Option<Duration> {
        let deadline = self.active.as_ref().and_then(|s| s.respawn_at)?;
        let now = Instant::now();
        if now >= deadline {
            self.handle_respawn_timer(now);
            self.active
                .as_ref()
                .and_then(|s| s.respawn_at)
                .map(|d| d.saturating_duration_since(Instant::now()))
        } else {
            Some(deadline.saturating_duration_since(now))
        }
    }

    fn accept_clients(&mut self) {
        while let Some(peer_fd) = self.listener.accept(&self.kq) {
            // Drop already-closed readiness probes immediately so they never occupy `self.active`
            // ahead of a real VMM connection queued in the same accept backlog.
            if is_peer_eof(peer_fd.as_raw_fd()) {
                drop(peer_fd);
                continue;
            }
            if self.active.as_ref().is_some_and(|s| !s.hello_done && is_peer_eof(s.sock.as_raw_fd())) {
                self.teardown_active_session();
            }
            if self.active.is_some() {
                // Single active VMM client connection at a time: reject additional peers.
                drop(peer_fd);
                continue;
            }
            if set_sock_nosigpipe(peer_fd.as_raw_fd()).is_err()
                || self.kq.add_read(peer_fd.as_raw_fd(), TAG_CLIENT).is_err()
            {
                drop(peer_fd);
                continue;
            }
            self.active = Some(ActiveSession::new(peer_fd));
        }
    }

    fn read_client_requests(&mut self) {
        loop {
            let Some(ref mut sess) = self.active else {
                return;
            };
            let dst = &mut sess.rx_buf[sess.rx_used..];
            match recv_msg_with_fds(sess.sock.as_raw_fd(), dst, 1) {
                Ok(RecvMsgOutcome::WouldBlock) => return,
                Ok(RecvMsgOutcome::FatalCtrunc) => {
                    self.fatal_ctrunc.store(true, Ordering::Release);
                    self.should_exit = true;
                    self.teardown_active_session();
                    return;
                }
                Ok(RecvMsgOutcome::Eof) | Err(_) => {
                    self.teardown_active_session();
                    return;
                }
                Ok(RecvMsgOutcome::Data { bytes, fds }) => {
                    sess.rx_used += bytes;
                    sess.rx_fds.extend(fds);
                    if sess.rx_fds.len() > 1 {
                        self.teardown_active_session();
                        return;
                    }
                    if sess.rx_used == SUP_MSG_BYTES {
                        let req = SupReqMsg::from_bytes(&sess.rx_buf);
                        let req_fds = std::mem::take(&mut sess.rx_fds);
                        sess.rx_used = 0;
                        if !self.handle_client_req(req, req_fds) {
                            self.teardown_active_session();
                            return;
                        }
                    }
                }
            }
        }
    }

    fn handle_client_req(&mut self, req: SupReqMsg, req_fds: Vec<OwnedFd>) -> bool {
        if !req.has_valid_header() {
            return false;
        }
        match req.op {
            SUP_REQ_HELLO => self.handle_hello(req, req_fds),
            SUP_REQ_RESPAWN => {
                if !req_fds.is_empty() {
                    return false;
                }
                self.handle_respawn_req(req.arg0)
            }
            SUP_REQ_NOTIFY_ACK => {
                if !req_fds.is_empty() {
                    return false;
                }
                self.handle_notify_ack(req)
            }
            _ => false,
        }
    }

    fn handle_hello(&mut self, req: SupReqMsg, mut req_fds: Vec<OwnedFd>) -> bool {
        let Some(ref mut sess) = self.active else {
            return false;
        };
        if sess.hello_done || req_fds.len() != 1 || req.arg0 != GH_BUS_BAR4_FS_SIZE {
            let _ = send_msg_with_fds(sess.sock.as_raw_fd(), &SupRepMsg::error(libc::EINVAL).to_bytes(), &[]);
            return false;
        }
        let raw_shm = req_fds.pop().expect("len == 1");
        if validate_pshm_fd(raw_shm.as_raw_fd(), GH_BUS_BAR4_FS_SIZE).is_err() {
            let _ = send_msg_with_fds(sess.sock.as_raw_fd(), &SupRepMsg::error(libc::EINVAL).to_bytes(), &[]);
            return false;
        }
        let Ok(shm_fd) = move_fd_above(raw_shm, GHFS_CTRL_FD + 1) else {
            let _ = send_msg_with_fds(sess.sock.as_raw_fd(), &SupRepMsg::error(libc::EMFILE).to_bytes(), &[]);
            return false;
        };

        // Rate-limit every HELLO-triggered spawn through the supervisor-wide RestartLimiter
        // (persisted across sessions) so rapid disconnect/HELLO loops cannot bypass backoff.
        let spawn_now = if self.spawn_spec.is_some() {
            let now = Instant::now();
            match self.limiter.check_hello_spawn(now) {
                RestartDecision::Now => Some(now),
                RestartDecision::Backoff(_) => {
                    let _ = send_msg_with_fds(
                        sess.sock.as_raw_fd(),
                        &SupRepMsg::error(libc::EAGAIN).to_bytes(),
                        &[],
                    );
                    return false;
                }
                RestartDecision::Throttled(_) => {
                    let _ = send_msg_with_fds(
                        sess.sock.as_raw_fd(),
                        &SupRepMsg::error(libc::EBUSY).to_bytes(),
                        &[],
                    );
                    return false;
                }
            }
        } else {
            None
        };

        let Ok(ctrl_shm) = CtrlShmRegion::create() else {
            let _ = send_msg_with_fds(sess.sock.as_raw_fd(), &SupRepMsg::error(libc::ENOMEM).to_bytes(), &[]);
            return false;
        };
        let ctrl_shm = Arc::new(ctrl_shm);
        let shm_raw = shm_fd.as_raw_fd();
        let ctrl_raw = ctrl_shm.as_raw_fd();

        let Some(ref spec) = self.spawn_spec else {
            sess.hello_done = true;
            self.vmm_connected.store(true, Ordering::Release);
            sess.shm_fd = Some(shm_fd);
            sess.ctrl_shm = Some(Arc::clone(&ctrl_shm));
            #[cfg(test)]
            if let Ok(mut g) = self.active_ctrl_shm.lock() {
                *g = Some(Arc::clone(&ctrl_shm));
            }
            sess.tx_queue.push_back(QueuedReply { msg: SupRepMsg::dry(), fds: None });
            self.flush_client_tx();
            return true;
        };

        self.limiter.record_spawn(spawn_now.expect("checked when spawn_spec is Some"));
        #[cfg(target_os = "macos")]
        let launcher_ref = self.launcher.as_ref();
        #[cfg(not(target_os = "macos"))]
        let launcher_ref: Option<()> = None;
        let child = match spawn_fsd_via(launcher_ref, spec, shm_raw, ctrl_raw) {
            Ok(c) => c,
            Err(err) => {
                let code = err.raw_os_error().unwrap_or(libc::EIO);
                let _ = send_msg_with_fds(sess.sock.as_raw_fd(), &SupRepMsg::error(code).to_bytes(), &[]);
                return false;
            }
        };

        sess.hello_done = true;
        self.vmm_connected.store(true, Ordering::Release);
        sess.shm_fd = Some(shm_fd);
        sess.ctrl_shm = Some(Arc::clone(&ctrl_shm));
        #[cfg(test)]
        if let Ok(mut g) = self.active_ctrl_shm.lock() {
            *g = Some(Arc::clone(&ctrl_shm));
        }
        let (proc, req_tx, rep_rx) = child.into_process_and_pipes();
        let pid = proc.pid();
        sess.spawn_epoch = 1;
        sess.child = Some(proc);
        self.current_fsd_pid.store(pid, Ordering::Release);
        self.spawn_count.fetch_add(1, Ordering::AcqRel);

        // Start FSEvents watcher feeding supervisor-private CtrlShmRegion.
        sess.watcher = self.canonical_share.as_deref().and_then(|root| {
            FsEventWatcher::start(
                root,
                self.project,
                Arc::clone(&ctrl_shm),
                Arc::clone(&self.inval_queue),
                Arc::clone(&self.inval_pipe),
            )
        });

        sess.tx_queue.push_back(QueuedReply {
            msg: SupRepMsg::spawned(sess.spawn_epoch, pid),
            fds: Some([req_tx, rep_rx]),
        });
        self.flush_client_tx();
        true
    }

    fn handle_respawn_req(&mut self, reason: u64) -> bool {
        let is_reset = match reason {
            RESPAWN_REASON_CRASH => false,
            RESPAWN_REASON_RESET => true,
            _ => return false,
        };
        let Some(ref mut sess) = self.active else {
            return false;
        };
        if !sess.hello_done {
            return false;
        }
        if self.spawn_spec.is_none() {
            if sess.tx_queue.len() < SUP_TX_QUEUE_CAP {
                sess.tx_queue.push_back(QueuedReply { msg: SupRepMsg::dry(), fds: None });
            }
            self.flush_client_tx();
            return true;
        }

        if let Some(old_proc) = sess.child.take() {
            self.current_fsd_pid.store(0, Ordering::Release);
            let uptime = old_proc.started_at.elapsed();
            self.limiter.note_uptime(uptime);
            #[cfg(target_os = "macos")]
            let launcher_ref = self.launcher.as_ref();
            #[cfg(not(target_os = "macos"))]
            let launcher_ref: Option<()> = None;
            terminate_fsd_via(launcher_ref, old_proc);
        }

        // Reset CtrlShmRegion counters and advance host_epoch before spawning the replacement.
        if let Some(ref ctrl) = sess.ctrl_shm {
            ctrl.reset_for_restart();
            ctrl.hdr().host_epoch.fetch_add(1, Ordering::Release);
        }
        sess.inval_prod = 0;
        sess.pending_overflow_inval = false;
        let respawn_already_armed = sess.respawn_at.is_some();
        self.clear_inval_queue();

        // Coalesce concurrent resets while a backoff respawn timer is already armed.
        if respawn_already_armed {
            return true;
        }

        let now = Instant::now();
        match self.limiter.schedule_restart(now, is_reset) {
            RestartDecision::Now => self.spawn_replacement(now),
            RestartDecision::Backoff(delay) => {
                if let Some(ref mut sess) = self.active {
                    sess.respawn_at = Some(now + delay);
                }
            }
            RestartDecision::Throttled(wait) => {
                let retry_ms = wait.as_millis().clamp(1, u64::MAX as u128) as u64;
                if let Some(ref mut sess) = self.active
                    && sess.tx_queue.len() < SUP_TX_QUEUE_CAP
                {
                    sess.tx_queue.push_back(QueuedReply {
                        msg: SupRepMsg::throttled(sess.spawn_epoch, retry_ms),
                        fds: None,
                    });
                }
                self.flush_client_tx();
            }
        }
        true
    }

    fn handle_respawn_timer(&mut self, now: Instant) {
        let Some(ref mut sess) = self.active else {
            return;
        };
        sess.respawn_at = None;
        if let Some(wait) = self.limiter.throttle_remaining(now) {
            let retry_ms = wait.as_millis().clamp(1, u64::MAX as u128) as u64;
            if sess.tx_queue.len() < SUP_TX_QUEUE_CAP {
                sess.tx_queue.push_back(QueuedReply {
                    msg: SupRepMsg::throttled(sess.spawn_epoch, retry_ms),
                    fds: None,
                });
            }
            self.flush_client_tx();
            return;
        }
        self.spawn_replacement(now);
    }

    fn spawn_replacement(&mut self, now: Instant) {
        let Some(ref spec) = self.spawn_spec.clone() else {
            return;
        };
        let (shm_raw, ctrl_raw) = {
            let Some(ref sess) = self.active else {
                return;
            };
            let (Some(shm_fd), Some(ctrl_shm)) = (sess.shm_fd.as_ref(), sess.ctrl_shm.as_ref()) else {
                return;
            };
            ctrl_shm.reset_for_restart();
            (shm_fd.as_raw_fd(), ctrl_shm.as_raw_fd())
        };
        self.limiter.record_spawn(now);

        #[cfg(target_os = "macos")]
        let launcher_ref = self.launcher.as_ref();
        #[cfg(not(target_os = "macos"))]
        let launcher_ref: Option<()> = None;
        let spawned = spawn_fsd_via(launcher_ref, spec, shm_raw, ctrl_raw);
        let Some(ref mut sess) = self.active else {
            return;
        };
        match spawned {
            Ok(child) => {
                let (proc, req_tx, rep_rx) = child.into_process_and_pipes();
                let pid = proc.pid();
                sess.spawn_epoch = sess.spawn_epoch.wrapping_add(1).max(1);
                sess.inval_prod = 0;
                sess.child = Some(proc);
                self.current_fsd_pid.store(pid, Ordering::Release);
                self.spawn_count.fetch_add(1, Ordering::AcqRel);

                // Make sure SPAWNED always fits by dropping any stale INVAL_READY tail entries.
                while sess.tx_queue.len() >= SUP_TX_QUEUE_CAP {
                    let _ = sess.tx_queue.pop_back();
                }
                sess.tx_queue.push_back(QueuedReply {
                    msg: SupRepMsg::spawned(sess.spawn_epoch, pid),
                    fds: Some([req_tx, rep_rx]),
                });
                self.flush_client_tx();
                self.drain_inval_queue();
            }
            Err(_) => {
                let retry_now = Instant::now();
                match self.limiter.schedule_restart(retry_now, false) {
                    RestartDecision::Now => {
                        sess.respawn_at = Some(retry_now + Duration::from_millis(50));
                    }
                    RestartDecision::Backoff(delay) => {
                        sess.respawn_at = Some(retry_now + delay);
                    }
                    RestartDecision::Throttled(wait) => {
                        let retry_ms = wait.as_millis().clamp(1, u64::MAX as u128) as u64;
                        if sess.tx_queue.len() < SUP_TX_QUEUE_CAP {
                            sess.tx_queue.push_back(QueuedReply {
                                msg: SupRepMsg::throttled(sess.spawn_epoch, retry_ms),
                                fds: None,
                            });
                        }
                        self.flush_client_tx();
                    }
                }
            }
        }
    }

    fn handle_notify_ack(&mut self, req: SupReqMsg) -> bool {
        let Some(ref sess) = self.active else {
            return false;
        };
        if !sess.hello_done {
            return false;
        }
        let (credit, dropped, ack_epoch) = req.decode_notify_ack();
        if credit > MAX_NOTIFY_ACK_DELTA || dropped > MAX_NOTIFY_ACK_DELTA {
            return false;
        }
        if sess.child.is_some()
            && ack_epoch == sess.spawn_epoch
            && let Some(ref ctrl) = sess.ctrl_shm
        {
            if credit > 0 {
                ctrl.hdr().notify_consumed.fetch_add(u64::from(credit), Ordering::Release);
            }
            if dropped > 0 {
                ctrl.hdr().notify_dropped.fetch_add(u64::from(dropped), Ordering::Relaxed);
            }
        }
        true
    }

    fn drain_inval_queue(&mut self) {
        let ready =
            self.active.as_ref().is_some_and(|s| s.hello_done && s.child.is_some() && s.ctrl_shm.is_some());
        if !ready {
            return;
        }

        self.inval_batch.clear();
        let mut overflow = false;
        if let Ok(mut q) = self.inval_queue.lock() {
            overflow = q.overflow;
            q.overflow = false;
            while let Some(ev) = q.events.pop_front() {
                self.inval_batch.push(ev);
            }
        }

        if self.inval_batch.is_empty() && !overflow {
            return;
        }

        let Some(ref mut sess) = self.active else {
            self.inval_batch.clear();
            return;
        };
        let Some(ctrl_shm) = sess.ctrl_shm.as_ref().map(Arc::clone) else {
            self.inval_batch.clear();
            return;
        };

        let ghfs_hdr = ctrl_shm.hdr();
        let host_epoch = ghfs_hdr.host_epoch.load(Ordering::Acquire);
        let spawn_epoch = sess.spawn_epoch;
        let mut need_full = overflow || sess.pending_overflow_inval;
        sess.pending_overflow_inval = false;
        let mut queued_any = false;

        for ev in &self.inval_batch {
            let consumed = ghfs_hdr.inval_consumed.load(Ordering::Acquire);
            if sess.inval_prod.wrapping_sub(consumed) >= u64::from(GH_FS_INVAL_RING) {
                ghfs_hdr.inval_dropped.fetch_add(1, Ordering::Relaxed);
                need_full = true;
                break;
            }
            if sess.tx_queue.len() + 2 >= SUP_TX_QUEUE_CAP {
                need_full = true;
                break;
            }
            let slot = (sess.inval_prod % u64::from(GH_FS_INVAL_RING)) as u16;
            let Some(dst) = ctrl_shm.inval_path_ptr(slot) else {
                need_full = true;
                break;
            };
            let len = ev.path.len();
            if len == 0 || len >= GH_FS_INVAL_PATH_MAX as usize {
                need_full = true;
                break;
            }
            // SAFETY: `dst` points to `GH_FS_INVAL_PATH_MAX` bytes in supervisor-private
            // `ctrl_shm` (never mapped into guest BAR 4 or sent to `guesthouse-vmm`) and
            // `len + 1 <= 1024`.
            unsafe {
                std::ptr::copy_nonoverlapping(ev.path.as_ptr(), dst, len);
                *dst.add(len) = 0;
            }
            fence(Ordering::Release);
            sess.inval_prod = sess.inval_prod.wrapping_add(1);

            sess.tx_queue.push_back(QueuedReply {
                msg: SupRepMsg::inval_ready(ev.flags, slot, len as u32, spawn_epoch, host_epoch),
                fds: None,
            });
            queued_any = true;
        }
        self.inval_batch.clear();

        if need_full {
            if sess.tx_queue.len() < SUP_TX_QUEUE_CAP {
                sess.tx_queue.push_back(QueuedReply {
                    msg: SupRepMsg::inval_ready(GHFS_DB_FLAG_FULL_INVAL, 0, 0, spawn_epoch, host_epoch),
                    fds: None,
                });
                queued_any = true;
            } else {
                sess.pending_overflow_inval = true;
            }
        }

        if queued_any {
            self.flush_client_tx();
        }
    }

    fn flush_client_tx(&mut self) {
        let mut disconnect = false;
        let mut need_drain_overflow = false;

        if let Some(ref mut sess) = self.active {
            let sock_fd = sess.sock.as_raw_fd();
            while let Some(front) = sess.tx_queue.front() {
                let bytes = front.msg.to_bytes();
                let raw_fds: [i32; 2];
                let fd_slice: &[i32] = match &front.fds {
                    Some([a, b]) => {
                        raw_fds = [a.as_raw_fd(), b.as_raw_fd()];
                        &raw_fds
                    }
                    None => &[],
                };
                match send_msg_with_fds(sock_fd, &bytes, fd_slice) {
                    Ok(SendMsgOutcome::Sent) => {
                        // Immediately drops supervisor's copies of `[req_tx, rep_rx]` after send.
                        let _ = sess.tx_queue.pop_front();
                    }
                    Ok(SendMsgOutcome::WouldBlock) => break,
                    Ok(SendMsgOutcome::Closed) | Err(_) => {
                        disconnect = true;
                        break;
                    }
                }
            }

            if !disconnect {
                let want_write = !sess.tx_queue.is_empty();
                if want_write && !sess.tx_write_armed {
                    if self.kq.add_write(sock_fd, TAG_CLIENT_WR).is_ok() {
                        sess.tx_write_armed = true;
                    } else {
                        disconnect = true;
                    }
                } else if !want_write && sess.tx_write_armed {
                    self.kq.delete_write(sock_fd);
                    sess.tx_write_armed = false;
                }
                if !want_write && sess.pending_overflow_inval {
                    need_drain_overflow = true;
                }
            }
        }

        if disconnect {
            self.teardown_active_session();
        } else if need_drain_overflow {
            self.drain_inval_queue();
        }
    }

    fn clear_inval_queue(&self) {
        if let Ok(mut q) = self.inval_queue.lock() {
            q.events.clear();
            q.overflow = false;
        }
    }

    fn teardown_active_session(&mut self) {
        let Some(mut sess) = self.active.take() else {
            return;
        };
        let had_hello = sess.hello_done;
        self.vmm_connected.store(false, Ordering::Release);
        // Stop FSEvents first so no GCD callback touches CtrlShmRegion during teardown.
        sess.watcher.take();
        self.kq.delete_read(sess.sock.as_raw_fd());
        if sess.tx_write_armed {
            self.kq.delete_write(sess.sock.as_raw_fd());
        }
        if let Some(child) = sess.child.take() {
            self.current_fsd_pid.store(0, Ordering::Release);
            self.limiter.note_uptime(child.started_at.elapsed());
            #[cfg(target_os = "macos")]
            let launcher_ref = self.launcher.as_ref();
            #[cfg(not(target_os = "macos"))]
            let launcher_ref: Option<()> = None;
            terminate_fsd_via(launcher_ref, child);
        }
        #[cfg(test)]
        if let Ok(mut g) = self.active_ctrl_shm.lock() {
            *g = None;
        }
        self.clear_inval_queue();
        drop(sess);
        if self.exit_on_session_end && had_hello {
            self.should_exit = true;
        }
    }
}

#[cfg(target_os = "macos")]
fn spawn_fsd_via(
    launcher: Option<&FsdLauncher>,
    spec: &FsdSpawnSpec,
    shm_raw: i32,
    ctrl_raw: i32,
) -> io::Result<FsdChild> {
    if let Some(launcher) = launcher {
        return launcher.spawn(shm_raw, ctrl_raw);
    }
    FsdChild::spawn(spec, shm_raw, ctrl_raw)
}

#[cfg(not(target_os = "macos"))]
fn spawn_fsd_via(
    _launcher: Option<()>,
    spec: &FsdSpawnSpec,
    shm_raw: i32,
    ctrl_raw: i32,
) -> io::Result<FsdChild> {
    FsdChild::spawn(spec, shm_raw, ctrl_raw)
}

#[cfg(target_os = "macos")]
fn terminate_fsd_via(launcher: Option<&FsdLauncher>, proc: FsdProcess) {
    if let Some(launcher) = launcher {
        let _ = proc;
        launcher.terminate_child();
        return;
    }
    proc.terminate_and_reap();
}

#[cfg(not(target_os = "macos"))]
fn terminate_fsd_via(_launcher: Option<()>, proc: FsdProcess) {
    proc.terminate_and_reap();
}
