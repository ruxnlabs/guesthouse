//! What the client's tests run against: a stream in memory, and a broker between many clients and
//! one guest. The broker goes by the same rules as a real one, so what the tests show of a slow
//! reader, a restart and a cancel is shown of the protocol and not only of the client. To its clients
//! it is the end that serves, and to the guest the one that opens streams.

use crate::guest_exec::connect::{ConnectError, GuestConnector, GuestPathStyle, GuestStream};
use guesthouse_guest_exec::frame::encode_hello;
use guesthouse_guest_exec::{
    BrokerEvent, BrokerSession, ClientEvent, ClientSession, CpResultPayload, CreditPayload, ExecError,
    FrameDecoder, FrameType, Hello, LostStream, OpenKind, ResultPayload, encode_frame, encode_open,
};
use std::collections::{BTreeMap, VecDeque};
use std::io::{self, ErrorKind, Read, Write};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// About what a socket holds.
const PIPE_ROOM: usize = 128 * 1024;
const PIECE: usize = 64 * 1024;
/// How often a thread of the broker's looks whether the broker is still there.
const LOOK: Duration = Duration::from_millis(5);
/// Longer than any one read or write in a test waits, so a test that would hang fails instead.
const NO_LIMIT: Duration = Duration::from_secs(60);

static NEXT_SESSION: AtomicU64 = AtomicU64::new(1);

pub fn new_hello(max_streams: u32) -> Hello {
    Hello::new(NEXT_SESSION.fetch_add(1, Ordering::Relaxed), max_streams)
}

/// One direction of a stream.
#[derive(Default)]
struct Pipe {
    held: Mutex<(VecDeque<u8>, bool)>,
    changed: Condvar,
}

impl Pipe {
    fn read(&self, into: &mut [u8], wait: Duration) -> io::Result<usize> {
        let held = self.held.lock().unwrap();
        let empty = |held: &mut (VecDeque<u8>, bool)| held.0.is_empty() && !held.1;
        let (mut held, waited) = self.changed.wait_timeout_while(held, wait, empty).unwrap();
        if waited.timed_out() {
            return Err(ErrorKind::WouldBlock.into());
        }
        // What was written before the end is still read.
        let read = held.0.read(into)?;
        self.changed.notify_all();
        Ok(read)
    }

    fn write(&self, bytes: &[u8], wait: Duration) -> io::Result<usize> {
        let held = self.held.lock().unwrap();
        let full = |held: &mut (VecDeque<u8>, bool)| held.0.len() >= PIPE_ROOM && !held.1;
        let (mut held, waited) = self.changed.wait_timeout_while(held, wait, full).unwrap();
        if held.1 {
            return Err(ErrorKind::BrokenPipe.into());
        }
        if waited.timed_out() {
            return Err(ErrorKind::WouldBlock.into());
        }
        let taken = bytes.len().min(PIPE_ROOM - held.0.len());
        held.0.extend(&bytes[..taken]);
        self.changed.notify_all();
        Ok(taken)
    }

    fn close(&self) {
        self.held.lock().unwrap().1 = true;
        self.changed.notify_all();
    }
}

/// One end of a stream in memory. A clone is the same end, for a second thread. Only
/// `shutdown_both` closes it, as a VM's port stays when the program at its end is gone.
#[derive(Clone)]
pub struct MockStream {
    from: Arc<Pipe>,
    to: Arc<Pipe>,
    timeouts: Arc<Mutex<(Duration, Duration)>>,
}

impl MockStream {
    /// Whether the other end can't write more before this one reads.
    pub fn is_full(&self) -> bool {
        self.from.held.lock().unwrap().0.len() >= PIPE_ROOM
    }
}

pub fn stream_pair() -> (MockStream, MockStream) {
    let (one, other) = (Arc::new(Pipe::default()), Arc::new(Pipe::default()));
    let end = |from: &Arc<Pipe>, to: &Arc<Pipe>| MockStream {
        from: from.clone(),
        to: to.clone(),
        timeouts: Arc::new(Mutex::new((NO_LIMIT, NO_LIMIT))),
    };
    (end(&one, &other), end(&other, &one))
}

impl Read for MockStream {
    fn read(&mut self, into: &mut [u8]) -> io::Result<usize> {
        let wait = self.timeouts.lock().unwrap().0;
        self.from.read(into, wait)
    }
}

impl Write for MockStream {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let wait = self.timeouts.lock().unwrap().1;
        self.to.write(bytes, wait)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl GuestStream for MockStream {
    fn set_timeouts(&self, read: Duration, write: Duration) -> io::Result<()> {
        *self.timeouts.lock().unwrap() = (read, write);
        Ok(())
    }

    fn shutdown_both(&self) -> io::Result<()> {
        self.from.close();
        self.to.close();
        Ok(())
    }

    fn has_readable(&self) -> bool {
        let held = self.from.held.lock().unwrap();
        !held.0.is_empty() || held.1
    }
}

struct Outgoing {
    bytes: Vec<u8>,
    /// The stream in the guest that these bytes open.
    opens: Option<u32>,
}

/// Frames on their way to one end, which a thread of its own writes, so that one end which doesn't
/// read holds up nobody else. For a client this is where credit shows: it bounds what can wait here.
/// The thread doesn't hold this, so it ends once this is dropped.
struct Outbox {
    frames: Sender<Outgoing>,
    waiting: Arc<AtomicUsize>,
    most_waiting: Arc<AtomicUsize>,
}

impl Outbox {
    fn new(most_waiting: Arc<AtomicUsize>) -> (Self, Receiver<Outgoing>) {
        let (frames, receiver) = channel();
        (Self { frames, waiting: Arc::default(), most_waiting }, receiver)
    }

    fn send(&self, kind: FrameType, stream_id: u32, payload: &[u8]) {
        let opens = (kind == FrameType::Open).then_some(stream_id);
        self.send_bytes(encode_frame(kind, stream_id, payload).unwrap(), opens);
    }

    fn send_hello(&self, hello: &Hello) {
        self.send_bytes(encode_hello(hello).to_vec(), None);
    }

    fn send_bytes(&self, bytes: Vec<u8>, opens: Option<u32>) {
        let waiting = self.waiting.fetch_add(bytes.len(), Ordering::Relaxed) + bytes.len();
        self.most_waiting.fetch_max(waiting, Ordering::Relaxed);
        // An end that is gone hears nothing more.
        let _ = self.frames.send(Outgoing { bytes, opens });
    }
}

/// Ends once the client is gone, whose outbox goes with it.
fn write_client(frames: &Receiver<Outgoing>, waiting: &AtomicUsize, mut stream: MockStream) {
    for Outgoing { bytes, .. } in frames {
        // Before the write, as credit for the frame can be back before a write returns.
        waiting.fetch_sub(bytes.len(), Ordering::Relaxed);
        if stream.write_all(&bytes).is_err() {
            return;
        }
    }
}

fn write_guest(frames: &Receiver<Outgoing>, waiting: &AtomicUsize, mut port: MockStream, shared: &Shared) {
    while !shared.is_dead() {
        let Ok(Outgoing { bytes, opens }) = frames.recv_timeout(LOOK) else { continue };
        waiting.fetch_sub(bytes.len(), Ordering::Relaxed);
        if let Some(id) = opens
            && !shared.state().begin_open(id)
        {
            continue;
        }
        let mut left = &bytes[..];
        while !left.is_empty() {
            match port.write(left) {
                Ok(written @ 1..) => left = &left[written..],
                _ => {
                    if let Some(id) = opens {
                        shared.state().open_failed(id, left.len() < bytes.len());
                        shared.changed.notify_all();
                    }
                    return;
                }
            }
        }
    }
}

fn state_guest_waiting(shared: &Shared) -> Arc<AtomicUsize> {
    shared.state().guest_outbox.waiting.clone()
}

struct Client {
    session: BrokerSession,
    outbox: Outbox,
    stream: MockStream,
}

#[derive(Clone, Copy)]
struct Route {
    client: u32,
    stream_id: u32,
    is_cp: bool,
}

fn failed_result(is_cp: bool, error: ExecError) -> ResultPayload {
    if is_cp {
        ResultPayload::Cp(CpResultPayload {
            error: Some(error),
            message: Some(error.to_string()),
            ..CpResultPayload::default()
        })
    } else {
        ResultPayload::failed_exec(error, error.to_string())
    }
}

struct State {
    guest: ClientSession,
    guest_outbox: Outbox,
    clients: BTreeMap<u32, Client>,
    /// Which client's stream each open stream in the guest is. A client's own numbers all start at 1.
    routes: BTreeMap<u32, Route>,
}

/// What the broker's threads have in common.
struct Shared {
    state: Mutex<State>,
    /// A stream in the guest can be over, or the broker is dead.
    changed: Condvar,
    dead: AtomicBool,
}

impl Shared {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap()
    }

    fn is_dead(&self) -> bool {
        self.dead.load(Ordering::Relaxed)
    }

    /// Ends what is left of a session of this client's that is over, and comes back once the guest said
    /// that nothing of it runs.
    /// Until then the guest counts it, so an echo before that would let the client open a stream that
    /// the guest is too busy for. A guest that never says so holds up this client, and no other.
    fn end_commands<'a>(&self, mut state: MutexGuard<'a, State>, number: u32) -> MutexGuard<'a, State> {
        let is_its = |route: &Route| route.client == number;
        let started: Vec<u32> =
            state.routes.iter().filter(|(_, route)| is_its(route)).map(|(id, _)| *id).collect();
        started.into_iter().for_each(|id| state.abandon(id));
        let still_there = |state: &mut State| !self.is_dead() && state.routes.values().any(is_its);
        self.changed.wait_while(state, still_there).unwrap()
    }
}

pub struct MockBroker {
    shared: Arc<Shared>,
    guest_threads: Vec<JoinHandle<()>>,
    /// Two for each client, which end once it is gone.
    client_threads: Mutex<Vec<JoinHandle<()>>>,
    /// The most bytes that ever waited for one client to read them.
    pub most_waiting: Arc<AtomicUsize>,
    /// The most bytes that ever waited to be written to the guest.
    pub most_guest_waiting: Arc<AtomicUsize>,
    /// Held by each thread that writes to a client.
    client_writers: Arc<()>,
    path_style: Mutex<GuestPathStyle>,
}

impl MockBroker {
    pub fn start(port: &MockStream) -> Self {
        let most_guest_waiting = Arc::default();
        let (guest_outbox, frames) = Outbox::new(Arc::clone(&most_guest_waiting));
        let guest = ClientSession::new(new_hello(32));
        guest_outbox.send_hello(guest.hello());
        let state = State { guest, guest_outbox, clients: BTreeMap::new(), routes: BTreeMap::new() };
        let shared = Arc::new(Shared {
            state: Mutex::new(state),
            changed: Condvar::new(),
            dead: AtomicBool::new(false),
        });
        port.set_timeouts(LOOK, NO_LIMIT).unwrap();
        let writer = {
            let (port, shared) = (port.clone(), shared.clone());
            let waiting = state_guest_waiting(&shared);
            thread::spawn(move || write_guest(&frames, &waiting, port, &shared))
        };
        let reader = {
            let (port, shared) = (port.clone(), shared.clone());
            thread::spawn(move || read_guest(port, &shared))
        };
        Self {
            shared,
            guest_threads: vec![writer, reader],
            client_threads: Mutex::default(),
            most_waiting: Arc::default(),
            most_guest_waiting,
            client_writers: Arc::default(),
            path_style: Mutex::new(GuestPathStyle::Posix),
        }
    }

    pub fn set_path_style(&self, style: GuestPathStyle) {
        *self.path_style.lock().unwrap() = style;
    }

    /// How many threads there are that write to a client.
    pub fn client_writers(&self) -> usize {
        Arc::strong_count(&self.client_writers) - 1
    }

    /// How many streams there are in the guest, with those whose OPEN waits here.
    pub fn guest_streams(&self) -> usize {
        self.shared.state().guest.active_streams()
    }

    pub fn wait_for_guest(&self) {
        wait_until("the guest is connected", || self.shared.state().guest.peer().is_some());
    }

    /// The broker's process ends, with no word to anyone. The clients' sockets close with it, and the
    /// guest's port doesn't. None of its threads is left after this.
    pub fn crash(&mut self) {
        self.shared.dead.store(true, Ordering::Relaxed);
        for client in self.shared.state().clients.values() {
            client.stream.shutdown_both().unwrap();
        }
        self.shared.changed.notify_all();
        let clients = self.client_threads.get_mut().unwrap();
        for thread in self.guest_threads.drain(..).chain(clients.drain(..)) {
            thread.join().unwrap();
        }
    }
}

impl Drop for MockBroker {
    fn drop(&mut self) {
        self.crash();
    }
}

impl GuestConnector for MockBroker {
    fn path_style(&self) -> GuestPathStyle {
        *self.path_style.lock().unwrap()
    }

    fn connect(&self) -> Result<Box<dyn GuestStream>, ConnectError> {
        let (near, far) = stream_pair();
        let (outbox, frames) = Outbox::new(self.most_waiting.clone());
        let waiting = outbox.waiting.clone();
        let mut state = self.shared.state();
        let number = state.clients.last_key_value().map_or(1, |(last, _)| last + 1);
        let client = Client { session: BrokerSession::new(32), outbox, stream: far.clone() };
        state.clients.insert(number, client);
        drop(state);
        let (stream, writer) = (far.clone(), self.client_writers.clone());
        let writer = thread::spawn(move || {
            write_client(&frames, &waiting, stream);
            drop(writer);
        });
        let shared = self.shared.clone();
        let reader = thread::spawn(move || read_client(far, number, &shared));
        let mut threads = self.client_threads.lock().unwrap();
        threads.retain(|thread| !thread.is_finished());
        threads.extend([writer, reader]);
        Ok(Box::new(near))
    }
}

fn read_client(mut stream: MockStream, number: u32, shared: &Shared) {
    let (mut decoder, mut piece) = (FrameDecoder::new(), vec![0; PIECE]);
    while let Ok(read @ 1..) = stream.read(&mut piece) {
        let mut left = &piece[..read];
        loop {
            let frame = match decoder.next_frame(&mut left) {
                Ok(None) => break,
                Ok(Some(frame)) => Some(frame),
                Err(_) => None,
            };
            let mut state = shared.state();
            let client = state.clients.get_mut(&number).unwrap();
            match frame.and_then(|frame| client.session.receive(frame).ok()) {
                // Its session is over, which this HELLO says. The next one can begin in what is here
                // already.
                None => {
                    decoder.reset();
                    client.session.disconnect();
                    state = shared.end_commands(state, number);
                    state.clients[&number].outbox.send_hello(&new_hello(32));
                }
                Some(BrokerEvent::Connected { hello, .. }) => {
                    // Before the echo, so nothing of the session before comes after it.
                    state = shared.end_commands(state, number);
                    state.clients[&number].outbox.send_hello(&hello.echo(32));
                }
                Some(event) => state.client_said(number, event),
            }
        }
    }
    stream.shutdown_both().unwrap();
    let mut state = shared.state();
    state.clients.get_mut(&number).unwrap().session.disconnect();
    shared.end_commands(state, number).clients.remove(&number);
}

fn read_guest(mut port: MockStream, shared: &Shared) {
    let (mut decoder, mut piece) = (FrameDecoder::new(), vec![0; PIECE]);
    while !shared.is_dead() {
        let read = match port.read(&mut piece) {
            Ok(0) => {
                shared.state().guest_gone();
                return shared.changed.notify_all();
            }
            Ok(read) => read,
            Err(_) => continue,
        };
        let mut left = &piece[..read];
        loop {
            let frame = match decoder.next_frame(&mut left) {
                Ok(None) => break,
                Ok(Some(frame)) => Some(frame),
                Err(_) => None,
            };
            let mut state = shared.state();
            match frame.and_then(|frame| state.guest.receive(frame).ok()) {
                Some(ClientEvent::NotAnEcho) => {
                    decoder.reset();
                    state.guest_outbox.send_hello(state.guest.hello());
                }
                Some(ClientEvent::Restarted { lost }) => {
                    decoder.reset();
                    state.streams_lost(lost);
                    state.start_over();
                }
                Some(event) => state.guest_said(event),
                None => {
                    decoder.reset();
                    state.start_over();
                }
            }
            drop(state);
            shared.changed.notify_all();
        }
    }
}

impl State {
    fn guest_stream(&self, client: u32, stream_id: u32) -> Option<u32> {
        self.routes
            .iter()
            .find(|(_, route)| route.client == client && route.stream_id == stream_id)
            .map(|(id, _)| *id)
    }

    /// Says a new session's HELLO to the guest. What was open in the one before is lost.
    fn start_over(&mut self) {
        let lost = self.guest.propose(new_hello(32));
        self.streams_lost(lost);
        self.guest_outbox.send_hello(self.guest.hello());
    }

    /// Whether to write the OPEN of this stream, which waited for its turn. The stream can be over by
    /// now, and nothing has to run then. It counts as sent before the first byte goes out and not only
    /// after, as the guest can be gone between the two.
    fn begin_open(&mut self, id: u32) -> bool {
        self.guest.open_sent(id);
        self.guest.sending_credit(id).is_some()
    }

    /// The port took only a part of the OPEN, or nothing, and only then may it be tried again.
    fn open_failed(&mut self, id: u32, in_part: bool) {
        if self.guest.forget(id).is_some() {
            let error = if in_part { ExecError::ConnectionLost } else { ExecError::AgentUnreachable };
            self.streams_lost(vec![LostStream { stream_id: id, error }]);
        }
    }

    /// Nobody waits any more for what runs on this stream in the guest. It keeps its place until its
    /// RESULT, unless its OPEN still waits here and now never goes out.
    fn abandon(&mut self, id: u32) {
        if self.guest.cancel(id) {
            self.guest_outbox.send(FrameType::Cancel, id, &[]);
        } else if !self.guest.is_open_sent(id) {
            self.guest.forget(id);
            self.routes.remove(&id);
        }
    }

    fn client_said(&mut self, number: u32, event: BrokerEvent) {
        match event {
            BrokerEvent::Connected { .. } => unreachable!("read_client has this"),
            BrokerEvent::Open { stream_id, open } => match self.guest.open() {
                Ok(id) => {
                    let is_cp = matches!(open, OpenKind::CpGet(_) | OpenKind::CpPut(_));
                    self.routes.insert(id, Route { client: number, stream_id, is_cp });
                    self.guest_outbox.send(FrameType::Open, id, &encode_open(&open).unwrap());
                }
                Err(error) => {
                    let result = ResultPayload::failed(&open, error, error.to_string());
                    self.finish(number, stream_id, &result);
                }
            },
            BrokerEvent::Refused { stream_id, result } => {
                self.clients[&number].outbox.send(FrameType::Result, stream_id, &result.encode().unwrap());
            }
            BrokerEvent::Credit { stream_id, bytes } => {
                if let Some(id) = self.guest_stream(number, stream_id)
                    && self.guest.grant(id, bytes).unwrap()
                {
                    self.guest_outbox.send(FrameType::Credit, id, &CreditPayload(bytes).encode());
                }
            }
            BrokerEvent::Cancel { stream_id } => {
                let Some(id) = self.guest_stream(number, stream_id) else { return };
                let is_cp = self.routes.get(&id).is_some_and(|route| route.is_cp);
                if self.guest.cancel(id) {
                    self.guest_outbox.send(FrameType::Cancel, id, &[]);
                } else {
                    // Its OPEN still waits here, and now it never goes out.
                    self.abandon(id);
                    self.finish(number, stream_id, &failed_result(is_cp, ExecError::Cancelled));
                }
            }
            BrokerEvent::Data { stream_id, bytes } => {
                if let Some(id) = self.guest_stream(number, stream_id)
                    && self.guest.send_data(id, bytes.len()).is_ok()
                {
                    self.guest_outbox.send(FrameType::Data, id, &bytes);
                }
            }
            BrokerEvent::Dropped => {}
        }
    }

    fn guest_said(&mut self, event: ClientEvent) {
        match event {
            ClientEvent::Stdout { stream_id, bytes } => self.forward(FrameType::Stdout, stream_id, &bytes),
            ClientEvent::Stderr { stream_id, bytes } => self.forward(FrameType::Stderr, stream_id, &bytes),
            ClientEvent::Data { stream_id, bytes } => self.forward(FrameType::Data, stream_id, &bytes),
            ClientEvent::Credit { stream_id, bytes } => {
                let Some(&route) = self.routes.get(&stream_id) else { return };
                if let Some(client) = self.clients.get_mut(&route.client)
                    && client.session.grant(route.stream_id, bytes).is_ok_and(|open| open)
                {
                    client.outbox.send(FrameType::Credit, route.stream_id, &CreditPayload(bytes).encode());
                }
            }
            ClientEvent::Result { stream_id, result } => {
                let route = self.routes.remove(&stream_id).unwrap();
                self.finish(route.client, route.stream_id, &result);
            }
            ClientEvent::Connected { .. } | ClientEvent::Dropped => {}
            ClientEvent::NotAnEcho | ClientEvent::Restarted { .. } => unreachable!("read_guest has these"),
        }
    }

    fn forward(&mut self, kind: FrameType, id: u32, bytes: &[u8]) {
        let route = self.routes[&id];
        let Some(client) = self.clients.get_mut(&route.client) else { return };
        // The command was abandoned, and prints until it hears of that.
        if client.session.sending_credit(route.stream_id).is_none() {
            return;
        }
        // The guest has what this client gave and no more.
        client.session.send_output(route.stream_id, bytes.len()).unwrap();
        client.outbox.send(kind, route.stream_id, bytes);
    }

    fn finish(&mut self, number: u32, stream_id: u32, result: &ResultPayload) {
        // Nobody is told of the end of what was abandoned.
        if let Some(client) = self.clients.get_mut(&number)
            && client.session.finish(stream_id)
        {
            client.outbox.send(FrameType::Result, stream_id, &result.encode().unwrap());
        }
    }

    fn streams_lost(&mut self, lost: Vec<LostStream>) {
        for LostStream { stream_id, error } in lost {
            let route = self.routes.remove(&stream_id).unwrap();
            self.finish(route.client, route.stream_id, &failed_result(route.is_cp, error));
        }
    }

    fn guest_gone(&mut self) {
        let lost = self.guest.disconnect();
        self.streams_lost(lost);
    }
}

/// A connector that hands out one stream, or an error if there is none.
pub struct OneStream {
    stream: Mutex<Option<Box<dyn GuestStream>>>,
    path_style: GuestPathStyle,
}

impl OneStream {
    pub fn new(stream: impl GuestStream + 'static) -> Self {
        Self { stream: Mutex::new(Some(Box::new(stream))), path_style: GuestPathStyle::Posix }
    }

    pub fn none() -> Self {
        Self { stream: Mutex::new(None), path_style: GuestPathStyle::Posix }
    }

    pub fn with_path_style(mut self, style: GuestPathStyle) -> Self {
        self.path_style = style;
        self
    }
}

impl GuestConnector for OneStream {
    fn path_style(&self) -> GuestPathStyle {
        self.path_style
    }

    fn connect(&self) -> Result<Box<dyn GuestStream>, ConnectError> {
        let gone = ConnectError { error: ExecError::VmNotRunning, message: "It is off.".into() };
        self.stream.lock().unwrap().take().ok_or(gone)
    }
}

pub fn wait_until(what: &str, is_so: impl Fn() -> bool) {
    let give_up = Instant::now() + Duration::from_secs(20);
    while !is_so() {
        assert!(Instant::now() < give_up, "waited too long until {what}");
        thread::sleep(Duration::from_millis(1));
    }
}
