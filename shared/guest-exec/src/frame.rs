//! The wire's layout, version 1, which no other module knows.
//!
//! A frame is a header of nine bytes and its payload. All numbers are little-endian:
//!
//! | Bytes | Field |
//! |---|---|
//! | 0 to 3 | the payload's length, at most [`MAX_PAYLOAD_LEN`] |
//! | 4 | the frame's type, a [`FrameType`] |
//! | 5 to 8 | the stream it belongs to, 0 for the connection itself |
//!
//! The channel to a guest is one that outlives the programs at its ends, so a reader can find the
//! rest of an earlier session in it. [`FrameDecoder`] therefore starts by looking for a HELLO, and
//! drops every byte that isn't part of one.
//!
//! A program that died while it wrote its HELLO leaves the start of one, and the next program's HELLO
//! right behind it. The two can look like one whole HELLO, with the start of the second as the first
//! one's numbers. What follows then never makes a header, so the decoder goes back to the second by
//! itself, and its user only sees one HELLO more, whose numbers nobody meant.

use crate::messages::{HELLO_MAGIC, HELLO_PAYLOAD_LEN, HELLO_VERSION, Hello};
use std::fmt;

pub const HEADER_LEN: usize = 9;
pub const MAX_PAYLOAD_LEN: usize = 65_536;
/// The stream of a frame that is about the connection and no stream on it.
pub const CONNECTION_STREAM: u32 = 0;

const TYPE_AT: usize = 4;
const STREAM_AT: usize = 5;
const HELLO_FRAME_LEN: usize = HEADER_LEN + HELLO_PAYLOAD_LEN;
/// The part of a HELLO's frame that is the same in every one: the header, the version and the magic.
const HELLO_FIXED_LEN: usize = HEADER_LEN + 1 + HELLO_MAGIC.len();
const HELLO_FIXED: [u8; HELLO_FIXED_LEN] = hello_fixed();

const fn hello_fixed() -> [u8; HELLO_FIXED_LEN] {
    let mut bytes = [0; HELLO_FIXED_LEN];
    // Its length fits one byte, and its stream is 0, so the rest of the header stays 0.
    const { assert!(HELLO_PAYLOAD_LEN <= 0xFF && CONNECTION_STREAM == 0) };
    bytes[0] = HELLO_PAYLOAD_LEN as u8;
    bytes[TYPE_AT] = FrameType::Hello as u8;
    bytes[HEADER_LEN] = HELLO_VERSION;
    let mut at = 0;
    while at < HELLO_MAGIC.len() {
        bytes[HEADER_LEN + 1 + at] = HELLO_MAGIC[at];
        at += 1;
    }
    bytes
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum FrameType {
    /// Starts a session. The only frame of stream 0.
    Hello = 1,
    /// Opens a stream, with what is to be done on it.
    Open = 2,
    /// Bytes a command wrote to its standard output.
    Stdout = 3,
    /// Bytes a command wrote to its standard error.
    Stderr = 4,
    /// A file's bytes, in either direction. An empty one is the end of the file.
    Data = 5,
    /// How many more bytes the other end may send on this stream.
    Credit = 6,
    /// How the stream's work ended. The last frame of its stream.
    Result = 7,
    /// Asks for the stream's work to be stopped. The RESULT still comes.
    Cancel = 8,
}

impl FrameType {
    fn from_byte(byte: u8) -> Option<Self> {
        Some(match byte {
            1 => Self::Hello,
            2 => Self::Open,
            3 => Self::Stdout,
            4 => Self::Stderr,
            5 => Self::Data,
            6 => Self::Credit,
            7 => Self::Result,
            8 => Self::Cancel,
            _ => return None,
        })
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct Frame {
    pub kind: FrameType,
    pub stream_id: u32,
    pub payload: Vec<u8>,
}

/// Says how long the payload is and never what is in it, as an OPEN's environment can hold secrets.
impl fmt::Debug for Frame {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Frame")
            .field("kind", &self.kind)
            .field("stream_id", &self.stream_id)
            .field("payload_len", &self.payload.len())
            .finish()
    }
}

/// The bytes make no sense as frames, so nothing after them can be trusted. The session is over.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecodeError {
    FrameTooLarge {
        length: u32,
    },
    UnknownType {
        byte: u8,
    },
    /// It has a HELLO's type, and another length or a stream of its own.
    NotAHello,
}

impl fmt::Display for DecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::FrameTooLarge { length } => {
                write!(f, "a frame said it has {length} bytes, and {MAX_PAYLOAD_LEN} is the most")
            }
            Self::UnknownType { byte } => write!(f, "a frame has the unknown type {byte}"),
            Self::NotAHello => f.write_str("a frame says it is a HELLO and isn't laid out as one"),
        }
    }
}

impl std::error::Error for DecodeError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EncodeError {
    PayloadTooLarge { length: usize },
}

impl fmt::Display for EncodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self::PayloadTooLarge { length } = self;
        write!(f, "a payload of {length} bytes is over the {MAX_PAYLOAD_LEN} a frame can carry")
    }
}

impl std::error::Error for EncodeError {}

pub fn encode_frame(kind: FrameType, stream_id: u32, payload: &[u8]) -> Result<Vec<u8>, EncodeError> {
    let length = payload.len();
    if length > MAX_PAYLOAD_LEN {
        return Err(EncodeError::PayloadTooLarge { length });
    }
    let mut bytes = Vec::with_capacity(HEADER_LEN + length);
    // At most `MAX_PAYLOAD_LEN`, so it fits.
    bytes.extend_from_slice(&(length as u32).to_le_bytes());
    bytes.push(kind as u8);
    bytes.extend_from_slice(&stream_id.to_le_bytes());
    bytes.extend_from_slice(payload);
    Ok(bytes)
}

/// A HELLO's frame, which is always small enough to be one.
pub fn encode_hello(hello: &Hello) -> [u8; HELLO_FRAME_LEN] {
    let mut bytes = [0; HELLO_FRAME_LEN];
    bytes[..HELLO_FIXED_LEN].copy_from_slice(&HELLO_FIXED);
    bytes[HEADER_LEN..].copy_from_slice(&hello.encode());
    bytes
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reading {
    /// Everything is dropped until a HELLO.
    UntilHello,
    Header,
    Payload {
        kind: FrameType,
        stream_id: u32,
        length: usize,
    },
    /// Only [`FrameDecoder::reset`] goes on from here.
    Failed(DecodeError),
}

/// Makes frames of bytes that come in pieces of any size. It holds at most one frame and a HELLO,
/// whatever it is given.
#[derive(Clone)]
pub struct FrameDecoder {
    reading: Reading,
    /// The frame that isn't whole yet, or, before a HELLO, what may be the start of one.
    held: Vec<u8>,
    /// The last HELLO, until a good header follows it. Without one, it may have been the start of a
    /// HELLO that was cut off and the start of the real one, which is then looked for in here.
    doubted: Vec<u8>,
    /// What was held when the session was reset, still to be searched for a HELLO.
    again: Vec<u8>,
    again_at: usize,
}

impl fmt::Debug for FrameDecoder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FrameDecoder")
            .field("reading", &self.reading)
            .field("held_len", &self.held_len())
            .finish()
    }
}

impl Default for FrameDecoder {
    fn default() -> Self {
        Self::new()
    }
}

impl FrameDecoder {
    /// One for a channel that may hold anything, which drops all before the first HELLO.
    pub fn new() -> Self {
        Self {
            reading: Reading::UntilHello,
            held: Vec::new(),
            doubted: Vec::new(),
            again: Vec::new(),
            again_at: 0,
        }
    }

    /// One for bytes that are known to start with a frame.
    pub fn at_frame_start() -> Self {
        Self { reading: Reading::Header, ..Self::new() }
    }

    /// The next whole frame. It takes bytes off the front of `input` until there is one, so call it
    /// until it answers `None`, which it does once `input` is empty.
    ///
    /// After an error it answers with that error until [`reset`](Self::reset).
    pub fn next_frame(&mut self, input: &mut &[u8]) -> Result<Option<Frame>, DecodeError> {
        if self.again_at < self.again.len() {
            let again = std::mem::take(&mut self.again);
            let mut rest = &again[self.again_at..];
            let found = self.take_from(&mut rest);
            self.again_at = again.len() - rest.len();
            self.again = again;
            if !matches!(found, Ok(None)) {
                return found;
            }
            (self.again, self.again_at) = (Vec::new(), 0);
        }
        self.take_from(input)
    }

    /// Starts over at the next HELLO. One that began in what is already here is found too, as the
    /// other end may have started its new session in the middle of a frame.
    pub fn reset(&mut self) {
        let mut again = self.doubted.split_off(self.doubted.len().min(1));
        again.append(&mut self.held);
        again.extend_from_slice(&self.again[self.again_at..]);
        *self = Self { again, ..Self::new() };
    }

    /// How many bytes are kept here, which is never more than one frame and a HELLO.
    pub fn held_len(&self) -> usize {
        self.doubted.len() + self.held.len() + self.again.len() - self.again_at
    }

    fn take_from(&mut self, input: &mut &[u8]) -> Result<Option<Frame>, DecodeError> {
        loop {
            match self.reading {
                Reading::Failed(error) => return Err(error),
                Reading::UntilHello => {
                    let Some(frame) = self.find_hello(input) else { return Ok(None) };
                    self.reading = Reading::Header;
                    return Ok(Some(frame));
                }
                Reading::Header => {
                    if !self.fill(HEADER_LEN, input) {
                        return Ok(None);
                    }
                    match read_header(&self.held) {
                        Ok(payload) => {
                            self.held.clear();
                            self.doubted = Vec::new();
                            self.reading = payload;
                        }
                        Err(error) => {
                            let Some(start) = self.start_behind_a_cut_hello() else {
                                self.reading = Reading::Failed(error);
                                return Err(error);
                            };
                            (self.held, self.doubted) = (start, Vec::new());
                            self.reading = Reading::UntilHello;
                        }
                    }
                }
                Reading::Payload { kind, stream_id, length } => {
                    if !self.fill(length, input) {
                        return Ok(None);
                    }
                    self.reading = Reading::Header;
                    let payload = std::mem::take(&mut self.held);
                    if kind == FrameType::Hello {
                        self.doubted = [&HELLO_FIXED[..HEADER_LEN], &payload].concat();
                    }
                    return Ok(Some(Frame { kind, stream_id, payload }));
                }
            }
        }
    }

    /// What there is so far of a HELLO that began among the last one's numbers and goes on in the
    /// header held now, which isn't one. It is always shorter than a HELLO.
    fn start_behind_a_cut_hello(&self) -> Option<Vec<u8>> {
        let bytes = [&self.doubted[..], &self.held].concat();
        let start = (HELLO_FIXED_LEN..self.doubted.len()).find(|start| starts_a_hello(&bytes[*start..]))?;
        Some(bytes[start..].to_vec())
    }

    /// Moves bytes over until `length` are held, and says whether they are. `length` is a header's or
    /// one that `read_header` let through.
    fn fill(&mut self, length: usize, input: &mut &[u8]) -> bool {
        let taken = (length - self.held.len()).min(input.len());
        let (now, later) = input.split_at(taken);
        self.held.extend_from_slice(now);
        *input = later;
        self.held.len() == length
    }

    /// Keeps the longest end of the bytes so far that a HELLO could begin with, so one that starts
    /// inside a false start is still found.
    fn find_hello(&mut self, input: &mut &[u8]) -> Option<Frame> {
        while let Some((&byte, rest)) = input.split_first() {
            *input = rest;
            self.held.push(byte);
            while !starts_a_hello(&self.held) {
                self.held.remove(0);
            }
            if self.held.len() == HELLO_FRAME_LEN {
                let payload = self.held[HEADER_LEN..].to_vec();
                self.doubted = std::mem::take(&mut self.held);
                return Some(Frame { kind: FrameType::Hello, stream_id: CONNECTION_STREAM, payload });
            }
        }
        None
    }
}

/// Whether `bytes`, at most a HELLO's length, is how one could begin. No bytes at all could be.
fn starts_a_hello(bytes: &[u8]) -> bool {
    let fixed = bytes.len().min(HELLO_FIXED_LEN);
    bytes[..fixed] == HELLO_FIXED[..fixed]
}

/// The type, the stream and the payload's length of a header, which is the same in every version. The
/// length is checked here, before any room is made for the payload.
pub(crate) fn read_header_fields(header: &[u8]) -> Result<(FrameType, u32, usize), DecodeError> {
    let number = |at: usize| u32::from_le_bytes([header[at], header[at + 1], header[at + 2], header[at + 3]]);
    let length = number(0);
    if length as usize > MAX_PAYLOAD_LEN {
        return Err(DecodeError::FrameTooLarge { length });
    }
    let byte = header[TYPE_AT];
    let kind = FrameType::from_byte(byte).ok_or(DecodeError::UnknownType { byte })?;
    Ok((kind, number(STREAM_AT), length as usize))
}

fn read_header(header: &[u8]) -> Result<Reading, DecodeError> {
    let (kind, stream_id, length) = read_header_fields(header)?;
    if kind == FrameType::Hello && (stream_id != CONNECTION_STREAM || length != HELLO_PAYLOAD_LEN) {
        return Err(DecodeError::NotAHello);
    }
    Ok(Reading::Payload { kind, stream_id, length })
}

#[cfg(test)]
#[path = "frame_tests.rs"]
mod tests;
