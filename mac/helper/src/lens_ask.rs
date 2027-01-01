// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Pre-Seatbelt descriptors and cross-process clients for Interface 2 (`lens-ask` and
//! `lens-gpu.bin`) on macOS.

use crate::lens_log::{monotonic_raw_ns, now_ns};
pub use guesthouse_lens_l0::{
    AskDepth, AskError, AskSummary, CLOCK_FLAG_HAS_COUNTER_OFFSET, ClockLine, GPU_HDR_FLAG_KOSM_READY,
    GPU_HDR_FLAG_LAST_DRAIN_INCOMPLETE, GpuRingBody, GpuRingError, GpuRingHeader, GpuRingRecord,
    KOSM_HOST_LENS_COMMIT, KOSM_HOST_LENS_COMPUTE, KOSM_HOST_LENS_DEEP, KOSM_HOST_LENS_LIGHT,
    KOSM_HOST_LENS_MESH, KOSM_HOST_LENS_OFF, KOSM_HOST_LENS_PART, KOSM_HOST_LENS_PASS,
    KOSM_HOST_LENS_PASS_HELPER, KOSM_HOST_LENS_PASS_MIXED, KOSM_HOST_LENS_PIPE, KOSM_HOST_LENS_PIPE_FAILED,
    KOSM_HOST_LENS_PIPE_WAIT, KOSM_HOST_LENS_RENDER, KOSM_HOST_LENS_SHOW, KOSM_HOST_LENS_SHOWN,
    KOSM_HOST_LENS_SKIP, KOSM_HOST_LENS_SKIP_GROUP, KOSM_HOST_LENS_SKIP_INSTANCE,
    KOSM_HOST_LENS_SKIP_LIBRARY, KOSM_HOST_LENS_SKIP_MULTI, KOSM_HOST_LENS_SKIP_PIPELINE,
    KOSM_HOST_LENS_SKIP_RENDER, KOSM_HOST_LENS_SURF, KOSM_HOST_LENS_SURF_IMPORTED,
    KOSM_HOST_LENS_SURF_INFERRED, KOSM_HOST_LENS_SURF_READ, KOSM_HOST_LENS_SURF_WRITE, KOSM_HOST_LENS_WAIT,
    KosmLensRow, LENS_ASK_FILE, LENS_GPU_DEFAULT_CAPACITY, LENS_GPU_FILE, ParsedGpuRing,
};
use guesthouse_lens_l0::{
    AskSlot, AskState, FLOCK_WAIT_LIMIT, FlockGuard, LENS_ASK_BYTES, LENS_ASK_DEFAULT_TTL_NS,
    LENS_GPU_MAX_CAPACITY, LENS_GPU_RECORD_BYTES, clear_nonblock, decode_ask, decode_header, encode_ask,
    encode_header, encode_record, open_safe_slot, parse_ring_bytes, pread_at_most, pwrite_all_raw,
    truncate_raw,
};
use std::fs::{File, OpenOptions};
use std::io::{self, ErrorKind};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// How often an active `LensAskLease` renews its slot while `exec --lens` runs.
pub const LENS_ASK_RENEW_INTERVAL: Duration = Duration::from_millis(1500);
/// Maximum retries when taking a lock-free snapshot of `lens-gpu.bin` while the helper writes.
const MAX_SNAPSHOT_RETRIES: usize = 6;
/// Poll interval when waiting for helper start/end handshake in `lens-gpu.bin`'s 128-byte header.
const HANDSHAKE_POLL_INTERVAL: Duration = Duration::from_millis(5);

#[repr(C)]
#[derive(Clone, Copy)]
struct MachTimebaseInfo {
    numer: u32,
    denom: u32,
}

unsafe extern "C" {
    fn mach_absolute_time() -> u64;
    fn mach_timebase_info(info: *mut MachTimebaseInfo) -> libc::c_int;
}

/// Returns `(numer, denom)` for converting `mach_absolute_time()` ticks to nanoseconds.
pub fn mach_timebase() -> (u32, u32) {
    static TIMEBASE: OnceLock<(u32, u32)> = OnceLock::new();
    *TIMEBASE.get_or_init(|| {
        let mut info = MachTimebaseInfo { numer: 1, denom: 1 };
        // SAFETY: `info` is valid writable storage matching Darwin `mach_timebase_info_data_t`.
        let rc = unsafe { mach_timebase_info(&raw mut info) };
        if rc == 0 && info.numer > 0 && info.denom > 0 { (info.numer, info.denom) } else { (1, 1) }
    })
}

/// Current `mach_absolute_time()` scaled to nanoseconds, matching `libkosm_host`'s `kh_now_ns`.
pub fn mach_now_ns() -> u64 {
    let (numer, denom) = mach_timebase();
    // SAFETY: `mach_absolute_time` is a lock-free userspace counter read on macOS.
    let ticks = unsafe { mach_absolute_time() };
    let ns = (u128::from(ticks) * u128::from(numer)) / u128::from(denom);
    u64::try_from(ns).unwrap_or(u64::MAX)
}

/// Reads `mach_now_ns` bracketed around Unix `now_ns` to minimize cross-clock skew.
pub fn mach_and_wall_now_ns() -> (u64, u64) {
    let before = mach_now_ns();
    let wall = now_ns();
    let after = mach_now_ns();
    let mid = before.saturating_add(after.saturating_sub(before) / 2);
    (mid, wall)
}

/// Pre-opened `<run_dir>/lens-ask` handle owned by `guesthouse-pvg-host` across Seatbelt.
pub struct LensAskHost {
    file: File,
    always_on: bool,
}

impl LensAskHost {
    /// Opens `<run_dir>/lens-ask` (`0600`, regular single-link, `O_NOFOLLOW`) strictly before
    /// Seatbelt and writes the helper header while preserving any live CLI leases (e.g. across
    /// `--resume`).
    pub fn open(run_dir: &Path, always_on: bool) -> io::Result<Self> {
        let path = run_dir.join(LENS_ASK_FILE);
        let (file, _, initial_len) = open_safe_slot(&path, false)?;
        let fd = file.as_raw_fd();
        let _lock = FlockGuard::acquire_bounded(fd, FLOCK_WAIT_LIMIT)?;
        let now_mono = monotonic_raw_ns();
        let mut state = if initial_len > 0 {
            let mut raw = [0u8; LENS_ASK_BYTES];
            let n = pread_at_most(fd, 0, &mut raw)?;
            decode_ask(&raw[..n]).unwrap_or_default()
        } else {
            AskState::default()
        };
        state.prune_expired(now_mono);
        state.set_always_on(always_on);
        state.helper_pid = std::process::id();
        let encoded = encode_ask(&state);
        pwrite_all_raw(fd, 0, &encoded)?;
        Ok(Self { file, always_on })
    }

    /// Reads the current effective ask state using a single 544-byte `pread` with zero heap
    /// allocations and no `open`/`fstat` syscalls.
    pub fn poll(&self) -> AskSummary {
        let mut raw = [0u8; LENS_ASK_BYTES];
        let Ok(n) = pread_at_most(self.file.as_raw_fd(), 0, &mut raw) else {
            return AskSummary {
                always_on: self.always_on,
                depth: AskDepth::Off,
                pid: 0,
                active_leases: 0,
                seq: 0,
            };
        };
        let now_mono = monotonic_raw_ns();
        match decode_ask(&raw[..n]) {
            Ok(state) => {
                let mut summary = state.effective(now_mono);
                summary.always_on |= self.always_on;
                summary
            }
            Err(_) => AskSummary {
                always_on: self.always_on,
                depth: AskDepth::Off,
                pid: 0,
                active_leases: 0,
                seq: 0,
            },
        }
    }
}

/// Outcome of waiting for `guesthouse-pvg-host` to acknowledge an activation or end-of-command
/// flush in `<run_dir>/lens-gpu.bin`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HandshakeWait {
    /// Helper acknowledged the requested sequence cleanly (and for end flush, emptied the queue).
    Acknowledged,
    /// Helper acknowledged the sequence, but the drain hit its batch cap or a write error before
    /// emptying the dylib queue.
    Incomplete,
    /// Timed out waiting for the helper to publish the acknowledgment.
    TimedOut,
    /// Wait skipped immediately because `lens-gpu.bin` is absent (older helper), no Kosmodrom row
    /// drainer is active (`GPU_HDR_FLAG_KOSM_READY` clear), or the helper process is gone.
    Skipped,
}

impl HandshakeWait {
    pub const fn is_acknowledged(self) -> bool {
        matches!(self, Self::Acknowledged)
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Acknowledged => "acknowledged",
            Self::Incomplete => "incomplete",
            Self::TimedOut => "timed_out",
            Self::Skipped => "skipped",
        }
    }
}

/// Active lease held by `guesthouse-vm exec --lens` or `mcp-agent` on `<run_dir>/lens-ask`.
///
/// Renewed automatically while alive and removed cleanly on drop; if the CLI is killed with
/// `SIGKILL`, the lease expires on its own within [`LENS_ASK_DEFAULT_TTL_NS`].
pub struct LensAskLease {
    file: Arc<File>,
    lease_id: u64,
    initial_seq: u64,
    always_on: bool,
    depth: AskDepth,
    pid: u32,
    ttl_ns: u64,
    stop: Arc<(Mutex<bool>, Condvar)>,
    renewer: Option<JoinHandle<()>>,
}

impl LensAskLease {
    /// Registers a lease on an existing `<run_dir>/lens-ask` with the default TTL and renewal
    /// cadence. Returns `Ok(None)` when `lens-ask` does not exist (older helper) or is an
    /// unrecognized version; returns `Err` when `lens-ask` is unsafe, unreadable, or full.
    pub fn acquire(run_dir: &Path, depth: AskDepth, pid: u32) -> io::Result<Option<Self>> {
        Self::acquire_with_timing(run_dir, depth, pid, LENS_ASK_DEFAULT_TTL_NS, LENS_ASK_RENEW_INTERVAL)
    }

    /// Registers a lease with explicit TTL and renewal interval (for tests).
    pub fn acquire_with_timing(
        run_dir: &Path,
        depth: AskDepth,
        pid: u32,
        ttl_ns: u64,
        renew_every: Duration,
    ) -> io::Result<Option<Self>> {
        if matches!(depth, AskDepth::Off) {
            return Ok(None);
        }
        let Some(file) = open_existing_safe(&run_dir.join(LENS_ASK_FILE), true)? else {
            return Ok(None);
        };
        let lease_id = next_lease_id();
        let client_pid = std::process::id();
        let ttl_ns = ttl_ns.max(1);
        let (initial_seq, always_on) =
            match upsert_lease_file(&file, lease_id, depth, pid, client_pid, ttl_ns)? {
                UpsertOutcome::Acquired { seq, always_on } => (seq, always_on),
                UpsertOutcome::UnsupportedVersion => return Ok(None),
                UpsertOutcome::TableFull => {
                    return Err(io::Error::new(ErrorKind::WouldBlock, "lens-ask lease table is full"));
                }
            };

        let file = Arc::new(file);
        let stop = Arc::new((Mutex::new(false), Condvar::new()));
        let bg_file = Arc::clone(&file);
        let bg_stop = Arc::clone(&stop);
        let renewer = thread::Builder::new()
            .name("lens-ask-renew".to_owned())
            .spawn(move || {
                let (lock, cvar) = &*bg_stop;
                let mut stopped = lock.lock().unwrap_or_else(|p| p.into_inner());
                while !*stopped {
                    let (guard, _) =
                        cvar.wait_timeout(stopped, renew_every).unwrap_or_else(|p| p.into_inner());
                    stopped = guard;
                    if *stopped {
                        break;
                    }
                    drop(stopped);
                    let _ = upsert_lease_file(&bg_file, lease_id, depth, pid, client_pid, ttl_ns);
                    stopped = lock.lock().unwrap_or_else(|p| p.into_inner());
                }
            })
            .ok();

        Ok(Some(Self { file, lease_id, initial_seq, always_on, depth, pid, ttl_ns, stop, renewer }))
    }

    pub fn lease_id(&self) -> u64 {
        self.lease_id
    }

    pub fn initial_seq(&self) -> u64 {
        self.initial_seq
    }

    /// True if `lens-ask` already had `lens-events on` (`always_on`) set when this lease was taken.
    pub fn always_on(&self) -> bool {
        self.always_on
    }

    /// Renews this lease and bumps `lens-ask`'s sequence counter while keeping the lease active so
    /// the helper flushes its logs and drains final GPU rows before the CLI reads them.
    pub fn request_flush(&self) -> io::Result<Option<u64>> {
        match upsert_lease_file(
            &self.file,
            self.lease_id,
            self.depth,
            self.pid,
            std::process::id(),
            self.ttl_ns,
        )? {
            UpsertOutcome::Acquired { seq, .. } => Ok(Some(seq)),
            UpsertOutcome::UnsupportedVersion | UpsertOutcome::TableFull => Ok(None),
        }
    }

    /// Waits up to `timeout` for `guesthouse-pvg-host` to acknowledge this lease (and establish
    /// baselines) in `lens-gpu.bin`'s header with at least the requested depth. Returns
    /// [`HandshakeWait::Skipped`] immediately without sleeping when `lens-gpu.bin` is absent
    /// (older helper), the helper is gone, or no Kosmodrom drainer is active
    /// (`GPU_HDR_FLAG_KOSM_READY` clear).
    pub fn wait_for_activation(&self, run_dir: &Path, timeout: Duration) -> HandshakeWait {
        let wanted_level = self.depth.as_kosm_level();
        wait_for_gpu_header(run_dir, timeout, |hdr| {
            hdr.ack_ask_seq >= self.initial_seq && hdr.last_clock_depth >= wanted_level
        })
    }

    /// Waits up to `timeout` for `guesthouse-pvg-host` to flush both `lens-events.jsonl` and
    /// `lens-gpu.bin` with a clock line at or after `after_mach_ns` acknowledging `flush_seq`.
    /// Returns [`HandshakeWait::Incomplete`] if the helper flagged the drain as capped or failed,
    /// and [`HandshakeWait::Skipped`] immediately without sleeping if the helper is older or has
    /// no Kosmodrom running.
    pub fn wait_for_end_flush(
        &self,
        run_dir: &Path,
        flush_seq: u64,
        after_mach_ns: u64,
        timeout: Duration,
    ) -> HandshakeWait {
        wait_for_gpu_header(run_dir, timeout, |hdr| {
            hdr.ack_ask_seq >= flush_seq && hdr.last_clock_mach_ns >= after_mach_ns
        })
    }
}

impl Drop for LensAskLease {
    fn drop(&mut self) {
        {
            let (lock, cvar) = &*self.stop;
            let mut stopped = lock.lock().unwrap_or_else(|p| p.into_inner());
            *stopped = true;
            cvar.notify_all();
        }
        if let Some(thread) = self.renewer.take() {
            let _ = thread.join();
        }
        let _ = remove_lease_file(&self.file, self.lease_id);
    }
}

/// Inspects an existing `<run_dir>/lens-ask` without creating or modifying it.
/// Returns `Ok(None)` when absent (older helper) and `Err` on unsafe path or version mismatch.
pub fn inspect_lens_ask(run_dir: &Path) -> Result<Option<AskSummary>, AskError> {
    let Ok(Some(file)) = open_existing_safe(&run_dir.join(LENS_ASK_FILE), false) else {
        return Ok(None);
    };
    let mut raw = [0u8; LENS_ASK_BYTES];
    let Ok(n) = pread_at_most(file.as_raw_fd(), 0, &mut raw) else {
        return Err(AskError::Truncated);
    };
    let state = decode_ask(&raw[..n])?;
    Ok(Some(state.effective(monotonic_raw_ns())))
}

fn next_lease_id() -> u64 {
    static COUNTER: AtomicU64 = AtomicU64::new(1);
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let pid = u64::from(std::process::id());
    let mono = monotonic_raw_ns();
    let id = (pid << 32) ^ mono.rotate_left(13) ^ seq.wrapping_mul(0x9e37_79b9_7f4a_7c15);
    if id == 0 { 1 } else { id }
}

fn open_existing_safe(path: &Path, writable: bool) -> io::Result<Option<File>> {
    let mut opts = OpenOptions::new();
    opts.read(true).write(writable).custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK);
    let file = match opts.open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    let meta = file.metadata()?;
    if !meta.file_type().is_file() || meta.nlink() != 1 {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "lens file must be a regular file with a single link",
        ));
    }
    clear_nonblock(file.as_raw_fd());
    Ok(Some(file))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UpsertOutcome {
    Acquired { seq: u64, always_on: bool },
    UnsupportedVersion,
    TableFull,
}

fn upsert_lease_file(
    file: &File,
    lease_id: u64,
    depth: AskDepth,
    pid: u32,
    client_pid: u32,
    ttl_ns: u64,
) -> io::Result<UpsertOutcome> {
    let fd = file.as_raw_fd();
    let _lock = FlockGuard::acquire_bounded(fd, FLOCK_WAIT_LIMIT)?;
    let mut raw = [0u8; LENS_ASK_BYTES];
    let n = pread_at_most(fd, 0, &mut raw)?;
    let mut state = match decode_ask(&raw[..n]) {
        Ok(state) => state,
        Err(_) => return Ok(UpsertOutcome::UnsupportedVersion),
    };
    let now_mono = monotonic_raw_ns();
    let slot = AskSlot { lease_id, until_mono_ns: now_mono.saturating_add(ttl_ns), depth, pid, client_pid };
    if !state.upsert_lease(slot, now_mono) {
        return Ok(UpsertOutcome::TableFull);
    }
    let seq = state.seq;
    let always_on = state.is_always_on();
    let encoded = encode_ask(&state);
    pwrite_all_raw(fd, 0, &encoded)?;
    Ok(UpsertOutcome::Acquired { seq, always_on })
}

fn remove_lease_file(file: &File, lease_id: u64) -> io::Result<()> {
    let fd = file.as_raw_fd();
    let _lock = FlockGuard::acquire_bounded(fd, FLOCK_WAIT_LIMIT)?;
    let mut raw = [0u8; LENS_ASK_BYTES];
    let n = pread_at_most(fd, 0, &mut raw)?;
    let Ok(mut state) = decode_ask(&raw[..n]) else {
        return Ok(());
    };
    let now_mono = monotonic_raw_ns();
    if state.remove_lease(lease_id, now_mono) {
        let encoded = encode_ask(&state);
        pwrite_all_raw(fd, 0, &encoded)?;
    }
    Ok(())
}

/// Pre-opened `<run_dir>/lens-gpu.bin` ring writer owned by `guesthouse-pvg-host` across Seatbelt.
pub struct LensGpuWriter {
    file: File,
    header: GpuRingHeader,
    /// Cumulative rows lost by the writer itself (single-batch overflow or failed `pwrite`),
    /// added to `clock.lost_total` so write failures never cause silent drops.
    writer_lost: u64,
    scratch: Vec<u8>,
}

impl LensGpuWriter {
    /// Pre-opens `<run_dir>/lens-gpu.bin` with [`LENS_GPU_DEFAULT_CAPACITY`] strictly before
    /// Seatbelt. If an existing valid ring of matching capacity is present (e.g. across
    /// `--resume`), resumes appending with an incremented `helper_epoch` so earlier rows stay
    /// readable.
    pub fn open(run_dir: &Path) -> io::Result<Self> {
        Self::open_with_capacity(run_dir, LENS_GPU_DEFAULT_CAPACITY)
    }

    pub fn open_with_capacity(run_dir: &Path, capacity: u64) -> io::Result<Self> {
        if capacity == 0 || capacity > LENS_GPU_MAX_CAPACITY {
            return Err(io::Error::new(ErrorKind::InvalidInput, "invalid lens-gpu.bin ring capacity"));
        }
        let path = run_dir.join(LENS_GPU_FILE);
        let (file, _, initial_len) = open_safe_slot(&path, false)?;
        let fd = file.as_raw_fd();
        let helper_pid = std::process::id();

        let existing = if initial_len >= LENS_GPU_RECORD_BYTES as u64 {
            let mut hdr_bytes = [0u8; LENS_GPU_RECORD_BYTES];
            let n = pread_at_most(fd, 0, &mut hdr_bytes)?;
            decode_header(&hdr_bytes[..n]).ok().filter(|h| h.capacity == capacity)
        } else {
            None
        };

        let header = match existing {
            Some(prev) => GpuRingHeader {
                capacity,
                write_seq: prev.write_seq,
                helper_epoch: prev.helper_epoch.saturating_add(1).max(1),
                helper_pid,
                lost_total: 0,
                ack_ask_seq: prev.ack_ask_seq,
                last_clock_mach_ns: prev.last_clock_mach_ns,
                last_clock_depth: 0,
                flags: 0,
            },
            None => {
                if initial_len > 0 {
                    truncate_raw(fd, 0)?;
                }
                GpuRingHeader {
                    capacity,
                    write_seq: 0,
                    helper_epoch: 1,
                    helper_pid,
                    lost_total: 0,
                    ack_ask_seq: 0,
                    last_clock_mach_ns: 0,
                    last_clock_depth: 0,
                    flags: 0,
                }
            }
        };
        pwrite_all_raw(fd, 0, &encode_header(&header))?;
        Ok(Self { file, header, writer_lost: 0, scratch: Vec::new() })
    }

    pub fn helper_epoch(&self) -> u32 {
        self.header.helper_epoch
    }

    pub fn write_seq(&self) -> u64 {
        self.header.write_seq
    }

    pub fn writer_lost(&self) -> u64 {
        self.writer_lost
    }

    /// Updates [`GPU_HDR_FLAG_KOSM_READY`] in the ring header so the CLI knows whether a
    /// Kosmodrom row drainer is active before deciding whether to wait on handshakes.
    pub fn set_kosm_ready(&mut self, ready: bool) -> io::Result<()> {
        if ready {
            self.header.flags |= GPU_HDR_FLAG_KOSM_READY;
        } else {
            self.header.flags &= !GPU_HDR_FLAG_KOSM_READY;
        }
        pwrite_all_raw(self.file.as_raw_fd(), 0, &encode_header(&self.header))
    }

    /// Writes a clock line followed by `rows` into the bounded ring using only `pwrite` syscalls.
    pub fn write_batch(&mut self, clock: ClockLine, rows: &[KosmLensRow]) -> io::Result<()> {
        self.write_batch_with_status(clock, rows, 0, false)
    }

    /// Like [`Self::write_batch`], also publishing `ack_ask_seq` and latest clock metadata in the
    /// header, and accounting for any overflow or write errors into `lost_total`.
    pub fn write_batch_with_ack(
        &mut self,
        clock: ClockLine,
        rows: &[KosmLensRow],
        ack_ask_seq: u64,
    ) -> io::Result<()> {
        self.write_batch_with_status(clock, rows, ack_ask_seq, false)
    }

    /// Writes a batch and, when `ack_ask_seq` advances past the header's current `ack_ask_seq`,
    /// updates both `ack_ask_seq` and [`GPU_HDR_FLAG_LAST_DRAIN_INCOMPLETE`]. Periodic writes
    /// passing `ack_ask_seq == 0` never clear an incomplete drain flag set by an earlier ack.
    pub fn write_batch_with_status(
        &mut self,
        mut clock: ClockLine,
        rows: &[KosmLensRow],
        ack_ask_seq: u64,
        drain_incomplete: bool,
    ) -> io::Result<()> {
        let cap = self.header.capacity as usize;
        // Always keep the clock line and at most `cap - 1` newest rows if a single batch exceeds capacity.
        let (keep_rows, overflow_dropped) = if rows.len() + 1 > cap {
            let keep = cap.saturating_sub(1);
            (&rows[rows.len() - keep..], (rows.len() - keep) as u64)
        } else {
            (rows, 0)
        };
        if overflow_dropped > 0 {
            self.writer_lost = self.writer_lost.saturating_add(overflow_dropped);
        }
        clock.lost_total = clock.lost_total.saturating_add(self.writer_lost);

        let total = 1 + keep_rows.len();
        self.scratch.clear();
        self.scratch.reserve(total * LENS_GPU_RECORD_BYTES);

        let first_seq = self.header.write_seq.saturating_add(1);
        let epoch = self.header.helper_epoch;

        let clock_rec =
            GpuRingRecord { seq: first_seq, helper_epoch: epoch, body: GpuRingBody::Clock(clock) };
        self.scratch.extend_from_slice(&encode_record(&clock_rec));

        let mut seq = first_seq;
        for &row in keep_rows {
            seq = seq.saturating_add(1);
            let rec = GpuRingRecord { seq, helper_epoch: epoch, body: GpuRingBody::Row(row) };
            self.scratch.extend_from_slice(&encode_record(&rec));
        }

        let fd = self.file.as_raw_fd();
        let start_slot = (first_seq - 1) % self.header.capacity;
        let first_part = (self.header.capacity - start_slot).min(total as u64) as usize;
        let first_bytes = first_part * LENS_GPU_RECORD_BYTES;
        let first_offset = (1 + start_slot) * LENS_GPU_RECORD_BYTES as u64;
        let write_result = pwrite_all_raw(fd, first_offset, &self.scratch[..first_bytes]).and_then(|()| {
            if first_part < total {
                pwrite_all_raw(fd, LENS_GPU_RECORD_BYTES as u64, &self.scratch[first_bytes..])
            } else {
                Ok(())
            }
        });
        if let Err(err) = write_result {
            self.writer_lost = self.writer_lost.saturating_add(keep_rows.len() as u64);
            return Err(err);
        }

        let mut next_header = self.header;
        next_header.write_seq = seq;
        next_header.lost_total = clock.lost_total;
        next_header.last_clock_mach_ns = clock.mach_ns;
        next_header.last_clock_depth = clock.depth;
        let effective_incomplete = drain_incomplete || overflow_dropped > 0;
        if ack_ask_seq > next_header.ack_ask_seq {
            next_header.ack_ask_seq = ack_ask_seq;
            if effective_incomplete {
                next_header.flags |= GPU_HDR_FLAG_LAST_DRAIN_INCOMPLETE;
            } else {
                next_header.flags &= !GPU_HDR_FLAG_LAST_DRAIN_INCOMPLETE;
            }
        } else if ack_ask_seq > 0 && ack_ask_seq == next_header.ack_ask_seq && effective_incomplete {
            next_header.flags |= GPU_HDR_FLAG_LAST_DRAIN_INCOMPLETE;
        }
        if let Err(err) = pwrite_all_raw(fd, 0, &encode_header(&next_header)) {
            self.writer_lost = self.writer_lost.saturating_add(keep_rows.len() as u64);
            return Err(err);
        }
        self.header = next_header;
        Ok(())
    }
}

/// Reads the 128-byte header of `<run_dir>/lens-gpu.bin` via a single `pread`, retrying briefly on
/// a torn concurrent header write. Returns `Ok(None)` when absent (older helper).
pub fn read_gpu_ring_header(run_dir: &Path) -> Result<Option<GpuRingHeader>, GpuRingError> {
    let file = match open_existing_safe(&run_dir.join(LENS_GPU_FILE), false) {
        Ok(Some(file)) => file,
        Ok(None) => return Ok(None),
        Err(_) => return Err(GpuRingError::BadMagic),
    };
    read_header_from_fd(file.as_raw_fd()).map(Some)
}

fn read_header_from_fd(fd: i32) -> Result<GpuRingHeader, GpuRingError> {
    read_header_raw_from_fd(fd).map(|(_, hdr)| hdr)
}

fn read_header_raw_from_fd(fd: i32) -> Result<([u8; LENS_GPU_RECORD_BYTES], GpuRingHeader), GpuRingError> {
    let mut last_err = GpuRingError::Empty;
    for attempt in 0..MAX_SNAPSHOT_RETRIES {
        let mut buf = [0u8; LENS_GPU_RECORD_BYTES];
        let Ok(n) = pread_at_most(fd, 0, &mut buf) else {
            return Err(GpuRingError::TruncatedHeader);
        };
        match decode_header(&buf[..n]) {
            Ok(hdr) => return Ok((buf, hdr)),
            Err(GpuRingError::BadChecksum) if attempt + 1 < MAX_SNAPSHOT_RETRIES => {
                last_err = GpuRingError::BadChecksum;
                thread::yield_now();
            }
            Err(err) => return Err(err),
        }
    }
    Err(last_err)
}

fn helper_pid_is_gone(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    // SAFETY: `kill(pid, 0)` only probes process existence without sending a signal.
    let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
    rc != 0 && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
}

fn classify_acked_header(hdr: &GpuRingHeader) -> HandshakeWait {
    if (hdr.flags & GPU_HDR_FLAG_LAST_DRAIN_INCOMPLETE) != 0 {
        HandshakeWait::Incomplete
    } else {
        HandshakeWait::Acknowledged
    }
}

fn wait_for_gpu_header(
    run_dir: &Path,
    timeout: Duration,
    pred: impl Fn(&GpuRingHeader) -> bool,
) -> HandshakeWait {
    let Ok(Some(hdr)) = read_gpu_ring_header(run_dir) else {
        return HandshakeWait::Skipped;
    };
    if (hdr.flags & GPU_HDR_FLAG_KOSM_READY) == 0 || helper_pid_is_gone(hdr.helper_pid) {
        return HandshakeWait::Skipped;
    }
    if pred(&hdr) {
        return classify_acked_header(&hdr);
    }
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        thread::sleep(HANDSHAKE_POLL_INTERVAL);
        let Ok(Some(cur)) = read_gpu_ring_header(run_dir) else {
            return HandshakeWait::Skipped;
        };
        if (cur.flags & GPU_HDR_FLAG_KOSM_READY) == 0 || helper_pid_is_gone(cur.helper_pid) {
            return HandshakeWait::Skipped;
        }
        if pred(&cur) {
            return classify_acked_header(&cur);
        }
    }
    HandshakeWait::TimedOut
}

/// Safely reads and validates `<run_dir>/lens-gpu.bin` from another process without blocking the
/// helper. Verifies header consistency before and after reading the slots, retrying up to
/// [`MAX_SNAPSHOT_RETRIES`] times if the writer tore the header or lapped slots mid-snapshot.
/// Returns `Ok(None)` when absent (older helper).
pub fn read_lens_gpu_ring(run_dir: &Path) -> Result<Option<ParsedGpuRing>, GpuRingError> {
    let file = match open_existing_safe(&run_dir.join(LENS_GPU_FILE), false) {
        Ok(Some(file)) => file,
        Ok(None) => return Ok(None),
        Err(_) => return Err(GpuRingError::BadMagic),
    };
    let fd = file.as_raw_fd();
    let max_bytes = (1 + LENS_GPU_MAX_CAPACITY) * LENS_GPU_RECORD_BYTES as u64;
    let mut best: Option<ParsedGpuRing> = None;
    let mut last_err: Option<GpuRingError> = None;

    for attempt in 0..MAX_SNAPSHOT_RETRIES {
        let (hdr_raw, hdr_before) = match read_header_raw_from_fd(fd) {
            Ok(pair) => pair,
            Err(err) => {
                last_err = Some(err);
                if matches!(err, GpuRingError::BadChecksum) && attempt + 1 < MAX_SNAPSHOT_RETRIES {
                    thread::yield_now();
                    continue;
                }
                break;
            }
        };
        let slots_needed = hdr_before.write_seq.min(hdr_before.capacity);
        let max_ring_bytes = ((1 + slots_needed) * LENS_GPU_RECORD_BYTES as u64).min(max_bytes);
        let file_len = file.metadata().map_or(max_ring_bytes, |m| m.len());
        let read_len = max_ring_bytes.min(file_len).max(LENS_GPU_RECORD_BYTES as u64) as usize;
        // Anchor the snapshot to `hdr_before` in `bytes[..128]` and `pread` only the slots
        // starting at offset 128 in 4 MiB slices, so concurrent writes after `hdr_before` cannot
        // advance `header.write_seq` past `read_len` and cause a spurious truncation retry.
        let mut bytes = vec![0u8; read_len];
        bytes[..LENS_GPU_RECORD_BYTES].copy_from_slice(&hdr_raw);
        let mut offset = LENS_GPU_RECORD_BYTES;
        const CHUNK_BYTES: usize = 4 * 1024 * 1024;
        while offset < read_len {
            let end = (offset + CHUNK_BYTES).min(read_len);
            match pread_at_most(fd, offset as u64, &mut bytes[offset..end]) {
                Ok(0) => break,
                Ok(n) => offset += n,
                Err(_) => {
                    last_err = Some(GpuRingError::TruncatedHeader);
                    offset = 0;
                    break;
                }
            }
        }
        bytes.truncate(offset);
        if bytes.is_empty() {
            last_err = Some(GpuRingError::Empty);
            break;
        }
        let parsed = match parse_ring_bytes(&bytes) {
            Ok(p) => p,
            Err(err) => {
                last_err = Some(err);
                if matches!(err, GpuRingError::BadChecksum) && attempt + 1 < MAX_SNAPSHOT_RETRIES {
                    thread::yield_now();
                    continue;
                }
                break;
            }
        };
        let hdr_after = read_header_from_fd(fd).ok();
        let lapped = hdr_after.is_some_and(|after| {
            after.helper_epoch != parsed.header.helper_epoch
                || after.write_seq.saturating_sub(parsed.header.write_seq) >= parsed.header.capacity
        });
        let consistent = !lapped && parsed.in_ring_missing == 0;
        let is_better = best.as_ref().is_none_or(|prev| parsed.in_ring_missing < prev.in_ring_missing);
        if is_better {
            best = Some(parsed);
        }
        if consistent {
            return Ok(best);
        }
        if attempt + 1 < MAX_SNAPSHOT_RETRIES {
            thread::sleep(Duration::from_millis(1));
        }
    }

    match best {
        Some(parsed) => Ok(Some(parsed)),
        None => Err(last_err.unwrap_or(GpuRingError::Empty)),
    }
}

#[cfg(test)]
#[path = "lens_ask_tests.rs"]
mod tests;
