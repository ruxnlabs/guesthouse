use crate::client::{handle_client, refuse};
use crate::from_guest::{GuestFrames, GuestHellos, GuestRuns, drop_old_words};
use crate::mailbox::ClientSink;
use crate::patient::Patient;
use crate::scheduler::{RoundRobinQueue, StreamKey};
use guesthouse_agent_proto::{
    CLIENT_STREAM_ID, DEFAULT_INITIAL_WINDOW, DEFAULT_MAX_STREAMS, ExecError, ExecResult, FEATURE_CP_DIR,
    FEATURE_EXEC_DESKTOP, FEATURE_EXEC_STDIN, FEATURE_EXEC_UNPRIVILEGED, FailureReason, Frame, FrameType,
    Hello, MAX_PAYLOAD, OpenRequest, PROTOCOL_VERSION, STREAM_CONTROL, WireError, read_frame, write_frame,
};
use guesthouse_guest_exec::v2::NO_SESSION;
use std::cell::Cell;
use std::collections::HashMap;
use std::fs;
use std::hash::{BuildHasher, Hasher, RandomState};
use std::io::{self, Cursor, ErrorKind, Read, Write};
use std::net::Shutdown;
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const ACCEPT_POLL_INTERVAL: Duration = Duration::from_millis(25);
/// How long it takes to find out that a client is gone, or wants the end, whose frames have to wait.
pub(crate) const LOOK_FOR_CLIENT: Duration = Duration::from_millis(100);
/// A guest's agent ends all that is left of the last session before it answers, for which it takes up to ten
/// seconds.
const HELLO_WAIT: Duration = Duration::from_secs(15);
/// How long an answer without a session's number waits for one with it. By then an agent of today that is there has
/// answered, or has asked for another HELLO as the one before it got this one.
const NUMBERED_WITHIN: Duration = Duration::from_secs(1);
/// How often HELLO is said to a guest that asks for one again. Its agent asks twice at once, and in [`HELLO_WAIT`]
/// that can be some sixty times.
const MOST_HELLOS: u32 = 100;
/// A guest that runs has a frame whole before it begins with it, and the host takes that as fast as it comes. So
/// this is only for a guest with a lot to do.
const FRAME_WAIT: Duration = Duration::from_secs(5);
/// A client sends its OPEN right after it connected.
const OPEN_WAIT: Duration = Duration::from_secs(10);
/// Beside those with a stream there are the ones before their OPEN, and those that still read what is left of
/// a stream that is over. Each takes two threads and two files at most.
const MOST_CLIENTS: usize = 4 * DEFAULT_MAX_STREAMS as usize;
/// How long the last of what a guest said may take to be read, which is here already: by the broker, and once the
/// session is over by the clients, however little each of them reads.
const LAST_WORDS: Duration = Duration::from_secs(1);
/// How long a client that sent CANCEL waits for the guest's RESULT. Matches the default `tombstone_ttl` so
/// every reply the guest can still send under `HEARD_AFTER_CANCEL` (4 s) reaches the client, while a client's
/// shorter wait expires first on a silent guest.
const CANCEL_WAIT: Duration = Duration::from_secs(5);
/// How much of a silence of the guest's counts as time that it had for a cancelled stream, as a part of all that
/// it has. That much may be too much each time that the VM is paused, and its agent stops a second earlier.
const SILENCE_THAT_COUNTS: u32 = 20;
const OWNER_ONLY_SOCKET_MODE: u32 = 0o600;
#[cfg(target_os = "macos")]
const MACOS_UNIX_SOCKET_BUF: libc::c_int = 256 * 1024;

#[cfg(target_os = "macos")]
fn set_nosigpipe(stream: &UnixStream) {
    use std::os::fd::AsRawFd;
    let on: libc::c_int = 1;
    // SAFETY: `stream` owns a valid Unix socket descriptor and `on` is a valid `c_int`.
    unsafe {
        let _ = libc::setsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_NOSIGPIPE,
            (&raw const on).cast(),
            size_of::<libc::c_int>() as libc::socklen_t,
        );
    }
}

/// Raises Darwin's 8 KiB default Unix-socket buffer so full 64 KiB v2 frames fit in flight and
/// one-frame read-ahead can unblock `CANCEL` when a guest stops granting credit.
#[cfg(target_os = "macos")]
fn tune_socket_buffers(stream: &UnixStream) {
    use std::os::fd::AsRawFd;
    let size = MACOS_UNIX_SOCKET_BUF;
    // SAFETY: `stream` owns a valid Unix socket descriptor and `size` is a valid `c_int`.
    unsafe {
        let _ = libc::setsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_RCVBUF,
            (&raw const size).cast(),
            size_of::<libc::c_int>() as libc::socklen_t,
        );
        let _ = libc::setsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_SNDBUF,
            (&raw const size).cast(),
            size_of::<libc::c_int>() as libc::socklen_t,
        );
    }
}

#[cfg(target_os = "macos")]
fn peer_is_same_euid(stream: &UnixStream) -> bool {
    use std::os::fd::AsRawFd;
    let mut uid: libc::uid_t = 0;
    let mut gid: libc::gid_t = 0;
    // SAFETY: `stream` owns a valid Unix socket descriptor and `uid`/`gid` are valid out-params.
    if unsafe { libc::getpeereid(stream.as_raw_fd(), &raw mut uid, &raw mut gid) } != 0 {
        return false;
    }
    // SAFETY: `geteuid` takes no pointers and cannot fail.
    uid == unsafe { libc::geteuid() }
}

#[cfg(not(target_os = "macos"))]
fn set_nosigpipe(_stream: &UnixStream) {}

#[cfg(not(target_os = "macos"))]
fn tune_socket_buffers(_stream: &UnixStream) {}

#[cfg(not(target_os = "macos"))]
fn peer_is_same_euid(_stream: &UnixStream) -> bool {
    true
}

/// What the broker knows of. A session has those of them that its guest names too.
const FEATURES: &[&str] = &[
    "exec",
    "cp_in",
    "cp_out",
    FEATURE_EXEC_UNPRIVILEGED,
    FEATURE_EXEC_DESKTOP,
    FEATURE_EXEC_STDIN,
    FEATURE_CP_DIR,
];
/// Those that a guest has to promise, as one that doesn't know them leaves their field of an OPEN unread.
const PROMISES: &[&str] =
    &[FEATURE_EXEC_UNPRIVILEGED, FEATURE_EXEC_DESKTOP, FEATURE_EXEC_STDIN, FEATURE_CP_DIR];

#[derive(Debug, Clone)]
pub struct BrokerConfig {
    pub socket_path: PathBuf,
    pub max_streams: u32,
    pub initial_window: u32,
    /// How long there may be frames of a stream after its CANCEL went out, in the [`GuestTime`].
    pub tombstone_ttl: Duration,
    /// How long a client that sent CANCEL waits for the guest's RESULT, and has to read it, before the broker
    /// closes its side.
    pub cancel_wait: Duration,
    /// How long the guest has for the answer to the HELLO.
    pub hello_wait: Duration,
    /// How long the guest has for all of a frame that it began, as far as it runs meanwhile. Whoever gave up
    /// in the middle of one won't go on with it, and all that comes would count as the rest of it.
    pub frame_wait: Duration,
    pub guest_runs: GuestRuns,
    /// How long a client has for its OPEN, all of it.
    pub open_wait: Duration,
    /// The most connections to clients at once, whatever they are at.
    pub most_clients: usize,
}

impl BrokerConfig {
    pub fn new(socket_path: impl Into<PathBuf>) -> Self {
        Self {
            socket_path: socket_path.into(),
            max_streams: DEFAULT_MAX_STREAMS,
            initial_window: DEFAULT_INITIAL_WINDOW,
            tombstone_ttl: Duration::from_secs(5),
            cancel_wait: CANCEL_WAIT,
            hello_wait: HELLO_WAIT,
            frame_wait: FRAME_WAIT,
            guest_runs: GuestRuns::default(),
            open_wait: OPEN_WAIT,
            most_clients: MOST_CLIENTS,
        }
    }
}

struct Upstream {
    queue: RoundRobinQueue,
    closed: bool,
}

/// The time that the guest had, as far as what it says shows that. A silence can be a pause of the VM of any
/// length, or this PC's sleep, so next to nothing of it counts. With a guest that says little this goes far too
/// slowly, which only has the broker know of some numbers for longer.
#[derive(Default)]
struct GuestTime {
    passed: Duration,
    heard: Option<Instant>,
}

impl GuestTime {
    /// The guest said something now.
    fn hear(&mut self, now: Instant, most: Duration) {
        let since =
            self.heard.replace(now).map_or(Duration::ZERO, |heard| now.saturating_duration_since(heard));
        self.passed += since.min(most);
    }
}

/// A stream that was cancelled and is waiting out its tombstone.
struct Tombstone {
    /// Since when the guest can know that, in its own time. `None` is that the CANCEL is still here, as with
    /// a guest that doesn't read.
    told_at: Option<Duration>,
    /// The client still waiting for the guest's RESULT, if it sent CANCEL and has not left or timed out.
    waiting: Option<Arc<ClientSink>>,
}

impl Tombstone {
    fn unwatched() -> Self {
        Self { told_at: None, waiting: None }
    }
}

/// Whoever needs both locks takes this one before the one of [`Upstream`].
struct BrokerState {
    next_key: StreamKey,
    active: HashMap<StreamKey, Arc<ClientSink>>,
    /// By the numbers that the guest knows them by.
    tombstones: HashMap<u32, Tombstone>,
    guest_time: GuestTime,
    max_streams: u32,
    tombstone_ttl: Duration,
    failed: bool,
}

impl BrokerState {
    /// The guest said something, and forgets the streams that it had enough time for.
    fn hear(&mut self, now: Instant) {
        let ttl = self.tombstone_ttl;
        self.guest_time.hear(now, ttl / SILENCE_THAT_COUNTS);
        let now = self.guest_time.passed;
        self.tombstones.retain(|_, tombstone| {
            let keep = tombstone.told_at.is_none_or(|at| now.saturating_sub(at) < ttl);
            if !keep && let Some(sink) = tombstone.waiting.take() {
                sink.close();
            }
            keep
        });
    }
}

pub(crate) struct Shared {
    #[cfg(target_os = "macos")]
    listener: Mutex<Option<UnixListener>>,
    #[cfg(not(target_os = "macos"))]
    listener: UnixListener,
    state: Mutex<BrokerState>,
    upstream: Mutex<Upstream>,
    upstream_wake: Condvar,
    /// A stream has more room than before, or none any more.
    room: Condvar,
    /// Since when the session is over.
    over: OnceLock<Instant>,
    alive: AtomicBool,
    clients: AtomicUsize,
    pub(crate) most_clients: usize,
    pub(crate) open_wait: Duration,
    pub(crate) cancel_wait: Duration,
    /// What the guest of this session and the broker agreed on. Another session has a broker of its own.
    pub(crate) agreed: Hello,
    /// Called once it is clear who a guest's frame is for, and before it goes there.
    #[cfg(test)]
    after_route: OnceLock<Box<dyn Fn() + Send + Sync>>,
}

/// A client's place among the most there may be, for as long as anything here is still busy with it.
pub(crate) struct Place(Arc<Shared>);

impl Place {
    /// `None` if all are taken. Only the thread that accepts clients gives them out.
    pub(crate) fn take(shared: &Arc<Shared>) -> Option<Self> {
        if shared.clients.load(Ordering::SeqCst) >= shared.most_clients {
            return None;
        }
        shared.clients.fetch_add(1, Ordering::SeqCst);
        Some(Self(Arc::clone(shared)))
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        self.0.clients.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Shared {
    pub(crate) fn is_stopping(&self) -> bool {
        self.over.get().is_some()
    }

    /// Whether a client may still take its time to read what is left for it.
    pub(crate) fn may_read_on(&self) -> bool {
        self.over.get().is_none_or(|over| over.elapsed() < LAST_WORDS)
    }

    /// Passes a client's frame on to the guest once there is room for it, which only the frames that are ahead
    /// of it make. Says whether that came to be: it doesn't if the stream is over or `is_over` says so of
    /// the client's side, which is asked now and then.
    pub(crate) fn enqueue_upstream(
        &self,
        key: StreamKey,
        frame: Frame,
        mut is_over: impl FnMut() -> bool,
    ) -> bool {
        let mut look_at = Instant::now() + LOOK_FOR_CLIENT;
        let mut up = self.upstream.lock().unwrap_or_else(|e| e.into_inner());
        while !up.closed {
            match up.queue.has_room(key) {
                None => return false,
                Some(true) => {
                    up.queue.push(key, frame);
                    self.upstream_wake.notify_one();
                    return true;
                }
                Some(false) => {
                    let left = look_at.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        // The others don't wait for that.
                        drop(up);
                        if is_over() {
                            return false;
                        }
                        look_at = Instant::now() + LOOK_FOR_CLIENT;
                        up = self.upstream.lock().unwrap_or_else(|e| e.into_inner());
                        continue;
                    }
                    // The other streams' frames end this wait as well, however long this one stands still.
                    up = self.room.wait_timeout(up, left).unwrap_or_else(|e| e.into_inner()).0;
                }
            }
        }
        false
    }

    /// Whether this session's guest promised what the OPEN needs of it, or what the client is to hear. A guest
    /// that doesn't know `unprivileged` would run the command with whatever rights there are, one that doesn't
    /// know `desktop` without the desktop, one that doesn't know `stdin` would silently drop standard input,
    /// and one that doesn't know `cp_dir` would treat a folder stream as a single file.
    fn check_promises(&self, open: &Frame) -> Result<(), ExecResult> {
        let promises = |name| self.agreed.features.iter().any(|feature| feature == name);
        match open.decode_json::<OpenRequest>() {
            Ok(OpenRequest::Exec { unprivileged, desktop, stdin, .. }) => {
                if unprivileged && !promises(FEATURE_EXEC_UNPRIVILEGED) {
                    return Err(ExecResult::permission_denied());
                }
                if desktop && !promises(FEATURE_EXEC_DESKTOP) {
                    return Err(ExecResult::knows_no_desktop());
                }
                if stdin && !promises(FEATURE_EXEC_STDIN) {
                    return Err(ExecResult::knows_no_stdin());
                }
            }
            Ok(OpenRequest::CpIn { recursive: true, .. } | OpenRequest::CpOut { recursive: true, .. }) => {
                if !promises(FEATURE_CP_DIR) {
                    return Err(ExecResult::knows_no_cp_dir());
                }
            }
            Ok(OpenRequest::CpIn { .. } | OpenRequest::CpOut { .. }) => {}
            Err(_) => {
                // Reject malformed `exec`, `cp_in`, or `cp_out` OPENs right here so a bad field
                // (such as non-boolean `stdin` or `recursive`) can never skip promise checks and
                // reach an older guest that ignores it.
                let is_checked_op = serde_json::from_slice::<serde_json::Value>(&open.payload)
                    .ok()
                    .and_then(|val| {
                        val.get("op")?.as_str().map(|op| matches!(op, "exec" | "cp_in" | "cp_out"))
                    })
                    .unwrap_or(false);
                if is_checked_op {
                    return Err(ExecResult::failed(ExecError::StartFailed, 0));
                }
            }
        }
        Ok(())
    }

    /// Gives a client its stream and passes its OPEN on. Otherwise nothing was started, and this is what the client
    /// is to hear.
    pub(crate) fn open_stream(&self, open: Frame) -> Result<(StreamKey, Arc<ClientSink>), ExecResult> {
        self.check_promises(&open)?;
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.failed {
            return Err(ExecResult::failed(ExecError::AgentUnreachable, 0));
        }
        if st.active.len() >= st.max_streams as usize {
            return Err(ExecResult::busy());
        }
        let key = st.next_key;
        st.next_key += 1;
        let sink = ClientSink::new();
        st.active.insert(key, Arc::clone(&sink));
        let mut up = self.upstream.lock().unwrap_or_else(|e| e.into_inner());
        up.queue.open_stream(key);
        up.queue.push(key, open);
        self.upstream_wake.notify_one();
        Ok((key, sink))
    }

    fn add_upstream_credit(&self, key: StreamKey, bytes: u32) {
        let mut guard = self.upstream.lock().unwrap_or_else(|e| e.into_inner());
        if !guard.closed {
            guard.queue.add_credit(key, bytes);
            self.upstream_wake.notify_one();
        }
    }

    /// Whether the guest had credit for a frame, or `None` if the stream is over.
    fn receive(&self, key: StreamKey, frame: &Frame) -> Option<bool> {
        let mut up = self.upstream.lock().unwrap_or_else(|e| e.into_inner());
        up.queue.receive(key, frame.consumes_window().unwrap_or(0))
    }

    /// Tells the guest that a client has read so much of its stream.
    pub(crate) fn grant(&self, key: StreamKey, bytes: u32) {
        let mut guard = self.upstream.lock().unwrap_or_else(|e| e.into_inner());
        guard.queue.grant(key, bytes);
        self.upstream_wake.notify_one();
    }

    /// Ends a stream whose client is gone. The guest only hears of it if it knows the stream.
    pub(crate) fn cancel_stream(&self, key: StreamKey) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(sink) = st.active.remove(&key) else { return };
        let mut up = self.upstream.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(number) = up.queue.cancel_stream(key) {
            st.tombstones.insert(number, Tombstone::unwatched());
            self.upstream_wake.notify_one();
        }
        drop((up, st));
        self.room.notify_all();
        sink.close();
    }

    /// Ends a stream whose client sent CANCEL. Drops unsent DATA and queues CANCEL ahead of it just like
    /// [`cancel_stream`](Self::cancel_stream), but keeps the client's sink attached to the tombstone so the
    /// guest's RESULT can still be forwarded. Gives the number of the stream whose RESULT is waited for: none if
    /// the stream was already over or its OPEN never went out.
    pub(crate) fn cancel_stream_waiting(&self, key: StreamKey) -> Option<u32> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let sink = st.active.remove(&key)?;
        let mut up = self.upstream.lock().unwrap_or_else(|e| e.into_inner());
        let number = up.queue.cancel_stream(key);
        if let Some(number) = number {
            st.tombstones.insert(number, Tombstone { told_at: None, waiting: Some(sink) });
            self.upstream_wake.notify_one();
            drop((up, st));
            self.room.notify_all();
            return Some(number);
        }
        drop((up, st));
        self.room.notify_all();
        // The OPEN never left the broker, so nothing was started in the guest.
        let not_started = ExecResult {
            reason: Some(FailureReason::Cancelled),
            message: Some("Nothing was started.".into()),
            ..ExecResult::failed(ExecError::StartFailed, 0)
        };
        if let Ok(frame) = Frame::json(FrameType::Result, CLIENT_STREAM_ID, &not_started) {
            sink.push(&frame);
        }
        sink.close();
        None
    }

    /// Stops waiting for the guest's RESULT on a cancelled stream while keeping its tombstone for late
    /// frames. Returns `true` if this call closed the sink.
    pub(crate) fn stop_waiting(&self, number: u32) -> bool {
        let waiting = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.tombstones.get_mut(&number).and_then(|tombstone| tombstone.waiting.take())
        };
        if let Some(sink) = waiting {
            sink.close();
            true
        } else {
            false
        }
    }

    /// Nothing gets to the guest any more, but what it said before it left may still be to be read, even the
    /// RESULT of all that runs. Whoever reads that comes to its end and then ends the rest.
    fn hear_guest_out(&self) {
        let up = self.upstream.lock().unwrap_or_else(|e| e.into_inner());
        let waited = self.upstream_wake.wait_timeout_while(up, LAST_WORDS, |up| !up.closed);
        let is_over = waited.unwrap_or_else(|e| e.into_inner()).0.closed;
        if !is_over {
            self.fail_all();
        }
    }

    /// The connection to the guest is over, and what waits for it is thrown away. Every client hears whether
    /// something of its request may have been started, which holds as no frame is taken out after this.
    fn fail_all(&self) {
        self.alive.store(false, Ordering::SeqCst);
        // Before anybody hears of the end: whoever asks again right then is turned away at the door, and not left
        // to wonder what became of its command.
        #[cfg(target_os = "macos")]
        if let Some(listener) = self.listener.lock().unwrap_or_else(|e| e.into_inner()).take() {
            // Drain connections already queued before closing so macOS returns ECONNREFUSED on new connects.
            while let Ok((mut stream, _)) = listener.accept() {
                refuse(&mut stream, &ExecResult::failed(ExecError::AgentUnreachable, 0));
            }
            drop(listener);
        }
        #[cfg(not(target_os = "macos"))]
        let _ = rustix::net::shutdown(&self.listener, rustix::net::Shutdown::Both);
        self.over.get_or_init(Instant::now);
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.failed = true;
        // Close any cancelled waiter without pushing `connection_lost` so the client keeps its `cancelled`
        // outcome (exit 130) and reports that the connection was lost before confirmation.
        for (_, tombstone) in st.tombstones.drain() {
            if let Some(sink) = tombstone.waiting {
                sink.close();
            }
        }
        let mut up = self.upstream.lock().unwrap_or_else(|e| e.into_inner());
        up.closed = true;
        for (key, sink) in st.active.drain() {
            // Whether the guest did something with an OPEN that went out is for nobody to know now.
            let result = if up.queue.is_known(key) {
                ExecResult::connection_lost()
            } else {
                ExecResult::failed(ExecError::AgentUnreachable, 0)
            };
            if let Ok(frame) = Frame::json(FrameType::Result, CLIENT_STREAM_ID, &result) {
                sink.push(&frame);
            }
            sink.close();
        }
        up.queue.clear();
        self.upstream_wake.notify_all();
        self.room.notify_all();
    }
}

/// Waits for the guest's next frame. An error is the end of the session.
type NextFrame = Box<dyn FnMut() -> Result<Frame, WireError> + Send>;

pub struct Broker;

pub struct BrokerHandle {
    socket_path: PathBuf,
    /// Which file the socket is, as another broker may have put its own in that place since.
    socket_file: (u64, u64),
    shared: Arc<Shared>,
    guest_shutdown: Option<Box<dyn FnOnce() + Send>>,
    threads: Vec<JoinHandle<()>>,
}

impl BrokerHandle {
    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    pub fn is_alive(&self) -> bool {
        self.shared.alive.load(Ordering::SeqCst)
    }

    /// Ends the session. A client that still has something to read has [`LAST_WORDS`] for that, which nobody waits
    /// for here.
    pub fn shutdown(mut self) {
        self.stop_inner();
    }

    fn stop_inner(&mut self) {
        self.shared.fail_all();
        if let Some(close) = self.guest_shutdown.take() {
            close();
        }
        for handle in self.threads.drain(..) {
            let _ = handle.join();
        }
        if file_at(&self.socket_path).is_ok_and(|file| file == self.socket_file) {
            let _ = fs::remove_file(&self.socket_path);
        }
    }
}

impl Drop for BrokerHandle {
    fn drop(&mut self) {
        if !self.threads.is_empty() {
            self.stop_inner();
        }
    }
}

impl Broker {
    pub fn start_unix(config: BrokerConfig, guest_conn: UnixStream) -> io::Result<BrokerHandle> {
        Self::start_unix_unless(config, guest_conn, &AtomicBool::new(false))
    }

    /// Starts with a guest that answers the HELLO in time. Otherwise the guest may never have got it: it may
    /// have no agent, or one that closed the port with the HELLO in it. Only a new connection and another
    /// HELLO go on from there. An error too once `stop` is set.
    pub fn start_unix_unless(
        config: BrokerConfig,
        guest_conn: UnixStream,
        stop: &AtomicBool,
    ) -> io::Result<BrokerHandle> {
        set_nosigpipe(&guest_conn);
        tune_socket_buffers(&guest_conn);
        let (from_guest, mut writer) = (guest_conn.try_clone()?, guest_conn.try_clone()?);
        let until = Cell::new(Instant::now() + config.hello_wait);
        let is_wanted = || Instant::now() < until.get() && !stop.load(Ordering::SeqCst);
        drop_old_words(&guest_conn, is_wanted)?;
        let guest = Patient::new(&guest_conn, is_wanted)?;
        let (agreed, begun) = handshake(&config, guest, &mut writer, Some(&until))?;
        if stop.load(Ordering::SeqCst) {
            return Err(ErrorKind::TimedOut.into());
        }
        let mut frames = GuestFrames::new(begun, from_guest, config.frame_wait, config.guest_runs.clone());
        let close = move || {
            let _ = guest_conn.shutdown(Shutdown::Both);
        };
        Self::serve(config, agreed, Box::new(move || frames.next()), Box::new(writer), Some(Box::new(close)))
    }

    /// The same for a guest behind anything else, which has as long as it likes for each frame.
    pub fn start(
        config: BrokerConfig,
        mut guest_reader: Box<dyn Read + Send>,
        mut guest_writer: Box<dyn Write + Send>,
    ) -> io::Result<BrokerHandle> {
        let (agreed, begun) = handshake(&config, &mut guest_reader, &mut guest_writer, None)?;
        let mut guest_reader = Cursor::new(begun).chain(guest_reader);
        Self::serve(config, agreed, Box::new(move || read_frame(&mut guest_reader)), guest_writer, None)
    }

    fn serve(
        config: BrokerConfig,
        agreed: Hello,
        next_frame: NextFrame,
        guest_writer: Box<dyn Write + Send>,
        guest_shutdown: Option<Box<dyn FnOnce() + Send>>,
    ) -> io::Result<BrokerHandle> {
        match fs::symlink_metadata(&config.socket_path) {
            Ok(meta) => {
                if !meta.file_type().is_socket() {
                    return Err(io::Error::new(
                        ErrorKind::AlreadyExists,
                        format!("refusing to replace non-socket path {}", config.socket_path.display()),
                    ));
                }
                match fs::remove_file(&config.socket_path) {
                    Err(err) if err.kind() != ErrorKind::NotFound => return Err(err),
                    _ => {}
                }
            }
            Err(err) if err.kind() == ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }
        if let Some(parent) = config.socket_path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }
        let listener = UnixListener::bind(&config.socket_path)?;
        fs::set_permissions(&config.socket_path, fs::Permissions::from_mode(OWNER_ONLY_SOCKET_MODE))?;
        listener.set_nonblocking(true)?;
        let socket_file = file_at(&config.socket_path)?;

        let shared = Arc::new(Shared {
            #[cfg(target_os = "macos")]
            listener: Mutex::new(Some(listener)),
            #[cfg(not(target_os = "macos"))]
            listener,
            state: Mutex::new(BrokerState {
                next_key: 1,
                active: HashMap::new(),
                tombstones: HashMap::new(),
                guest_time: GuestTime::default(),
                max_streams: agreed.max_streams,
                tombstone_ttl: config.tombstone_ttl,
                failed: false,
            }),
            upstream: Mutex::new(Upstream {
                queue: RoundRobinQueue::new(agreed.initial_window),
                closed: false,
            }),
            upstream_wake: Condvar::new(),
            room: Condvar::new(),
            over: OnceLock::new(),
            alive: AtomicBool::new(true),
            clients: AtomicUsize::new(0),
            most_clients: config.most_clients,
            open_wait: config.open_wait,
            cancel_wait: config.cancel_wait,
            agreed,
            #[cfg(test)]
            after_route: OnceLock::new(),
        });

        let up_shared = Arc::clone(&shared);
        let up_thread = thread::spawn(move || upstream_loop(up_shared, guest_writer));
        let guest_shared = Arc::clone(&shared);
        let guest_thread = thread::spawn(move || guest_read_loop(guest_shared, next_frame));
        let accept_shared = Arc::clone(&shared);
        let accept_thread = thread::spawn(move || accept_loop(accept_shared));

        Ok(BrokerHandle {
            socket_path: config.socket_path,
            socket_file,
            shared,
            guest_shutdown,
            threads: vec![accept_thread, up_thread, guest_thread],
        })
    }
}

/// The device and the number of what is at `path` itself, whatever a link there leads to.
fn file_at(path: &Path) -> io::Result<(u64, u64)> {
    fs::symlink_metadata(path).map(|about| (about.dev(), about.ino()))
}

/// Comes to a session with the guest, by the rule of [`start`](guesthouse_guest_exec::start). Gives what both ends
/// agreed on, and what was read beyond that.
///
/// `until` is when the guest's reads end, which is moved closer once there is an answer without a number. Without
/// it they never end, and such an answer counts at once.
fn handshake(
    config: &BrokerConfig,
    guest: impl Read,
    writer: &mut impl Write,
    until: Option<&Cell<Instant>>,
) -> io::Result<(Hello, Vec<u8>)> {
    let last = until.map(Cell::get);
    let mut answers = GuestHellos::new(guest);
    for _ in 0..MOST_HELLOS {
        let session = new_session();
        let own = Hello {
            version: PROTOCOL_VERSION,
            features: FEATURES.iter().map(|&feature| feature.to_owned()).collect(),
            max_streams: config.max_streams,
            initial_window: config.initial_window,
            session: Some(session),
        };
        let hello = Frame::json(FrameType::Hello, STREAM_CONTROL, &own)
            .map_err(|e| io::Error::new(ErrorKind::InvalidData, e.to_string()))?;
        write_frame(writer, &hello).map_err(|e| io::Error::new(ErrorKind::BrokenPipe, e.to_string()))?;
        // It may be an agent's that is gone, and the one that is there may still say its own.
        let mut unnumbered: Option<Hello> = None;
        loop {
            let answer = match (answers.next(), &unnumbered) {
                (Err(error), Some(guest)) if error.kind() == ErrorKind::TimedOut => {
                    // No guest has anything to say before it is asked, so that is the rest of something.
                    if answers.said_more() {
                        return Err(ErrorKind::InvalidData.into());
                    }
                    return Ok((agree(own, guest), Vec::new()));
                }
                (answer, _) => answer?,
            };
            if answer.version != PROTOCOL_VERSION {
                let why = format!("unsupported guest protocol version {}", answer.version);
                return Err(io::Error::new(ErrorKind::InvalidData, why));
            }
            match answer.session {
                // It never got that HELLO.
                Some(NO_SESSION) => break,
                Some(other) if other != session => {}
                None if let Some(until) = until => {
                    if unnumbered.is_none() {
                        until.set(until.get().min(Instant::now() + NUMBERED_WITHIN));
                    }
                    unnumbered = Some(answer);
                }
                _ => return Ok((agree(own, &answer), answers.rest())),
            }
        }
        if let Some((until, last)) = until.zip(last) {
            until.set(last);
        }
    }
    Err(io::Error::new(ErrorKind::InvalidData, "the guest asks for a session and never takes one"))
}

/// Any but [`NO_SESSION`]. Every hasher std makes has random keys of its own.
fn new_session() -> u64 {
    RandomState::new().build_hasher().finish().max(NO_SESSION + 1)
}

/// What both ends take: the most streams at once, the window of each, and the features that both know.
fn agree(own: Hello, guest: &Hello) -> Hello {
    let mut features = own.features;
    // In the broker's own words, so nothing that a guest makes up goes on to a client.
    features.retain(|feature| {
        // Without the number it may be the answer of an agent that is gone, and none that keeps to this leaves
        // the number out.
        let can_be_its = guest.session.is_some() || !PROMISES.contains(&feature.as_str());
        can_be_its && guest.features.contains(feature)
    });
    Hello {
        version: PROTOCOL_VERSION,
        features,
        max_streams: own.max_streams.min(guest.max_streams).max(1),
        initial_window: own.initial_window.min(guest.initial_window).max(MAX_PAYLOAD as u32),
        session: None,
    }
}

fn upstream_loop(shared: Arc<Shared>, mut writer: Box<dyn Write + Send>) {
    loop {
        let frame = {
            let mut guard = shared.upstream.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                // First of all: whoever waits for one of these frames has heard by now that it never went out.
                if guard.closed {
                    break None;
                }
                if let Some(frame) = guard.queue.pop_next() {
                    shared.room.notify_all();
                    break Some(frame);
                }
                if guard.queue.is_out_of_numbers() {
                    // The next session starts from the first one again.
                    drop(guard);
                    return shared.fail_all();
                }
                guard = shared.upstream_wake.wait(guard).unwrap_or_else(|e| e.into_inner());
            }
        };
        let Some(frame) = frame else { break };
        if write_frame(&mut writer, &frame).is_err() {
            shared.hear_guest_out();
            break;
        }
        if frame.frame_type == FrameType::Cancel {
            let mut st = shared.state.lock().unwrap_or_else(|e| e.into_inner());
            let now = st.guest_time.passed;
            if let Some(tombstone) = st.tombstones.get_mut(&frame.stream_id) {
                tombstone.told_at = Some(now);
            }
        }
    }
}

fn guest_read_loop(shared: Arc<Shared>, mut next_frame: NextFrame) {
    while !shared.is_stopping() {
        let Ok(frame) = next_frame() else {
            shared.fail_all();
            break;
        };
        let sid = frame.stream_id;
        if sid == STREAM_CONTROL {
            shared.fail_all();
            break;
        }
        enum Route {
            Active(StreamKey, Arc<ClientSink>),
            /// The RESULT of a stream that is over with it, for whoever waits for that. It was taken out here, so a
            /// CANCEL that comes now finds nothing to end, and the client hears this.
            Ends(Option<Arc<ClientSink>>),
            Tombstoned,
            Unknown,
        }
        let is_result = frame.frame_type == FrameType::Result;
        let route = {
            let mut st = shared.state.lock().unwrap_or_else(|e| e.into_inner());
            st.hear(Instant::now());
            let mut up = shared.upstream.lock().unwrap_or_else(|e| e.into_inner());
            let key = up.queue.find(sid);
            let active = key.and_then(|key| Some((key, Arc::clone(st.active.get(&key)?))));
            match active {
                Some((key, sink)) if is_result => {
                    // Its place is free before the client reads that, as the next one may come right after.
                    st.active.remove(&key);
                    up.queue.remove_stream(key);
                    Route::Ends(Some(sink))
                }
                Some((key, sink)) => Route::Active(key, sink),
                None if is_result && let Some(tombstone) = st.tombstones.remove(&sid) => {
                    Route::Ends(tombstone.waiting)
                }
                None if st.tombstones.contains_key(&sid) => Route::Tombstoned,
                None => Route::Unknown,
            }
        };
        #[cfg(test)]
        if let Some(hook) = shared.after_route.get() {
            hook();
        }
        match route {
            Route::Unknown => {
                shared.fail_all();
                break;
            }
            Route::Ends(sink) => {
                shared.room.notify_all();
                if let Some(sink) = sink {
                    sink.push(&frame.with_stream_id(CLIENT_STREAM_ID));
                    sink.close();
                }
            }
            Route::Tombstoned => {}
            Route::Active(key, sink) => match frame.frame_type {
                FrameType::Credit => match frame.credit_bytes() {
                    Ok(bytes) => shared.add_upstream_credit(key, bytes),
                    Err(_) => {
                        shared.fail_all();
                        break;
                    }
                },
                FrameType::Stdout | FrameType::Stderr | FrameType::Data => {
                    match shared.receive(key, &frame) {
                        Some(true) => sink.push(&frame.with_stream_id(CLIENT_STREAM_ID)),
                        // Its client left a moment ago.
                        None => {}
                        Some(false) => {
                            shared.fail_all();
                            break;
                        }
                    }
                }
                FrameType::Result | FrameType::Hello | FrameType::Open | FrameType::Cancel => {
                    shared.fail_all();
                    break;
                }
            },
        }
    }
}

fn accept_loop(shared: Arc<Shared>) {
    while !shared.is_stopping() {
        #[cfg(target_os = "macos")]
        let accepted = {
            let guard = shared.listener.lock().unwrap_or_else(|e| e.into_inner());
            let Some(listener) = guard.as_ref() else { break };
            listener.accept()
        };
        #[cfg(not(target_os = "macos"))]
        let accepted = shared.listener.accept();
        match accepted {
            Ok((stream, _)) => {
                set_nosigpipe(&stream);
                tune_socket_buffers(&stream);
                if !peer_is_same_euid(&stream) {
                    continue;
                }
                handle_client(&shared, stream);
            }
            Err(err) if err.kind() == ErrorKind::WouldBlock => thread::sleep(ACCEPT_POLL_INTERVAL),
            Err(_) => {
                if !shared.is_stopping() {
                    shared.fail_all();
                }
                break;
            }
        }
    }
    // These knocked before the door was shut, and nothing of theirs was read.
    #[cfg(not(target_os = "macos"))]
    while let Ok((mut stream, _)) = shared.listener.accept() {
        refuse(&mut stream, &ExecResult::failed(ExecError::AgentUnreachable, 0));
    }
}

#[cfg(test)]
#[path = "broker_tests.rs"]
mod tests;
