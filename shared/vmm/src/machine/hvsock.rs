// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! The four service sockets are bound before confinement. Even a guest
//! connect is an accept of a waiting local peer, never a pathname lookup.

use std::collections::VecDeque;
use std::fs;
use std::io::{self, ErrorKind};
use std::net::Shutdown;
use std::os::fd::AsRawFd;
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
#[cfg(test)]
use std::sync::atomic::AtomicU64;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::arch::x86_64::serial::bind_socket_0600;
use crate::devices::hvsock::{HvSocket, Service, Stream, Work};
use crate::devices::vmbus::{MAX_DYNAMIC_CHANNELS, SocketProvider, VmbusBridge, VmbusDevice, VmbusGuid};
use crate::os::{EventPoller, PollEvent, WakePipe, get_random_bytes, verify_peer_euid};

const SERVICES: [(Service, &str); 4] = [
    (Service::Agent, "hv-agent.sock"),
    (Service::Clipboard, "hv-clipboard.sock"),
    (Service::Session, "hv-session.sock"),
    (Service::Share, "hv-share.sock"),
];
// Fit a burst of waiting local clients in the kernel listen queue and park up
// to the same number of live waiting clients per service while slots are busy.
const BACKLOG: usize = 32;
const MAX_WAITING: usize = BACKLOG;
// Every service keeps at least four dynamic channel slots, and at most four
// unopened or unreleased offers per service may sit in flight at once.
const SERVICE_RESERVE: usize = 4;
const MAX_SERVICE_PENDING: usize = 4;
const _: () = assert!(SERVICES.len() * SERVICE_RESERVE <= MAX_DYNAMIC_CHANNELS);
const OPEN_TIMEOUT: Duration = Duration::from_secs(10);
const STALL_TIMEOUT: Duration = Duration::from_secs(60);
// Reading the last FIN need not cross a pending-send threshold.
const DRAIN_RETRY: Duration = Duration::from_millis(10);
// Back off briefly after a transient OS accept error such as EMFILE.
const ACCEPT_RETRY: Duration = Duration::from_millis(100);
const WAKE: u64 = 0;
const STREAM: u64 = 1;
const LISTENER_BASE: u64 = 2;
const WAITING_BASE: u64 = LISTENER_BASE + SERVICES.len() as u64;

const fn service_index(service: Service) -> usize {
    match service {
        Service::Agent => 0,
        Service::Clipboard => 1,
        Service::Session => 2,
        Service::Share => 3,
    }
}

fn is_transient_accept_error(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        ErrorKind::PermissionDenied
            | ErrorKind::Interrupted
            | ErrorKind::ConnectionAborted
            | ErrorKind::ConnectionReset
    )
}

/// A peer that closed its socket before accept reports POLLHUP even with no
/// requested events, whereas a half-closed reader (SHUT_WR only) does not.
fn peer_hung_up(fd: std::os::fd::RawFd) -> bool {
    let mut pfd = libc::pollfd { fd, events: 0, revents: 0 };
    loop {
        // SAFETY: `pfd` is a valid single-element `pollfd` for our open socket.
        let rc = unsafe { libc::poll(&mut pfd, 1, 0) };
        if rc < 0 && io::Error::last_os_error().kind() == ErrorKind::Interrupted {
            continue;
        }
        return rc > 0 && (pfd.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL)) != 0;
    }
}

pub(super) fn paths(dir: &Path) -> impl Iterator<Item = PathBuf> {
    SERVICES.into_iter().map(|(_, name)| dir.join(name))
}

struct Listener {
    service: Service,
    socket: UnixListener,
    path: PathBuf,
    inode: u64,
}

impl Listener {
    fn bind(service: Service, path: PathBuf) -> io::Result<Self> {
        let (socket, inode) = bind_socket_0600(&path, true, |stage| UnixListener::bind(stage))?;
        let listener = Self { service, socket, path, inode };
        listener.socket.set_nonblocking(true)?;
        // SAFETY: this is our listening socket. Linux queues up to backlog + 1 peers.
        if unsafe { libc::listen(listener.socket.as_raw_fd(), BACKLOG as i32 - 1) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(listener)
    }

    fn accept(&self) -> io::Result<UnixStream> {
        let (stream, _) = self.socket.accept()?;
        verify_peer_euid(stream.as_raw_fd())?;
        stream.set_nonblocking(true)?;
        Ok(stream)
    }

    fn accept_live(&self) -> io::Result<Option<UnixStream>> {
        for _ in 0..BACKLOG {
            match self.accept() {
                Ok(stream) if peer_hung_up(stream.as_raw_fd()) => continue,
                Ok(stream) => return Ok(Some(stream)),
                Err(e) if e.kind() == ErrorKind::WouldBlock => return Ok(None),
                Err(e) if is_transient_accept_error(&e) => continue,
                Err(e) => return Err(e),
            }
        }
        Ok(None)
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        // With strict Landlock the launcher clears stale sockets on the next start.
        if fs::symlink_metadata(&self.path).is_ok_and(|meta| meta.ino() == self.inode) {
            let _ = fs::remove_file(&self.path);
        }
    }
}

pub(crate) struct Hub {
    shared: Arc<Shared>,
    bus: Arc<VmbusBridge>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

#[derive(Default)]
struct Clock {
    paused: Option<Instant>,
    skipped: Duration,
}

struct Shared {
    listeners: Vec<Listener>,
    peers: Mutex<Peers>,
    wake: Arc<WakePipe>,
    clock: Mutex<Clock>,
    stopped: AtomicBool,
    #[cfg(test)]
    turns: AtomicU64,
}

#[derive(Default)]
struct Peers {
    incoming: Vec<Connection>,
    // Include replies draining after RELID_RELEASED and slots still awaiting RELID_RELEASED.
    live: Vec<(Service, Weak<HvSocket>)>,
    // Accepted local clients waiting for a VMBus slot, watched only for EPOLLHUP.
    waiting: [VecDeque<UnixStream>; SERVICES.len()],
}

impl Peers {
    fn can_admit(&mut self, service: Service) -> bool {
        let mut total = [0usize; SERVICES.len()];
        let mut pending = [0usize; SERVICES.len()];
        self.live.retain(|&(svc, ref weak)| {
            let Some(device) = weak.upgrade() else { return false };
            let idx = service_index(svc);
            total[idx] += 1;
            if !device.is_open() {
                pending[idx] += 1;
            }
            true
        });
        let idx = service_index(service);
        // Share is guest-initiated and always gated by waiting host servers, so
        // only host-initiated services need the four-pending offer cap.
        if (service != Service::Share && pending[idx] >= MAX_SERVICE_PENDING)
            || total.iter().sum::<usize>() >= MAX_DYNAMIC_CHANNELS
        {
            return false;
        }
        if total[idx] < SERVICE_RESERVE {
            return true;
        }
        let committed: usize = total.iter().map(|&n| n.max(SERVICE_RESERVE)).sum();
        committed < MAX_DYNAMIC_CHANNELS
    }
}

impl Hub {
    pub fn bind(dir: &Path, bus: Arc<VmbusBridge>) -> Result<Arc<Self>, String> {
        let mut listeners = Vec::new();
        for (service, name) in SERVICES {
            listeners.push(Listener::bind(service, dir.join(name)).map_err(|e| format!("bind {name}: {e}"))?);
        }
        let shared = Arc::new(Shared {
            listeners,
            peers: Mutex::default(),
            wake: Arc::new(WakePipe::new().map_err(|e| format!("hvsock wake: {e}"))?),
            clock: Mutex::default(),
            stopped: AtomicBool::new(false),
            #[cfg(test)]
            turns: AtomicU64::new(0),
        });
        bus.register_socket_provider(shared.clone()).map_err(|e| format!("register hvsock: {e}"))?;
        Ok(Arc::new(Self { shared, bus, worker: Mutex::default() }))
    }

    pub fn start(&self) -> io::Result<()> {
        let mut worker = self.worker.lock().unwrap();
        if worker.is_none() {
            let shared = self.shared.clone();
            let bus = self.bus.clone();
            let poller = EventPoller::new()?;
            let paused = EventPoller::new()?;
            for each in [&poller, &paused] {
                each.register(shared.wake.read_raw(), WAKE, true, false)?;
            }
            *worker = Some(thread::Builder::new().name("hvsock".into()).spawn(move || {
                let mut connections = Vec::new();
                if let Err(e) = shared.run(&bus, &poller, &paused, &mut connections) {
                    eprintln!("guesthouse-vmm: hvsock worker stopped: {e}");
                }
                // A failed poller must leave no guest offers or local peers
                // waiting for a worker that is no longer there.
                shared.stopped.store(true, Ordering::Release);
                connections.append(&mut shared.peers.lock().unwrap().incoming);
                for conn in connections {
                    bus.rescind_dynamic(&(conn.device as Arc<dyn VmbusDevice>));
                }
                for listener in &shared.listeners {
                    // SAFETY: the listener owns this fd through the call.
                    // Refuse new connects before draining the last backlog.
                    unsafe { libc::shutdown(listener.socket.as_raw_fd(), libc::SHUT_RDWR) };
                }
                shared.disconnect();
            })?);
        }
        Ok(())
    }

    pub fn set_paused(&self, paused: bool) {
        // A bounded service turn holds this lock, so no ring or stream I/O
        // is still in progress when stop acknowledges the pause.
        let mut clock = self.shared.clock.lock().unwrap();
        if paused {
            clock.paused.get_or_insert_with(Instant::now);
        } else if let Some(since) = clock.paused.take() {
            clock.skipped += since.elapsed();
        }
        self.shared.wake.wake();
    }

    pub fn shutdown(&self) {
        self.shared.stopped.store(true, Ordering::Release);
        self.shared.wake.force_wake();
        if let Some(thread) = self.worker.lock().unwrap().take() {
            let _ = thread.join();
        }
    }
}

impl Drop for Hub {
    fn drop(&mut self) {
        self.shutdown();
    }
}

impl SocketProvider for Shared {
    fn connect(&self, service: VmbusGuid, endpoint: VmbusGuid) -> Option<Arc<dyn VmbusDevice>> {
        if service != Service::Share.id() {
            return None;
        }
        let mut peers = self.peers.lock().unwrap();
        if self.stopped.load(Ordering::Acquire) || !peers.can_admit(Service::Share) {
            return None;
        }
        let listener = self.listeners.iter().find(|l| l.service == Service::Share)?;
        let share_idx = service_index(Service::Share);
        let mut popped = false;
        let peer = loop {
            if let Some(stream) = peers.waiting[share_idx].pop_front() {
                popped = true;
                if peer_hung_up(stream.as_raw_fd()) {
                    continue;
                }
                break Some((stream, true));
            }
            break listener.accept_live().ok().flatten().map(|stream| (stream, false));
        };
        let Some((stream, watched_waiting)) = peer else {
            if popped {
                self.wake.wake();
            }
            return None;
        };
        let mut connection = Connection::new(stream, Service::Share, endpoint, self.wake.clone());
        connection.watched_waiting = watched_waiting;
        let device = connection.device.clone();
        peers.live.push((Service::Share, Arc::downgrade(&device)));
        peers.incoming.push(connection);
        self.wake.wake();
        Some(device)
    }

    fn disconnect(&self) {
        let mut peers = self.peers.lock().unwrap();
        peers.incoming.clear();
        for queue in &mut peers.waiting {
            queue.clear();
        }
        for device in peers.live.drain(..).filter_map(|(_, weak)| weak.upgrade()) {
            device.on_reset();
        }
        drop(peers);
        // Keep the bound names through warm reset, but discard the old
        // guest's backlog. Never loop indefinitely against a busy client.
        for listener in &self.listeners {
            for _ in 0..BACKLOG {
                if listener.socket.accept().is_err() {
                    break;
                }
            }
        }
        self.wake.wake();
    }

    fn wake(&self) {
        self.wake.wake();
    }
}

fn sync_listener_watch(
    poller: &EventPoller,
    fd: std::os::fd::RawFd,
    token: u64,
    watching: &mut bool,
    want: bool,
) -> io::Result<()> {
    if *watching != want {
        if want {
            poller.register(fd, token, true, false)?;
        } else {
            poller.deregister(fd)?;
        }
        *watching = want;
    }
    Ok(())
}

fn service_connection(
    conn: &mut Connection,
    bus: &VmbusBridge,
    poller: &EventPoller,
    now: Instant,
    timeout: &mut Option<Duration>,
    reported_missing_fin: &mut bool,
) -> bool {
    match conn.service(poller, now) {
        Ok(delay) => {
            *timeout = (*timeout).into_iter().chain(delay).min();
            true
        }
        Err(e) => {
            if e.kind() == ErrorKind::UnexpectedEof && !*reported_missing_fin {
                // A guest controls how often this happens. Bound its log output.
                eprintln!(
                    "guesthouse-vmm: hvsock guest closed without FIN, reply may be incomplete (reported once)"
                );
                *reported_missing_fin = true;
            }
            bus.rescind_dynamic(&(conn.device.clone() as Arc<dyn VmbusDevice>));
            false
        }
    }
}

#[derive(Default)]
struct ListenerState {
    watching: bool,
    retry_at: Option<Instant>,
    reported_error: bool,
    ready: bool,
    waiting_hup: bool,
    has_waiting: bool,
}

impl ListenerState {
    fn back_off(&mut self, service: Service, err: &io::Error, now: Instant, timeout: &mut Option<Duration>) {
        if !self.reported_error {
            eprintln!("guesthouse-vmm: hvsock accept on {service:?} failed (retrying): {err}");
            self.reported_error = true;
        }
        self.retry_at = Some(now + ACCEPT_RETRY);
        *timeout = (*timeout).into_iter().chain(Some(ACCEPT_RETRY)).min();
    }
}

fn reap_waiting(poller: &EventPoller, queue: &mut VecDeque<UnixStream>) {
    queue.retain(|stream| {
        if peer_hung_up(stream.as_raw_fd()) {
            let _ = poller.deregister(stream.as_raw_fd());
            false
        } else {
            true
        }
    });
}

impl Shared {
    fn sync_listeners(
        &self,
        bus: &VmbusBridge,
        poller: &EventPoller,
        connections: &mut Vec<Connection>,
        states: &mut [ListenerState; SERVICES.len()],
        now: Instant,
        timeout: &mut Option<Duration>,
    ) -> io::Result<()> {
        for (idx, listener) in self.listeners.iter().enumerate() {
            let is_share = listener.service == Service::Share;
            let state = &mut states[idx];
            if state.watching && !state.ready && !state.waiting_hup && (is_share || !state.has_waiting) {
                continue;
            }
            if state.waiting_hup {
                reap_waiting(poller, &mut self.peers.lock().unwrap().waiting[idx]);
            }
            // Promote already-waiting live clients in FIFO order whenever a VMBus slot is free.
            if !is_share {
                if let Some(contact) = bus.socket_contact() {
                    while state.has_waiting && bus.can_offer_dynamic(contact) {
                        let next = {
                            let mut peers = self.peers.lock().unwrap();
                            if !peers.can_admit(listener.service) {
                                None
                            } else {
                                loop {
                                    let Some(stream) = peers.waiting[idx].pop_front() else { break None };
                                    let _ = poller.deregister(stream.as_raw_fd());
                                    if peer_hung_up(stream.as_raw_fd()) {
                                        continue;
                                    }
                                    let mut endpoint = VmbusGuid::default();
                                    get_random_bytes(&mut endpoint.0)?;
                                    let conn = Connection::new(
                                        stream,
                                        listener.service,
                                        endpoint,
                                        self.wake.clone(),
                                    );
                                    peers.live.push((listener.service, Arc::downgrade(&conn.device)));
                                    break Some(conn);
                                }
                            }
                        };
                        let Some(conn) = next else { break };
                        if bus.offer_dynamic(contact, conn.device.clone()).is_ok() {
                            connections.push(conn);
                        }
                    }
                } else if state.has_waiting {
                    let mut peers = self.peers.lock().unwrap();
                    for stream in peers.waiting[idx].drain(..) {
                        let _ = poller.deregister(stream.as_raw_fd());
                    }
                }
            }

            if let Some(retry_at) = state.retry_at {
                if retry_at > now {
                    *timeout = (*timeout).into_iter().chain(Some(retry_at - now)).min();
                    sync_listener_watch(
                        poller,
                        listener.socket.as_raw_fd(),
                        LISTENER_BASE + idx as u64,
                        &mut state.watching,
                        false,
                    )?;
                    continue;
                }
                state.retry_at = None;
            }

            if state.ready || !state.watching {
                for _ in 0..BACKLOG {
                    let contact = if is_share { None } else { bus.socket_contact() };
                    if is_share || contact.is_some() {
                        let bus_room = contact.is_some_and(|c| bus.can_offer_dynamic(c));
                        let mut peers = self.peers.lock().unwrap();
                        let can_offer = !is_share
                            && bus_room
                            && peers.waiting[idx].is_empty()
                            && peers.can_admit(listener.service);
                        if !can_offer && peers.waiting[idx].len() >= MAX_WAITING {
                            break;
                        }
                        let stream = match listener.accept() {
                            Ok(stream) => {
                                state.reported_error = false;
                                if peer_hung_up(stream.as_raw_fd()) {
                                    continue;
                                }
                                stream
                            }
                            Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                            Err(e) if is_transient_accept_error(&e) => continue,
                            Err(e) => {
                                state.back_off(listener.service, &e, now, timeout);
                                break;
                            }
                        };
                        if can_offer {
                            let mut endpoint = VmbusGuid::default();
                            get_random_bytes(&mut endpoint.0)?;
                            let conn = Connection::new(stream, listener.service, endpoint, self.wake.clone());
                            peers.live.push((listener.service, Arc::downgrade(&conn.device)));
                            drop(peers);
                            if bus.offer_dynamic(contact.unwrap(), conn.device.clone()).is_ok() {
                                connections.push(conn);
                            }
                        } else {
                            // Watch only for EPOLLHUP/EPOLLERR (events = 0 on Linux epoll) so a
                            // live waiting peer never wakes the worker even after writing data.
                            poller.register(stream.as_raw_fd(), WAITING_BASE + idx as u64, false, false)?;
                            peers.waiting[idx].push_back(stream);
                        }
                    } else {
                        match listener.accept() {
                            Ok(_) => state.reported_error = false,
                            Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                            Err(e) if is_transient_accept_error(&e) => continue,
                            Err(e) => {
                                state.back_off(listener.service, &e, now, timeout);
                                break;
                            }
                        }
                    }
                }
            }
            let waiting_len = self.peers.lock().unwrap().waiting[idx].len();
            let want = state.retry_at.is_none()
                && (waiting_len < MAX_WAITING || (!is_share && bus.socket_contact().is_none()));
            sync_listener_watch(
                poller,
                listener.socket.as_raw_fd(),
                LISTENER_BASE + idx as u64,
                &mut state.watching,
                want,
            )?;
        }
        Ok(())
    }

    fn run(
        &self,
        bus: &VmbusBridge,
        poller: &EventPoller,
        paused: &EventPoller,
        connections: &mut Vec<Connection>,
    ) -> io::Result<()> {
        let mut events = [PollEvent::default(); 32];
        let mut listeners = std::array::from_fn(|_| ListenerState::default());
        let mut reported_missing_fin = false;
        loop {
            #[cfg(test)]
            self.turns.fetch_add(1, Ordering::Relaxed);
            self.wake.drain();
            if self.stopped.load(Ordering::Acquire) {
                return Ok(());
            }
            let clock = self.clock.lock().unwrap();
            let mut timeout = None;
            let wait = if clock.paused.is_some() {
                connections.retain(|c| !c.device.is_closed());
                paused
            } else {
                let incoming = {
                    let mut peers = self.peers.lock().unwrap();
                    for (state, queue) in listeners.iter_mut().zip(&peers.waiting) {
                        state.has_waiting = !queue.is_empty();
                    }
                    std::mem::take(&mut peers.incoming)
                };
                for mut conn in incoming {
                    if conn.watched_waiting {
                        let _ = poller.deregister(conn.stream.as_raw_fd());
                        conn.watched_waiting = false;
                    }
                    connections.push(conn);
                }
                connections.retain(|c| !c.device.is_closed());
                let now = Instant::now() - clock.skipped;
                connections.retain_mut(|conn| {
                    service_connection(conn, bus, poller, now, &mut timeout, &mut reported_missing_fin)
                });
                let existing = connections.len();
                self.sync_listeners(bus, poller, connections, &mut listeners, now, &mut timeout)?;
                let mut i = existing;
                while i < connections.len() {
                    if service_connection(
                        &mut connections[i],
                        bus,
                        poller,
                        now,
                        &mut timeout,
                        &mut reported_missing_fin,
                    ) {
                        i += 1;
                    } else {
                        connections.swap_remove(i);
                    }
                }
                poller
            };
            drop(clock);
            let count = match wait.wait(&mut events, timeout) {
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                result => result?,
            };
            for state in &mut listeners {
                state.ready = false;
                state.waiting_hup = false;
            }
            for event in &events[..count] {
                if let Some(idx) = event.token.checked_sub(WAITING_BASE)
                    && (idx as usize) < SERVICES.len()
                {
                    listeners[idx as usize].waiting_hup = true;
                } else if let Some(idx) = event.token.checked_sub(LISTENER_BASE)
                    && (idx as usize) < SERVICES.len()
                {
                    listeners[idx as usize].ready = true;
                }
            }
        }
    }
}

impl Stream for UnixStream {
    fn shutdown_write(&self) -> io::Result<()> {
        self.shutdown(Shutdown::Write)
    }
}

struct Connection {
    device: Arc<HvSocket>,
    stream: UnixStream,
    interest: (bool, bool),
    deadline: Option<Instant>,
    watched_waiting: bool,
}

impl Connection {
    fn new(stream: UnixStream, service: Service, endpoint: VmbusGuid, wake: Arc<WakePipe>) -> Self {
        let device = Arc::new(HvSocket::new(service, endpoint, move || wake.wake()));
        Self { device, stream, interest: (false, false), deadline: None, watched_waiting: false }
    }

    fn watch(&mut self, poller: &EventPoller, read: bool, write: bool) -> io::Result<()> {
        let fd = self.stream.as_raw_fd();
        if self.interest != (read, write) {
            if !read && !write {
                poller.deregister(fd)?;
            } else if self.interest == (false, false) {
                poller.register(fd, STREAM, read, write)?;
            } else {
                poller.modify(fd, STREAM, read, write)?;
            }
            self.interest = (read, write);
        }
        Ok(())
    }

    fn service(&mut self, poller: &EventPoller, now: Instant) -> io::Result<Option<Duration>> {
        let mut retry = None;
        match self.device.service(&mut self.stream).map_err(io::Error::other)? {
            Work::Closed => return Err(ErrorKind::NotConnected.into()),
            Work::Truncated => return Err(ErrorKind::UnexpectedEof.into()),
            Work::Opening => {
                self.deadline.get_or_insert(now + OPEN_TIMEOUT);
            }
            Work::Again => {
                self.deadline = None;
                return Ok(Some(Duration::ZERO));
            }
            Work::Wait { read, write, draining, progress, half_closed } => {
                self.watch(poller, read, write)?;
                if progress || !(draining || write || half_closed) {
                    self.deadline = None;
                }
                if draining || write || half_closed {
                    self.deadline.get_or_insert(now + STALL_TIMEOUT);
                }
                if draining {
                    retry = Some(DRAIN_RETRY);
                }
            }
        }
        if let Some(deadline) = self.deadline {
            if deadline <= now {
                return Err(ErrorKind::TimedOut.into());
            }
            return Ok(Some(retry.map_or(deadline - now, |d| d.min(deadline - now))));
        }
        Ok(retry)
    }
}

#[cfg(test)]
mod tests;
