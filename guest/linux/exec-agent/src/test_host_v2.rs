//! The host's broker, for the tests of version 2. It keeps to the rules, and fails when the agent doesn't.

use crate::link::Ticket;
use crate::serve::serve;
use crate::sys::{self, For};
use crate::test_host::PATIENCE;
use crate::wire::Protocol;
use guesthouse_guest_exec::v2::{
    HelloV2, V2FrameDecoder, decode_cp_result_v2, decode_exec_result_v2, encode_open_v2,
};
use guesthouse_guest_exec::{
    CpResultPayload, CreditPayload, ExecResultPayload, Frame, FrameType, MAX_PAYLOAD_LEN, OpenKind,
    encode_frame,
};
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, ErrorKind, Read, Write};
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

/// A stream, from its OPEN to its RESULT.
#[derive(Default)]
pub struct Stream {
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub file: Vec<u8>,
    /// The file's end was said.
    pub is_whole: bool,
    /// The RESULT, as it came.
    pub result: Option<Vec<u8>>,
    /// Total credit granted by the agent for DATA sent to this stream.
    pub credit_received: usize,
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

pub struct HostV2 {
    pub end: File,
    decoder: V2FrameDecoder,
    received: Vec<u8>,
    pub window: usize,
    pub streams: BTreeMap<u32, Stream>,
    /// How many it began.
    sessions: u64,
}

impl HostV2 {
    pub fn on(end: impl Into<OwnedFd>) -> Self {
        let end = File::from(end.into());
        sys::set_nonblocking(end.as_fd()).unwrap();
        let (decoder, received, streams) = (V2FrameDecoder::new(), Vec::new(), BTreeMap::new());
        Self { end, decoder, received, window: 0, streams, sessions: 0 }
    }

    /// Starts an agent that answers with `run`. Gives what [`serve`] says at its end, too.
    pub fn with_agent(
        max_streams: u32,
        run: impl Fn(Ticket, OpenKind) + Send + Sync + 'static,
    ) -> (Self, Receiver<io::Result<()>>) {
        let (host, agent) = UnixStream::pair().unwrap();
        let (say, ended) = mpsc::channel();
        let output = agent.try_clone().unwrap();
        thread::spawn(move || say.send(serve(agent, output, Protocol::V2, max_streams, run)));
        (Self::on(host), ended)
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

    pub fn write(&mut self, mut bytes: &[u8]) {
        let until = Instant::now() + PATIENCE;
        while !bytes.is_empty() {
            match self.end.write(bytes) {
                Ok(written) => bytes = &bytes[written..],
                Err(error) if error.kind() == ErrorKind::WouldBlock => {
                    assert!(Instant::now() < until, "the agent doesn't read");
                    sys::wait_for(&[(self.end.as_fd(), For::Writing)], Some(until));
                }
                Err(error) => panic!("the agent is gone: {error}"),
            }
        }
    }

    pub fn send(&mut self, kind: FrameType, stream_id: u32, payload: &[u8]) {
        self.write(&encode_frame(kind, stream_id, payload).unwrap());
    }

    /// Sends one DATA frame and accounts for its bytes against this stream's send window.
    pub fn send_data(&mut self, stream_id: u32, payload: &[u8]) {
        let stream = self.streams.get_mut(&stream_id).expect("a stream that never was");
        stream.may_send = stream.may_send.checked_sub(payload.len()).expect("more data than credit");
        self.send(FrameType::Data, stream_id, payload);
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
    pub fn next_until(&mut self, until: Instant) -> io::Result<Option<Frame>> {
        let mut piece = vec![0; MAX_PAYLOAD_LEN];
        loop {
            let mut left = &self.received[..];
            let frame = self.decoder.next_frame(&mut left).unwrap();
            self.received = left.to_vec();
            if frame.is_some() {
                return Ok(frame);
            }
            match self.end.read(&mut piece) {
                Ok(0) => return Err(ErrorKind::UnexpectedEof.into()),
                Ok(read) => self.received.extend_from_slice(&piece[..read]),
                Err(error) if error.kind() == ErrorKind::WouldBlock => {
                    if Instant::now() >= until {
                        return Ok(None);
                    }
                    sys::wait(&[self.end.as_fd()], Some(until));
                }
                Err(error) => return Err(error),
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
                let granted = CreditPayload::decode(&payload).unwrap().0 as usize;
                stream.may_send += granted;
                stream.credit_received += granted;
                assert!(stream.may_send <= self.window, "more credit than was used");
            }
            FrameType::Result => {
                stream.result = Some(payload);
                stream.input = None;
            }
            FrameType::Data if payload.is_empty() => stream.is_whole = true,
            _ => {
                let length = payload.len();
                stream.may_come =
                    stream.may_come.checked_sub(length).expect("more than there was credit for");
                match kind {
                    FrameType::Stdout => stream.stdout.extend(payload),
                    FrameType::Stderr => stream.stderr.extend(payload),
                    FrameType::Data => stream.file.extend(payload),
                    _ => panic!("this has no place here: {kind:?}"),
                }
                if length > 0 {
                    stream.may_come += length;
                    self.send(FrameType::Credit, stream_id, &CreditPayload(length as u32).encode());
                }
            }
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
        self.write(&frames);
    }

    /// Goes on until the stream's RESULT is here.
    pub fn finish(&mut self, stream_id: u32) -> Stream {
        while self.streams[&stream_id].result.is_none() {
            self.step();
        }
        self.streams.remove(&stream_id).unwrap()
    }
}
