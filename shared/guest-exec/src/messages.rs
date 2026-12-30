//! What the frames carry: the HELLO's few numbers, an OPEN and a RESULT as JSON, and a CREDIT.
//!
//! An OPEN can hold secrets anywhere in it. Nothing here prints one: `Debug` leaves out every text of
//! it, the names of variables and files too, and an error never quotes the text it is about.

use crate::frame::{FrameType, MAX_PAYLOAD_LEN};
use crate::lens::{LensOpen, LensResult, lens_if_any, lens_is_omitted};
use crate::result::ExecError;
use serde::{Deserialize, Serialize};
use std::fmt;

/// What a HELLO is told apart by. It starts with a byte no UTF-8 text has, so no text can hold one.
pub const HELLO_MAGIC: [u8; 8] = [0xF5, b'G', b'H', b'E', b'X', b'E', b'C', 0x0A];
pub const HELLO_VERSION: u8 = 1;
pub const DEFAULT_MAX_STREAMS: u32 = 32;

/// Its version, the magic, the session's number and the most streams.
pub const HELLO_PAYLOAD_LEN: usize = 1 + HELLO_MAGIC.len() + 8 + 4;

/// The start of a session. The end that opens streams proposes the session's number in its HELLO, and
/// the end that serves them answers with an [echo](Self::echo) of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Hello {
    pub version: u8,
    pub magic: [u8; 8],
    /// Random, and new for each session. In an answer it is the number that was proposed, so an answer
    /// to somebody else, which can still be in the channel, isn't taken for one.
    pub session_id: u64,
    /// The most streams its sender takes at once.
    pub max_streams: u32,
}

impl Hello {
    pub fn new(session_id: u64, max_streams: u32) -> Self {
        Self { version: HELLO_VERSION, magic: HELLO_MAGIC, session_id, max_streams }
    }

    /// The answer to this HELLO, from an end that takes `max_streams` at once.
    pub fn echo(&self, max_streams: u32) -> Self {
        Self::new(self.session_id, max_streams)
    }

    /// Always the same length, and not JSON, so it can be found among bytes that are anything.
    pub fn encode(&self) -> [u8; HELLO_PAYLOAD_LEN] {
        let mut bytes = [0; HELLO_PAYLOAD_LEN];
        bytes[0] = self.version;
        bytes[1..9].copy_from_slice(&self.magic);
        bytes[9..17].copy_from_slice(&self.session_id.to_le_bytes());
        bytes[17..].copy_from_slice(&self.max_streams.to_le_bytes());
        bytes
    }

    pub fn decode(payload: &[u8]) -> Result<Self, MessageError> {
        let malformed = MessageError::Malformed { what: FrameType::Hello };
        let bytes: &[u8; HELLO_PAYLOAD_LEN] = payload.try_into().map_err(|_| malformed)?;
        let (version, rest) = (bytes[0], &bytes[1..]);
        let (magic, rest) = rest.split_first_chunk::<8>().ok_or(malformed)?;
        let (session_id, rest) = rest.split_first_chunk::<8>().ok_or(malformed)?;
        let max_streams = rest.first_chunk::<4>().ok_or(malformed)?;
        if version != HELLO_VERSION || *magic != HELLO_MAGIC {
            return Err(malformed);
        }
        Ok(Self {
            version,
            magic: *magic,
            session_id: u64::from_le_bytes(*session_id),
            max_streams: u32::from_le_bytes(*max_streams),
        })
    }
}

/// What an OPEN asks for.
///
/// A copy is of one file. How a folder's entries would follow each other in the DATA frames isn't
/// settled yet, so version 1 has no message for a folder.
///
/// Its `Debug` shows the kind and what the kind's own `Debug` lets through, which is no text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum OpenKind {
    Exec(ExecOpen),
    /// Copies one file out of the guest.
    CpGet(CpOpen),
    /// Copies one file into the guest.
    CpPut(CpPutOpen),
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecOpen {
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub cwd: Option<String>,
    /// Set on top of the environment the command would have had.
    #[serde(default)]
    pub env: Vec<(String, String)>,
    #[serde(default)]
    pub admin: bool,
    /// Not to be started at all if it would have admin rights, which is so where the guest's user has nothing
    /// less. Only to be relied on with a guest that is known to keep to it, as another leaves it unread.
    #[serde(default, skip_serializing_if = "is_false")]
    pub unprivileged: bool,
    /// With the environment of the desktop session that the guest's user is signed in to, or not at all. `env` counts
    /// before it. Only to be relied on with a guest that is known to keep to it, as another leaves it unread.
    /// Every command has that on Windows.
    #[serde(default, skip_serializing_if = "is_false")]
    pub desktop: bool,
    /// Standard input is streamed in DATA frames (with an empty DATA frame for EOF). Without it, the command
    /// receives immediate EOF. Only to be relied on with a guest that promises `exec_stdin`.
    #[serde(default, skip_serializing_if = "is_false")]
    pub stdin: bool,
    /// The guest stops the command after this long. `None` lets it run.
    #[serde(default)]
    pub timeout_ms: Option<u64>,
    /// Optional Lens capture configuration for `agent.sock` v2. Omitted when absent or `mode: "off"`.
    #[serde(default, skip_serializing_if = "lens_is_omitted")]
    pub lens: Option<LensOpen>,
}

pub(crate) fn is_false(value: &bool) -> bool {
    !value
}

/// Any text a person typed can hold a token or name what is private, so none of it is shown.
pub(crate) struct Redacted;

impl fmt::Debug for Redacted {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<redacted>")
    }
}

/// Says how much there is of each part and never what is in it.
impl fmt::Debug for ExecOpen {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ExecOpen")
            .field("command", &Redacted)
            .field("args", &format_args!("<{} redacted>", self.args.len()))
            .field("cwd", &self.cwd.as_ref().map(|_| Redacted))
            .field("env", &format_args!("<{} redacted>", self.env.len()))
            .field("admin", &self.admin)
            .field("unprivileged", &self.unprivileged)
            .field("desktop", &self.desktop)
            .field("stdin", &self.stdin)
            .field("timeout_ms", &self.timeout_ms)
            .field("lens", &self.lens)
            .finish()
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CpOpen {
    pub path: String,
    /// Copies a directory as an uncompressed PAX tar stream. Requires [`crate::v2::FEATURE_CP_DIR`].
    #[serde(default, skip_serializing_if = "is_false")]
    pub recursive: bool,
}

impl fmt::Debug for CpOpen {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CpOpen").field("path", &Redacted).field("recursive", &self.recursive).finish()
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CpPutOpen {
    pub path: String,
    /// How big the file was when the copy began. The end of the file is the empty DATA, not this.
    #[serde(default)]
    pub size_hint: Option<u64>,
    /// The permission bits the file is to have, if its sender says any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<u32>,
    /// Copies a directory as an uncompressed PAX tar stream. Requires [`crate::v2::FEATURE_CP_DIR`].
    #[serde(default, skip_serializing_if = "is_false")]
    pub recursive: bool,
}

impl fmt::Debug for CpPutOpen {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CpPutOpen")
            .field("path", &Redacted)
            .field("size_hint", &self.size_hint)
            .field("mode", &self.mode)
            .field("recursive", &self.recursive)
            .finish()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MessageError {
    /// Its JSON is longer than a frame can carry.
    TooLarge { what: FrameType, length: usize },
    /// It can't be read. What it said is left out, as that may be a secret.
    Malformed { what: FrameType },
}

impl fmt::Display for MessageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooLarge { what: FrameType::Open, length } => write!(
                f,
                "the command with its arguments and environment takes {length} bytes, and \
                 {MAX_PAYLOAD_LEN} is the most"
            ),
            Self::TooLarge { what, length } => {
                write!(f, "a {what:?} message takes {length} bytes, and {MAX_PAYLOAD_LEN} is the most")
            }
            Self::Malformed { what } => write!(f, "a {what:?} message can't be read"),
        }
    }
}

impl std::error::Error for MessageError {}

/// An OPEN's payload, refused here if no frame can carry it, before anything is sent.
pub fn encode_open(open: &OpenKind) -> Result<Vec<u8>, MessageError> {
    encode_json(FrameType::Open, open)
}

pub fn decode_open(payload: &[u8]) -> Result<OpenKind, MessageError> {
    decode_json(FrameType::Open, payload)
}

pub(crate) fn encode_json(what: FrameType, message: &impl Serialize) -> Result<Vec<u8>, MessageError> {
    let bytes = serde_json::to_vec(message).map_err(|_| MessageError::Malformed { what })?;
    match bytes.len() {
        length if length > MAX_PAYLOAD_LEN => Err(MessageError::TooLarge { what, length }),
        _ => Ok(bytes),
    }
}

/// `serde_json`'s own error quotes the value it stopped at, so it goes no further than here.
fn decode_json<'a, T: Deserialize<'a>>(what: FrameType, payload: &'a [u8]) -> Result<T, MessageError> {
    serde_json::from_slice(payload).map_err(|_| MessageError::Malformed { what })
}

/// How many more bytes may be sent on a stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CreditPayload(pub u32);

impl CreditPayload {
    pub fn encode(self) -> [u8; 4] {
        self.0.to_le_bytes()
    }

    pub fn decode(payload: &[u8]) -> Result<Self, MessageError> {
        let bytes = payload.try_into().map_err(|_| MessageError::Malformed { what: FrameType::Credit })?;
        Ok(Self(u32::from_le_bytes(bytes)))
    }
}

/// How a stream's work ended, as its guest says it. All of it is the guest's word: a `message` or a
/// name in it is shown as plain text and never acted on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ResultPayload {
    Exec(ExecResultPayload),
    Cp(CpResultPayload),
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecResultPayload {
    #[serde(default)]
    pub exit_code: Option<i64>,
    #[serde(default)]
    pub error: Option<ExecError>,
    #[serde(default)]
    pub message: Option<String>,
    #[serde(default)]
    pub duration_ms: u64,
    /// Whether anything the command had started was still running and was ended with it.
    #[serde(default)]
    pub killed_children: bool,
    /// On the heap, as few results have it.
    #[serde(default, flatten, skip_serializing_if = "Option::is_none", deserialize_with = "lens_if_any")]
    pub lens: Option<Box<LensResult>>,
}

/// Typed failure category reported by a guest agent on recursive directory copy so host callers
/// (such as `guesthouse-vm mcp-agent`) preserve limit and policy refusal codes even when the guest
/// refuses before streaming archive entries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CpFailureKind {
    ByteLimit,
    EntryLimit,
    PolicyDenied,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CpResultPayload {
    #[serde(default)]
    pub error: Option<ExecError>,
    #[serde(default)]
    pub message: Option<String>,
    #[serde(default)]
    pub files: u64,
    #[serde(default)]
    pub bytes: u64,
    #[serde(default)]
    pub skipped: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_kind: Option<CpFailureKind>,
}

impl ResultPayload {
    /// The answer to work that wasn't begun or didn't finish, in the kind the OPEN asked for.
    pub fn failed(open: &OpenKind, error: ExecError, message: impl Into<String>) -> Self {
        match open {
            OpenKind::Exec(_) => Self::failed_exec(error, message),
            OpenKind::CpGet(_) | OpenKind::CpPut(_) => Self::Cp(CpResultPayload {
                error: Some(error),
                message: Some(message.into()),
                ..CpResultPayload::default()
            }),
        }
    }

    pub fn failed_exec(error: ExecError, message: impl Into<String>) -> Self {
        Self::Exec(ExecResultPayload {
            error: Some(error),
            message: Some(message.into()),
            ..ExecResultPayload::default()
        })
    }

    pub fn error(&self) -> Option<ExecError> {
        match self {
            Self::Exec(result) => result.error,
            Self::Cp(result) => result.error,
        }
    }

    pub fn encode(&self) -> Result<Vec<u8>, MessageError> {
        encode_json(FrameType::Result, self)
    }

    /// An exit code beside an error is dropped, as nothing ran to its end when there was an error.
    pub fn decode(payload: &[u8]) -> Result<Self, MessageError> {
        let mut result = decode_json(FrameType::Result, payload)?;
        if let Self::Exec(exec) = &mut result
            && exec.error.is_some()
        {
            exec.exit_code = None;
        }
        Ok(result)
    }
}

/// Whether a DATA frame with this payload is the end of its file.
pub fn is_eof_data(payload: &[u8]) -> bool {
    payload.is_empty()
}

#[cfg(test)]
#[path = "messages_tests.rs"]
mod tests;
