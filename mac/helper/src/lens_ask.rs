// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Pre-Seatbelt descriptors and cross-process clients for Interface 2 (`lens-ask` and
//! `lens-gpu.bin`) on macOS.

use crate::lens_log::{monotonic_raw_ns, now_ns};
pub use guesthouse_lens_l0::{
    AskDepth, AskError, AskSummary, CLOCK_FLAG_HAS_COUNTER_OFFSET, ClockLine, GpuRingBody, GpuRingError,
    GpuRingHeader, GpuRingRecord, KOSM_HOST_LENS_COMMIT, KOSM_HOST_LENS_COMPUTE, KOSM_HOST_LENS_DEEP,
    KOSM_HOST_LENS_LIGHT, KOSM_HOST_LENS_MESH, KOSM_HOST_LENS_OFF, KOSM_HOST_LENS_PART, KOSM_HOST_LENS_PASS,
    KOSM_HOST_LENS_PIPE, KOSM_HOST_LENS_PIPE_FAILED, KOSM_HOST_LENS_PIPE_WAIT, KOSM_HOST_LENS_RENDER,
    KOSM_HOST_LENS_SHOW, KOSM_HOST_LENS_SHOWN, KOSM_HOST_LENS_SKIP, KOSM_HOST_LENS_SKIP_GROUP,
    KOSM_HOST_LENS_SKIP_INSTANCE, KOSM_HOST_LENS_SKIP_LIBRARY, KOSM_HOST_LENS_SKIP_MULTI,
    KOSM_HOST_LENS_SKIP_PIPELINE, KOSM_HOST_LENS_SKIP_RENDER, KOSM_HOST_LENS_WAIT, KosmLensRow,
    LENS_ASK_FILE, LENS_GPU_DEFAULT_CAPACITY, LENS_GPU_FILE, ParsedGpuRing,
};
use guesthouse_lens_l0::{
    AskSlot, AskState, FLOCK_WAIT_LIMIT, FlockGuard, LENS_ASK_BYTES, LENS_ASK_DEFAULT_TTL_NS,
    LENS_GPU_MAX_CAPACITY, LENS_GPU_RECORD_BYTES, clear_nonblock, decode_ask, decode_header, encode_ask,
    encode_header, encode_record, open_safe_slot, parse_ring_bytes, pread_at_most, pwrite_all_raw,
    truncate_raw,
};
use std::fs::{File, OpenOptions};
use std::io::{self, ErrorKind, Read};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::Duration;

/// How often an active `LensAskLease` renews its slot while `exec --lens` runs.
pub const LENS_ASK_RENEW_INTERVAL: Duration = Duration::from_millis(1500);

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
            return AskSummary { always_on: self.always_on, depth: AskDepth::Off, pid: 0, active_leases: 0 };
        };
        let now_mono = monotonic_raw_ns();
        match decode_ask(&raw[..n]) {
            Ok(state) => {
                let mut summary = state.effective(now_mono);
                summary.always_on |= self.always_on;
                summary
            }
            Err(_) => {
                AskSummary { always_on: self.always_on, depth: AskDepth::Off, pid: 0, active_leases: 0 }
            }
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
    stop: Arc<(Mutex<bool>, Condvar)>,
    renewer: Option<JoinHandle<()>>,
}

impl LensAskLease {
    /// Registers a lease on an existing `<run_dir>/lens-ask` with the default TTL and renewal
    /// cadence. Returns `Ok(None)` when `lens-ask` does not exist (older helper) or is not a
    /// supported version.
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
        if !upsert_lease_file(&file, lease_id, depth, pid, client_pid, ttl_ns)? {
            return Ok(None);
        }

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

        Ok(Some(Self { file, lease_id, stop, renewer }))
    }

    pub fn lease_id(&self) -> u64 {
        self.lease_id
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

fn upsert_lease_file(
    file: &File,
    lease_id: u64,
    depth: AskDepth,
    pid: u32,
    client_pid: u32,
    ttl_ns: u64,
) -> io::Result<bool> {
    let fd = file.as_raw_fd();
    let _lock = FlockGuard::acquire_bounded(fd, FLOCK_WAIT_LIMIT)?;
    let mut raw = [0u8; LENS_ASK_BYTES];
    let n = pread_at_most(fd, 0, &mut raw)?;
    let Ok(mut state) = decode_ask(&raw[..n]) else {
        return Ok(false);
    };
    let now_mono = monotonic_raw_ns();
    let slot = AskSlot { lease_id, until_mono_ns: now_mono.saturating_add(ttl_ns), depth, pid, client_pid };
    if !state.upsert_lease(slot, now_mono) {
        return Ok(false);
    }
    let encoded = encode_ask(&state);
    pwrite_all_raw(fd, 0, &encoded)?;
    Ok(true)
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
            },
            None => {
                if initial_len > 0 {
                    truncate_raw(fd, 0)?;
                }
                GpuRingHeader { capacity, write_seq: 0, helper_epoch: 1, helper_pid, lost_total: 0 }
            }
        };
        pwrite_all_raw(fd, 0, &encode_header(&header))?;
        Ok(Self { file, header, scratch: Vec::new() })
    }

    pub fn helper_epoch(&self) -> u32 {
        self.header.helper_epoch
    }

    pub fn write_seq(&self) -> u64 {
        self.header.write_seq
    }

    /// Writes a clock line followed by `rows` into the bounded ring using only `pwrite` syscalls.
    pub fn write_batch(&mut self, clock: ClockLine, rows: &[KosmLensRow]) -> io::Result<()> {
        let cap = self.header.capacity as usize;
        // Always keep the clock line and at most `cap - 1` newest rows if a single batch exceeds capacity.
        let keep_rows = if rows.len() + 1 > cap { &rows[rows.len() - (cap - 1)..] } else { rows };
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
        pwrite_all_raw(fd, first_offset, &self.scratch[..first_bytes])?;
        if first_part < total {
            pwrite_all_raw(fd, LENS_GPU_RECORD_BYTES as u64, &self.scratch[first_bytes..])?;
        }

        self.header.write_seq = seq;
        self.header.lost_total = clock.lost_total;
        pwrite_all_raw(fd, 0, &encode_header(&self.header))
    }
}

/// Safely reads and validates `<run_dir>/lens-gpu.bin` from another process without blocking the
/// helper. Returns `Ok(None)` when absent (older helper).
pub fn read_lens_gpu_ring(run_dir: &Path) -> Result<Option<ParsedGpuRing>, GpuRingError> {
    let file = match open_existing_safe(&run_dir.join(LENS_GPU_FILE), false) {
        Ok(Some(file)) => file,
        Ok(None) => return Ok(None),
        Err(_) => return Err(GpuRingError::BadMagic),
    };
    let max_bytes = (1 + LENS_GPU_MAX_CAPACITY) * LENS_GPU_RECORD_BYTES as u64;
    let mut bytes = Vec::new();
    if file.take(max_bytes).read_to_end(&mut bytes).is_err() {
        return Err(GpuRingError::TruncatedHeader);
    }
    if bytes.is_empty() {
        return Err(GpuRingError::Empty);
    }
    parse_ring_bytes(&bytes).map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::{PermissionsExt, symlink};

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("gh-lens-ask-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn concurrent_leases_do_not_disable_each_other_and_killed_lease_expires() {
        let dir = temp_dir("concurrent");
        let host = LensAskHost::open(&dir, false).unwrap();
        let mode = fs::metadata(dir.join(LENS_ASK_FILE)).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        assert_eq!(host.poll().depth, AskDepth::Off);
        assert!(!host.poll().wants_events());

        let lease_a = LensAskLease::acquire(&dir, AskDepth::Light, 0).unwrap().unwrap();
        assert_eq!(host.poll().depth, AskDepth::Light);
        assert_eq!(host.poll().active_leases, 1);

        let lease_b = LensAskLease::acquire(&dir, AskDepth::Deep, 42).unwrap().unwrap();
        let sum = host.poll();
        assert_eq!((sum.depth, sum.pid, sum.active_leases), (AskDepth::Deep, 42, 2));

        // Dropping A keeps B active.
        drop(lease_a);
        let sum = host.poll();
        assert_eq!((sum.depth, sum.pid, sum.active_leases), (AskDepth::Deep, 42, 1));

        // Dropping B returns host to Off.
        drop(lease_b);
        let sum = host.poll();
        assert_eq!((sum.depth, sum.active_leases), (AskDepth::Off, 0));

        // Simulate a killed CLI: write a short-lived slot directly without dropping cleanly.
        let file = open_existing_safe(&dir.join(LENS_ASK_FILE), true).unwrap().unwrap();
        assert!(upsert_lease_file(&file, 9999, AskDepth::Light, 0, 123, 80_000_000).unwrap());
        assert_eq!(host.poll().depth, AskDepth::Light);
        thread::sleep(Duration::from_millis(110));
        assert_eq!(host.poll().depth, AskDepth::Off);

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn older_helper_without_lens_ask_is_not_created_and_symlinks_are_refused() {
        let dir = temp_dir("compat");
        assert!(LensAskLease::acquire(&dir, AskDepth::Light, 0).unwrap().is_none());
        assert!(!dir.join(LENS_ASK_FILE).exists());
        assert_eq!(inspect_lens_ask(&dir), Ok(None));

        let target = dir.join("outside");
        fs::write(&target, b"keep").unwrap();
        symlink(&target, dir.join(LENS_ASK_FILE)).unwrap();
        assert!(LensAskHost::open(&dir, false).is_err());
        assert!(LensAskLease::acquire(&dir, AskDepth::Light, 0).is_err());
        assert_eq!(fs::read(&target).unwrap(), b"keep");

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn gpu_ring_writer_wraps_resumes_epoch_and_rejects_torn_or_cutoff_records() {
        let dir = temp_dir("gpu-ring");
        let mut writer = LensGpuWriter::open_with_capacity(&dir, 8).unwrap();
        assert_eq!(writer.helper_epoch(), 1);
        let clock = ClockLine {
            mach_ns: 1_000_000,
            wall_ns: 2_000_000,
            counter_offset: -42,
            lost_total: 3,
            helper_pid: std::process::id(),
            timebase_numer: 125,
            timebase_denom: 3,
            depth: 1,
            flags: guesthouse_lens_l0::CLOCK_FLAG_HAS_COUNTER_OFFSET,
        };
        let rows: Vec<KosmLensRow> = (1..=10)
            .map(|i| KosmLensRow { kind: 1, pid: 77, commit_no: i, ..KosmLensRow::default() })
            .collect();
        // Write 3 batches so the 8-slot ring wraps around cleanly.
        writer.write_batch(clock, &rows[0..3]).unwrap(); // seq 1..=4
        writer.write_batch(clock, &rows[3..7]).unwrap(); // seq 5..=9 (wraps slot 0)
        drop(writer);

        // Resume helper: bumps epoch to 2 and preserves previous rows in ring.
        let mut resumed = LensGpuWriter::open_with_capacity(&dir, 8).unwrap();
        assert_eq!(resumed.helper_epoch(), 2);
        resumed.write_batch(clock, &rows[7..9]).unwrap(); // seq 10..=12
        drop(resumed);

        let parsed = read_lens_gpu_ring(&dir).unwrap().unwrap();
        assert_eq!(parsed.header.write_seq, 12);
        assert_eq!(parsed.header.helper_epoch, 2);
        assert_eq!(parsed.records.len(), 8);
        assert_eq!(parsed.records.first().unwrap().seq, 5);
        assert_eq!(parsed.records.last().unwrap().seq, 12);
        assert_eq!(parsed.records.first().unwrap().helper_epoch, 1);
        assert_eq!(parsed.records.last().unwrap().helper_epoch, 2);
        assert_eq!(parsed.ring_overwritten, 4);
        assert_eq!(parsed.torn_slots, 0);

        // Corrupt one slot mid-record (torn write) and cut off trailing bytes.
        let path = dir.join(LENS_GPU_FILE);
        let mut raw = fs::read(&path).unwrap();
        raw[LENS_GPU_RECORD_BYTES + 20] ^= 0xff; // slot 0 (seq 9) corrupted
        raw.truncate(raw.len() - 40); // cut off last slot (slot 7 -> partial)
        fs::write(&path, &raw).unwrap();
        let parsed = read_lens_gpu_ring(&dir).unwrap().unwrap();
        assert_eq!(parsed.torn_slots, 1);
        assert_eq!(parsed.truncated_tail_bytes, LENS_GPU_RECORD_BYTES - 40);
        assert_eq!(parsed.records.len(), 6);

        fs::remove_dir_all(&dir).unwrap();
    }
}
