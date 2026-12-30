// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Optional, off-by-default JSONL event writer for L0 Lens telemetry on macOS.
//!
//! Opens `<run_folder>/lens-events.jsonl` (mode `0600`, `O_NOFOLLOW`, `O_CLOEXEC`, regular
//! single-link file verified) once before `guesthouse-pvg-host` enters its Seatbelt sandbox so
//! runtime writes never need `open` or `rename` under `<run_folder>`.
//!
//! Both `guesthouse-pvg-host` (GPU telemetry) and `guesthouse-host-mac` (`vm.pause` and host-side
//! graphics-helper exit events) may append to the same file concurrently. Each record is capped at
//! 4096 UTF-8 bytes (excluding the trailing newline), coordinated via a bounded exclusive `flock`
//! on the open descriptor plus a single `O_APPEND` `write(2)` syscall, and total file growth stops
//! cleanly at `max_bytes` (default 16 MiB) across all writers. For logs at or above 8 MiB,
//! high-rate `gpu.present` rows stop at 75% of the cap (12 MiB of 16 MiB) with a single
//! `log.reduced` notice so `gpu.vram`, faults, queue stalls, cap-exceedance events, and VM pause
//! transitions retain dedicated headroom. Room for one closing `log.full` line is reserved from
//! log open.

use std::collections::HashMap;
use std::fs::{File, OpenOptions, Permissions};
use std::io::{self, ErrorKind, Seek, SeekFrom};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::sync::{Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const LENS_EVENTS_FILE: &str = "lens-events.jsonl";
pub const MAX_EVENT_LINE_BYTES: usize = 4096;
pub const DEFAULT_MAX_FILE_BYTES: u64 = 16 << 20;
/// Logs at or above this size reserve the last 25% of their byte budget for rare diagnostic events.
pub const PRESENT_BUDGET_MIN_FILE_BYTES: u64 = 8 << 20;
const OWNER_ONLY: u32 = 0o600;
const FLOCK_WAIT_LIMIT: Duration = Duration::from_millis(100);
const FLOCK_INITIAL_BACKOFF: Duration = Duration::from_micros(250);
const FLOCK_MAX_BACKOFF: Duration = Duration::from_millis(2);
const TAIL_INSPECT_BYTES: u64 = 64 * 1024;
const PRESENT_KIND: &str = "gpu.present";
const LOG_REDUCED_KIND: &str = "log.reduced";
const LOG_FULL_KIND: &str = "log.full";
const REDUCED_MARKER_NEEDLE: &[u8] = b"\"kind\":\"log.reduced\"";
const LEGACY_TRUNCATED_MARKER_NEEDLE: &[u8] = b"\"layer\":\"truncated\"";
const FULL_MARKER_NEEDLE: &[u8] = b"\"kind\":\"log.full\"";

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

/// Returns `true` when opening the Lens log failed because the target path was not a safe regular
/// single-link file (for example a symlink `ELOOP`, FIFO `ENXIO`, directory `EISDIR`, or hardlink).
pub fn is_unsafe_path_error(err: &io::Error) -> bool {
    err.kind() == ErrorKind::InvalidInput
        || matches!(err.raw_os_error(), Some(libc::ELOOP | libc::ENXIO | libc::EISDIR))
}

/// Real, schema-conformant V1 host GPU and VM lifecycle events observed on macOS.
///
/// Every numeric payload is an integer or boolean, guaranteeing valid JSON without `NaN` or
/// `Infinity` and without V1-prohibited `possible_causes` heuristics.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LensEvent {
    GpuPresent {
        seq: u64,
        /// Host monotonic clock in nanoseconds (`CLOCK_MONOTONIC_RAW`), captured at completion.
        present_time: u64,
        slot: Option<u32>,
        width: u32,
        height: u32,
        zero_copy: bool,
        /// Measured Metal GPU execution time in nanoseconds, or `None` when not GPU-measured.
        gpu_ns: Option<u64>,
    },
    GpuVram {
        /// Metal device `currentAllocatedSize`, or `None` when no Metal device is available.
        used_bytes: Option<u64>,
        /// Enforced VM VRAM cap in bytes, or `None` when no hard VM limit is enforced.
        cap_bytes: Option<u64>,
        /// Metal `recommendedMaxWorkingSetSize` advisory value, distinct from an enforced cap.
        recommended_max_bytes: Option<u64>,
        footprint_bytes: Option<u64>,
        hostmem_bytes: u64,
    },
    /// Emitted only when an actual enforced VRAM cap is exceeded (`used + wanted > cap`).
    VramCapExceeded {
        wanted_bytes: u64,
        used_bytes: u64,
        cap_bytes: u64,
    },
    GpuFault {
        space: Option<u64>,
        stopped: bool,
        reason: &'static str,
        code: Option<i64>,
    },
    GpuQueueStall {
        /// Guest context index when context-scoped, or `None` for host-wide export queues.
        space: Option<u64>,
        /// Queue index when known, or `None` when unavailable at the protocol boundary.
        queue: Option<u32>,
        /// Fence/sequence value when known, or `None` when unavailable.
        fence_value: Option<u64>,
        reason: &'static str,
        slot: Option<u32>,
        timeout_ms: Option<u64>,
    },
    VmPaused,
    VmResumed {
        /// Sleep-inclusive paused duration in milliseconds, or `None` when start time is unknown.
        paused_ms: Option<u64>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StampedEvent {
    pub ts_ns: u64,
    pub event: LensEvent,
}

impl StampedEvent {
    pub fn now(event: LensEvent) -> Self {
        Self { ts_ns: now_ns(), event }
    }
}

pub struct LensLog {
    file: File,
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
    high_rate_truncated: bool,
    full_emitted: bool,
    damaged: bool,
    warned_error: bool,
}

struct FlockGuard {
    fd: libc::c_int,
}

impl FlockGuard {
    fn acquire_bounded(fd: libc::c_int, limit: Duration) -> io::Result<Self> {
        let start = Instant::now();
        let mut backoff = FLOCK_INITIAL_BACKOFF;
        loop {
            // SAFETY: `fd` is an open file descriptor owned by `LensLog` for the duration of the call.
            let rc = unsafe { libc::flock(fd, libc::LOCK_EX | libc::LOCK_NB) };
            if rc == 0 {
                return Ok(Self { fd });
            }
            let err = io::Error::last_os_error();
            match err.kind() {
                ErrorKind::Interrupted => continue,
                ErrorKind::WouldBlock => {
                    let elapsed = start.elapsed();
                    if elapsed >= limit {
                        return Err(err);
                    }
                    let remaining = limit.saturating_sub(elapsed);
                    thread::sleep(backoff.min(remaining));
                    backoff = (backoff * 2).min(FLOCK_MAX_BACKOFF);
                }
                _ => return Err(err),
            }
        }
    }
}

impl Drop for FlockGuard {
    fn drop(&mut self) {
        // SAFETY: `self.fd` is still open while `FlockGuard` lives.
        let _ = unsafe { libc::flock(self.fd, libc::LOCK_UN) };
    }
}

impl LensLog {
    /// Opens `<run_folder>/lens-events.jsonl` (mode `0600`, `O_NOFOLLOW`, `O_CLOEXEC`).
    /// Call before Seatbelt locks down file opens in `guesthouse-pvg-host`.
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
        let path = run_folder.join(LENS_EVENTS_FILE);
        // `O_NONBLOCK` prevents blocking if a hostile FIFO was pre-placed at the path.
        // Opening read+append (`O_RDWR | O_APPEND`) keeps pre-opened descriptor `pread(2)` tail
        // validation working even inside macOS Seatbelt without requiring path reopens.
        let mut file = OpenOptions::new()
            .read(true)
            .create(true)
            .append(true)
            .mode(OWNER_ONLY)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
            .open(&path)?;
        let metadata = file.metadata()?;
        if !metadata.file_type().is_file() || metadata.nlink() != 1 {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                "lens event log path must be a regular file with a single link",
            ));
        }
        // Tighten permissions even when reopening an existing regular file with a looser mode.
        file.set_permissions(Permissions::from_mode(OWNER_ONLY))?;
        clear_nonblock(file.as_raw_fd());
        let inode = (metadata.dev(), metadata.ino());
        let mut written_bytes = metadata.len();
        let mut tail_verified = written_bytes == 0;
        let mut marker_scanned = written_bytes == 0;
        let mut repaired = false;
        let mut tail_damaged = false;
        let mut marker_seen = false;
        let mut full_seen = false;
        if written_bytes > 0 {
            let outcome = inspect_and_repair_tail(&mut file, max_bytes);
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
            file,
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
            high_rate_truncated,
            full_emitted,
            damaged,
            warned_error: false,
        })
    }

    /// Returns the OS `(st_dev, st_ino)` identity of this opened log file.
    pub fn file_identity(&self) -> (u64, u64) {
        self.inode
    }

    /// Overrides the byte ceiling after which high-rate `gpu.present` events stop so `gpu.vram`
    /// and higher-priority diagnostic events retain the remaining budget up to `max_bytes`.
    pub fn with_present_cap(mut self, present_cap: u64) -> Self {
        self.high_rate_cap = present_cap.min(self.max_bytes);
        self
    }

    pub fn write_event(&mut self, item: StampedEvent) -> bool {
        self.write_event_with_lock_budget(item, FLOCK_WAIT_LIMIT)
    }

    /// Writes `item` while waiting at most `lock_budget` for the cross-process file lock.
    pub fn write_event_with_lock_budget(&mut self, item: StampedEvent, lock_budget: Duration) -> bool {
        let is_high_rate = matches!(item.event, LensEvent::GpuPresent { .. });
        if self.damaged
            || self.full_emitted
            || self.written_bytes >= self.max_bytes
            || (is_high_rate && self.high_rate_truncated)
        {
            return false;
        }
        let (kind, data) = format_event(item.event);
        let fd = self.file.as_raw_fd();
        self.write_line_with(
            item.ts_ns,
            kind,
            &data,
            is_high_rate,
            || FlockGuard::acquire_bounded(fd, lock_budget),
            |file| file.seek(SeekFrom::End(0)),
            |bytes| write_all_raw(fd, bytes),
            |len| truncate_raw(fd, len),
        )
    }

    pub fn write_events(&mut self, events: &[StampedEvent]) {
        for &item in events {
            let _ = self.write_event(item);
        }
    }

    /// Drains as many events from `events` as fit before `deadline`, bounding total lock-wait time
    /// across the whole batch (for example during helper shutdown).
    pub fn write_events_until(&mut self, events: &[StampedEvent], deadline: Instant) -> usize {
        let mut written = 0usize;
        for &item in events {
            if self.damaged || self.written_bytes >= self.max_bytes {
                break;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            if self.write_event_with_lock_budget(item, remaining.min(FLOCK_WAIT_LIMIT)) {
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
        format!(
            "{{\"id\":\"h{}-{id}\",\"ts_ns\":{ts_ns},\"guest_ts_ns\":null,\"source\":\"host\",\
             \"vm\":\"{}\",\"kind\":\"{kind}\",\"pid\":null,\"proc\":null,\"data\":{data_json}}}\n",
            self.pid, self.vm_escaped
        )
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
        let (id, damaged, truncated, full) = self.sync_shared_state();
        if damaged || full || (is_high_rate && truncated) {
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
        // Measure the shared file end with `lseek`, not `fstat`: Seatbelt refuses `fstat` on this
        // pre-opened descriptor in `guesthouse-pvg-host`. On error, skip rather than guessing.
        let mut current_len = match seek_end(&mut self.file) {
            Ok(len) => len,
            Err(error) => {
                self.warn_error_once(&format!("skipping event {kind}: seek end failed ({error})"));
                return false;
            }
        };
        // If another process appended since our last verified write (or open-time inspection could
        // not acquire the lock), verify the shared tail ends in '\n' before appending.
        if current_len > 0 && (!self.tail_verified || current_len != self.written_bytes) {
            let fd = self.file.as_raw_fd();
            match verify_or_repair_tail_locked(fd, current_len, &mut truncate_to) {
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
        if !self.marker_scanned && current_len > 0 {
            let fd = self.file.as_raw_fd();
            self.marker_scanned = true;
            let (reduced_seen, full_seen) = file_marker_flags(fd, current_len.min(self.max_bytes));
            if reduced_seen {
                self.mark_shared_truncated();
            }
            if full_seen {
                self.mark_shared_full();
                self.written_bytes = current_len;
                return false;
            }
        }
        if current_len >= self.event_limit {
            self.emit_full_marker(id, ts_ns, current_len, &mut write_raw, &mut truncate_to);
            self.mark_shared_full();
            return false;
        }
        if is_high_rate
            && self.high_rate_cap < self.max_bytes
            && (current_len >= self.high_rate_cap
                || current_len.saturating_add(line.len() as u64) > self.high_rate_cap)
        {
            if !self.high_rate_truncated {
                let emitted =
                    self.emit_reduced_marker(id, ts_ns, current_len, &mut write_raw, &mut truncate_to);
                if emitted || self.damaged {
                    self.mark_shared_truncated();
                } else if current_len >= self.event_limit {
                    self.emit_full_marker(id, ts_ns, current_len, &mut write_raw, &mut truncate_to);
                    self.mark_shared_full();
                }
            }
            return false;
        }
        if current_len.saturating_add(line.len() as u64) > self.event_limit {
            self.emit_full_marker(id, ts_ns, current_len, &mut write_raw, &mut truncate_to);
            self.mark_shared_full();
            return false;
        }
        self.commit_line(id, current_len, line.as_bytes(), &mut write_raw, &mut truncate_to)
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
        let data = format!("{{\"left_out\":[\"{PRESENT_KIND}\"],\"max_bytes\":{}}}", self.max_bytes);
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
        let data = format!("{{\"max_bytes\":{}}}", self.max_bytes);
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
                    // Stop appending on this file rather than gluing or terminating an unknown
                    // partial JSON/UTF-8 fragment.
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

struct TailInspect {
    len: u64,
    verified: bool,
    marker_scanned: bool,
    repaired: bool,
    damaged: bool,
    marker_seen: bool,
    full_seen: bool,
}

fn pread_exact(fd: libc::c_int, mut offset: u64, mut buf: &mut [u8]) -> io::Result<()> {
    while !buf.is_empty() {
        let off = libc::off_t::try_from(offset)
            .map_err(|_| io::Error::new(ErrorKind::InvalidInput, "offset exceeds off_t"))?;
        // SAFETY: `buf` points to `buf.len()` writable bytes for the duration of `pread`.
        let n = unsafe { libc::pread(fd, buf.as_mut_ptr().cast(), buf.len(), off) };
        if n > 0 {
            let read = n as usize;
            offset = offset.saturating_add(read as u64);
            buf = &mut buf[read..];
        } else if n == 0 {
            return Err(io::Error::new(ErrorKind::UnexpectedEof, "unexpected EOF in pread"));
        } else {
            let err = io::Error::last_os_error();
            if err.kind() != ErrorKind::Interrupted {
                return Err(err);
            }
        }
    }
    Ok(())
}

/// Verifies under `flock` that byte `current_len - 1` is `'\n'`. If another process left an
/// incomplete trailing fragment, trims back to the last complete newline or returns `Err` if
/// repair fails so no writer concatenates onto a partial JSON row.
fn verify_or_repair_tail_locked<FT>(
    fd: libc::c_int,
    current_len: u64,
    truncate_to: &mut FT,
) -> io::Result<u64>
where
    FT: FnMut(u64) -> io::Result<()>,
{
    let mut last = [0u8; 1];
    pread_exact(fd, current_len - 1, &mut last)?;
    if last[0] == b'\n' {
        return Ok(current_len);
    }
    let read_len = current_len.min(TAIL_INSPECT_BYTES) as usize;
    let start = current_len - read_len as u64;
    let mut buf = vec![0u8; read_len];
    pread_exact(fd, start, &mut buf)?;
    let clean_len = if let Some(last_nl) = buf.iter().rposition(|&b| b == b'\n') {
        start + last_nl as u64 + 1
    } else if start == 0 {
        0
    } else {
        return Err(io::Error::new(ErrorKind::InvalidData, "incomplete tail exceeds inspect window"));
    };
    truncate_to(clean_len)?;
    Ok(clean_len)
}

/// Scans `[0, scan_len)` in bounded chunks via `pread` for an existing high-rate truncation
/// notice so helper restarts never emit duplicates even after > 64 KiB of later diagnostics.
fn file_marker_flags(fd: libc::c_int, scan_len: u64) -> (bool, bool) {
    let max_needle =
        REDUCED_MARKER_NEEDLE.len().max(LEGACY_TRUNCATED_MARKER_NEEDLE.len()).max(FULL_MARKER_NEEDLE.len());
    let overlap = max_needle.saturating_sub(1);
    let mut reduced_seen = false;
    let mut full_seen = false;
    let mut offset = 0u64;
    let mut buf = vec![0u8; TAIL_INSPECT_BYTES as usize];
    while offset < scan_len {
        let chunk = (scan_len - offset).min(TAIL_INSPECT_BYTES) as usize;
        if pread_exact(fd, offset, &mut buf[..chunk]).is_err() {
            return (reduced_seen, full_seen);
        }
        let slice = &buf[..chunk];
        if !reduced_seen
            && (slice.windows(REDUCED_MARKER_NEEDLE.len()).any(|w| w == REDUCED_MARKER_NEEDLE)
                || slice
                    .windows(LEGACY_TRUNCATED_MARKER_NEEDLE.len())
                    .any(|w| w == LEGACY_TRUNCATED_MARKER_NEEDLE))
        {
            reduced_seen = true;
        }
        if !full_seen && slice.windows(FULL_MARKER_NEEDLE.len()).any(|w| w == FULL_MARKER_NEEDLE) {
            full_seen = true;
        }
        if reduced_seen && full_seen {
            break;
        }
        let next = offset.saturating_add(chunk as u64);
        if next >= scan_len {
            break;
        }
        offset = next.saturating_sub(overlap as u64);
    }
    (reduced_seen, full_seen)
}

fn max_full_line_bytes(pid: u32, vm_escaped: &str, max_bytes: u64) -> u64 {
    format!(
        "{{\"id\":\"h{pid}-{}\",\"ts_ns\":{},\"guest_ts_ns\":null,\"source\":\"host\",\
         \"vm\":\"{vm_escaped}\",\"kind\":\"{LOG_FULL_KIND}\",\"pid\":null,\"proc\":null,\
         \"data\":{{\"max_bytes\":{max_bytes}}}}}\n",
        u64::MAX,
        u64::MAX,
    )
    .len() as u64
}

/// Inspects the existing log under `flock` on open: repairs any incomplete trailing fragment and
/// checks whether `log.reduced` (or legacy `layer:"truncated"`) or `log.full` already exists.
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

fn clear_nonblock(fd: libc::c_int) {
    // SAFETY: `fd` is a verified open regular file descriptor owned by this process.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags >= 0 && (flags & libc::O_NONBLOCK) != 0 {
        // SAFETY: clears `O_NONBLOCK` on the verified regular file descriptor.
        let _ = unsafe { libc::fcntl(fd, libc::F_SETFL, flags & !libc::O_NONBLOCK) };
    }
}

/// Writes `buf` to an `O_APPEND` descriptor, issuing a single `write(2)` syscall in the common
/// case (`<= 4097` bytes) and retrying `EINTR` or rare short writes under the caller's `flock`.
/// Returns `(bytes_written_before_failure, error)` on failure so the caller can roll back.
fn write_all_raw(fd: libc::c_int, buf: &[u8]) -> Result<(), (usize, io::Error)> {
    let mut written_total = 0usize;
    while written_total < buf.len() {
        let slice = &buf[written_total..];
        // SAFETY: `slice` points to `slice.len()` readable bytes for the duration of the syscall.
        let written = unsafe { libc::write(fd, slice.as_ptr().cast(), slice.len()) };
        if written > 0 {
            written_total += written as usize;
        } else if written == 0 {
            return Err((written_total, io::Error::new(ErrorKind::WriteZero, "write returned 0 bytes")));
        } else {
            let err = io::Error::last_os_error();
            if err.kind() != ErrorKind::Interrupted {
                return Err((written_total, err));
            }
        }
    }
    Ok(())
}

fn truncate_raw(fd: libc::c_int, len: u64) -> io::Result<()> {
    let off = libc::off_t::try_from(len)
        .map_err(|_| io::Error::new(ErrorKind::InvalidInput, "file length exceeds off_t"))?;
    // SAFETY: `fd` is an open writable file descriptor owned by `LensLog` under exclusive `flock`.
    if unsafe { libc::ftruncate(fd, off) } == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
}

fn opt_u64(value: Option<u64>) -> String {
    value.map_or_else(|| "null".to_owned(), |v| v.to_string())
}

fn format_event(event: LensEvent) -> (&'static str, String) {
    match event {
        LensEvent::GpuPresent { seq, present_time, slot, width, height, zero_copy, gpu_ns } => {
            let slot_json = slot.map_or_else(|| "null".to_owned(), |s| s.to_string());
            let gpu_ns_json = opt_u64(gpu_ns);
            (
                "gpu.present",
                format!(
                    "{{\"layer\":\"frame_done\",\"seq\":{seq},\"present_time\":{present_time},\
                     \"slot\":{slot_json},\"width\":{width},\"height\":{height},\
                     \"zero_copy\":{zero_copy},\"gpu_ns\":{gpu_ns_json}}}"
                ),
            )
        }
        LensEvent::GpuVram {
            used_bytes,
            cap_bytes,
            recommended_max_bytes,
            footprint_bytes,
            hostmem_bytes,
        } => {
            let used_json = opt_u64(used_bytes);
            let cap_json = opt_u64(cap_bytes);
            let rec_json = opt_u64(recommended_max_bytes);
            let fp_json = opt_u64(footprint_bytes);
            (
                "gpu.vram",
                format!(
                    "{{\"used_bytes\":{used_json},\"cap_bytes\":{cap_json},\
                     \"recommended_max_bytes\":{rec_json},\"footprint_bytes\":{fp_json},\
                     \"hostmem_bytes\":{hostmem_bytes}}}"
                ),
            )
        }
        LensEvent::VramCapExceeded { wanted_bytes, used_bytes, cap_bytes } => (
            "gpu.vram",
            format!(
                "{{\"cap_exceeded\":true,\"wanted_bytes\":{wanted_bytes},\
                 \"used_bytes\":{used_bytes},\"cap_bytes\":{cap_bytes}}}"
            ),
        ),
        LensEvent::GpuFault { space, stopped, reason, code } => {
            let space_json = opt_u64(space);
            let reason_esc = escape_json(reason);
            let data = match code {
                Some(c) => {
                    format!(
                        "{{\"space\":{space_json},\"stopped\":{stopped},\"reason\":\"{reason_esc}\",\"code\":{c}}}"
                    )
                }
                None => {
                    format!("{{\"space\":{space_json},\"stopped\":{stopped},\"reason\":\"{reason_esc}\"}}")
                }
            };
            ("gpu.fault", data)
        }
        LensEvent::GpuQueueStall { space, queue, fence_value, reason, slot, timeout_ms } => {
            let queue_json = queue.map_or_else(|| "null".to_owned(), |q| q.to_string());
            let fence_json = opt_u64(fence_value);
            let reason_esc = escape_json(reason);
            let mut data =
                format!("{{\"queue\":{queue_json},\"fence_value\":{fence_json},\"reason\":\"{reason_esc}\"");
            if let Some(id) = space {
                use std::fmt::Write as _;
                let _ = write!(&mut data, ",\"space\":{id}");
            }
            if let Some(s) = slot {
                use std::fmt::Write as _;
                let _ = write!(&mut data, ",\"slot\":{s}");
            }
            if let Some(ms) = timeout_ms {
                use std::fmt::Write as _;
                let _ = write!(&mut data, ",\"timeout_ms\":{ms}");
            }
            data.push('}');
            ("gpu.queue_stall", data)
        }
        LensEvent::VmPaused => ("vm.pause", "{\"state\":\"paused\"}".to_owned()),
        LensEvent::VmResumed { paused_ms } => {
            let paused_json = opt_u64(paused_ms);
            ("vm.pause", format!("{{\"state\":\"resumed\",\"paused_ms\":{paused_json}}}"))
        }
    }
}

pub fn escape_json(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                use std::fmt::Write as _;
                let _ = write!(&mut out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests;
