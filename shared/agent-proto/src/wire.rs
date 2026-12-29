use serde::{Serialize, de::DeserializeOwned};
use std::fmt;
use std::io::{self, ErrorKind, Read, Write};

pub const HEADER_LEN: usize = 9;
pub const MAX_PAYLOAD: usize = 65_536;
pub const STREAM_CONTROL: u32 = 0;
pub const CLIENT_STREAM_ID: u32 = 1;
pub const PROTOCOL_VERSION: u32 = 2;
pub const DEFAULT_INITIAL_WINDOW: u32 = 256 * 1024;
pub const DEFAULT_MAX_STREAMS: u32 = 32;

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameType {
    Hello = 1,
    Open = 2,
    Stdout = 3,
    Stderr = 4,
    Data = 5,
    Credit = 6,
    Result = 7,
    Cancel = 8,
}

impl FrameType {
    pub const fn is_flow_controlled(self) -> bool {
        matches!(self, Self::Stdout | Self::Stderr | Self::Data)
    }
}

impl TryFrom<u8> for FrameType {
    type Error = WireError;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            1 => Ok(Self::Hello),
            2 => Ok(Self::Open),
            3 => Ok(Self::Stdout),
            4 => Ok(Self::Stderr),
            5 => Ok(Self::Data),
            6 => Ok(Self::Credit),
            7 => Ok(Self::Result),
            8 => Ok(Self::Cancel),
            other => Err(WireError::UnknownType(other)),
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct Frame {
    pub frame_type: FrameType,
    pub stream_id: u32,
    pub payload: Vec<u8>,
}

impl fmt::Debug for Frame {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Frame")
            .field("frame_type", &self.frame_type)
            .field("stream_id", &self.stream_id)
            .field("payload_len", &self.payload.len())
            .finish()
    }
}

impl Frame {
    pub fn new(frame_type: FrameType, stream_id: u32, payload: Vec<u8>) -> Self {
        Self { frame_type, stream_id, payload }
    }

    pub fn credit(stream_id: u32, bytes: u32) -> Self {
        Self { frame_type: FrameType::Credit, stream_id, payload: bytes.to_le_bytes().to_vec() }
    }

    pub fn credit_bytes(&self) -> Result<u32, WireError> {
        let bytes: [u8; 4] = self
            .payload
            .as_slice()
            .try_into()
            .map_err(|_| WireError::InvalidCreditLength(self.payload.len()))?;
        Ok(u32::from_le_bytes(bytes))
    }

    pub fn cancel(stream_id: u32) -> Self {
        Self { frame_type: FrameType::Cancel, stream_id, payload: Vec::new() }
    }

    pub fn data_eof(stream_id: u32) -> Self {
        Self { frame_type: FrameType::Data, stream_id, payload: Vec::new() }
    }

    pub fn is_eof(&self) -> bool {
        self.frame_type == FrameType::Data && self.payload.is_empty()
    }

    /// True when this frame counts against the stream's byte send window.
    /// Zero-byte DATA frames signal EOF and bypass flow control.
    pub fn consumes_window(&self) -> Option<u32> {
        if self.frame_type.is_flow_controlled() && !self.payload.is_empty() {
            Some(self.payload.len() as u32)
        } else {
            None
        }
    }

    pub fn json<T: Serialize>(frame_type: FrameType, stream_id: u32, value: &T) -> Result<Self, WireError> {
        let payload = serde_json::to_vec(value).map_err(WireError::Json)?;
        if payload.len() > MAX_PAYLOAD {
            return Err(WireError::PayloadTooLarge(payload.len() as u32));
        }
        Ok(Self { frame_type, stream_id, payload })
    }

    pub fn decode_json<T: DeserializeOwned>(&self) -> Result<T, WireError> {
        serde_json::from_slice(&self.payload).map_err(WireError::Json)
    }

    pub fn with_stream_id(mut self, stream_id: u32) -> Self {
        self.stream_id = stream_id;
        self
    }
}

#[derive(Debug)]
pub enum WireError {
    Io(io::Error),
    Eof,
    PayloadTooLarge(u32),
    UnknownType(u8),
    InvalidCreditLength(usize),
    Json(serde_json::Error),
}

impl fmt::Display for WireError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => write!(f, "io error: {err}"),
            Self::Eof => write!(f, "unexpected eof"),
            Self::PayloadTooLarge(len) => write!(f, "payload length {len} exceeds max {MAX_PAYLOAD}"),
            Self::UnknownType(kind) => write!(f, "unknown frame type {kind}"),
            Self::InvalidCreditLength(len) => write!(f, "credit payload length {len}, expected 4"),
            Self::Json(err) => write!(f, "json error: {err}"),
        }
    }
}

impl std::error::Error for WireError {}

impl From<io::Error> for WireError {
    fn from(err: io::Error) -> Self {
        if err.kind() == ErrorKind::UnexpectedEof { Self::Eof } else { Self::Io(err) }
    }
}

/// Reads a single 9-byte little-endian header plus payload.
/// Validates `length <= MAX_PAYLOAD` before allocating the payload buffer.
pub fn read_frame<R: Read + ?Sized>(reader: &mut R) -> Result<Frame, WireError> {
    let mut header = [0u8; HEADER_LEN];
    let mut read = 0;
    while read < HEADER_LEN {
        match reader.read(&mut header[read..]) {
            Ok(0) if read == 0 => return Err(WireError::Eof),
            Ok(0) => return Err(WireError::Io(io::Error::from(ErrorKind::UnexpectedEof))),
            Ok(n) => read += n,
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(err) => return Err(WireError::Io(err)),
        }
    }

    let len = u32::from_le_bytes([header[0], header[1], header[2], header[3]]);
    if len as usize > MAX_PAYLOAD {
        return Err(WireError::PayloadTooLarge(len));
    }
    let frame_type = FrameType::try_from(header[4])?;
    let stream_id = u32::from_le_bytes([header[5], header[6], header[7], header[8]]);

    let mut payload = vec![0u8; len as usize];
    if len > 0 {
        reader.read_exact(&mut payload)?;
    }

    Ok(Frame { frame_type, stream_id, payload })
}

pub fn write_frame<W: Write + ?Sized>(writer: &mut W, frame: &Frame) -> Result<(), WireError> {
    if frame.payload.len() > MAX_PAYLOAD {
        return Err(WireError::PayloadTooLarge(frame.payload.len() as u32));
    }
    let len_bytes = (frame.payload.len() as u32).to_le_bytes();
    let sid_bytes = frame.stream_id.to_le_bytes();
    let header = [
        len_bytes[0],
        len_bytes[1],
        len_bytes[2],
        len_bytes[3],
        frame.frame_type as u8,
        sid_bytes[0],
        sid_bytes[1],
        sid_bytes[2],
        sid_bytes[3],
    ];
    writer.write_all(&header)?;
    if !frame.payload.is_empty() {
        writer.write_all(&frame.payload)?;
    }
    writer.flush()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn encodes_exact_little_endian_header() {
        let frame = Frame::new(FrameType::Stdout, 0x0102_0304, b"hi!".to_vec());
        let mut buf = Vec::new();
        write_frame(&mut buf, &frame).unwrap();
        assert_eq!(buf, vec![3, 0, 0, 0, 3, 4, 3, 2, 1, b'h', b'i', b'!']);
        assert_eq!(read_frame(&mut Cursor::new(&buf)).unwrap(), frame);
    }

    #[test]
    fn max_payload_boundary() {
        let ok = Frame::new(FrameType::Data, 1, vec![0xAB; MAX_PAYLOAD]);
        let mut buf = Vec::new();
        write_frame(&mut buf, &ok).unwrap();
        assert_eq!(read_frame(&mut Cursor::new(&buf)).unwrap().payload.len(), MAX_PAYLOAD);

        let too_big = Frame::new(FrameType::Data, 1, vec![0; MAX_PAYLOAD + 1]);
        assert!(matches!(write_frame(&mut Vec::new(), &too_big), Err(WireError::PayloadTooLarge(65_537))));

        let mut bad_hdr = (MAX_PAYLOAD as u32 + 1).to_le_bytes().to_vec();
        bad_hdr.extend_from_slice(&[FrameType::Data as u8, 1, 0, 0, 0]);
        assert!(matches!(read_frame(&mut Cursor::new(&bad_hdr)), Err(WireError::PayloadTooLarge(65_537))));
    }

    #[test]
    fn rejects_unknown_type_and_bad_credit() {
        let bad_type = [0, 0, 0, 0, 99, 1, 0, 0, 0];
        assert!(matches!(read_frame(&mut Cursor::new(&bad_type)), Err(WireError::UnknownType(99))));

        let bad_credit = Frame::new(FrameType::Credit, 1, vec![1, 2]);
        assert!(matches!(bad_credit.credit_bytes(), Err(WireError::InvalidCreditLength(2))));

        let ok_credit = Frame::credit(7, 65_536);
        assert_eq!(ok_credit.credit_bytes().unwrap(), 65_536);
        assert_eq!(ok_credit.consumes_window(), None);
    }

    #[test]
    fn data_eof_and_window_consumption() {
        let eof = Frame::data_eof(3);
        assert!(eof.is_eof());
        assert_eq!(eof.consumes_window(), None);

        let chunk = Frame::new(FrameType::Data, 3, vec![1, 2, 3, 4]);
        assert!(!chunk.is_eof());
        assert_eq!(chunk.consumes_window(), Some(4));

        assert!(matches!(read_frame(&mut Cursor::new(&[] as &[u8])), Err(WireError::Eof)));
    }

    #[test]
    fn all_frame_type_discriminants_round_trip() {
        let expected = [
            (1, FrameType::Hello),
            (2, FrameType::Open),
            (3, FrameType::Stdout),
            (4, FrameType::Stderr),
            (5, FrameType::Data),
            (6, FrameType::Credit),
            (7, FrameType::Result),
            (8, FrameType::Cancel),
        ];
        for (raw, kind) in expected {
            assert_eq!(kind as u8, raw);
            assert_eq!(FrameType::try_from(raw).unwrap(), kind);
        }
    }

    #[test]
    fn frame_debug_reports_payload_length_without_dumping_bytes() {
        let frame = Frame::new(FrameType::Data, 7, b"SECRET_PAYLOAD".to_vec());
        let formatted = format!("{frame:?}");
        assert!(formatted.contains("payload_len: 14"), "missing payload_len: {formatted}");
        assert!(!formatted.contains("83, 69, 67"), "raw payload bytes leaked: {formatted}");
        assert!(!formatted.contains("SECRET"), "payload text leaked: {formatted}");
    }
}
