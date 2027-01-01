// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Optional, off-by-default JSONL event writer for L0 Lens telemetry on macOS.
//!
//! Pre-opens BOTH `<run_folder>/lens-events.jsonl` (`slots[0]`) and
//! `<run_folder>/lens-events.1.jsonl` (`slots[1]`) (mode `0600`, `O_NOFOLLOW`, `O_CLOEXEC`,
//! `O_NONBLOCK`, regular single-link file verified) once before `guesthouse-pvg-host` enters its
//! Seatbelt sandbox so runtime writes and rotation never need `open`, `rename`, `unlink`, or
//! `fstat` under `<run_folder>`.
//!
//! By default (`RotationMode::Ring2` + 1-second `gpu.present` rollups):
//! - Routine `gpu.present` frames aggregate into compact 1-second rollup rows
//!   (`data.layer == "rollup"`).
//! - Slow spikes (`> 40 ms`), `gpu.vram`, `gpu.fault`, `gpu.queue_stall`, and `vm.pause` pass
//!   through immediately, and VM pause/resume resets the monotonic frame-delta anchor.
//! - A `gpu.fault` or `gpu.queue_stall` comes after the rollup of the frames before it, and a window
//!   that no frame came to end is written once it is over.
//! - When `slots[0]` reaches `max_bytes`, it rotates in place into `slots[1]` using ONLY `flock`,
//!   `lseek`, `pread`, `write`, and `ftruncate`.
//!
//! `RotationMode::StopAtCap` preserves bounded single-file growth stopping at `max_bytes` with
//! `log.reduced` (75% cutoff for raw `gpu.present` when `max_bytes >= 8 MiB`) and `log.full`.

mod event;

use event::format_event;
pub use event::{LensEvent, PipelineCounts, StampedEvent};
pub use guesthouse_lens_l0::{
    DEFAULT_MAX_FILE_BYTES, LENS_EVENTS_FILE, LENS_EVENTS_PREVIOUS_FILE, MAX_EVENT_LINE_BYTES,
    PRESENT_BUDGET_MIN_FILE_BYTES, RotationMode, escape_json, is_unsafe_path_error,
};
use guesthouse_lens_l0::{
    FLOCK_WAIT_LIMIT, FlockGuard, LOG_FULL_KIND, LOG_REDUCED_KIND, PRESENT_KIND, PresentRollup,
    TAIL_INSPECT_BYTES, file_marker_flags, format_host_line, full_line_data, max_full_line_bytes,
    open_safe_slot, range_contains_needle, reduced_line_data, rotate_slots_in_place, seek_end_raw,
    truncate_raw, verify_or_repair_tail_locked, write_all_raw,
};
use std::collections::HashMap;
use std::fs::File;
use std::io::{self, Seek, SeekFrom};
use std::os::fd::AsRawFd;
use std::path::Path;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const VM_PAUSE_NEEDLE: &[u8] = b"\"kind\":\"vm.pause\"";

#[derive(Default)]
struct InodeCoord {
    next_seq: u64,
    damaged: bool,
    truncated_emitted: bool,
    full_emitted: bool,
}

fn inode_table() -> &'static Mutex<HashMap<(u64, u64), InodeCoord>> {
    static TABLE: OnceLock<Mutex<HashMap<(u64, u64), InodeCoord>>> = OnceLock::new();
    TABLE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Host wall-clock timestamp in Unix nanoseconds, clamped to `u64::MAX`.
pub fn now_ns() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_nanos()).unwrap_or(u64::MAX))
}

/// Sleep-inclusive host monotonic timestamp in nanoseconds (`CLOCK_MONOTONIC_RAW`).
pub fn monotonic_raw_ns() -> u64 {
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: `CLOCK_MONOTONIC_RAW` is a valid macOS clock ID and `ts` is writable.
    if unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC_RAW, &raw mut ts) } != 0 {
        return 0;
    }
    (ts.tv_sec.max(0) as u64).saturating_mul(1_000_000_000).saturating_add(ts.tv_nsec.max(0) as u64)
}

/// Sleep-inclusive host monotonic timestamp in milliseconds (`CLOCK_MONOTONIC_RAW`).
pub fn monotonic_raw_ms() -> u64 {
    monotonic_raw_ns() / 1_000_000
}

pub struct LensLog {
    /// Pre-opened `[active (lens-events.jsonl), archive (lens-events.1.jsonl)]` descriptors.
    slots: [File; 2],
    inode: (u64, u64),
    vm_escaped: String,
    pid: u32,
    next_id: u64,
    written_bytes: u64,
    tail_verified: bool,
    marker_scanned: bool,
    max_bytes: u64,
    event_limit: u64,
    high_rate_cap: u64,
    rotation_mode: RotationMode,
    rollup_presents: bool,
    rollup: PresentRollup,
    high_rate_truncated: bool,
    full_emitted: bool,
    damaged: bool,
    warned_error: bool,
}

impl LensLog {
    /// Pre-opens `<run_folder>/lens-events.jsonl` and `<run_folder>/lens-events.1.jsonl` (mode
    /// `0600`, `O_NOFOLLOW`, `O_CLOEXEC`, `O_NONBLOCK`). Defaults to `RotationMode::Ring2` and
    /// 1-second `gpu.present` rollups. Call before Seatbelt locks down file opens in
    /// `guesthouse-pvg-host`.
    pub fn open(run_folder: &Path, vm_name: &str, max_bytes: u64) -> io::Result<Self> {
        Self::open_from_seq(run_folder, vm_name, max_bytes, 1)
    }

    /// Like [`Self::open`], starting event sequence IDs at `start_seq.max(1)`.
    pub fn open_from_seq(
        run_folder: &Path,
        vm_name: &str,
        max_bytes: u64,
        start_seq: u64,
    ) -> io::Result<Self> {
        let active_path = run_folder.join(LENS_EVENTS_FILE);
        let prev_path = run_folder.join(LENS_EVENTS_PREVIOUS_FILE);
        let (mut active, inode, initial_len) = open_safe_slot(&active_path, true)?;
        let (archive, _, _) = open_safe_slot(&prev_path, false)?;

        let mut written_bytes = initial_len;
        let mut tail_verified = written_bytes == 0;
        let mut marker_scanned = written_bytes == 0;
        let mut repaired = false;
        let mut tail_damaged = false;
        let mut marker_seen = false;
        let mut full_seen = false;
        if written_bytes > 0 {
            let outcome = inspect_and_repair_tail(&mut active, max_bytes);
            written_bytes = outcome.len;
            tail_verified = outcome.verified;
            marker_scanned = outcome.marker_scanned;
            repaired = outcome.repaired;
            tail_damaged = outcome.damaged;
            marker_seen = outcome.marker_seen;
            full_seen = outcome.full_seen;
        }
        let vm_escaped = escape_json(vm_name);
        let pid = std::process::id();
        let reserve = max_full_line_bytes(pid, &vm_escaped, max_bytes);
        let event_limit = max_bytes.saturating_sub(reserve);
        let high_rate_cap = default_present_cap(max_bytes);
        let (next_id, high_rate_truncated, full_emitted, damaged) = {
            let mut table = inode_table().lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let entry = table.entry(inode).or_default();
            if repaired {
                entry.damaged = false;
            }
            if tail_damaged {
                entry.damaged = true;
            }
            if marker_seen {
                entry.truncated_emitted = true;
            }
            if full_seen {
                entry.full_emitted = true;
            }
            entry.next_seq = entry.next_seq.max(start_seq.max(1));
            (entry.next_seq, entry.truncated_emitted, entry.full_emitted, entry.damaged)
        };
        Ok(Self {
            slots: [active, archive],
            inode,
            vm_escaped,
            pid,
            next_id,
            written_bytes,
            tail_verified,
            marker_scanned: marker_scanned || (high_rate_truncated && full_emitted),
            max_bytes,
            event_limit,
            high_rate_cap,
            rotation_mode: RotationMode::Ring2,
            rollup_presents: true,
            rollup: PresentRollup::new(),
            high_rate_truncated,
            full_emitted,
            damaged,
            warned_error: false,
        })
    }

    /// Returns the OS `(st_dev, st_ino)` identity of this opened active log file.
    pub fn file_identity(&self) -> (u64, u64) {
        self.inode
    }

    /// Overrides the byte ceiling after which high-rate `gpu.present` events stop in `StopAtCap`
    /// mode so `gpu.vram` and higher-priority diagnostic events retain headroom up to `max_bytes`.
    pub fn with_present_cap(mut self, present_cap: u64) -> Self {
        self.high_rate_cap = present_cap.min(self.max_bytes);
        self
    }

    pub fn with_rotation_mode(mut self, mode: RotationMode) -> Self {
        self.rotation_mode = mode;
        self
    }

    pub fn with_present_rollup(mut self, enabled: bool) -> Self {
        self.rollup_presents = enabled;
        self
    }

    pub fn write_event(&mut self, item: StampedEvent) -> bool {
        self.write_event_with_lock_budget(item, FLOCK_WAIT_LIMIT)
    }

    /// Writes `item` while waiting at most `lock_budget` for the cross-process file lock.
    pub fn write_event_with_lock_budget(&mut self, item: StampedEvent, lock_budget: Duration) -> bool {
        match item.event {
            LensEvent::VmPaused => {
                if self.rollup_presents
                    && let Some(row) = self.rollup.on_pause()
                {
                    let _ = self.write_formatted(
                        row.ts_ns,
                        PRESENT_KIND,
                        &row.to_data_json(),
                        false,
                        lock_budget,
                    );
                }
                let (kind, data) = format_event(item.event);
                self.write_formatted(item.ts_ns, kind, &data, false, lock_budget)
            }
            LensEvent::VmResumed { .. } => {
                if self.rollup_presents {
                    self.rollup.on_resume();
                }
                let (kind, data) = format_event(item.event);
                self.write_formatted(item.ts_ns, kind, &data, false, lock_budget)
            }
            LensEvent::GpuPresent { present_time, .. } if self.rollup_presents => {
                if self.is_stopped(false) {
                    return false;
                }
                // Detect cross-process `vm.pause` rows written directly by `guesthouse-host-mac`
                // (using only `lseek` + `flock` + `pread`) so `prev_frame_mono_ns` is reset BEFORE
                // evaluating the new frame and no false post-resume `> 40 ms` spike is emitted.
                self.sync_cross_process_pause(lock_budget);
                let outcome = self.rollup.on_present(item.ts_ns, present_time);
                let mut ok = true;
                if let Some(row) = outcome.completed_rollup {
                    ok &= self.write_formatted(
                        row.ts_ns,
                        PRESENT_KIND,
                        &row.to_data_json(),
                        false,
                        lock_budget,
                    );
                }
                if outcome.is_spike {
                    let (kind, data) = format_event(item.event);
                    ok &= self.write_formatted(item.ts_ns, kind, &data, false, lock_budget);
                }
                ok
            }
            _ => {
                if matches!(item.event, LensEvent::GpuFault { .. } | LensEvent::GpuQueueStall { .. }) {
                    self.flush_rollup_within(lock_budget);
                }
                let is_high_rate = matches!(item.event, LensEvent::GpuPresent { .. });
                let (kind, data) = format_event(item.event);
                self.write_formatted(item.ts_ns, kind, &data, is_high_rate, lock_budget)
            }
        }
    }

    /// Flushes any accumulated frames in the current partial 1-second rollup window.
    pub fn flush_rollup(&mut self) {
        self.flush_rollup_within(FLOCK_WAIT_LIMIT);
    }

    /// Discards any partial pre-lease rollup state and resets frame-delta tracking so the first
    /// present after activation starts a clean window.
    pub fn reset_rollup(&mut self) {
        let _ = self.rollup.flush();
        self.rollup.on_resume();
    }

    fn flush_rollup_within(&mut self, lock_budget: Duration) {
        if self.rollup_presents
            && let Some(row) = self.rollup.flush()
        {
            let _ = self.write_formatted(row.ts_ns, PRESENT_KIND, &row.to_data_json(), false, lock_budget);
        }
    }

    /// Writes the rollup window if it is over at `now_mono_ns` ([`monotonic_raw_ns`]) and no frame came
    /// to end it, as when the guest stopped drawing.
    pub fn flush_rollup_if_over(&mut self, now_mono_ns: u64) {
        if self.rollup_presents
            && let Some(row) = self.rollup.flush_if_over(now_mono_ns)
        {
            let _ =
                self.write_formatted(row.ts_ns, PRESENT_KIND, &row.to_data_json(), false, FLOCK_WAIT_LIMIT);
        }
    }

    /// Checks whether another process (such as `guesthouse-host-mac`) appended or rotated the
    /// shared log with a `vm.pause` row since `self.written_bytes`, resetting `self.rollup` before
    /// the next frame delta is computed. Uses only descriptor syscalls (`lseek`/`flock`/`pread`).
    fn sync_cross_process_pause(&mut self, lock_budget: Duration) {
        let fd0 = self.slots[0].as_raw_fd();
        let Ok(probed_len) = seek_end_raw(fd0) else {
            return;
        };
        if probed_len == self.written_bytes {
            return;
        }
        let saw_pause = {
            let Ok(_guard) = FlockGuard::acquire_bounded(fd0, lock_budget) else {
                return;
            };
            let Ok(current_len) = seek_end_raw(fd0) else {
                return;
            };
            if current_len == self.written_bytes {
                false
            } else {
                let found = self.tail_saw_vm_pause_locked(self.written_bytes, current_len, lock_budget);
                if current_len == 0 {
                    self.written_bytes = 0;
                    self.tail_verified = true;
                } else if let Ok(clean_len) =
                    verify_or_repair_tail_locked(fd0, current_len, &mut |len| truncate_raw(fd0, len))
                {
                    self.written_bytes = clean_len;
                    self.tail_verified = true;
                }
                found
            }
        };
        if saw_pause {
            if let Some(row) = self.rollup.on_pause() {
                let _ =
                    self.write_formatted(row.ts_ns, PRESENT_KIND, &row.to_data_json(), false, lock_budget);
            }
            self.rollup.on_resume();
        }
    }

    /// Scans cross-process bytes appended since `prev_len` (or the rotated archive tail when
    /// `current_len < prev_len`) for `"kind":"vm.pause"`. Caller MUST hold `flock(slots[0])`.
    fn tail_saw_vm_pause_locked(&self, prev_len: u64, current_len: u64, lock_budget: Duration) -> bool {
        let fd0 = self.slots[0].as_raw_fd();
        if current_len > prev_len {
            let start = prev_len.max(current_len.saturating_sub(TAIL_INSPECT_BYTES));
            return range_contains_needle(fd0, start, current_len, VM_PAUSE_NEEDLE);
        }
        if current_len < prev_len {
            let start0 = current_len.saturating_sub(TAIL_INSPECT_BYTES);
            if range_contains_needle(fd0, start0, current_len, VM_PAUSE_NEEDLE) {
                return true;
            }
            let fd1 = self.slots[1].as_raw_fd();
            if let Ok(_archive_guard) = FlockGuard::acquire_bounded(fd1, lock_budget)
                && let Ok(len1) = seek_end_raw(fd1)
                && len1 > 0
            {
                let start1 = len1.saturating_sub(TAIL_INSPECT_BYTES);
                return range_contains_needle(fd1, start1, len1, VM_PAUSE_NEEDLE);
            }
        }
        false
    }

    fn is_stopped(&self, is_high_rate: bool) -> bool {
        if self.damaged {
            return true;
        }
        match self.rotation_mode {
            RotationMode::Ring2 => false,
            RotationMode::StopAtCap => {
                self.full_emitted
                    || self.written_bytes >= self.max_bytes
                    || (is_high_rate && self.high_rate_truncated)
            }
        }
    }

    fn write_formatted(
        &mut self,
        ts_ns: u64,
        kind: &str,
        data: &str,
        is_high_rate: bool,
        lock_budget: Duration,
    ) -> bool {
        if self.is_stopped(is_high_rate) {
            return false;
        }
        let fd0 = self.slots[0].as_raw_fd();
        self.write_line_with(
            ts_ns,
            kind,
            data,
            is_high_rate,
            lock_budget,
            || FlockGuard::acquire_bounded(fd0, lock_budget),
            |file| file.seek(SeekFrom::End(0)),
            |bytes| write_all_raw(fd0, bytes),
            |len| truncate_raw(fd0, len),
        )
    }

    pub fn write_events(&mut self, events: &[StampedEvent]) {
        for item in events {
            let _ = self.write_event(item.clone());
        }
    }

    /// Drains as many events from `events` as fit before `deadline`, bounding total lock-wait time
    /// across the whole batch (for example during helper shutdown).
    pub fn write_events_until(&mut self, events: &[StampedEvent], deadline: Instant) -> usize {
        let mut written = 0usize;
        for item in events {
            if self.is_stopped(false) {
                break;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            if self.write_event_with_lock_budget(item.clone(), remaining.min(FLOCK_WAIT_LIMIT)) {
                written += 1;
            }
        }
        written
    }

    pub fn written_bytes(&self) -> u64 {
        self.written_bytes
    }

    pub fn next_id(&self) -> u64 {
        self.next_id
    }

    /// Advances or synchronizes the next sequence ID (minimum `1`) when multiple writers in the
    /// same process share a coordinated sequence source across guest restarts.
    pub fn set_next_id(&mut self, next_id: u64) {
        let clamped = next_id.max(1);
        let mut table = inode_table().lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let entry = table.entry(self.inode).or_default();
        entry.next_seq = entry.next_seq.max(clamped);
        self.next_id = entry.next_seq;
    }

    fn sync_shared_state(&mut self) -> (u64, bool, bool, bool) {
        let mut table = inode_table().lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let entry = table.entry(self.inode).or_default();
        entry.next_seq = entry.next_seq.max(self.next_id.max(1));
        self.next_id = entry.next_seq;
        self.damaged |= entry.damaged;
        self.high_rate_truncated |= entry.truncated_emitted;
        self.full_emitted |= entry.full_emitted;
        (self.next_id, self.damaged, self.high_rate_truncated, self.full_emitted)
    }

    fn advance_shared_seq(&mut self, next_seq: u64) {
        let mut table = inode_table().lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let entry = table.entry(self.inode).or_default();
        entry.next_seq = entry.next_seq.max(next_seq);
        self.next_id = entry.next_seq;
    }

    fn mark_shared_damaged(&mut self) {
        self.damaged = true;
        let mut table = inode_table().lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        table.entry(self.inode).or_default().damaged = true;
    }

    fn mark_shared_truncated(&mut self) {
        self.high_rate_truncated = true;
        let mut table = inode_table().lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        table.entry(self.inode).or_default().truncated_emitted = true;
    }

    fn mark_shared_full(&mut self) {
        self.full_emitted = true;
        let mut table = inode_table().lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        table.entry(self.inode).or_default().full_emitted = true;
    }

    fn format_record(&self, id: u64, ts_ns: u64, kind: &str, data_json: &str) -> String {
        format_host_line(self.pid, &self.vm_escaped, id, ts_ns, kind, data_json)
    }

    fn warn_error_once(&mut self, detail: &str) {
        if !self.warned_error {
            self.warned_error = true;
            eprintln!("lens-log: {detail}");
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn write_line_with<G, FL, FS, FW, FT>(
        &mut self,
        ts_ns: u64,
        kind: &str,
        data_json: &str,
        is_high_rate: bool,
        lock_budget: Duration,
        acquire_lock: FL,
        seek_end: FS,
        mut write_raw: FW,
        mut truncate_to: FT,
    ) -> bool
    where
        FL: FnOnce() -> io::Result<G>,
        FS: FnOnce(&mut File) -> io::Result<u64>,
        FW: FnMut(&[u8]) -> Result<(), (usize, io::Error)>,
        FT: FnMut(u64) -> io::Result<()>,
    {
        if self.damaged {
            return false;
        }
        let _guard = match acquire_lock() {
            Ok(guard) => guard,
            Err(error) => {
                self.warn_error_once(&format!("skipping event {kind}: lock unavailable ({error})"));
                return false;
            }
        };
        let (_, damaged, truncated, full) = self.sync_shared_state();
        if damaged || (self.rotation_mode == RotationMode::StopAtCap && (full || (is_high_rate && truncated)))
        {
            return false;
        }
        // Measure the shared file end with `lseek`, not `fstat`: Seatbelt refuses `fstat` on this
        // pre-opened descriptor in `guesthouse-pvg-host`. On error, skip rather than guessing.
        let mut current_len = match seek_end(&mut self.slots[0]) {
            Ok(len) => len,
            Err(error) => {
                self.warn_error_once(&format!("skipping event {kind}: seek end failed ({error})"));
                return false;
            }
        };
        // If another process appended or rotated since our last verified write, check whether the
        // new tail carried a `vm.pause` row (so intervening non-present writes like `gpu.vram`
        // cannot hide a pause before the next frame) and verify the tail ends in '\n'.
        let mut pause_rollup = None;
        if current_len != self.written_bytes {
            if self.rollup_presents
                && self.tail_saw_vm_pause_locked(self.written_bytes, current_len, lock_budget)
            {
                pause_rollup = self.rollup.on_pause();
                self.rollup.on_resume();
            }
            if current_len == 0 {
                self.written_bytes = 0;
                self.tail_verified = true;
            }
        }
        if current_len > 0 && (!self.tail_verified || current_len != self.written_bytes) {
            let fd0 = self.slots[0].as_raw_fd();
            match verify_or_repair_tail_locked(fd0, current_len, &mut truncate_to) {
                Ok(clean_len) => {
                    current_len = clean_len;
                    self.written_bytes = clean_len;
                    self.tail_verified = true;
                }
                Err(error) => {
                    self.warn_error_once(&format!("skipping event {kind}: damaged log tail ({error})"));
                    return false;
                }
            }
        }
        if let Some(row) = pause_rollup {
            let rollup_data = row.to_data_json();
            let _ = self.write_entry_locked(
                row.ts_ns,
                PRESENT_KIND,
                &rollup_data,
                false,
                &mut current_len,
                lock_budget,
                &mut write_raw,
                &mut truncate_to,
            );
        }
        self.write_entry_locked(
            ts_ns,
            kind,
            data_json,
            is_high_rate,
            &mut current_len,
            lock_budget,
            &mut write_raw,
            &mut truncate_to,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn write_entry_locked<FW, FT>(
        &mut self,
        ts_ns: u64,
        kind: &str,
        data_json: &str,
        is_high_rate: bool,
        current_len: &mut u64,
        lock_budget: Duration,
        write_raw: &mut FW,
        truncate_to: &mut FT,
    ) -> bool
    where
        FW: FnMut(&[u8]) -> Result<(), (usize, io::Error)>,
        FT: FnMut(u64) -> io::Result<()>,
    {
        let (id, damaged, truncated, full) = self.sync_shared_state();
        if damaged || (self.rotation_mode == RotationMode::StopAtCap && (full || (is_high_rate && truncated)))
        {
            return false;
        }
        let line = self.format_record(id, ts_ns, kind, data_json);
        if line.len() - 1 > MAX_EVENT_LINE_BYTES {
            self.warn_error_once(&format!(
                "dropping event {kind}: line of {} bytes exceeds {MAX_EVENT_LINE_BYTES}",
                line.len() - 1
            ));
            return false;
        }
        if self.rotation_mode == RotationMode::Ring2 {
            if (line.len() as u64) > self.max_bytes {
                self.warn_error_once(&format!(
                    "dropping event {kind}: line of {} bytes exceeds max_bytes {}",
                    line.len(),
                    self.max_bytes
                ));
                return false;
            }
            if current_len.saturating_add(line.len() as u64) > self.max_bytes {
                let fd0 = self.slots[0].as_raw_fd();
                let fd1 = self.slots[1].as_raw_fd();
                if let Err(error) = rotate_slots_in_place(fd0, fd1, *current_len, lock_budget) {
                    self.warn_error_once(&format!("rotating lens event log failed: {error}"));
                    return false;
                }
                *current_len = 0;
                self.written_bytes = 0;
                self.tail_verified = true;
            }
            let ok = self.commit_line(id, *current_len, line.as_bytes(), write_raw, truncate_to);
            if ok {
                *current_len = self.written_bytes;
            }
            return ok;
        }
        if !self.marker_scanned && *current_len > 0 {
            let fd0 = self.slots[0].as_raw_fd();
            self.marker_scanned = true;
            let (reduced_seen, full_seen) = file_marker_flags(fd0, (*current_len).min(self.max_bytes));
            if reduced_seen {
                self.mark_shared_truncated();
            }
            if full_seen {
                self.mark_shared_full();
                self.written_bytes = *current_len;
                return false;
            }
        }
        if *current_len >= self.event_limit {
            self.emit_full_marker(id, ts_ns, *current_len, write_raw, truncate_to);
            self.mark_shared_full();
            *current_len = self.written_bytes;
            return false;
        }
        if is_high_rate
            && self.high_rate_cap < self.max_bytes
            && (*current_len >= self.high_rate_cap
                || current_len.saturating_add(line.len() as u64) > self.high_rate_cap)
        {
            if !self.high_rate_truncated {
                let emitted = self.emit_reduced_marker(id, ts_ns, *current_len, write_raw, truncate_to);
                if emitted || self.damaged {
                    self.mark_shared_truncated();
                } else if *current_len >= self.event_limit {
                    self.emit_full_marker(id, ts_ns, *current_len, write_raw, truncate_to);
                    self.mark_shared_full();
                }
                *current_len = self.written_bytes;
            }
            return false;
        }
        if current_len.saturating_add(line.len() as u64) > self.event_limit {
            self.emit_full_marker(id, ts_ns, *current_len, write_raw, truncate_to);
            self.mark_shared_full();
            *current_len = self.written_bytes;
            return false;
        }
        let ok = self.commit_line(id, *current_len, line.as_bytes(), write_raw, truncate_to);
        if ok {
            *current_len = self.written_bytes;
        }
        ok
    }

    fn emit_reduced_marker<FW, FT>(
        &mut self,
        id: u64,
        ts_ns: u64,
        current_len: u64,
        write_raw: &mut FW,
        truncate_to: &mut FT,
    ) -> bool
    where
        FW: FnMut(&[u8]) -> Result<(), (usize, io::Error)>,
        FT: FnMut(u64) -> io::Result<()>,
    {
        if current_len > 0 && file_marker_flags(self.slots[0].as_raw_fd(), current_len.min(self.max_bytes)).0
        {
            self.written_bytes = current_len;
            return true;
        }
        let data = reduced_line_data(self.max_bytes);
        let marker = self.format_record(id, ts_ns, LOG_REDUCED_KIND, &data);
        if marker.len() - 1 > MAX_EVENT_LINE_BYTES
            || current_len.saturating_add(marker.len() as u64) > self.event_limit
        {
            return false;
        }
        self.commit_line(id, current_len, marker.as_bytes(), write_raw, truncate_to)
    }

    fn emit_full_marker<FW, FT>(
        &mut self,
        id: u64,
        ts_ns: u64,
        current_len: u64,
        write_raw: &mut FW,
        truncate_to: &mut FT,
    ) -> bool
    where
        FW: FnMut(&[u8]) -> Result<(), (usize, io::Error)>,
        FT: FnMut(u64) -> io::Result<()>,
    {
        if current_len > 0 && file_marker_flags(self.slots[0].as_raw_fd(), current_len.min(self.max_bytes)).1
        {
            self.written_bytes = current_len;
            return false;
        }
        let data = full_line_data(self.max_bytes);
        let marker = self.format_record(id, ts_ns, LOG_FULL_KIND, &data);
        if marker.len() - 1 > MAX_EVENT_LINE_BYTES
            || current_len.saturating_add(marker.len() as u64) > self.max_bytes
        {
            self.written_bytes = current_len;
            return false;
        }
        self.commit_line(id, current_len, marker.as_bytes(), write_raw, truncate_to)
    }

    fn commit_line<FW, FT>(
        &mut self,
        id: u64,
        current_len: u64,
        bytes: &[u8],
        write_raw: &mut FW,
        truncate_to: &mut FT,
    ) -> bool
    where
        FW: FnMut(&[u8]) -> Result<(), (usize, io::Error)>,
        FT: FnMut(u64) -> io::Result<()>,
    {
        match write_raw(bytes) {
            Ok(()) => {
                self.written_bytes = current_len.saturating_add(bytes.len() as u64);
                self.tail_verified = true;
                self.advance_shared_seq(id.saturating_add(1));
                self.warned_error = false;
                true
            }
            Err((partial, error)) => {
                if partial > 0
                    && let Err(trunc_err) = truncate_to(current_len)
                {
                    self.mark_shared_damaged();
                    self.warn_error_once(&format!(
                        "writing event log ({error}); rollback truncate failed ({trunc_err}); halting further writes"
                    ));
                    return false;
                }
                self.warn_error_once(&format!("writing event log: {error}"));
                false
            }
        }
    }
}

impl Drop for LensLog {
    fn drop(&mut self) {
        self.flush_rollup();
    }
}

struct TailInspect {
    len: u64,
    verified: bool,
    marker_scanned: bool,
    repaired: bool,
    damaged: bool,
    marker_seen: bool,
    full_seen: bool,
}

fn inspect_and_repair_tail(file: &mut File, max_bytes: u64) -> TailInspect {
    let fallback_len = file.metadata().map_or(0, |m| m.len());
    let fd = file.as_raw_fd();
    let Ok(_guard) = FlockGuard::acquire_bounded(fd, FLOCK_WAIT_LIMIT) else {
        return TailInspect {
            len: fallback_len,
            verified: false,
            marker_scanned: false,
            repaired: false,
            damaged: false,
            marker_seen: false,
            full_seen: false,
        };
    };
    let Ok(cur_len) = file.seek(SeekFrom::End(0)) else {
        return TailInspect {
            len: fallback_len,
            verified: false,
            marker_scanned: false,
            repaired: false,
            damaged: false,
            marker_seen: false,
            full_seen: false,
        };
    };
    if cur_len == 0 {
        return TailInspect {
            len: 0,
            verified: true,
            marker_scanned: true,
            repaired: false,
            damaged: false,
            marker_seen: false,
            full_seen: false,
        };
    }
    let (clean_len, verified, repaired, damaged) =
        match verify_or_repair_tail_locked(fd, cur_len, &mut |len| truncate_raw(fd, len)) {
            Ok(len) => (len, true, len < cur_len, false),
            Err(_) => (cur_len, false, false, true),
        };
    let (marker_seen, full_seen) =
        if clean_len > 0 { file_marker_flags(fd, clean_len.min(max_bytes)) } else { (false, false) };
    TailInspect { len: clean_len, verified, marker_scanned: true, repaired, damaged, marker_seen, full_seen }
}

fn default_present_cap(max_bytes: u64) -> u64 {
    if max_bytes >= PRESENT_BUDGET_MIN_FILE_BYTES { max_bytes - (max_bytes / 4) } else { max_bytes }
}

#[cfg(test)]
mod tests;
