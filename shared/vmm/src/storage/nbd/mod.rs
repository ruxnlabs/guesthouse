// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! NBD block backend for host-drive partitions (`guesthouse-partitions`) and confined disk-image
//! servers (such as `qemu-storage-daemon`).
//!
//! Host-drive partitions stay strictly one request at a time with no extra threads. Disk images
//! use a bounded pipelined session with a single lazily-spawned reader thread so confinement can
//! still be entered while the VMM is single-threaded.

mod session;
mod wire;

#[cfg(test)]
mod tests;

use std::io;
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use guesthouse_nbd_server::protocol::*;

use self::session::{MAX_IN_FLIGHT_BYTES, MAX_IN_FLIGHT_REQUESTS, Session, WireOutcome};
use self::wire::{
    CMD_FLAG_NO_HOLE, Export, FLAG_READ_ONLY, FLAG_SEND_TRIM, FLAG_SEND_WRITE_ZEROES, HANDSHAKE_WAIT,
    MAX_TRANSFER_BYTES, NBD_ENOTSUP, NbdMode, handshake,
};
use super::sectors::check_sectors;
use super::{BlockBackend, Flushed, check_range, checked_len};
use crate::mem::{volatile_copy_from_guest, volatile_copy_to_guest};

/// Static zero source for fallback zeroing so `write_zeroes` allocates nothing on the heap while
/// matching the previous 1 MiB wire chunk size on host partitions.
const ZERO_CHUNK: usize = MAX_TRANSFER_BYTES as usize;
static ZEROES: [u8; ZERO_CHUNK] = [0; ZERO_CHUNK];

/// Small writes up to this size stage on the stack instead of heap-allocating per I/O.
const STACK_WRITE_BYTES: usize = 8192;

/// Only an explicit disk-image server reply can request a space pause. In particular
/// a local fsync, a host partition and a socket error can all carry the same errno.
#[derive(Debug)]
pub(super) struct ImageFlushFull;

impl std::fmt::Display for ImageFlushFull {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        io::Error::from_raw_os_error(libc::ENOSPC).fmt(out)
    }
}

impl std::error::Error for ImageFlushFull {}

pub struct NbdBackend {
    session: Session,
    /// Tracks whether any `CMD_FLUSH` has failed; once set, every future
    /// flush continues to report an error (while still flushing newer writes when the socket lives).
    flushed: Arc<Mutex<Flushed>>,
    mode: NbdMode,
    export: Export,
    no_trim: AtomicBool,
    no_write_zeroes: AtomicBool,
    serial: String,
}

impl NbdBackend {
    /// Connects to `guesthouse-partitions` (host drive partitions, one request at a time).
    pub fn connect(stream: UnixStream, serial: String) -> io::Result<Self> {
        Self::connect_with_options(
            stream,
            serial,
            NbdMode::Partitions,
            HANDSHAKE_WAIT,
            1,
            MAX_IN_FLIGHT_BYTES,
        )
    }

    /// Connects to an NBD disk-image server (for example a confined `qemu-storage-daemon`).
    pub fn connect_image(stream: UnixStream, serial: String, read_only: bool) -> io::Result<Self> {
        Self::connect_with_options(
            stream,
            serial,
            NbdMode::Image { read_only },
            HANDSHAKE_WAIT,
            MAX_IN_FLIGHT_REQUESTS,
            MAX_IN_FLIGHT_BYTES,
        )
    }

    fn connect_with_options(
        stream: UnixStream,
        serial: String,
        mode: NbdMode,
        handshake_wait: Duration,
        max_requests: usize,
        max_bytes: usize,
    ) -> io::Result<Self> {
        // A launcher may hand over a socket left non-blocking (for example after a timed connect)
        // or with inherited socket timeouts; transmission expects a blocking socket with none.
        stream.set_nonblocking(false)?;
        stream.set_read_timeout(None)?;
        stream.set_write_timeout(None)?;
        let mut export = handshake(&stream, mode, handshake_wait)?;
        let no_trim = export.flags & FLAG_SEND_TRIM == 0;
        let no_write_zeroes = export.flags & FLAG_SEND_WRITE_ZEROES == 0;
        let flushed = Arc::new(Mutex::new(Flushed::default()));
        let session = match mode {
            NbdMode::Partitions => Session::serial(stream, mode),
            NbdMode::Image { .. } => {
                // Keep every single transfer within the pipelined byte budget so one request can
                // never deadlock waiting for more memory than the session allows.
                let block = export.guest_block as usize;
                let capped = max_bytes.max(block);
                let aligned_budget = (capped - (capped % block)).min(u32::MAX as usize) as u32;
                export.max_transfer = export.max_transfer.min(aligned_budget);
                Session::pipelined(stream, mode, max_requests, capped, Arc::clone(&flushed))
            }
        };
        Ok(Self {
            session,
            flushed,
            mode,
            export,
            no_trim: AtomicBool::new(no_trim),
            no_write_zeroes: AtomicBool::new(no_write_zeroes),
            serial,
        })
    }

    fn mark_lost(&self) {
        self.flushed.lock().unwrap_or_else(PoisonError::into_inner).lost = true;
    }

    fn check_lost(&self) -> io::Result<()> {
        self.flushed.lock().unwrap_or_else(PoisonError::into_inner).said()
    }

    fn ensure_writable(&self) -> io::Result<()> {
        if self.read_only() {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "disk is read-only"));
        }
        Ok(())
    }

    fn ask_wire(
        &self,
        flags: u16,
        kind: u16,
        offset: u64,
        length: u32,
        out: &[u8],
        expected_read_len: usize,
    ) -> io::Result<Vec<u8>> {
        match self.session.execute(flags, kind, offset, length, out, expected_read_len) {
            WireOutcome::Ok(data) => Ok(data),
            WireOutcome::ServerError(code)
                if code == libc::ENOSPC as u32
                    && kind == CMD_FLUSH
                    && matches!(self.mode, NbdMode::Image { .. }) =>
            {
                Err(io::Error::new(io::ErrorKind::StorageFull, ImageFlushFull))
            }
            // The protocol's numbers for these are Linux's.
            WireOutcome::ServerError(code) => Err(io::Error::from_raw_os_error(code.min(4095) as i32)),
            WireOutcome::TransportError(err) => Err(err),
        }
    }

    fn write_zero_bytes(&self, offset: u64, len: u64) -> io::Result<()> {
        let max_chunk = u64::from(self.export.max_transfer).min(ZERO_CHUNK as u64);
        let mut done = 0u64;
        while done < len {
            let chunk = (len - done).min(max_chunk) as usize;
            self.ask_wire(0, CMD_WRITE, offset + done, chunk as u32, &ZEROES[..chunk], 0)?;
            done += chunk as u64;
        }
        Ok(())
    }
}

/// Cursor walking scatter/gather guest slices across request chunks.
#[derive(Default)]
struct SpanCursor {
    span: usize,
    within: usize,
}

impl SpanCursor {
    fn advance<P: Copy>(
        &mut self,
        spans: &[(P, usize)],
        len: usize,
        mut copy: impl FnMut(P, usize, usize, usize),
    ) {
        let mut done = 0;
        while done < len {
            let (pointer, size) = spans[self.span];
            let piece = (size - self.within).min(len - done);
            if piece > 0 {
                copy(pointer, self.within, done, piece);
            }
            done += piece;
            self.within += piece;
            if self.within == size {
                self.span += 1;
                self.within = 0;
            }
        }
    }
}

impl BlockBackend for NbdBackend {
    fn capacity_bytes(&self) -> u64 {
        self.export.bytes
    }

    /// For partitions: the made disk's own block size. For disk images: 512..=4096 (mapping a 1-byte
    /// server minimum to 512).
    fn logical_block_size(&self) -> u32 {
        self.export.guest_block
    }

    fn physical_block_size(&self) -> u32 {
        let preferred = self.export.preferred;
        if preferred.is_power_of_two() {
            preferred.clamp(self.export.guest_block, 4096)
        } else {
            self.export.guest_block
        }
    }

    fn discard_granularity(&self) -> u32 {
        self.physical_block_size()
    }

    fn writeback(&self) -> bool {
        true
    }

    fn read_only(&self) -> bool {
        match self.mode {
            NbdMode::Partitions => self.export.flags & FLAG_READ_ONLY != 0,
            NbdMode::Image { read_only } => read_only,
        }
    }

    fn serial(&self) -> &str {
        &self.serial
    }

    unsafe fn readv(&self, offset: u64, slices: &mut [(*mut u8, usize)]) -> io::Result<()> {
        let total = checked_len(self.export.bytes, offset, slices)?;
        check_sectors(self.export.guest_block, offset, total)?;
        if total == 0 {
            return Ok(());
        }
        let max_chunk = u64::from(self.export.max_transfer);
        let mut cursor = SpanCursor::default();
        let mut done = 0u64;
        while done < total {
            let chunk = (total - done).min(max_chunk) as usize;
            let data = self.ask_wire(0, CMD_READ, offset + done, chunk as u32, &[], chunk)?;
            cursor.advance(slices, chunk, |span, within, at, len| {
                // SAFETY: caller guarantees writable guest RAM spans, `advance` stays in bounds, and
                // volatile stores avoid data-race UB with a running guest.
                unsafe { volatile_copy_to_guest(&data[at..at + len], span.add(within)) };
            });
            self.session.return_read_buf(data);
            done += chunk as u64;
        }
        Ok(())
    }

    unsafe fn writev(&self, offset: u64, slices: &[(*const u8, usize)]) -> io::Result<()> {
        self.ensure_writable()?;
        let total = checked_len(self.export.bytes, offset, slices)?;
        check_sectors(self.export.guest_block, offset, total)?;
        if total == 0 {
            return Ok(());
        }
        let max_chunk = u64::from(self.export.max_transfer);
        let mut cursor = SpanCursor::default();
        if total <= STACK_WRITE_BYTES as u64 && total <= max_chunk {
            let len = total as usize;
            let mut stack_buf = [0u8; STACK_WRITE_BYTES];
            cursor.advance(slices, len, |span, within, at, piece| {
                // SAFETY: caller guarantees readable guest RAM spans, `advance` stays in bounds, and
                // volatile loads avoid data-race UB with a running guest.
                unsafe { volatile_copy_from_guest(span.add(within), &mut stack_buf[at..at + piece]) };
            });
            // Every write chunk waits for the server's reply before returning. A split write
            // completes to the guest (and any controller FUA flush is issued) only after the
            // server has acknowledged all chunks, which matches what NBD guarantees `CMD_FLUSH`
            // covers.
            self.ask_wire(0, CMD_WRITE, offset, len as u32, &stack_buf[..len], 0)?;
            return Ok(());
        }
        let mut buf = vec![0u8; total.min(max_chunk) as usize];
        let mut done = 0u64;
        while done < total {
            let chunk = (total - done).min(max_chunk) as usize;
            cursor.advance(slices, chunk, |span, within, at, len| {
                // SAFETY: caller guarantees readable guest RAM spans, `advance` stays in bounds, and
                // volatile loads avoid data-race UB with a running guest.
                unsafe { volatile_copy_from_guest(span.add(within), &mut buf[at..at + len]) };
            });
            self.ask_wire(0, CMD_WRITE, offset + done, chunk as u32, &buf[..chunk], 0)?;
            done += chunk as u64;
        }
        Ok(())
    }

    /// Sends `CMD_FLUSH` directly without draining unrelated in-flight writes: NBD requires a
    /// flush to cover every write replied to before `CMD_FLUSH` is sent, and `writev`/`write_zeroes`
    /// only report completion to the guest (or proceed to a controller's FUA flush) once the
    /// server has replied to every chunk.
    fn flush(&self) -> io::Result<()> {
        match self.mode {
            // The serial session has no reader thread to record a failure before the next reply.
            NbdMode::Partitions => self
                .flushed
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .sync(|| self.ask_wire(0, CMD_FLUSH, 0, 0, &[], 0).map(|_| ())),
            NbdMode::Image { read_only: true } => Ok(()),
            NbdMode::Image { read_only: false } => {
                if let Err(err) = self.ask_wire(0, CMD_FLUSH, 0, 0, &[], 0) {
                    self.mark_lost();
                    return Err(err);
                }
                self.check_lost()
            }
        }
    }

    fn discard(&self, offset: u64, len: u64) -> io::Result<()> {
        self.ensure_writable()?;
        check_range(self.export.bytes, offset, len)?;
        if self.no_trim.load(Ordering::Relaxed) {
            return Ok(());
        }
        let align = u64::from(self.export.guest_block);
        // Trim only whole guest blocks strictly inside the range so neighbouring sectors stay intact.
        let start = offset.next_multiple_of(align);
        let end = (offset + len) & !(align - 1);
        if start >= end {
            return Ok(());
        }
        let max_chunk = u64::from(self.export.max_cmd);
        let mut pos = start;
        while pos < end {
            let chunk = (end - pos).min(max_chunk) as u32;
            match self.ask_wire(0, CMD_TRIM, pos, chunk, &[], 0) {
                Ok(_) => {}
                Err(err) if err.raw_os_error() == Some(NBD_ENOTSUP) => {
                    self.no_trim.store(true, Ordering::Relaxed);
                    return Ok(());
                }
                Err(err) => return Err(err),
            }
            pos += u64::from(chunk);
        }
        Ok(())
    }

    fn write_zeroes(&self, offset: u64, len: u64, unmap: bool) -> io::Result<()> {
        self.ensure_writable()?;
        check_range(self.export.bytes, offset, len)?;
        check_sectors(self.export.guest_block, offset, len)?;
        if len == 0 {
            return Ok(());
        }
        if !self.no_write_zeroes.load(Ordering::Relaxed) {
            // `NBD_CMD_WRITE_ZEROES` always guarantees reading back zeroes; `NO_HOLE` preserves
            // allocation when the guest did not ask to deallocate.
            let flags = if unmap { 0 } else { CMD_FLAG_NO_HOLE };
            let max_chunk = u64::from(self.export.max_cmd);
            let mut done = 0u64;
            while done < len {
                let chunk = (len - done).min(max_chunk) as u32;
                match self.ask_wire(flags, CMD_WRITE_ZEROES, offset + done, chunk, &[], 0) {
                    Ok(_) => {
                        done += u64::from(chunk);
                    }
                    Err(err) if err.raw_os_error() == Some(NBD_ENOTSUP) => {
                        if unmap {
                            self.no_write_zeroes.store(true, Ordering::Relaxed);
                        }
                        return self.write_zero_bytes(offset + done, len - done);
                    }
                    Err(err) => return Err(err),
                }
            }
            return Ok(());
        }
        self.write_zero_bytes(offset, len)
    }
}
