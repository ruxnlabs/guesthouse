//! The host's broker, for the tests of version 2. It keeps to the rules, and fails when the agent doesn't.

use super::link::Ticket;
use super::listen::{MOST_WRITTEN, Port, STOP_WITHIN};
use super::test_host::{PATIENCE, connection};
use super::wire::Protocol;
use super::{Transport, serve};
use guesthouse_guest_exec::v2::{
    HelloV2, V2FrameDecoder, decode_cp_result_v2, decode_exec_result_v2, encode_open_v2,
};
use guesthouse_guest_exec::{
    CpResultPayload, CreditPayload, ExecResultPayload, Frame, FrameType, MAX_PAYLOAD_LEN, OpenKind,
    encode_frame,
};
use std::collections::{BTreeMap, VecDeque};
use std::io::{self, ErrorKind, Read, Write};
use std::net::TcpStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

/// The host's end of what carries the bytes.
pub trait End {
    /// `None` if nothing came by then, and nothing if there won't be any more.
    fn read_by(&mut self, piece: &mut [u8], until: Instant) -> io::Result<Option<usize>>;
    fn write(&mut self, bytes: &[u8]);
}

impl End for TcpStream {
    fn read_by(&mut self, piece: &mut [u8], until: Instant) -> io::Result<Option<usize>> {
        let left = until.saturating_duration_since(Instant::now()).max(Duration::from_millis(1));
        self.set_read_timeout(Some(left))?;
        match self.read(piece) {
            Ok(read) => Ok(Some(read)),
            Err(error) if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => Ok(None),
            Err(error) => Err(error),
        }
    }

    fn write(&mut self, bytes: &[u8]) {
        self.write_all(bytes).unwrap();
    }
}

/// A stream, from its OPEN to its RESULT.
#[derive(Default)]
pub struct Stream {
    pub stdout: Vec<u8>,
    pub file: Vec<u8>,
    /// The file's end was said.
    pub is_whole: bool,
    /// The RESULT, as it came.
    pub result: Option<Vec<u8>>,
    /// What of a file is to go to the agent, and how much of it went.
    input: Option<(Vec<u8>, usize)>,
    may_send: usize,
    may_come: usize,
}

impl Stream {
    pub fn exec_result(&self) -> ExecResultPayload {
        decode_exec_result_v2(self.result.as_ref().unwrap()).unwrap().payload
    }

    pub fn cp_result(&self) -> CpResultPayload {
        decode_cp_result_v2(self.result.as_ref().unwrap()).unwrap()
    }
}

pub struct HostV2<E> {
    pub end: E,
    decoder: V2FrameDecoder,
    received: Vec<u8>,
    window: usize,
    pub streams: BTreeMap<u32, Stream>,
    /// How many it began.
    sessions: u64,
}

impl HostV2<TcpStream> {
    /// Starts an agent that answers with `run`. Gives what [`serve`] says at its end, too.
    pub fn with_agent(
        max_streams: u32,
        run: impl Fn(Ticket, OpenKind) + Send + Sync + 'static,
    ) -> (Self, Receiver<io::Result<()>>) {
        let (host, agent) = connection();
        let (say, ended) = mpsc::channel();
        thread::spawn(move || say.send(serve(agent, Protocol::V2, max_streams, run)));
        (Self::on(host), ended)
    }
}

impl<E: End> HostV2<E> {
    pub fn on(end: E) -> Self {
        let (decoder, received, streams) = (V2FrameDecoder::new(), Vec::new(), BTreeMap::new());
        Self { end, decoder, received, window: 0, streams, sessions: 0 }
    }

    /// Starts a session. Nothing may come before the answer.
    pub fn connect(&mut self, max_streams: u32, window: u32) -> HelloV2 {
        self.streams.clear();
        self.sessions += 1;
        let session = Some(self.sessions);
        let hello = HelloV2::new(max_streams, window).of_session(session);
        self.send(FrameType::Hello, 0, &hello.encode().unwrap());
        let answer = self.next();
        assert_eq!((answer.kind, answer.stream_id), (FrameType::Hello, 0));
        let hello = HelloV2::decode(&answer.payload).unwrap();
        assert_eq!(hello.session, session);
        self.window = hello.initial_window as usize;
        hello
    }

    pub fn send(&mut self, kind: FrameType, stream_id: u32, payload: &[u8]) {
        self.end.write(&encode_frame(kind, stream_id, payload).unwrap());
    }

    pub fn open(&mut self, stream_id: u32, open: &OpenKind) {
        let books = Stream { may_send: self.window, may_come: self.window, ..Default::default() };
        self.streams.insert(stream_id, books);
        self.send(FrameType::Open, stream_id, &encode_open_v2(open).unwrap());
    }

    /// Opens a stream with a file for the guest, which goes there as [`finish`](Self::finish) reads.
    pub fn open_with_file(&mut self, stream_id: u32, open: &OpenKind, file: Vec<u8>) {
        self.open(stream_id, open);
        self.streams.get_mut(&stream_id).unwrap().input = Some((file, 0));
        self.send_files();
    }

    pub fn cancel(&mut self, stream_id: u32) {
        self.send(FrameType::Cancel, stream_id, &[]);
    }

    /// The next frame, or `None` if none is there by then. An error is the connection's end.
    fn next_until(&mut self, until: Instant) -> io::Result<Option<Frame>> {
        let mut piece = vec![0; MAX_PAYLOAD_LEN];
        loop {
            let mut left = &self.received[..];
            let frame = self.decoder.next_frame(&mut left).unwrap();
            self.received = left.to_vec();
            if frame.is_some() {
                return Ok(frame);
            }
            match self.end.read_by(&mut piece, until)? {
                Some(0) => return Err(ErrorKind::UnexpectedEof.into()),
                Some(read) => self.received.extend_from_slice(&piece[..read]),
                None => return Ok(None),
            }
        }
    }

    pub fn next(&mut self) -> Frame {
        let next = self.next_until(Instant::now() + PATIENCE);
        next.expect("the agent closed the connection").expect("the agent says nothing")
    }

    pub fn assert_silent_for(&mut self, time: Duration) {
        let next = self.next_until(Instant::now() + time).expect("the agent closed the connection");
        assert!(next.is_none(), "it said {next:?}");
    }

    /// Nothing but the end may come.
    pub fn assert_closed(&mut self) {
        let next = self.next_until(Instant::now() + PATIENCE);
        assert!(next.is_err(), "it said {next:?}");
    }

    /// Takes one frame of the streams, gives credit back for it, and sends more of the files.
    pub fn step(&mut self) {
        let Frame { kind, stream_id, payload } = self.next();
        let stream = self.streams.get_mut(&stream_id).expect("a frame of a stream that never was");
        assert!(stream.result.is_none(), "a frame after the RESULT");
        match kind {
            FrameType::Credit => {
                stream.may_send += CreditPayload::decode(&payload).unwrap().0 as usize;
                assert!(stream.may_send <= self.window, "more credit than was used");
            }
            FrameType::Result => stream.result = Some(payload),
            FrameType::Data if payload.is_empty() => stream.is_whole = true,
            FrameType::Stdout | FrameType::Data => {
                let length = payload.len();
                assert!(length <= stream.may_come, "more than there was credit for");
                let to = if kind == FrameType::Data { &mut stream.file } else { &mut stream.stdout };
                to.extend(payload);
                self.send(FrameType::Credit, stream_id, &CreditPayload(length as u32).encode());
            }
            _ => panic!("this has no place here: {kind:?}"),
        }
        self.send_files();
    }

    fn send_files(&mut self) {
        let mut frames = Vec::new();
        for (stream_id, stream) in &mut self.streams {
            let Some((file, sent)) = &mut stream.input else { continue };
            while stream.may_send > 0 && *sent < file.len() {
                let length = (file.len() - *sent).min(stream.may_send).min(MAX_PAYLOAD_LEN);
                frames
                    .extend(encode_frame(FrameType::Data, *stream_id, &file[*sent..*sent + length]).unwrap());
                stream.may_send -= length;
                *sent += length;
            }
            if *sent == file.len() {
                stream.input = None;
                frames.extend(encode_frame(FrameType::Data, *stream_id, &[]).unwrap());
            }
        }
        self.end.write(&frames);
    }

    /// Goes on until the stream's RESULT is here.
    pub fn finish(&mut self, stream_id: u32) -> Stream {
        while self.streams[&stream_id].result.is_none() {
            self.step();
        }
        self.streams.remove(&stream_id).unwrap()
    }
}

/// One direction of a pretend port. `None` is that its host left.
#[derive(Default)]
struct Line {
    waiting: Mutex<VecDeque<Option<Vec<u8>>>>,
    changed: Condvar,
}

impl Line {
    fn put(&self, what: Option<Vec<u8>>) {
        self.waiting.lock().unwrap().push_back(what);
        self.changed.notify_all();
    }

    /// Takes what is next, as far as it fits. `None` is that nothing came by then.
    fn take(&self, piece: &mut [u8], until: Instant) -> Option<io::Result<usize>> {
        let mut waiting = self.waiting.lock().unwrap();
        while waiting.is_empty() {
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return None;
            }
            waiting = self.changed.wait_timeout(waiting, left).unwrap().0;
        }
        let Some(mut bytes) = waiting.pop_front()? else { return Some(Err(ErrorKind::UnexpectedEof.into())) };
        let length = bytes.len().min(piece.len());
        piece[..length].copy_from_slice(&bytes[..length]);
        if length < bytes.len() {
            waiting.push_front(Some(bytes.split_off(length)));
        }
        Some(Ok(length))
    }
}

/// A port that stays while its hosts come and go: a read says that one left, and the next brings what the
/// one after it says.
#[derive(Clone, Default)]
pub struct PretendPort {
    to_agent: Arc<Line>,
    to_host: Arc<Line>,
    over: Arc<AtomicBool>,
    pub stop: Arc<AtomicBool>,
}

impl PretendPort {
    /// The same for another agent, which isn't told to end with this one.
    #[cfg(unix)]
    pub fn for_next_agent(&self) -> Self {
        Self { over: Arc::default(), stop: Arc::default(), ..self.clone() }
    }

    /// Whoever is at the other end leaves.
    pub fn hang_up(&self) {
        self.to_agent.put(None);
    }
}

impl Transport for PretendPort {
    fn read(&self, piece: &mut [u8]) -> io::Result<usize> {
        loop {
            if let Some(read) = self.read_until(piece, Instant::now() + PATIENCE)? {
                return Ok(read);
            }
        }
    }

    fn write(&self, bytes: &[u8]) -> io::Result<usize> {
        if self.over.load(Ordering::SeqCst) {
            return Err(ErrorKind::ConnectionAborted.into());
        }
        // In small pieces, as a driver may.
        let written = bytes.len().min(MOST_WRITTEN);
        self.to_host.put(Some(bytes[..written].to_vec()));
        Ok(written)
    }

    fn shutdown(&self) {
        self.over.store(true, Ordering::SeqCst);
    }
}

impl Port for PretendPort {
    fn again(&self) -> io::Result<Self> {
        Ok(Self { over: Arc::default(), ..self.clone() })
    }

    fn read_until(&self, piece: &mut [u8], until: Instant) -> io::Result<Option<usize>> {
        while !self.over.load(Ordering::SeqCst) && !self.stop.load(Ordering::SeqCst) {
            if let Some(read) = self.to_agent.take(piece, until.min(Instant::now() + STOP_WITHIN / 10)) {
                return read.map(Some);
            }
            if Instant::now() >= until {
                return Ok(None);
            }
        }
        Err(ErrorKind::UnexpectedEof.into())
    }

    fn write_until(&self, bytes: &[u8], _until: Instant) -> io::Result<Option<usize>> {
        self.write(bytes).map(Some)
    }
}

/// The other end of the same.
impl End for PretendPort {
    fn read_by(&mut self, piece: &mut [u8], until: Instant) -> io::Result<Option<usize>> {
        self.to_host.take(piece, until).transpose()
    }

    fn write(&mut self, bytes: &[u8]) {
        if !bytes.is_empty() {
            self.to_agent.put(Some(bytes.to_vec()));
        }
    }
}
