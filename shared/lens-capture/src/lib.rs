//! Portable Lens capture core shared by Windows guest capture and host validators.

pub mod budget;
pub mod correlator;
pub mod digest;
pub mod frames;
pub mod pdb_policy;
pub mod scrub;
pub mod vram;

pub use budget::{
    EventPriority, MAX_EVENT_LINE_BYTES, MAX_LENS_EVENTS_BYTES, event_priority, make_v1_event, pack_events,
    pack_events_with_limits,
};
pub use correlator::{
    CSwitchRecord, CSwitchTracker, CorrelatedHotspot, CpuSample, DEFAULT_SLOW_FRAME_MS, FrameCorrelator,
    FrameProfileReport, FrameWindow, OffCpuSpan,
};
pub use digest::{DigestInput, MAX_DIGEST_BYTES, build_digest, classify_signal, serialized_len};
pub use frames::{
    FrameName, UNKNOWN_FRAME, first_own_frame, is_system_frame, representative_frame, strict_own_frame,
};
pub use pdb_policy::{
    MAX_PDB_PATH_LEN, MAX_PDB_PATHS, PdbPolicyError, validate_pdb_path, validate_pdb_paths,
};
pub use scrub::{REDACTED, scrub_event, scrub_str, scrub_value};
pub use vram::{AllocHotspot, LiveAlloc, VramSummary, VramTracker};
