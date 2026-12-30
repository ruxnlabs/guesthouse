//! Wire protocol for the multi-client `agent.sock` v2 guest channel.

pub mod lens;
pub mod messages;
pub mod wire;

pub use lens::{
    ClockSync, DigestAlloc, DigestFrames, DigestHotspot, DigestVram, FiniteMs, LensDigest, LensMode,
    LensOpen, LensResult, LensSignal, lens_is_omitted,
};
pub use messages::{
    CpResult, ExecError, ExecResult, FEATURE_CP_DIR, FEATURE_EXEC_DESKTOP, FEATURE_EXEC_STDIN,
    FEATURE_EXEC_UNPRIVILEGED, FEATURE_LENS_CAPTURE, FailureReason, Hello, OpenRequest, cli_exit_code,
};
pub use wire::{
    CLIENT_STREAM_ID, DEFAULT_INITIAL_WINDOW, DEFAULT_MAX_STREAMS, Frame, FrameType, HEADER_LEN, MAX_PAYLOAD,
    PROTOCOL_VERSION, STREAM_CONTROL, WireError, read_frame, write_frame,
};
