//! Pre-jail 2-file ring buffer rotation and safe descriptor-only I/O primitives.
//!
//! Pre-opens `slots[0]` (`lens-events.jsonl`) and `slots[1]` (`lens-events.1.jsonl`) BEFORE
//! Landlock/seccomp (Linux) or Seatbelt (macOS) with `O_RDWR | O_NOFOLLOW | O_CLOEXEC | O_NONBLOCK`,
//! `is_file() && nlink() == 1`, and `0o600` permissions.
//!
//! Post-jail rotation uses only `flock`, `lseek`, `pread`, `write`, and `ftruncate`, and no `open`,
//! `rename`, `unlink`, or `fstat`.

/// How a Lens L0 log handles reaching `max_bytes` per file.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum RotationMode {
    /// Default 2-file pre-opened ring buffer: rotates `slots[0]` -> `slots[1]` in place using
    /// descriptor-only syscalls so long sessions never stop logging late faults.
    #[default]
    Ring2,
    /// Legacy bounded single-file cap: stops writing at `max_bytes` after emitting `log.full`.
    StopAtCap,
}

#[cfg(unix)]
mod unix_impl {
    use crate::format::{LENS_EVENTS_FILE, LENS_EVENTS_PREVIOUS_FILE, OWNER_ONLY_MODE};
    use std::fs::{self, File, OpenOptions, Permissions};
    use std::io::{self, ErrorKind};
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
    use std::path::Path;
    use std::thread;
    use std::time::{Duration, Instant};

    pub const FLOCK_WAIT_LIMIT: Duration = Duration::from_millis(100);
    const FLOCK_INITIAL_BACKOFF: Duration = Duration::from_micros(250);
    const FLOCK_MAX_BACKOFF: Duration = Duration::from_millis(2);
    pub const TAIL_INSPECT_BYTES: u64 = 64 * 1024;
    const COPY_CHUNK_BYTES: usize = 64 * 1024;
    const REDUCED_MARKER_NEEDLE: &[u8] = b"\"kind\":\"log.reduced\"";
    const LEGACY_TRUNCATED_MARKER_NEEDLE: &[u8] = b"\"layer\":\"truncated\"";
    const FULL_MARKER_NEEDLE: &[u8] = b"\"kind\":\"log.full\"";

    /// Returns `true` when opening a Lens log path failed because the path was not a safe regular
    /// single-link file (symlink `ELOOP`, FIFO `ENXIO`, directory `EISDIR`, or hardlink).
    pub fn is_unsafe_path_error(err: &io::Error) -> bool {
        err.kind() == ErrorKind::InvalidInput
            || matches!(err.raw_os_error(), Some(libc::ELOOP | libc::ENXIO | libc::EISDIR))
    }

    /// Bounded exclusive `flock` RAII guard on a pre-opened descriptor.
    pub struct FlockGuard {
        fd: libc::c_int,
    }

    impl FlockGuard {
        pub fn acquire_bounded(fd: libc::c_int, limit: Duration) -> io::Result<Self> {
            let start = Instant::now();
            let mut backoff = FLOCK_INITIAL_BACKOFF;
            loop {
                // SAFETY: `fd` is a valid open descriptor owned by the caller across the guard's lifetime.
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
            // SAFETY: `self.fd` stays open while `FlockGuard` lives.
            let _ = unsafe { libc::flock(self.fd, libc::LOCK_UN) };
        }
    }

    /// Opens a single regular single-link `0o600` slot file using `O_NOFOLLOW | O_CLOEXEC | O_NONBLOCK`.
    /// When `append` is true, opens with `O_RDWR | O_APPEND`; otherwise `O_RDWR` (for the archive slot).
    pub fn open_safe_slot(path: &Path, append: bool) -> io::Result<(File, (u64, u64), u64)> {
        let mut opts = OpenOptions::new();
        opts.read(true)
            .create(true)
            .mode(OWNER_ONLY_MODE)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK);
        if append {
            opts.append(true);
        } else {
            opts.write(true);
        }
        let file = opts.open(path)?;
        let metadata = file.metadata()?;
        if !metadata.file_type().is_file() || metadata.nlink() != 1 {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                "lens event log path must be a regular file with a single link",
            ));
        }
        file.set_permissions(Permissions::from_mode(OWNER_ONLY_MODE))?;
        clear_nonblock(file.as_raw_fd());
        Ok((file, (metadata.dev(), metadata.ino()), metadata.len()))
    }

    /// Pre-opens fresh Linux startup pair (`slots[0] = lens-events.jsonl`, `slots[1] = lens-events.1.jsonl`),
    /// rotating any pre-existing non-empty `lens-events.jsonl` to `lens-events.1.jsonl` first.
    pub fn open_fresh_ring2_slots(run_folder: &Path) -> io::Result<[File; 2]> {
        let active_path = run_folder.join(LENS_EVENTS_FILE);
        let prev_path = run_folder.join(LENS_EVENTS_PREVIOUS_FILE);

        let mut probe = OpenOptions::new();
        probe
            .read(true)
            .append(true)
            .mode(OWNER_ONLY_MODE)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK);
        let active = match probe.open(&active_path) {
            Ok(earlier) => {
                let meta = earlier.metadata()?;
                if !meta.file_type().is_file() || meta.nlink() != 1 {
                    return Err(io::Error::new(
                        ErrorKind::InvalidInput,
                        "lens event log path must be a regular file with a single link",
                    ));
                }
                earlier.set_permissions(Permissions::from_mode(OWNER_ONLY_MODE))?;
                if meta.len() == 0 {
                    clear_nonblock(earlier.as_raw_fd());
                    earlier
                } else {
                    fs::rename(&active_path, &prev_path)?;
                    let fresh = probe.create_new(true).open(&active_path)?;
                    fresh.set_permissions(Permissions::from_mode(OWNER_ONLY_MODE))?;
                    clear_nonblock(fresh.as_raw_fd());
                    fresh
                }
            }
            Err(err) if err.kind() == ErrorKind::NotFound => {
                let fresh = probe.create_new(true).open(&active_path)?;
                fresh.set_permissions(Permissions::from_mode(OWNER_ONLY_MODE))?;
                clear_nonblock(fresh.as_raw_fd());
                fresh
            }
            Err(err) => return Err(err),
        };
        let (archive, _, _) = open_safe_slot(&prev_path, false)?;
        Ok([active, archive])
    }

    /// Rotates `active_fd` (`slots[0]`) into `archive_fd` (`slots[1]`) in place using only
    /// `flock`, `lseek`, `pread`, `write`, and `ftruncate` (zero `open`, `rename`, `unlink`, `fstat`).
    ///
    /// The caller must hold an exclusive `flock` on `active_fd`.
    pub fn rotate_slots_in_place(
        active_fd: libc::c_int,
        archive_fd: libc::c_int,
        active_len: u64,
        lock_budget: Duration,
    ) -> io::Result<()> {
        let _archive_guard = FlockGuard::acquire_bounded(archive_fd, lock_budget)?;
        rotate_own_slots(active_fd, archive_fd, active_len)
    }

    /// [`rotate_slots_in_place`] for a process that is the only one to write these files, and so needs no lock.
    pub fn rotate_own_slots(
        active_fd: libc::c_int,
        archive_fd: libc::c_int,
        active_len: u64,
    ) -> io::Result<()> {
        truncate_raw(archive_fd, 0)?;
        seek_start_raw(archive_fd)?;
        let mut buf = vec![0u8; COPY_CHUNK_BYTES];
        let mut offset = 0u64;
        while offset < active_len {
            let chunk = (active_len - offset).min(COPY_CHUNK_BYTES as u64) as usize;
            pread_exact(active_fd, offset, &mut buf[..chunk])?;
            write_all_raw(archive_fd, &buf[..chunk]).map_err(|(_, err)| err)?;
            offset = offset.saturating_add(chunk as u64);
        }
        truncate_raw(active_fd, 0)?;
        seek_start_raw(active_fd)?;
        Ok(())
    }

    pub fn clear_nonblock(fd: libc::c_int) {
        // SAFETY: `fd` is a verified open regular descriptor owned by this process.
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        if flags >= 0 && (flags & libc::O_NONBLOCK) != 0 {
            // SAFETY: clears `O_NONBLOCK` on the verified descriptor.
            let _ = unsafe { libc::fcntl(fd, libc::F_SETFL, flags & !libc::O_NONBLOCK) };
        }
    }

    /// Returns the file's current end offset using `lseek(SEEK_END)` (never calls `fstat`).
    pub fn seek_end_raw(fd: libc::c_int) -> io::Result<u64> {
        // SAFETY: `fd` is an open seekable regular file descriptor.
        let pos = unsafe { libc::lseek(fd, 0, libc::SEEK_END) };
        if pos < 0 { Err(io::Error::last_os_error()) } else { Ok(pos as u64) }
    }

    pub fn seek_start_raw(fd: libc::c_int) -> io::Result<()> {
        // SAFETY: `fd` is an open seekable regular file descriptor.
        let pos = unsafe { libc::lseek(fd, 0, libc::SEEK_SET) };
        if pos < 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
    }

    pub fn pread_at_most(fd: libc::c_int, mut offset: u64, mut buf: &mut [u8]) -> io::Result<usize> {
        let mut total = 0usize;
        while !buf.is_empty() {
            let off = libc::off_t::try_from(offset)
                .map_err(|_| io::Error::new(ErrorKind::InvalidInput, "offset exceeds off_t"))?;
            // SAFETY: `buf` points to `buf.len()` writable bytes for the duration of `pread`.
            let n = unsafe { libc::pread(fd, buf.as_mut_ptr().cast(), buf.len(), off) };
            if n > 0 {
                let read = n as usize;
                total += read;
                offset = offset.saturating_add(read as u64);
                buf = &mut buf[read..];
            } else if n == 0 {
                break;
            } else {
                let err = io::Error::last_os_error();
                if err.kind() != ErrorKind::Interrupted {
                    return Err(err);
                }
            }
        }
        Ok(total)
    }

    pub fn pwrite_all_raw(fd: libc::c_int, mut offset: u64, mut buf: &[u8]) -> io::Result<()> {
        while !buf.is_empty() {
            let off = libc::off_t::try_from(offset)
                .map_err(|_| io::Error::new(ErrorKind::InvalidInput, "offset exceeds off_t"))?;
            // SAFETY: `buf` points to `buf.len()` readable bytes for the duration of `pwrite`.
            let n = unsafe { libc::pwrite(fd, buf.as_ptr().cast(), buf.len(), off) };
            if n > 0 {
                let written = n as usize;
                offset = offset.saturating_add(written as u64);
                buf = &buf[written..];
            } else if n == 0 {
                return Err(io::Error::new(ErrorKind::WriteZero, "pwrite returned 0 bytes"));
            } else {
                let err = io::Error::last_os_error();
                if err.kind() != ErrorKind::Interrupted {
                    return Err(err);
                }
            }
        }
        Ok(())
    }

    pub fn pread_exact(fd: libc::c_int, mut offset: u64, mut buf: &mut [u8]) -> io::Result<()> {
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

    pub fn write_all_raw(fd: libc::c_int, buf: &[u8]) -> Result<(), (usize, io::Error)> {
        let mut written_total = 0usize;
        while written_total < buf.len() {
            let slice = &buf[written_total..];
            // SAFETY: `slice` points to `slice.len()` readable bytes for the duration of `write`.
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

    pub fn truncate_raw(fd: libc::c_int, len: u64) -> io::Result<()> {
        let off = libc::off_t::try_from(len)
            .map_err(|_| io::Error::new(ErrorKind::InvalidInput, "file length exceeds off_t"))?;
        // SAFETY: `fd` is an open writable descriptor under caller's exclusive `flock`.
        if unsafe { libc::ftruncate(fd, off) } == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
    }

    /// Verifies under `flock` that byte `current_len - 1` is `'\n'`. Trims any incomplete tail.
    pub fn verify_or_repair_tail_locked<FT>(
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

    /// Scans `[start_offset, end_len)` in bounded chunks via `pread` for `needle` (zero path ops).
    pub fn range_contains_needle(fd: libc::c_int, start_offset: u64, end_len: u64, needle: &[u8]) -> bool {
        if needle.is_empty() || end_len <= start_offset {
            return false;
        }
        let overlap = needle.len().saturating_sub(1);
        let mut offset = start_offset;
        let mut buf = vec![0u8; TAIL_INSPECT_BYTES as usize];
        while offset < end_len {
            let chunk = (end_len - offset).min(TAIL_INSPECT_BYTES) as usize;
            if pread_exact(fd, offset, &mut buf[..chunk]).is_err() {
                return false;
            }
            if buf[..chunk].windows(needle.len()).any(|w| w == needle) {
                return true;
            }
            let next = offset.saturating_add(chunk as u64);
            if next >= end_len {
                break;
            }
            offset = next.saturating_sub(overlap as u64);
        }
        false
    }

    /// Scans `[0, scan_len)` in bounded chunks via `pread` for `log.reduced` or `log.full` markers.
    pub fn file_marker_flags(fd: libc::c_int, scan_len: u64) -> (bool, bool) {
        let max_needle = REDUCED_MARKER_NEEDLE
            .len()
            .max(LEGACY_TRUNCATED_MARKER_NEEDLE.len())
            .max(FULL_MARKER_NEEDLE.len());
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
}

#[cfg(unix)]
pub use unix_impl::{
    FLOCK_WAIT_LIMIT, FlockGuard, TAIL_INSPECT_BYTES, clear_nonblock, file_marker_flags,
    is_unsafe_path_error, open_fresh_ring2_slots, open_safe_slot, pread_at_most, pread_exact, pwrite_all_raw,
    range_contains_needle, rotate_own_slots, rotate_slots_in_place, seek_end_raw, seek_start_raw,
    truncate_raw, verify_or_repair_tail_locked, write_all_raw,
};
