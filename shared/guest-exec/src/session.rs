//! The rules of a connection with many streams on it, for each of its two ends, with no I/O.
//!
//! [`ClientSession`] is the end that opens streams: a program that asks the broker for one, and the
//! broker towards the guest. [`BrokerSession`] is the end that serves them: the broker towards its
//! programs, and the guest towards the broker. A frame goes in with `receive`, which says what it
//! means, and what a side is about to send is asked for first, so its books stay right.
//!
//! - Stream 0 is the connection's, and carries only HELLO. The others start at 1, each is higher than
//!   the last, and none is used twice in a session.
//! - A frame for a stream that is over is dropped: it crossed the stream's end on its way. One for a
//!   stream that never was is an error.
//! - The end that opens streams proposes a session in its HELLO, and the other end answers with an
//!   [echo](Hello::echo) of the number. Only the echo connects the opening end. Any other HELLO is an
//!   answer to somebody else, still in the channel, or the serving end saying that it just started,
//!   which it does with a number of its own as it can't know whether a HELLO was there before it.
//! - What follows a HELLO that is no echo isn't meant for this session either, so the opening end's
//!   [decoder](crate::frame::FrameDecoder::reset) looks for a HELLO again.
//! - A HELLO with a number the serving end didn't know is the other end starting over, and everything
//!   that was open is lost. So it is when a connected opening end hears one that is no echo.
//! - After an error the session is of no use. [`ClientSession::propose`] and
//!   [`BrokerSession::disconnect`] say what was lost with it, the decoder looks for a HELLO again, and
//!   this end says one with a new number.

use crate::credit::{CreditError, CreditWindow};
use crate::frame::{CONNECTION_STREAM, Frame, FrameType};
use crate::messages::{self, CreditPayload, Hello, MessageError, OpenKind, ResultPayload};
use crate::result::ExecError;
use std::collections::BTreeMap;
use std::fmt;

/// The other end broke the protocol, so the session is over with all its streams.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionError {
    /// There was no HELLO yet.
    NotConnected,
    /// This end never sends a frame of this type to the other, or not on this stream.
    Unexpected {
        kind: FrameType,
        stream_id: u32,
    },
    /// The stream was never opened.
    UnknownStream {
        stream_id: u32,
    },
    /// An OPEN with a number that isn't higher than all before it, or in version 2, with one of a stream
    /// that is still open.
    StreamReused {
        stream_id: u32,
    },
    Message(MessageError),
    Credit {
        stream_id: u32,
        error: CreditError,
    },
    /// An earlier error ended the session, and it wasn't reset since.
    Broken,
}

impl fmt::Display for SessionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotConnected => f.write_str("a frame came before the HELLO"),
            Self::Unexpected { kind, stream_id } => {
                write!(f, "a {kind:?} frame has no place on stream {stream_id} from this side")
            }
            Self::UnknownStream { stream_id } => write!(f, "stream {stream_id} was never opened"),
            Self::StreamReused { stream_id } => write!(f, "stream {stream_id} was opened twice"),
            Self::Message(error) => error.fmt(f),
            Self::Credit { stream_id, error } => write!(f, "on stream {stream_id}, {error}"),
            Self::Broken => f.write_str("the session already ended with an error"),
        }
    }
}

impl std::error::Error for SessionError {}

impl From<MessageError> for SessionError {
    fn from(error: MessageError) -> Self {
        Self::Message(error)
    }
}

/// A stream that ended with its connection and not with a RESULT.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LostStream {
    pub stream_id: u32,
    /// [`ExecError::AgentUnreachable`] if not a byte of its OPEN went out, so nothing ran and it may be
    /// tried again, and [`ExecError::ConnectionLost`] otherwise, as nobody knows what became of it.
    pub error: ExecError,
}

/// The streams of one session, and the highest number any of them had.
#[derive(Debug, Clone)]
struct Streams<S> {
    active: BTreeMap<u32, S>,
    highest: u32,
    peer: Option<Hello>,
    broken: bool,
}

impl<S> Streams<S> {
    fn new() -> Self {
        Self { active: BTreeMap::new(), highest: 0, peer: None, broken: false }
    }

    /// The stream, or `None` if it is over.
    fn find(&mut self, stream_id: u32) -> Result<Option<&mut S>, SessionError> {
        if stream_id > self.highest {
            return Err(SessionError::UnknownStream { stream_id });
        }
        Ok(self.active.get_mut(&stream_id))
    }

    /// What every frame goes through first. Answers with the HELLO if it is one.
    fn check(&self, frame: &Frame) -> Result<Option<Hello>, SessionError> {
        if self.broken {
            return Err(SessionError::Broken);
        }
        let Frame { kind, stream_id, .. } = *frame;
        if (kind == FrameType::Hello) != (stream_id == CONNECTION_STREAM) {
            return Err(SessionError::Unexpected { kind, stream_id });
        }
        if kind != FrameType::Hello {
            return if self.peer.is_some() { Ok(None) } else { Err(SessionError::NotConnected) };
        }
        Ok(Some(Hello::decode(&frame.payload)?))
    }

    /// Whether this HELLO is of the session there is. Said twice, the last one's numbers count, as the
    /// first may have been cut off and filled up with the start of the second.
    fn is_said_again(&mut self, hello: Hello) -> bool {
        let known = self.peer.as_mut().filter(|peer| peer.session_id == hello.session_id);
        known.map(|peer| *peer = hello).is_some()
    }

    fn end_all(&mut self) -> BTreeMap<u32, S> {
        std::mem::replace(self, Self::new()).active
    }
}

pub(crate) fn on_stream(stream_id: u32) -> impl Fn(CreditError) -> SessionError {
    move |error| SessionError::Credit { stream_id, error }
}

/// What a frame meant to the end that opens streams.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClientEvent {
    /// The other end answered this end's HELLO, so streams can be opened.
    Connected {
        hello: Hello,
    },
    /// A HELLO that is no answer to this end's, which the other may not have had. Reset the decoder and
    /// say this end's again, with the same number.
    NotAnEcho,
    /// The other end started over, and the streams in `lost` are over. To go on, reset the decoder,
    /// [`propose`](ClientSession::propose) another session and say its HELLO.
    Restarted {
        lost: Vec<LostStream>,
    },
    Stdout {
        stream_id: u32,
        bytes: Vec<u8>,
    },
    Stderr {
        stream_id: u32,
        bytes: Vec<u8>,
    },
    /// Empty at the end of the file.
    Data {
        stream_id: u32,
        bytes: Vec<u8>,
    },
    /// That many more bytes may be sent on the stream.
    Credit {
        stream_id: u32,
        bytes: u32,
    },
    /// The stream is over.
    Result {
        stream_id: u32,
        result: ResultPayload,
    },
    /// Nothing to do: a frame of a stream that is over, or a HELLO said twice.
    Dropped,
}

#[derive(Debug, Clone, Default)]
struct OpenedStream {
    open_sent: bool,
    cancel_sent: bool,
    sending: CreditWindow,
    receiving: CreditWindow,
}

impl OpenedStream {
    fn lost(&self, stream_id: u32) -> LostStream {
        let error = if self.open_sent { ExecError::ConnectionLost } else { ExecError::AgentUnreachable };
        LostStream { stream_id, error }
    }
}

fn all_lost(streams: BTreeMap<u32, OpenedStream>) -> Vec<LostStream> {
    streams.into_iter().map(|(stream_id, stream)| stream.lost(stream_id)).collect()
}

/// The end that opens streams.
#[derive(Debug, Clone)]
pub struct ClientSession {
    streams: Streams<OpenedStream>,
    hello: Hello,
}

impl ClientSession {
    /// Say `hello`. Its `max_streams` is this end's own limit, and the other end's counts too, once its
    /// answer is here.
    pub fn new(hello: Hello) -> Self {
        Self { streams: Streams::new(), hello }
    }

    /// The HELLO this end says.
    pub fn hello(&self) -> &Hello {
        &self.hello
    }

    /// Starts over with another session, whose HELLO is to be said next. Every open stream is lost.
    pub fn propose(&mut self, hello: Hello) -> Vec<LostStream> {
        self.hello = hello;
        self.disconnect()
    }

    /// The other end's HELLO, once it answered this end's.
    pub fn peer(&self) -> Option<&Hello> {
        self.streams.peer.as_ref()
    }

    pub fn active_streams(&self) -> usize {
        self.streams.active.len()
    }

    /// A number for a new stream. Send its OPEN, and say so with [`open_sent`](Self::open_sent).
    pub fn open(&mut self) -> Result<u32, ExecError> {
        let peer = self.streams.peer.filter(|_| !self.streams.broken).ok_or(ExecError::AgentUnreachable)?;
        if self.streams.active.len() >= self.hello.max_streams.min(peer.max_streams) as usize {
            return Err(ExecError::Busy);
        }
        // After four billion streams only a new session has numbers left, and nothing has run yet.
        let stream_id = self.streams.highest.checked_add(1).ok_or(ExecError::AgentUnreachable)?;
        self.streams.highest = stream_id;
        self.streams.active.insert(stream_id, OpenedStream::default());
        Ok(stream_id)
    }

    /// The OPEN is going out, which is so from its first byte on: whether the rest got there can't be
    /// known, so its work may have begun. An OPEN that only waits to be written isn't there yet.
    pub fn open_sent(&mut self, stream_id: u32) {
        if let Some(stream) = self.streams.active.get_mut(&stream_id) {
            stream.open_sent = true;
        }
    }

    /// Whether the stream is open and its OPEN went out, so the other end has work for it that only a
    /// RESULT ends. Without that, [`forget`](Self::forget) is all it takes.
    pub fn is_open_sent(&self, stream_id: u32) -> bool {
        self.streams.active.get(&stream_id).is_some_and(|stream| stream.open_sent)
    }

    /// Takes the credit for a DATA of `length` bytes, or says that it has to wait for more.
    pub fn send_data(&mut self, stream_id: u32, length: usize) -> Result<(), SessionError> {
        let stream = self.streams.find(stream_id)?.ok_or(SessionError::UnknownStream { stream_id })?;
        stream.sending.consume(length).map_err(on_stream(stream_id))
    }

    /// How many bytes of DATA may go out now.
    pub fn sending_credit(&self, stream_id: u32) -> Option<u32> {
        self.streams.active.get(&stream_id).map(|stream| stream.sending.left())
    }

    /// Whether to send a CREDIT of `bytes`. Not for a stream that is over.
    pub fn grant(&mut self, stream_id: u32, bytes: u32) -> Result<bool, SessionError> {
        let Some(stream) = self.streams.find(stream_id)? else { return Ok(false) };
        stream.receiving.grant(bytes).map_err(on_stream(stream_id))?;
        Ok(true)
    }

    /// Whether to send a CANCEL: once, and only while the stream is open and its OPEN went out. The
    /// stream stays open for its RESULT until [`forget`](Self::forget).
    pub fn cancel(&mut self, stream_id: u32) -> bool {
        match self.streams.active.get_mut(&stream_id) {
            Some(stream) if stream.open_sent => !std::mem::replace(&mut stream.cancel_sent, true),
            _ => false,
        }
    }

    /// Ends a stream here without its RESULT. What still comes for it is dropped.
    pub fn forget(&mut self, stream_id: u32) -> Option<LostStream> {
        self.streams.active.remove(&stream_id).map(|stream| stream.lost(stream_id))
    }

    /// The connection is gone or broke the rules. Every open stream is lost, and the next session
    /// starts with a HELLO.
    pub fn disconnect(&mut self) -> Vec<LostStream> {
        all_lost(self.streams.end_all())
    }

    pub fn receive(&mut self, frame: Frame) -> Result<ClientEvent, SessionError> {
        let event = self.read(frame);
        self.streams.broken |= event.is_err();
        event
    }

    fn read_hello(&mut self, hello: Hello) -> ClientEvent {
        if self.streams.is_said_again(hello) {
            ClientEvent::Dropped
        } else if self.peer().is_some() {
            ClientEvent::Restarted { lost: self.disconnect() }
        } else if hello.session_id == self.hello.session_id {
            self.streams.peer = Some(hello);
            ClientEvent::Connected { hello }
        } else {
            ClientEvent::NotAnEcho
        }
    }

    fn read(&mut self, frame: Frame) -> Result<ClientEvent, SessionError> {
        if let Some(hello) = self.streams.check(&frame)? {
            return Ok(self.read_hello(hello));
        }
        let Frame { kind, stream_id, payload } = frame;
        if matches!(kind, FrameType::Open | FrameType::Cancel) {
            return Err(SessionError::Unexpected { kind, stream_id });
        }
        let Some(stream) = self.streams.find(stream_id)? else { return Ok(ClientEvent::Dropped) };
        // Only an OPEN that arrived is answered, even if this end's books are a moment behind.
        stream.open_sent = true;
        match kind {
            FrameType::Credit => {
                let CreditPayload(bytes) = CreditPayload::decode(&payload)?;
                stream.sending.grant(bytes).map_err(on_stream(stream_id))?;
                Ok(ClientEvent::Credit { stream_id, bytes })
            }
            FrameType::Result => {
                let result = ResultPayload::decode(&payload)?;
                self.streams.active.remove(&stream_id);
                Ok(ClientEvent::Result { stream_id, result })
            }
            _ => {
                stream.receiving.consume(payload.len()).map_err(on_stream(stream_id))?;
                Ok(match kind {
                    FrameType::Stdout => ClientEvent::Stdout { stream_id, bytes: payload },
                    FrameType::Stderr => ClientEvent::Stderr { stream_id, bytes: payload },
                    _ => ClientEvent::Data { stream_id, bytes: payload },
                })
            }
        }
    }
}

/// What a frame meant to the end that serves streams.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BrokerEvent {
    /// The other end's session is new. Stop the work of the streams in `lost`, as nobody is left to
    /// hear how it ends, and answer with an [echo](Hello::echo) of `hello` once it is over. An earlier
    /// echo would promise places that the old work still has.
    Connected {
        hello: Hello,
        lost: Vec<u32>,
    },
    Open {
        stream_id: u32,
        open: OpenKind,
    },
    /// The stream can't be served and is over already. Send this RESULT.
    Refused {
        stream_id: u32,
        result: ResultPayload,
    },
    /// Empty at the end of the file.
    Data {
        stream_id: u32,
        bytes: Vec<u8>,
    },
    /// That many more bytes may be sent on the stream.
    Credit {
        stream_id: u32,
        bytes: u32,
    },
    /// Stop the stream's work, then [`finish`](BrokerSession::finish) it.
    Cancel {
        stream_id: u32,
    },
    /// Nothing to do: a frame of a stream that is over, or something said twice.
    Dropped,
}

#[derive(Debug, Clone, Default)]
struct ServedStream {
    cancelled: bool,
    sending: CreditWindow,
    receiving: CreditWindow,
}

/// The end that serves streams.
#[derive(Debug, Clone)]
pub struct BrokerSession {
    streams: Streams<ServedStream>,
    max_streams: u32,
}

impl BrokerSession {
    /// `max_streams` is what this end's HELLO says.
    pub fn new(max_streams: u32) -> Self {
        Self { streams: Streams::new(), max_streams }
    }

    pub fn peer(&self) -> Option<&Hello> {
        self.streams.peer.as_ref()
    }

    pub fn active_streams(&self) -> usize {
        self.streams.active.len()
    }

    /// Takes the credit for `length` bytes of STDOUT, STDERR or DATA, or says that they have to wait.
    pub fn send_output(&mut self, stream_id: u32, length: usize) -> Result<(), SessionError> {
        let stream = self.streams.find(stream_id)?.ok_or(SessionError::UnknownStream { stream_id })?;
        stream.sending.consume(length).map_err(on_stream(stream_id))
    }

    /// How many bytes may go out on the stream now, or `None` once it is over.
    pub fn sending_credit(&self, stream_id: u32) -> Option<u32> {
        self.streams.active.get(&stream_id).map(|stream| stream.sending.left())
    }

    /// Whether to send a CREDIT of `bytes`. Not for a stream that is over.
    pub fn grant(&mut self, stream_id: u32, bytes: u32) -> Result<bool, SessionError> {
        let Some(stream) = self.streams.find(stream_id)? else { return Ok(false) };
        stream.receiving.grant(bytes).map_err(on_stream(stream_id))?;
        Ok(true)
    }

    /// Whether to send the stream's RESULT, which is so exactly once. The stream is over with it.
    pub fn finish(&mut self, stream_id: u32) -> bool {
        self.streams.active.remove(&stream_id).is_some()
    }

    /// The connection is gone or broke the rules. The work of every stream named has to stop.
    pub fn disconnect(&mut self) -> Vec<u32> {
        self.streams.end_all().into_keys().collect()
    }

    pub fn receive(&mut self, frame: Frame) -> Result<BrokerEvent, SessionError> {
        let event = self.read(frame);
        self.streams.broken |= event.is_err();
        event
    }

    fn read(&mut self, frame: Frame) -> Result<BrokerEvent, SessionError> {
        if let Some(hello) = self.streams.check(&frame)? {
            if self.streams.is_said_again(hello) {
                return Ok(BrokerEvent::Dropped);
            }
            let lost = self.disconnect();
            self.streams.peer = Some(hello);
            return Ok(BrokerEvent::Connected { hello, lost });
        }
        let Frame { kind, stream_id, payload } = frame;
        match kind {
            FrameType::Open => return self.read_open(stream_id, &payload),
            FrameType::Stdout | FrameType::Stderr | FrameType::Result => {
                return Err(SessionError::Unexpected { kind, stream_id });
            }
            FrameType::Hello | FrameType::Data | FrameType::Credit | FrameType::Cancel => {}
        }
        let Some(stream) = self.streams.find(stream_id)? else { return Ok(BrokerEvent::Dropped) };
        match kind {
            FrameType::Credit => {
                let CreditPayload(bytes) = CreditPayload::decode(&payload)?;
                stream.sending.grant(bytes).map_err(on_stream(stream_id))?;
                Ok(BrokerEvent::Credit { stream_id, bytes })
            }
            FrameType::Cancel if std::mem::replace(&mut stream.cancelled, true) => Ok(BrokerEvent::Dropped),
            FrameType::Cancel => Ok(BrokerEvent::Cancel { stream_id }),
            _ => {
                stream.receiving.consume(payload.len()).map_err(on_stream(stream_id))?;
                Ok(BrokerEvent::Data { stream_id, bytes: payload })
            }
        }
    }

    /// An OPEN that can't be read ends only its own stream: it may come from a newer program that
    /// asks for something this end doesn't know.
    fn read_open(&mut self, stream_id: u32, payload: &[u8]) -> Result<BrokerEvent, SessionError> {
        if stream_id <= self.streams.highest {
            return Err(SessionError::StreamReused { stream_id });
        }
        self.streams.highest = stream_id;
        let open = match messages::decode_open(payload) {
            Ok(open) => open,
            Err(error) => {
                let result = ResultPayload::failed_exec(ExecError::StartFailed, error.to_string());
                return Ok(BrokerEvent::Refused { stream_id, result });
            }
        };
        if matches!(
            open,
            OpenKind::CpGet(messages::CpOpen { recursive: true, .. })
                | OpenKind::CpPut(messages::CpPutOpen { recursive: true, .. })
        ) {
            let result =
                ResultPayload::failed(&open, ExecError::StartFailed, "folder copy requires agent.sock v2");
            return Ok(BrokerEvent::Refused { stream_id, result });
        }
        if self.streams.active.len() >= self.max_streams as usize {
            let message = format!("{} commands or copies are already running", self.max_streams);
            let result = ResultPayload::failed(&open, ExecError::Busy, message);
            return Ok(BrokerEvent::Refused { stream_id, result });
        }
        self.streams.active.insert(stream_id, ServedStream::default());
        Ok(BrokerEvent::Open { stream_id, open })
    }
}

#[cfg(test)]
mod tests;
