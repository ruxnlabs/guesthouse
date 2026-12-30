//! The host's end of the connection, for the tests: it opens streams by the rules the broker goes by.

use super::link::Ticket;
use super::serve;
use super::wire::Protocol;
use guesthouse_guest_exec::frame::encode_hello;
use guesthouse_guest_exec::{
    ClientEvent, ClientSession, CreditPayload, ExecOpen, FrameDecoder, FrameType, Hello, INITIAL_CREDIT,
    MAX_PAYLOAD_LEN, OpenKind, ResultPayload, encode_frame, encode_open,
};
use std::collections::VecDeque;
use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, Shutdown, TcpListener, TcpStream};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::Duration;

/// Nothing here takes this long unless it hangs.
pub const PATIENCE: Duration = Duration::from_secs(20);

/// What a stream brought until its RESULT.
#[derive(Debug, Default)]
pub struct Said {
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

pub struct Host {
    pub stream: TcpStream,
    session: ClientSession,
    decoder: FrameDecoder,
    received: VecDeque<u8>,
    next_session: u64,
    /// What [`serve`] answered.
    ended: Receiver<io::Result<()>>,
}

impl Host {
    /// Starts an agent that answers with `run`, and connects to it.
    pub fn new(max_streams: u32, run: impl Fn(Ticket, ExecOpen) + Send + Sync + 'static) -> Self {
        let mut host = Self::without_hello(max_streams, run);
        host.connect();
        host
    }

    /// For commands only: a copy's ticket is dropped.
    pub fn without_hello(max_streams: u32, run: impl Fn(Ticket, ExecOpen) + Send + Sync + 'static) -> Self {
        Self::unconnected(max_streams, move |ticket, open| {
            if let OpenKind::Exec(open) = open {
                run(ticket, open);
            }
        })
    }

    /// The same as [`new`](Self::new), for copies too.
    pub fn for_all(max_streams: u32, run: impl Fn(Ticket, OpenKind) + Send + Sync + 'static) -> Self {
        let mut host = Self::unconnected(max_streams, run);
        host.connect();
        host
    }

    fn unconnected(max_streams: u32, run: impl Fn(Ticket, OpenKind) + Send + Sync + 'static) -> Self {
        let (stream, agent) = connection();
        stream.set_read_timeout(Some(PATIENCE)).unwrap();
        let (end, ended) = mpsc::channel();
        thread::spawn(move || end.send(serve(agent, Protocol::V1, max_streams, run)));
        Self::on(stream, ended)
    }

    /// On a connection whose other end is an agent already.
    pub fn on(stream: TcpStream, ended: Receiver<io::Result<()>>) -> Self {
        let session = ClientSession::new(Hello::new(1, u32::MAX));
        let (decoder, received) = (FrameDecoder::new(), VecDeque::new());
        Self { stream, session, decoder, received, next_session: 1, ended }
    }

    pub fn say_hello(&mut self) {
        self.next_session += 1;
        self.session.propose(Hello::new(self.next_session, u32::MAX));
        self.decoder.reset();
        self.write(&encode_hello(&self.session.hello().clone()));
    }

    /// Starts a new session, and waits for the agent's answer to it.
    pub fn connect(&mut self) -> Hello {
        self.say_hello();
        loop {
            match self.next_event() {
                ClientEvent::Connected { hello } => return hello,
                ClientEvent::NotAnEcho => self.decoder.reset(),
                event => panic!("no answer to a HELLO: {event:?}"),
            }
        }
    }

    pub fn write(&mut self, bytes: &[u8]) {
        self.stream.write_all(bytes).unwrap();
    }

    pub fn send(&mut self, kind: FrameType, stream_id: u32, payload: &[u8]) {
        self.write(&encode_frame(kind, stream_id, payload).unwrap());
    }

    pub fn open(&mut self, open: &OpenKind) -> u32 {
        let stream_id = self.session.open().unwrap();
        self.session.open_sent(stream_id);
        self.send(FrameType::Open, stream_id, &encode_open(open).unwrap());
        stream_id
    }

    pub fn exec(&mut self, command: &str, args: &[&str]) -> u32 {
        self.open(&OpenKind::Exec(exec_open(command, args)))
    }

    pub fn cancel(&mut self, stream_id: u32) {
        assert!(self.session.cancel(stream_id));
        self.send(FrameType::Cancel, stream_id, &[]);
    }

    pub fn grant(&mut self, stream_id: u32, bytes: usize) {
        let bytes = u32::try_from(bytes).unwrap();
        if bytes > 0 && self.session.grant(stream_id, bytes).unwrap() {
            self.send(FrameType::Credit, stream_id, &CreditPayload(bytes).encode());
        }
    }

    /// Sends a file's bytes, waiting for the credit they take. Only CREDITs may come meanwhile.
    pub fn send_data(&mut self, stream_id: u32, mut bytes: &[u8]) {
        while !bytes.is_empty() {
            let credit = self.session.sending_credit(stream_id).expect("the stream is over") as usize;
            if credit == 0 {
                match self.next_event() {
                    ClientEvent::Credit { stream_id: from, .. } if from == stream_id => {}
                    event => panic!("this is no credit of stream {stream_id}: {event:?}"),
                }
                continue;
            }
            let (piece, rest) = bytes.split_at(bytes.len().min(credit).min(MAX_PAYLOAD_LEN));
            self.session.send_data(stream_id, piece.len()).unwrap();
            self.send(FrameType::Data, stream_id, piece);
            bytes = rest;
        }
    }

    pub fn next_event(&mut self) -> ClientEvent {
        self.next_event_or_end().expect("the agent closed the connection")
    }

    /// Fails if the agent breaks the session's rules, as by sending more than it has credit for. `None`
    /// means that the agent closed the connection.
    pub fn next_event_or_end(&mut self) -> Option<ClientEvent> {
        loop {
            let (front, _) = self.received.as_slices();
            let mut input = front;
            let frame = self.decoder.next_frame(&mut input).unwrap();
            let used = front.len() - input.len();
            self.received.drain(..used);
            if let Some(frame) = frame {
                return Some(self.session.receive(frame).unwrap());
            }
            if self.received.is_empty() {
                let mut piece = [0; 65_536];
                let read = match self.stream.read(&mut piece) {
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                    // It closed with something of the host's unread.
                    Err(error) if error.kind() == io::ErrorKind::ConnectionReset => 0,
                    read => read.expect("the agent says nothing"),
                };
                if read == 0 {
                    return None;
                }
                self.received.extend(&piece[..read]);
            }
        }
    }

    /// Reads one stream to its end, and gives back the credit for it. Nothing may come of another.
    pub fn finish(&mut self, stream_id: u32) -> (Said, ResultPayload) {
        let mut said = Said::default();
        loop {
            let (from, bytes, to) = match self.next_event() {
                ClientEvent::Stdout { stream_id, bytes } => (stream_id, bytes, &mut said.stdout),
                ClientEvent::Stderr { stream_id, bytes } => (stream_id, bytes, &mut said.stderr),
                ClientEvent::Result { stream_id: from, result } if from == stream_id => {
                    return (said, result);
                }
                event => panic!("this is not of stream {stream_id}: {event:?}"),
            };
            assert_eq!(from, stream_id);
            to.extend_from_slice(&bytes);
            self.grant(stream_id, bytes.len());
        }
    }

    /// Reads all the output that a stream's first credit lets through, and gives none back.
    pub fn use_up_credit(&mut self, stream_id: u32) {
        let mut left = INITIAL_CREDIT as usize;
        while left > 0 {
            match self.next_event() {
                ClientEvent::Stdout { stream_id: from, bytes } if from == stream_id => left -= bytes.len(),
                event => panic!("this is no output of stream {stream_id}: {event:?}"),
            }
        }
    }

    /// Says that no more will come, and waits for the agent to end.
    pub fn hang_up(&mut self) -> io::Result<()> {
        self.stream.shutdown(Shutdown::Write).unwrap();
        self.agent_end()
    }

    pub fn agent_end(&self) -> io::Result<()> {
        self.ended.recv_timeout(PATIENCE).expect("the agent goes on without a host")
    }
}

/// The two ends of a connection on this PC.
pub fn connection() -> (TcpStream, TcpStream) {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let stream = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    (stream, listener.accept().unwrap().0)
}

pub fn exec_open(command: &str, args: &[&str]) -> ExecOpen {
    ExecOpen {
        command: command.to_owned(),
        args: args.iter().map(|arg| (*arg).to_owned()).collect(),
        cwd: None,
        env: Vec::new(),
        admin: false,
        unprivileged: false,
        desktop: false,
        stdin: false,
        timeout_ms: None,
        lens: None,
    }
}
