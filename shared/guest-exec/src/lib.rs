//! Running a command in a guest, and copying one file in or out, as the host and the guest agree on it.
//!
//! Both ends of the connection build on this crate, and so does the broker between them, so the wire
//! format and the rules are written once. Nothing here calls the system or knows what carries the
//! bytes: a value goes in and a value comes out.
//!
//! - [`frame`] is the wire's layout, and the only module that knows it.
//! - [`messages`] is what the frames carry.
//! - [`credit`] keeps a slow reader from filling anyone's memory.
//! - [`session`] holds the rules of a connection with many streams on it, for each end.
//! - [`v2`] is the JSON protocol of `agent.sock`, version 2, as its guest and its clients speak it.
//! - [`start`] is how a session of that begins, whatever is left of the last one.
//! - [`result`] is how a command ended, and the exit code a person or a script sees.
//! - [`paths`] reads the two sides of a copy, and checks a name that came from a guest.
//! - [`pax`] streams uncompressed PAX `tar` archives for directory copies, with strict path and size bounds.
//! - [`windows_cmd`] writes a Windows command line, and says why a batch file isn't started.

pub mod credit;
pub mod frame;
pub mod lens;
pub mod messages;
pub mod paths;
pub mod pax;
pub mod result;
pub mod session;
pub mod start;
pub mod v2;
pub mod windows_cmd;

pub use credit::{CreditError, CreditReturn, CreditWindow, INITIAL_CREDIT, MAX_OUTSTANDING_CREDIT};
pub use frame::{DecodeError, EncodeError, Frame, FrameDecoder, FrameType, MAX_PAYLOAD_LEN, encode_frame};
pub use lens::{
    ClockSync, DigestAlloc, DigestFrames, DigestHotspot, DigestVram, FiniteMs, LensDigest, LensMode,
    LensOpen, LensResult, LensSignal, VramSource, lens_is_omitted,
};
pub use messages::{
    CpFailureKind, CpOpen, CpPutOpen, CpResultPayload, CreditPayload, DEFAULT_MAX_STREAMS, ExecOpen,
    ExecResultPayload, HELLO_MAGIC, HELLO_VERSION, Hello, MessageError, OpenKind, ResultPayload, encode_open,
};
pub use result::{BoundedStream, CpResult, ExecError, ExecResult, map_cli_exit_code, windows_exit_code};
pub use session::{BrokerEvent, BrokerSession, ClientEvent, ClientSession, LostStream, SessionError};
