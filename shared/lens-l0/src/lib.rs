//! Shared portable Host L0 telemetry primitives:
//! - 1-second `gpu.present` rollups with integer fixed-1-decimal formatting & spike pass-through
//! - Pre-jail 2-file ring buffer rotation using only `flock`/`lseek`/`pread`/`write`/`ftruncate`
//! - What a guest's own capture says, marked as the guest's

pub mod format;
pub mod guest;
pub mod ring;
pub mod rollup;

pub use format::{
    DEFAULT_MAX_FILE_BYTES, LENS_EVENTS_FILE, LENS_EVENTS_PREVIOUS_FILE, LOG_FULL_KIND, LOG_REDUCED_KIND,
    MAX_EVENT_LINE_BYTES, OWNER_ONLY_MODE, PRESENT_BUDGET_MIN_FILE_BYTES, PRESENT_KIND, escape_json,
    format_host_line, format_tenths_ms, full_line_data, max_full_line_bytes, reduced_line_data,
};
pub use guest::{digest_line, mark_guest_events};
pub use ring::RotationMode;
#[cfg(unix)]
pub use ring::{
    FLOCK_WAIT_LIMIT, FlockGuard, TAIL_INSPECT_BYTES, clear_nonblock, file_marker_flags,
    is_unsafe_path_error, open_fresh_ring2_slots, open_safe_slot, pread_exact, range_contains_needle,
    rotate_own_slots, rotate_slots_in_place, seek_end_raw, seek_start_raw, truncate_raw,
    verify_or_repair_tail_locked, write_all_raw,
};
pub use rollup::{
    DEFAULT_SPIKE_THRESHOLD_NS, MAX_SAMPLES_PER_WINDOW, PresentOutcome, PresentRollup, ROLLUP_WINDOW_NS,
    RollupRow,
};

#[cfg(test)]
mod tests;
