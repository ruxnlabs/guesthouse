//! The protocol of `agent.sock`, version 2, for a guest that serves the host's broker and for the
//! broker's clients, with no I/O.
//!
//! The frames are laid out as in [`frame`](crate::frame), and the rules of a stream are those of
//! [`session`](crate::session). What differs is this:
//!
//! - A HELLO is JSON of any length, and has no magic. Only [`start`](crate::start) looks for one among
//!   other bytes, before there is a session. In one, a frame starts where the last one ended.
//! - Only the host starts a session. The guest says nothing before the host's HELLO and answers with
//!   the numbers that hold for both. A second HELLO is the host starting over.
//! - A stream starts with the window that was agreed on and not always with
//!   [`INITIAL_CREDIT`](crate::credit::INITIAL_CREDIT).
//! - A guest takes a stream's number in any order, a CANCEL for one that it never heard of, and a
//!   number again once its stream is over. The broker of today makes use of none of that: it numbers
//!   the streams from 1 on as their OPENs go out, and begins a new session before it gives a number
//!   twice. An agent that ends says of the numbers after the highest one that came that nothing was
//!   started for them.
//! - A CREDIT may come long after its stream is over, however many others ended since: the broker holds
//!   on to it for a client that is slow to read. So one for a stream that isn't open is dropped.
//! - A RESULT doesn't say its kind. Whoever sent the OPEN knows it, and reads the RESULT with
//!   [`decode_exec_result_v2`] or [`decode_cp_result_v2`].
//!
//! As in version 1, an OPEN can hold secrets anywhere in it, so no `Debug` and no error here shows any.

use crate::credit::{CreditWindow, MAX_OUTSTANDING_CREDIT};
use crate::frame::{
    CONNECTION_STREAM, DecodeError, Frame, FrameType, HEADER_LEN, MAX_PAYLOAD_LEN, read_header_fields,
};
use crate::lens::{LensMode, LensOpen, LensResult, lens_if_any, lens_is_omitted};
use crate::messages::{
    CpFailureKind, CpOpen, CpPutOpen, CpResultPayload, CreditPayload, ExecOpen, ExecResultPayload,
    MessageError, OpenKind, Redacted, encode_json, is_false,
};
use crate::result::ExecError;
use crate::session::{SessionError, on_stream};
use serde::de::value::{Error as ValueError, StrDeserializer};
use serde::de::{DeserializeOwned, IntoDeserializer};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, VecDeque};
use std::fmt;

pub const PROTOCOL_VERSION: u32 = 2;
/// The one stream of a client's own connection to `agent.sock`.
pub const CLIENT_STREAM_ID: u32 = 1;
pub const DEFAULT_INITIAL_WINDOW: u32 = 256 * 1024;
pub const DEFAULT_MAX_STREAMS: u32 = 32;
/// What a guest's agent says for the session's number when it has none and asks for one.
pub const NO_SESSION: u64 = 0;
/// The virtio-serial port between the guest and the host's broker.
pub const AGENT_V2_PORT_NAME: &str = "com.ruxn.guesthouse.agent.v2";
/// The broker's socket for its clients, in the machine's run folder.
pub const AGENT_SOCKET_NAME: &str = "agent.sock";

/// A guest that names this in its HELLO keeps to an exec's `unprivileged`. The broker refuses the field for any
/// other, and tells a client that says HELLO before its OPEN which it is.
pub const FEATURE_EXEC_UNPRIVILEGED: &str = "exec_unprivileged";
/// The same for an exec's `desktop`.
pub const FEATURE_EXEC_DESKTOP: &str = "exec_desktop";
/// The same for an exec's `stdin`.
pub const FEATURE_EXEC_STDIN: &str = "exec_stdin";
/// The same for recursive directory copy (`cp_in` / `cp_out` with `recursive: true`).
pub const FEATURE_CP_DIR: &str = "cp_dir";
/// The same for guest-side Lens capture (`lens` field in `exec` OPEN and `clock_sync`/`lens_digest`/
/// `lens_events` in `RESULT`). Only guests with Lens capture support advertise this.
pub const FEATURE_LENS_CAPTURE: &str = "lens_capture";

/// No window is smaller, so a frame of the biggest size always fits one.
const LEAST_WINDOW: u32 = MAX_PAYLOAD_LEN as u32;

/// How many streams that are over are still known, so that DATA that was on its way to them is dropped.
const MOST_RECENTLY_CLOSED: usize = 256;

/// Reads a JSON object. `serde` would take a list for a struct too, by the order of its fields.
fn decode_object<T: DeserializeOwned>(what: FrameType, payload: &[u8]) -> Result<T, MessageError> {
    let length = payload.len();
    if length > MAX_PAYLOAD_LEN {
        return Err(MessageError::TooLarge { what, length });
    }
    if payload.trim_ascii_start().first() != Some(&b'{') {
        return Err(MessageError::Malformed { what });
    }
    // `serde_json`'s own error quotes the value it stopped at, so it goes no further than here.
    serde_json::from_slice(payload).map_err(|_| MessageError::Malformed { what })
}

/// The start of a session, from the host, and the guest's answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HelloV2 {
    pub version: u32,
    #[serde(default)]
    pub features: Vec<String>,
    /// The most streams its sender takes at once.
    pub max_streams: u32,
    /// What each stream starts with, in each direction, without a CREDIT.
    pub initial_window: u32,
    /// The number of the session: any but [`NO_SESSION`] from the host, and the same in the guest's answer. An
    /// older host or guest leaves it out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<u64>,
}

impl HelloV2 {
    /// With all that this version has. A guest that answers with it has to keep to each, and both do.
    pub fn new(max_streams: u32, initial_window: u32) -> Self {
        Self {
            version: PROTOCOL_VERSION,
            features: [
                "exec",
                "cp_in",
                "cp_out",
                FEATURE_EXEC_UNPRIVILEGED,
                FEATURE_EXEC_DESKTOP,
                FEATURE_EXEC_STDIN,
                FEATURE_CP_DIR,
            ]
            .map(str::to_owned)
            .into(),
            max_streams,
            initial_window,
            session: None,
        }
    }

    /// The same for the session with this number.
    pub fn of_session(self, session: Option<u64>) -> Self {
        Self { session, ..self }
    }

    /// Adds a feature name to the advertised list if not already present.
    pub fn with_feature(mut self, feature: impl Into<String>) -> Self {
        let feature = feature.into();
        if !self.has(&feature) {
            self.features.push(feature);
        }
        self
    }

    pub fn encode(&self) -> Result<Vec<u8>, MessageError> {
        encode_json(FrameType::Hello, self)
    }

    /// Refuses another version, and numbers that no stream could work with.
    pub fn decode(payload: &[u8]) -> Result<Self, MessageError> {
        let hello: Self = decode_object(FrameType::Hello, payload)?;
        if hello.version != PROTOCOL_VERSION || hello.max_streams == 0 || hello.initial_window < LEAST_WINDOW
        {
            return Err(MessageError::Malformed { what: FrameType::Hello });
        }
        Ok(hello)
    }

    pub fn has(&self, feature: &str) -> bool {
        self.features.iter().any(|named| named == feature)
    }
}

/// An OPEN as version 2 writes it. The rest of the crate works with an [`OpenKind`].
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum OpenRequestV2 {
    Exec {
        /// The command and its arguments.
        argv: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cwd: Option<String>,
        /// Set on top of the environment the command would have had.
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        env: BTreeMap<String, String>,
        #[serde(default)]
        admin: bool,
        #[serde(default, skip_serializing_if = "is_false")]
        unprivileged: bool,
        /// See [`FEATURE_EXEC_DESKTOP`].
        #[serde(default, skip_serializing_if = "is_false")]
        desktop: bool,
        /// See [`FEATURE_EXEC_STDIN`].
        #[serde(default, skip_serializing_if = "is_false")]
        stdin: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timeout_ms: Option<u64>,
        /// See [`FEATURE_LENS_CAPTURE`].
        #[serde(default, skip_serializing_if = "lens_is_omitted")]
        lens: Option<LensOpen>,
    },
    /// Copies one file or (when `recursive` is true) a PAX tar directory stream into the guest.
    CpIn {
        path: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mode: Option<u32>,
        /// How big the file was when the copy began. The end of the file is the empty DATA, not this.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        size: Option<u64>,
        /// See [`FEATURE_CP_DIR`].
        #[serde(default, skip_serializing_if = "is_false")]
        recursive: bool,
    },
    /// Copies one file or (when `recursive` is true) a PAX tar directory stream out of the guest.
    CpOut {
        path: String,
        /// See [`FEATURE_CP_DIR`].
        #[serde(default, skip_serializing_if = "is_false")]
        recursive: bool,
    },
}

/// Says how much there is of each part and never what is in it.
impl fmt::Debug for OpenRequestV2 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Exec { argv, cwd, env, admin, unprivileged, desktop, stdin, timeout_ms, lens } => f
                .debug_struct("Exec")
                .field("argv", &format_args!("<{} redacted>", argv.len()))
                .field("cwd", &cwd.as_ref().map(|_| Redacted))
                .field("env", &format_args!("<{} redacted>", env.len()))
                .field("admin", admin)
                .field("unprivileged", unprivileged)
                .field("desktop", desktop)
                .field("stdin", stdin)
                .field("timeout_ms", timeout_ms)
                .field("lens", lens)
                .finish(),
            Self::CpIn { path: _, mode, size, recursive } => f
                .debug_struct("CpIn")
                .field("path", &Redacted)
                .field("mode", mode)
                .field("size", size)
                .field("recursive", recursive)
                .finish(),
            Self::CpOut { path: _, recursive } => {
                f.debug_struct("CpOut").field("path", &Redacted).field("recursive", recursive).finish()
            }
        }
    }
}

impl OpenRequestV2 {
    /// A variable that is set twice keeps its last value.
    pub fn from_open_kind(open: &OpenKind) -> Self {
        match open {
            OpenKind::Exec(exec) => Self::Exec {
                argv: std::iter::once(&exec.command).chain(&exec.args).cloned().collect(),
                cwd: exec.cwd.clone(),
                env: exec.env.iter().cloned().collect(),
                admin: exec.admin,
                unprivileged: exec.unprivileged,
                desktop: exec.desktop,
                stdin: exec.stdin,
                timeout_ms: exec.timeout_ms,
                lens: exec.lens.clone().filter(|l| l.mode != LensMode::Off),
            },
            OpenKind::CpPut(put) => Self::CpIn {
                path: put.path.clone(),
                mode: put.mode,
                size: put.size_hint,
                recursive: put.recursive,
            },
            OpenKind::CpGet(get) => Self::CpOut { path: get.path.clone(), recursive: get.recursive },
        }
    }

    /// Refuses an `argv` that names no command.
    pub fn into_open_kind(self) -> Result<OpenKind, MessageError> {
        Ok(match self {
            Self::Exec { argv, cwd, env, admin, unprivileged, desktop, stdin, timeout_ms, lens } => {
                let mut argv = argv.into_iter();
                let command = argv.next().filter(|command| !command.is_empty());
                let command = command.ok_or(MessageError::Malformed { what: FrameType::Open })?;
                let (args, env) = (argv.collect(), env.into_iter().collect());
                OpenKind::Exec(ExecOpen {
                    command,
                    args,
                    cwd,
                    env,
                    admin,
                    unprivileged,
                    desktop,
                    stdin,
                    timeout_ms,
                    lens: lens.filter(|l| l.mode != LensMode::Off),
                })
            }
            Self::CpIn { path, mode, size, recursive } => {
                OpenKind::CpPut(CpPutOpen { path, size_hint: size, mode, recursive })
            }
            Self::CpOut { path, recursive } => OpenKind::CpGet(CpOpen { path, recursive }),
        })
    }
}

/// An OPEN's payload, refused here if no frame can carry it, before anything is sent.
pub fn encode_open_v2(open: &OpenKind) -> Result<Vec<u8>, MessageError> {
    encode_json(FrameType::Open, &OpenRequestV2::from_open_kind(open))
}

pub fn decode_open_v2(payload: &[u8]) -> Result<OpenKind, MessageError> {
    decode_object::<OpenRequestV2>(FrameType::Open, payload)?.into_open_kind()
}

/// Whether version 2 has no name for `error`. A host fails to read a command's RESULT with any other
/// than its five, so there these go out as [`ExecError::StartFailed`] with a `reason`.
fn is_a_reason(error: ExecError) -> bool {
    matches!(
        error,
        ExecError::Busy | ExecError::Cancelled | ExecError::ConnectionLost | ExecError::PermissionDenied
    )
}

#[derive(Serialize)]
struct ExecResultOut<'a> {
    exit_code: Option<i64>,
    /// One of the five that every host reads.
    error: Option<ExecError>,
    /// What the error really was, if it is none of the five.
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<ExecError>,
    duration_ms: u64,
    /// The output went out in frames of its own, so these three are only there for whoever reads the
    /// same shape as `--json` prints.
    stdout: &'a str,
    stderr: &'a str,
    truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    message: Option<&'a str>,
    #[serde(skip_serializing_if = "is_false")]
    killed_children: bool,
    #[serde(flatten, skip_serializing_if = "Option::is_none")]
    lens: Option<&'a LensResult>,
}

/// A command's RESULT. An exit code beside an error is left out, as nothing ran to its end.
pub fn encode_exec_result_v2(result: &ExecResultPayload) -> Result<Vec<u8>, MessageError> {
    let reason = result.error.filter(|error| is_a_reason(*error));
    let out = ExecResultOut {
        exit_code: result.exit_code.filter(|_| result.error.is_none()),
        error: reason.map(|_| ExecError::StartFailed).or(result.error),
        reason,
        duration_ms: result.duration_ms,
        stdout: "",
        stderr: "",
        truncated: false,
        message: result.message.as_deref(),
        killed_children: result.killed_children,
        lens: result.lens.as_deref(),
    };
    encode_json(FrameType::Result, &out)
}

/// A command's RESULT, with the output that an agent may have put in it and not in frames.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DecodedExecResultV2 {
    pub payload: ExecResultPayload,
    pub stdout: String,
    pub stderr: String,
    pub truncated: bool,
}

#[derive(Deserialize)]
struct ExecResultIn {
    #[serde(default)]
    exit_code: Option<i64>,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    reason: Option<String>,
    #[serde(default)]
    duration_ms: u64,
    #[serde(default)]
    stdout: String,
    #[serde(default)]
    stderr: String,
    #[serde(default)]
    truncated: bool,
    #[serde(default)]
    message: Option<String>,
    #[serde(default)]
    killed_children: bool,
    #[serde(default, flatten, deserialize_with = "lens_if_any")]
    lens: Option<Box<LensResult>>,
}

fn error_named(name: &str) -> Option<ExecError> {
    let name: StrDeserializer<'_, ValueError> = name.into_deserializer();
    ExecError::deserialize(name).ok()
}

/// What `error`, `reason` and `message` say together. A reason counts only beside an error, and one
/// this end doesn't know is left out. An error this end doesn't know is one with words of its own, so
/// it becomes [`ExecError::StartFailed`] and its text goes in front of the message.
fn read_error(
    error: Option<String>,
    reason: Option<String>,
    message: Option<String>,
) -> (Option<ExecError>, Option<String>) {
    let Some(text) = error else { return (None, message) };
    let reason = reason.as_deref().and_then(error_named).filter(|reason| is_a_reason(*reason));
    if let Some(known) = error_named(&text) {
        return (Some(reason.unwrap_or(known)), message);
    }
    let said = match message.filter(|message| !message.is_empty()) {
        Some(message) if text.is_empty() => message,
        Some(message) => format!("{text}: {message}"),
        None => text,
    };
    (Some(reason.unwrap_or(ExecError::StartFailed)), Some(said).filter(|said| !said.is_empty()))
}

pub fn decode_exec_result_v2(payload: &[u8]) -> Result<DecodedExecResultV2, MessageError> {
    let said: ExecResultIn = decode_object(FrameType::Result, payload)?;
    let (error, message) = read_error(said.error, said.reason, said.message);
    Ok(DecodedExecResultV2 {
        payload: ExecResultPayload {
            exit_code: said.exit_code.filter(|_| error.is_none()),
            error,
            message,
            duration_ms: said.duration_ms,
            killed_children: said.killed_children,
            lens: said.lens,
        },
        stdout: said.stdout,
        stderr: said.stderr,
        truncated: said.truncated,
    })
}

fn failure_kind_named(name: &str) -> Option<CpFailureKind> {
    let name: StrDeserializer<'_, ValueError> = name.into_deserializer();
    CpFailureKind::deserialize(name).ok()
}

#[derive(Serialize)]
struct CpResultOut<'a> {
    bytes: u64,
    error: Option<ExecError>,
    #[serde(skip_serializing_if = "Option::is_none")]
    message: Option<&'a str>,
    /// Always said, as a reader takes a copy without an error and without this for one file.
    files: u64,
    #[serde(skip_serializing_if = "<[String]>::is_empty")]
    skipped: &'a [String],
    #[serde(skip_serializing_if = "Option::is_none")]
    failure_kind: Option<CpFailureKind>,
}

/// A copy's RESULT. Its `error` may be any text to the host, so it names all of them itself.
pub fn encode_cp_result_v2(result: &CpResultPayload) -> Result<Vec<u8>, MessageError> {
    let out = CpResultOut {
        bytes: result.bytes,
        error: result.error,
        message: result.message.as_deref(),
        files: result.files,
        skipped: &result.skipped,
        failure_kind: result.failure_kind.filter(|_| result.error.is_some()),
    };
    encode_json(FrameType::Result, &out)
}

#[derive(Deserialize)]
struct CpResultIn {
    #[serde(default)]
    bytes: Option<u64>,
    #[serde(default)]
    error: Option<String>,
    /// Only a command's RESULT has one.
    #[serde(default)]
    reason: Option<String>,
    #[serde(default)]
    message: Option<String>,
    #[serde(default)]
    files: Option<u64>,
    #[serde(default)]
    skipped: Vec<String>,
    #[serde(default)]
    failure_kind: Option<String>,
}

/// Reads a copy's RESULT, and a command's that says why there was no copy: the broker answers with one
/// of those whatever was asked for. Without an error it has to say how many bytes there were, so a
/// command's success is never taken for a copy's.
pub fn decode_cp_result_v2(payload: &[u8]) -> Result<CpResultPayload, MessageError> {
    let said: CpResultIn = decode_object(FrameType::Result, payload)?;
    let (error, message) = read_error(said.error, said.reason, said.message);
    if error.is_none() && said.bytes.is_none() {
        return Err(MessageError::Malformed { what: FrameType::Result });
    }
    let failure_kind =
        if error.is_some() { said.failure_kind.as_deref().and_then(failure_kind_named) } else { None };
    Ok(CpResultPayload {
        files: said.files.unwrap_or(u64::from(error.is_none())),
        bytes: said.bytes.unwrap_or(0),
        error,
        message,
        skipped: said.skipped,
        failure_kind,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reading {
    Header,
    Payload {
        kind: FrameType,
        stream_id: u32,
        length: usize,
    },
    /// Only [`V2FrameDecoder::reset`] goes on from here.
    Failed(DecodeError),
}

/// Makes frames of bytes that come in pieces of any size and start with a frame. It holds at most one
/// payload, whatever it is given.
///
/// It only knows the layout. Whether a frame has a place on its stream is for the session to say, but
/// for a HELLO on a stream of its own, which is none in any version.
#[derive(Clone)]
pub struct V2FrameDecoder {
    reading: Reading,
    /// The header or the payload that isn't whole yet.
    held: Vec<u8>,
}

impl fmt::Debug for V2FrameDecoder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("V2FrameDecoder")
            .field("reading", &self.reading)
            .field("held_len", &self.held_len())
            .finish()
    }
}

impl Default for V2FrameDecoder {
    fn default() -> Self {
        Self::new()
    }
}

impl V2FrameDecoder {
    pub fn new() -> Self {
        Self { reading: Reading::Header, held: Vec::new() }
    }

    /// The next whole frame. It takes bytes off the front of `input` until there is one, so call it
    /// until it answers `None`, which it does once `input` is empty.
    ///
    /// After an error it answers with that error until [`reset`](Self::reset).
    pub fn next_frame(&mut self, input: &mut &[u8]) -> Result<Option<Frame>, DecodeError> {
        loop {
            match self.reading {
                Reading::Failed(error) => return Err(error),
                Reading::Header => {
                    if !self.fill(HEADER_LEN, input) {
                        return Ok(None);
                    }
                    self.reading = read_header(&self.held).unwrap_or_else(Reading::Failed);
                    self.held.clear();
                }
                Reading::Payload { kind, stream_id, length } => {
                    if !self.fill(length, input) {
                        return Ok(None);
                    }
                    self.reading = Reading::Header;
                    let payload = std::mem::take(&mut self.held);
                    return Ok(Some(Frame { kind, stream_id, payload }));
                }
            }
        }
    }

    /// Drops what is here and takes the next byte for the start of a frame. Nothing in this version
    /// tells where a frame starts, so this is for a channel that was opened anew.
    pub fn reset(&mut self) {
        *self = Self::new();
    }

    /// How many bytes are kept here, which is never more than one payload.
    pub fn held_len(&self) -> usize {
        self.held.len()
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
}

fn read_header(header: &[u8]) -> Result<Reading, DecodeError> {
    let (kind, stream_id, length) = read_header_fields(header)?;
    if kind == FrameType::Hello && stream_id != CONNECTION_STREAM {
        return Err(DecodeError::NotAHello);
    }
    Ok(Reading::Payload { kind, stream_id, length })
}

/// What a frame from the host meant to the guest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum V2GuestEvent {
    /// The host started a session. Stop the work of the streams in `lost`, as nobody is left to hear
    /// how it ends, and send `reply` once it is over: the numbers of the streams start over with it.
    Connected {
        reply: HelloV2,
        lost: Vec<u32>,
    },
    Open {
        stream_id: u32,
        open: OpenKind,
    },
    /// The stream can't be served and is over already. Send a RESULT with this payload.
    ///
    /// A CANCEL that comes for it is [`Dropped`](Self::Dropped). But the host forgets the stream a while
    /// after that, so whoever still holds the RESULT then has to look out for the CANCEL itself.
    Refused {
        stream_id: u32,
        payload: Vec<u8>,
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
    /// Stop the stream's work, then [`finish`](V2GuestSession::finish) it.
    Cancel {
        stream_id: u32,
    },
    /// Nothing to do: DATA of a stream that ended lately, a second CANCEL, or a CREDIT or a CANCEL for a
    /// stream that isn't open, however long it is over and even if it never was.
    Dropped,
}

#[derive(Debug, Clone)]
struct ServedStream {
    cancelled: bool,
    sending: CreditWindow,
    receiving: CreditWindow,
}

/// What both ends take, once they agreed on it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Limits {
    max_streams: u32,
    window: u32,
}

/// The guest's end of a session with the host's broker. It has nothing to say before the host's HELLO.
///
/// A CREDIT or a CANCEL for a stream that isn't open changes nothing, whenever it comes. DATA does so only
/// if its stream is among the last that ended, and breaks the rules otherwise.
///
/// After an error the session is of no use until [`disconnect`](Self::disconnect), which says what was
/// lost with it.
#[derive(Debug, Clone)]
pub struct V2GuestSession {
    own: Limits,
    agreed: Limits,
    extra_features: Vec<String>,
    peer: Option<HelloV2>,
    active: BTreeMap<u32, ServedStream>,
    /// The streams that ended last, the latest at the back, and at most [`MOST_RECENTLY_CLOSED`]. One
    /// whose number was used again may be in here too, so `active` is looked at first.
    recently_closed: VecDeque<u32>,
    broken: bool,
}

impl V2GuestSession {
    /// The most this end takes. At least one stream, and a window that a frame of the biggest size
    /// fits, but not over [`MAX_OUTSTANDING_CREDIT`].
    pub fn new(max_streams: u32, initial_window: u32) -> Self {
        let window = initial_window.clamp(LEAST_WINDOW, MAX_OUTSTANDING_CREDIT);
        let own = Limits { max_streams: max_streams.max(1), window };
        Self {
            own,
            agreed: own,
            extra_features: Vec::new(),
            peer: None,
            active: BTreeMap::new(),
            recently_closed: VecDeque::new(),
            broken: false,
        }
    }

    /// Configures an additional feature advertised in every HELLO reply across reconnects.
    pub fn with_feature(mut self, feature: impl Into<String>) -> Self {
        let feature = feature.into();
        if !self.extra_features.iter().any(|existing| existing == &feature) {
            self.extra_features.push(feature);
        }
        self
    }

    /// The host's HELLO, once it was here.
    pub fn peer(&self) -> Option<&HelloV2> {
        self.peer.as_ref()
    }

    /// What a stream starts with in each direction. This end's own, as long as there is no session.
    pub fn negotiated_window(&self) -> u32 {
        self.agreed.window
    }

    /// The most streams at once. This end's own, as long as there is no session.
    pub fn negotiated_max_streams(&self) -> u32 {
        self.agreed.max_streams
    }

    pub fn active_streams(&self) -> usize {
        self.active.len()
    }

    /// Takes the credit for `length` bytes of STDOUT, STDERR or DATA, or says that they have to wait.
    pub fn send_output(&mut self, stream_id: u32, length: usize) -> Result<(), SessionError> {
        let stream = self.find(stream_id)?.ok_or(SessionError::UnknownStream { stream_id })?;
        stream.sending.consume(length).map_err(on_stream(stream_id))
    }

    /// How many bytes may go out on the stream now, or `None` once it is over.
    pub fn sending_credit(&self, stream_id: u32) -> Option<u32> {
        self.active.get(&stream_id).map(|stream| stream.sending.left())
    }

    /// Whether to send a CREDIT of `bytes`. Not for a stream that is over.
    pub fn grant(&mut self, stream_id: u32, bytes: u32) -> Result<bool, SessionError> {
        let Some(stream) = self.find(stream_id)? else { return Ok(false) };
        stream.receiving.grant(bytes).map_err(on_stream(stream_id))?;
        Ok(true)
    }

    /// Whether to send the stream's RESULT, which is so exactly once. The stream is over with it.
    pub fn finish(&mut self, stream_id: u32) -> bool {
        let was_active = self.active.remove(&stream_id).is_some();
        if was_active {
            self.remember_closed(stream_id);
        }
        was_active
    }

    /// The connection is gone or broke the rules. The work of every stream named has to stop, and the
    /// next session starts with the host's HELLO.
    pub fn disconnect(&mut self) -> Vec<u32> {
        let extra = self.extra_features.clone();
        let mut fresh = Self::new(self.own.max_streams, self.own.window);
        fresh.extra_features = extra;
        let ended = std::mem::replace(self, fresh);
        ended.active.into_keys().collect()
    }

    pub fn receive(&mut self, frame: Frame) -> Result<V2GuestEvent, SessionError> {
        let event = self.read(frame);
        self.broken |= event.is_err();
        event
    }

    /// The stream, or `None` if it ended lately.
    fn find(&mut self, stream_id: u32) -> Result<Option<&mut ServedStream>, SessionError> {
        let stream = self.active.get_mut(&stream_id);
        if stream.is_none() && !self.recently_closed.contains(&stream_id) {
            return Err(SessionError::UnknownStream { stream_id });
        }
        Ok(stream)
    }

    fn remember_closed(&mut self, stream_id: u32) {
        self.recently_closed.retain(|closed| *closed != stream_id);
        if self.recently_closed.len() == MOST_RECENTLY_CLOSED {
            self.recently_closed.pop_front();
        }
        self.recently_closed.push_back(stream_id);
    }

    fn read(&mut self, frame: Frame) -> Result<V2GuestEvent, SessionError> {
        if self.broken {
            return Err(SessionError::Broken);
        }
        let Frame { kind, stream_id, payload } = frame;
        if (kind == FrameType::Hello) != (stream_id == CONNECTION_STREAM) {
            return Err(SessionError::Unexpected { kind, stream_id });
        }
        if kind == FrameType::Hello {
            return self.read_hello(&payload);
        }
        if self.peer.is_none() {
            return Err(SessionError::NotConnected);
        }
        match kind {
            FrameType::Open => return self.read_open(stream_id, &payload),
            FrameType::Stdout | FrameType::Stderr | FrameType::Result => {
                return Err(SessionError::Unexpected { kind, stream_id });
            }
            // Its client may have left before it sent an OPEN, and this end never heard of the stream.
            FrameType::Cancel if !self.active.contains_key(&stream_id) => return Ok(V2GuestEvent::Dropped),
            // The broker may have kept it back until its stream was long forgotten here. That is no reason
            // to end all the others, but one that can't be read still is.
            FrameType::Credit if !self.active.contains_key(&stream_id) => {
                CreditPayload::decode(&payload)?;
                return Ok(V2GuestEvent::Dropped);
            }
            FrameType::Hello | FrameType::Data | FrameType::Credit | FrameType::Cancel => {}
        }
        let Some(stream) = self.find(stream_id)? else { return Ok(V2GuestEvent::Dropped) };
        match kind {
            FrameType::Credit => {
                let CreditPayload(bytes) = CreditPayload::decode(&payload)?;
                stream.sending.grant(bytes).map_err(on_stream(stream_id))?;
                Ok(V2GuestEvent::Credit { stream_id, bytes })
            }
            FrameType::Cancel if std::mem::replace(&mut stream.cancelled, true) => Ok(V2GuestEvent::Dropped),
            FrameType::Cancel => Ok(V2GuestEvent::Cancel { stream_id }),
            _ => {
                stream.receiving.consume(payload.len()).map_err(on_stream(stream_id))?;
                Ok(V2GuestEvent::Data { stream_id, bytes: payload })
            }
        }
    }

    /// The answer says what both ends take, which the host works out for itself in the same way.
    fn read_hello(&mut self, payload: &[u8]) -> Result<V2GuestEvent, SessionError> {
        let host = HelloV2::decode(payload)?;
        let lost = self.disconnect();
        self.agreed = Limits {
            max_streams: self.own.max_streams.min(host.max_streams).max(1),
            window: self.own.window.min(host.initial_window).max(LEAST_WINDOW),
        };
        let mut reply = HelloV2::new(self.agreed.max_streams, self.agreed.window).of_session(host.session);
        for feature in &self.extra_features {
            reply = reply.with_feature(feature.clone());
        }
        self.peer = Some(host);
        Ok(V2GuestEvent::Connected { reply, lost })
    }

    /// An OPEN that can't be read ends only its own stream: it may come from a newer client that asks
    /// for something this end doesn't know.
    fn read_open(&mut self, stream_id: u32, payload: &[u8]) -> Result<V2GuestEvent, SessionError> {
        if self.active.contains_key(&stream_id) {
            return Err(SessionError::StreamReused { stream_id });
        }
        let open = match decode_open_v2(payload) {
            Ok(open) => open,
            Err(error) => {
                let payload = refusal(None, ExecError::StartFailed, error.to_string())?;
                self.remember_closed(stream_id);
                return Ok(V2GuestEvent::Refused { stream_id, payload });
            }
        };
        let Limits { max_streams, window } = self.agreed;
        if self.active.len() >= max_streams as usize {
            let message = format!("{max_streams} commands or copies are already running");
            let payload = refusal(Some(&open), ExecError::Busy, message)?;
            self.remember_closed(stream_id);
            return Ok(V2GuestEvent::Refused { stream_id, payload });
        }
        let window = CreditWindow::with_initial(window);
        let stream = ServedStream { cancelled: false, sending: window.clone(), receiving: window };
        self.active.insert(stream_id, stream);
        Ok(V2GuestEvent::Open { stream_id, open })
    }
}

/// The RESULT of work that wasn't begun, in the kind the OPEN asked for if that could be read.
fn refusal(open: Option<&OpenKind>, error: ExecError, message: String) -> Result<Vec<u8>, MessageError> {
    let (error, message) = (Some(error), Some(message));
    match open {
        Some(OpenKind::CpGet(_) | OpenKind::CpPut(_)) => {
            encode_cp_result_v2(&CpResultPayload { error, message, ..CpResultPayload::default() })
        }
        Some(OpenKind::Exec(_)) | None => {
            encode_exec_result_v2(&ExecResultPayload { error, message, ..ExecResultPayload::default() })
        }
    }
}

#[cfg(test)]
#[path = "v2_tests.rs"]
mod tests;
