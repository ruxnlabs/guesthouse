//! Shared portable Host L0 telemetry primitives:
//! - 1-second `gpu.present` rollups with integer fixed-1-decimal formatting & spike pass-through
//! - Pre-jail 2-file ring buffer rotation using only `flock`/`lseek`/`pread`/`write`/`ftruncate`
//! - What a guest's own capture says, marked as the guest's

pub mod ask;
pub mod format;
pub mod gpu_ring;
pub mod guest;
pub mod ring;
pub mod rollup;

pub use ask::{
    AskDepth, AskError, AskSlot, AskState, AskSummary, LENS_ASK_BYTES, LENS_ASK_DEFAULT_TTL_NS,
    LENS_ASK_FILE, LENS_ASK_FLAG_ALWAYS_ON, LENS_ASK_HEADER_BYTES, LENS_ASK_MAGIC, LENS_ASK_MAX_HORIZON_NS,
    LENS_ASK_SLOT_BYTES, LENS_ASK_SLOTS, LENS_ASK_VERSION, decode_ask, encode_ask,
};
pub use format::{
    DEFAULT_MAX_FILE_BYTES, LENS_EVENTS_FILE, LENS_EVENTS_PREVIOUS_FILE, LOG_FULL_KIND, LOG_REDUCED_KIND,
    MAX_EVENT_LINE_BYTES, OWNER_ONLY_MODE, PRESENT_BUDGET_MIN_FILE_BYTES, PRESENT_KIND, escape_json,
    format_host_line, format_tenths_ms, full_line_data, max_full_line_bytes, reduced_line_data,
};
pub use gpu_ring::{
    CLOCK_FLAG_HAS_COUNTER_OFFSET, ClockLine, GPU_HDR_FLAG_KOSM_READY, GPU_HDR_FLAG_LAST_DRAIN_INCOMPLETE,
    GPU_RECORD_CLOCK, GPU_RECORD_ROW, GpuRingBody, GpuRingError, GpuRingHeader, GpuRingRecord,
    KOSM_HOST_LENS_COMMIT, KOSM_HOST_LENS_COMPUTE, KOSM_HOST_LENS_DEEP, KOSM_HOST_LENS_LIGHT,
    KOSM_HOST_LENS_MESH, KOSM_HOST_LENS_OFF, KOSM_HOST_LENS_PART, KOSM_HOST_LENS_PASS,
    KOSM_HOST_LENS_PASS_HELPER, KOSM_HOST_LENS_PASS_MIXED, KOSM_HOST_LENS_PIPE, KOSM_HOST_LENS_PIPE_FAILED,
    KOSM_HOST_LENS_PIPE_WAIT, KOSM_HOST_LENS_RENDER, KOSM_HOST_LENS_SHOW, KOSM_HOST_LENS_SHOWN,
    KOSM_HOST_LENS_SKIP, KOSM_HOST_LENS_SKIP_GROUP, KOSM_HOST_LENS_SKIP_INSTANCE,
    KOSM_HOST_LENS_SKIP_LIBRARY, KOSM_HOST_LENS_SKIP_MULTI, KOSM_HOST_LENS_SKIP_PIPELINE,
    KOSM_HOST_LENS_SKIP_RENDER, KOSM_HOST_LENS_START_ESTIMATED, KOSM_HOST_LENS_SURF,
    KOSM_HOST_LENS_SURF_IMPORTED, KOSM_HOST_LENS_SURF_INFERRED, KOSM_HOST_LENS_SURF_READ,
    KOSM_HOST_LENS_SURF_WRITE, KOSM_HOST_LENS_WAIT, KosmLensRow, LENS_GPU_DEFAULT_CAPACITY, LENS_GPU_FILE,
    LENS_GPU_MAGIC, LENS_GPU_MAX_CAPACITY, LENS_GPU_RECORD_BYTES, LENS_GPU_VERSION, ParsedGpuRing,
    decode_header, encode_header, encode_record, parse_ring_bytes,
};
pub use guest::{digest_line, digest_line_with_events, mark_guest_events};
pub use ring::RotationMode;
#[cfg(unix)]
pub use ring::{
    FLOCK_WAIT_LIMIT, FlockGuard, TAIL_INSPECT_BYTES, clear_nonblock, file_marker_flags,
    is_unsafe_path_error, open_fresh_ring2_slots, open_safe_slot, pread_at_most, pread_exact, pwrite_all_raw,
    range_contains_needle, rotate_own_slots, rotate_slots_in_place, seek_end_raw, seek_start_raw,
    truncate_raw, verify_or_repair_tail_locked, write_all_raw,
};
pub use rollup::{
    DEFAULT_SPIKE_THRESHOLD_NS, MAX_SAMPLES_PER_WINDOW, PresentOutcome, PresentRollup, ROLLUP_WINDOW_NS,
    RollupRow,
};

#[cfg(test)]
mod tests;
