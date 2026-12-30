// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! NBD request transports: a single-request-at-a-time session for host-drive partitions and a
//! pipelined, bounded, out-of-order session with a single lazily-spawned reader thread for disk
//! images.

use std::collections::HashMap;
use std::io::{self, ErrorKind, Read};
use std::net::Shutdown;
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::Instant;

use guesthouse_nbd_server::protocol::*;

use super::wire::{
    DISC_WAIT, NbdMode, SIMPLE_REPLY_HEADER_LEN, broken, decode_simple_reply, encode_request,
    read_exact_deadline, send_frame_deadline,
};
use crate::storage::Flushed;

/// Maximum number of concurrent in-flight NBD requests on a pipelined image connection.
pub(super) const MAX_IN_FLIGHT_REQUESTS: usize = 64;
/// Maximum combined payload bytes across all in-flight reads and writes on one connection.
pub(super) const MAX_IN_FLIGHT_BYTES: usize = 16 << 20;
/// Staging buffer owned by the reader thread so a reply header and payload (or a burst of
/// pipelined replies) can be pulled in a single socket read.
const READ_STAGING_BYTES: usize = 64 << 10;
/// Upper bound on recycled read buffers kept between requests.
const RECYCLE_BUF_MAX_BYTES: usize = 64 << 10;

/// Result of a single NBD wire request.
pub(super) enum WireOutcome {
    /// Reply arrived with NBD status `0`; for reads, `Vec<u8>` holds the exact requested bytes.
    Ok(Vec<u8>),
    /// Server returned a non-zero NBD wire error code while keeping the stream synchronized.
    ServerError(u32),
    /// Socket error, timeout, or protocol violation; the session is permanently dead.
    TransportError(io::Error),
}

pub(super) enum Session {
    Serial(SerialSession),
    Pipelined(PipelinedSession),
}

impl Session {
    pub(super) fn serial(stream: UnixStream, mode: NbdMode) -> Self {
        Self::Serial(SerialSession { stream: Mutex::new(Some(stream)), mode })
    }

    pub(super) fn pipelined(
        stream: UnixStream,
        mode: NbdMode,
        max_requests: usize,
        max_bytes: usize,
        flushed: Arc<Mutex<Flushed>>,
    ) -> Self {
        Self::Pipelined(PipelinedSession::new(stream, mode, max_requests, max_bytes, flushed))
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn execute(
        &self,
        flags: u16,
        kind: u16,
        offset: u64,
        length: u32,
        out: &[u8],
        expected_read_len: usize,
    ) -> WireOutcome {
        match self {
            Self::Serial(s) => s.execute(flags, kind, offset, length, out, expected_read_len),
            Self::Pipelined(p) => p.execute(flags, kind, offset, length, out, expected_read_len),
        }
    }

    pub(super) fn return_read_buf(&self, buf: Vec<u8>) {
        if let Self::Pipelined(p) = self {
            p.core.return_read_buf(buf);
        }
    }

    #[cfg(test)]
    pub(super) fn shutdown_socket_for_test(&self) {
        match self {
            Self::Serial(s) => {
                let held = s.stream.lock().unwrap();
                if let Some(stream) = held.as_ref() {
                    let _ = stream.shutdown(Shutdown::Both);
                }
            }
            Self::Pipelined(p) => {
                let _ = p.core.stream.shutdown(Shutdown::Both);
            }
        }
    }

    #[cfg(test)]
    pub(super) fn is_dead_for_test(&self) -> bool {
        match self {
            Self::Serial(s) => s.stream.lock().unwrap().is_none(),
            Self::Pipelined(p) => p.core.dead_fast.load(Ordering::Acquire),
        }
    }

    #[cfg(test)]
    pub(super) fn is_reader_started_for_test(&self) -> bool {
        match self {
            Self::Serial(_) => false,
            Self::Pipelined(p) => p.reader_started.load(Ordering::Acquire),
        }
    }

    #[cfg(test)]
    pub(super) fn in_flight_count_for_test(&self) -> usize {
        match self {
            Self::Serial(_) => 0,
            Self::Pipelined(p) => p.core.state.lock().unwrap().reserved_requests,
        }
    }

    #[cfg(test)]
    pub(super) fn panic_reader_on_next_reply_for_test(&self) {
        if let Self::Pipelined(p) = self {
            p.core.panic_reader_on_reply.store(true, Ordering::Release);
        }
    }
}

fn gone_error(mode: NbdMode) -> io::Error {
    let msg = match mode {
        NbdMode::Partitions => "the program that serves the partitions has gone",
        NbdMode::Image { .. } => "the program that serves the disk image has gone",
    };
    io::Error::new(ErrorKind::BrokenPipe, msg)
}

// ---------------------------------------------------------------------------
// Serial Session (Host Partitions: One Request at a Time, Zero Extra Threads)
// ---------------------------------------------------------------------------

pub(super) struct SerialSession {
    stream: Mutex<Option<UnixStream>>,
    mode: NbdMode,
}

impl SerialSession {
    fn execute(
        &self,
        flags: u16,
        kind: u16,
        offset: u64,
        length: u32,
        out: &[u8],
        expected_read_len: usize,
    ) -> WireOutcome {
        let mut held = self.stream.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(stream) = held.as_ref() else {
            return WireOutcome::TransportError(gone_error(self.mode));
        };
        let fd = stream.as_raw_fd();
        // With one request at a time, the offset distinguishes an answer from the previous one.
        let cookie = offset;
        let request = encode_request(flags, kind, cookie, offset, length);
        let exchange = || -> io::Result<WireOutcome> {
            send_frame_deadline(fd, &request, out, None)?;
            let mut header = [0u8; SIMPLE_REPLY_HEADER_LEN];
            read_exact_deadline(fd, &mut header, None)?;
            let (code, reply_cookie) = decode_simple_reply(self.mode, header)?;
            if reply_cookie != cookie {
                return Err(broken(self.mode, "an answer to another request"));
            }
            if code != 0 {
                return Ok(WireOutcome::ServerError(code));
            }
            let mut back = vec![0u8; expected_read_len];
            if expected_read_len > 0 {
                read_exact_deadline(fd, &mut back, None)?;
            }
            Ok(WireOutcome::Ok(back))
        };
        match exchange() {
            Ok(outcome) => outcome,
            Err(err) => {
                if let Some(dead) = held.take() {
                    let _ = dead.shutdown(Shutdown::Both);
                }
                WireOutcome::TransportError(err)
            }
        }
    }
}

impl Drop for SerialSession {
    fn drop(&mut self) {
        if let Some(stream) = self.stream.get_mut().unwrap_or_else(PoisonError::into_inner).take() {
            let request = encode_request(0, CMD_DISC, 0, 0, 0);
            let _ = send_frame_deadline(stream.as_raw_fd(), &request, &[], Some(Instant::now() + DISC_WAIT));
            let _ = stream.shutdown(Shutdown::Both);
        }
    }
}

// ---------------------------------------------------------------------------
// Pipelined Session (Disk Images: Concurrent Requests + Single Reader Thread)
// ---------------------------------------------------------------------------

struct Waiter {
    outcome: Mutex<Option<WireOutcome>>,
    done: Condvar,
}

impl Waiter {
    fn new() -> Self {
        Self { outcome: Mutex::new(None), done: Condvar::new() }
    }

    fn complete(&self, outcome: WireOutcome) {
        let mut slot = self.outcome.lock().unwrap_or_else(PoisonError::into_inner);
        if slot.is_none() {
            *slot = Some(outcome);
            self.done.notify_one();
        }
    }

    fn wait(&self) -> WireOutcome {
        let mut slot = self.outcome.lock().unwrap_or_else(PoisonError::into_inner);
        loop {
            if let Some(outcome) = slot.take() {
                return outcome;
            }
            slot = self.done.wait(slot).unwrap_or_else(PoisonError::into_inner);
        }
    }
}

struct InFlight {
    expected_read_len: usize,
    reserved_bytes: usize,
    is_flush: bool,
    waiter: Arc<Waiter>,
}

struct SessionState {
    dead: Option<(ErrorKind, String)>,
    closing: bool,
    next_cookie: u64,
    in_flight: HashMap<u64, InFlight>,
    reserved_requests: usize,
    reserved_bytes: usize,
}

struct PipelinedCore {
    stream: UnixStream,
    mode: NbdMode,
    max_requests: usize,
    max_bytes: usize,
    dead_fast: AtomicBool,
    flushed: Arc<Mutex<Flushed>>,
    write_lock: Mutex<()>,
    state: Mutex<SessionState>,
    state_cv: Condvar,
    recycle: Mutex<Vec<Vec<u8>>>,
    #[cfg(test)]
    panic_reader_on_reply: AtomicBool,
}

impl PipelinedCore {
    fn take_read_buf(&self, len: usize) -> Vec<u8> {
        if len == 0 {
            return Vec::new();
        }
        if len <= RECYCLE_BUF_MAX_BYTES {
            let mut pool = self.recycle.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(pos) = pool.iter().position(|buf| buf.capacity() >= len) {
                let mut buf = pool.swap_remove(pos);
                buf.resize(len, 0);
                return buf;
            }
        }
        vec![0u8; len]
    }

    fn return_read_buf(&self, mut buf: Vec<u8>) {
        if buf.capacity() == 0 || buf.capacity() > RECYCLE_BUF_MAX_BYTES {
            return;
        }
        if self.dead_fast.load(Ordering::Relaxed) {
            return;
        }
        buf.clear();
        let mut pool = self.recycle.lock().unwrap_or_else(PoisonError::into_inner);
        if pool.len() < self.max_requests {
            pool.push(buf);
        }
    }

    fn dead_error(&self, st: &SessionState) -> io::Error {
        if let Some((kind, ref msg)) = st.dead {
            io::Error::new(kind, msg.clone())
        } else {
            gone_error(self.mode)
        }
    }

    /// Permanently terminates the session, shuts down the socket to wake the reader thread and any
    /// blocked sender, and fails every pending waiter without ever reconnecting or retrying.
    fn fail_session(&self, err: &io::Error) {
        // Already set when we let go of the disk ourselves.
        if !self.dead_fast.swap(true, Ordering::AcqRel) {
            eprintln!("guesthouse-vmm: a disk image is lost until the next start: {err}");
        }
        let (waiters, lost_flush) = {
            let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            if st.dead.is_none() {
                st.dead = Some((ErrorKind::BrokenPipe, format!("{err}")));
            }
            let lost_flush = st.in_flight.values().any(|entry| entry.is_flush);
            st.reserved_requests = 0;
            st.reserved_bytes = 0;
            let drained: Vec<_> = st.in_flight.drain().map(|(_, entry)| entry.waiter).collect();
            self.state_cv.notify_all();
            (drained, lost_flush)
        };
        if lost_flush {
            self.flushed.lock().unwrap_or_else(PoisonError::into_inner).lost = true;
        }
        let _ = self.stream.shutdown(Shutdown::Both);
        self.recycle.lock().unwrap_or_else(PoisonError::into_inner).clear();
        for waiter in waiters {
            waiter.complete(WireOutcome::TransportError(io::Error::new(err.kind(), err.to_string())));
        }
    }

    /// Reserves one request slot and `reserve_bytes` of memory budget, registers the unique cookie
    /// BEFORE any bytes touch the socket, and returns `(cookie, waiter)`.
    fn reserve(
        &self,
        expected_read_len: usize,
        reserve_bytes: usize,
        is_flush: bool,
    ) -> io::Result<(u64, Arc<Waiter>)> {
        let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        loop {
            if st.dead.is_some() {
                return Err(self.dead_error(&st));
            }
            let fits_count = st.reserved_requests < self.max_requests;
            let fits_bytes = st.reserved_bytes.saturating_add(reserve_bytes) <= self.max_bytes;
            if fits_count && fits_bytes {
                break;
            }
            st = self.state_cv.wait(st).unwrap_or_else(PoisonError::into_inner);
        }

        let cookie = loop {
            let candidate = st.next_cookie;
            st.next_cookie = st.next_cookie.wrapping_add(1).max(1);
            if !st.in_flight.contains_key(&candidate) {
                break candidate;
            }
        };
        let waiter = Arc::new(Waiter::new());
        st.in_flight.insert(
            cookie,
            InFlight {
                expected_read_len,
                reserved_bytes: reserve_bytes,
                is_flush,
                waiter: Arc::clone(&waiter),
            },
        );
        st.reserved_requests += 1;
        st.reserved_bytes += reserve_bytes;
        Ok((cookie, waiter))
    }
}

pub(super) struct PipelinedSession {
    core: Arc<PipelinedCore>,
    /// Fast check avoiding `reader_handle` lock on every I/O once the single reader thread is up.
    reader_started: AtomicBool,
    /// Lazily spawned on first I/O so `connect_image` keeps the VMM single-threaded prior to jail.
    reader_handle: Mutex<Option<JoinHandle<()>>>,
}

impl PipelinedSession {
    fn new(
        stream: UnixStream,
        mode: NbdMode,
        max_requests: usize,
        max_bytes: usize,
        flushed: Arc<Mutex<Flushed>>,
    ) -> Self {
        let core = Arc::new(PipelinedCore {
            stream,
            mode,
            max_requests: max_requests.max(1),
            max_bytes: max_bytes.max(1),
            dead_fast: AtomicBool::new(false),
            flushed,
            write_lock: Mutex::new(()),
            state: Mutex::new(SessionState {
                dead: None,
                closing: false,
                next_cookie: 1,
                in_flight: HashMap::with_capacity(max_requests.min(MAX_IN_FLIGHT_REQUESTS)),
                reserved_requests: 0,
                reserved_bytes: 0,
            }),
            state_cv: Condvar::new(),
            recycle: Mutex::new(Vec::new()),
            #[cfg(test)]
            panic_reader_on_reply: AtomicBool::new(false),
        });
        Self { core, reader_started: AtomicBool::new(false), reader_handle: Mutex::new(None) }
    }

    fn ensure_reader_started(&self) -> io::Result<()> {
        if self.reader_started.load(Ordering::Acquire) {
            return Ok(());
        }
        let mut slot = self.reader_handle.lock().unwrap_or_else(PoisonError::into_inner);
        if self.reader_started.load(Ordering::Acquire) {
            return Ok(());
        }
        if self.core.dead_fast.load(Ordering::Acquire) {
            let st = self.core.state.lock().unwrap_or_else(PoisonError::into_inner);
            return Err(self.core.dead_error(&st));
        }
        let core = Arc::clone(&self.core);
        let handle = thread::Builder::new().name("nbd-reader".into()).spawn(move || reader_loop(core))?;
        *slot = Some(handle);
        self.reader_started.store(true, Ordering::Release);
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn execute(
        &self,
        flags: u16,
        kind: u16,
        offset: u64,
        length: u32,
        out: &[u8],
        expected_read_len: usize,
    ) -> WireOutcome {
        if let Err(err) = self.ensure_reader_started() {
            return WireOutcome::TransportError(err);
        }

        let reserve_bytes = out.len().max(expected_read_len);
        let (cookie, waiter) = match self.core.reserve(expected_read_len, reserve_bytes, kind == CMD_FLUSH) {
            Ok(pair) => pair,
            Err(err) => return WireOutcome::TransportError(err),
        };

        let header = encode_request(flags, kind, cookie, offset, length);
        let send_result = {
            let _tx = self.core.write_lock.lock().unwrap_or_else(PoisonError::into_inner);
            if self.core.dead_fast.load(Ordering::Acquire) {
                Err(gone_error(self.core.mode))
            } else {
                // Requests carry no per-op timeout so a slow disk or pause cannot kill the image;
                // pause, reset, and shutdown enforce their own deadlines, and `fail_session`
                // shuts down the socket to wake any sender blocked on a full buffer.
                send_frame_deadline(self.core.stream.as_raw_fd(), &header, out, None)
            }
        };
        if let Err(err) = send_result {
            self.core.fail_session(&err);
            return WireOutcome::TransportError(err);
        }

        waiter.wait()
    }
}

impl Drop for PipelinedSession {
    fn drop(&mut self) {
        let was_dead = {
            let mut st = self.core.state.lock().unwrap_or_else(PoisonError::into_inner);
            st.closing = true;
            st.dead.is_some()
        };
        if !was_dead {
            let request = encode_request(0, CMD_DISC, 0, 0, 0);
            let _ = send_frame_deadline(
                self.core.stream.as_raw_fd(),
                &request,
                &[],
                Some(Instant::now() + DISC_WAIT),
            );
        }
        // Wake the reader thread immediately even if the server never closes on CMD_DISC.
        self.core.dead_fast.store(true, Ordering::Release);
        let _ = self.core.stream.shutdown(Shutdown::Both);
        if let Some(handle) = self.reader_handle.get_mut().unwrap_or_else(PoisonError::into_inner).take() {
            let _ = handle.join();
        }
        self.core.recycle.lock().unwrap_or_else(PoisonError::into_inner).clear();
    }
}

/// Buffered reader over `&UnixStream` that pulls reply headers and payloads in batched syscalls and
/// detects unsolicited or trailing excess bytes from a misbehaving server.
struct ReaderBuffer {
    buf: Vec<u8>,
    pos: usize,
    len: usize,
}

impl ReaderBuffer {
    fn new() -> Self {
        Self { buf: vec![0u8; READ_STAGING_BYTES], pos: 0, len: 0 }
    }

    fn has_buffered(&self) -> bool {
        self.pos < self.len
    }

    fn refill(&mut self, mut stream: &UnixStream) -> io::Result<usize> {
        loop {
            match stream.read(&mut self.buf) {
                Ok(n) => {
                    self.pos = 0;
                    self.len = n;
                    return Ok(n);
                }
                Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                Err(err) => return Err(err),
            }
        }
    }

    fn read_exact(&mut self, mut stream: &UnixStream, mut dst: &mut [u8]) -> io::Result<()> {
        while !dst.is_empty() {
            let avail = self.len - self.pos;
            if avail > 0 {
                let take = avail.min(dst.len());
                dst[..take].copy_from_slice(&self.buf[self.pos..self.pos + take]);
                self.pos += take;
                dst = &mut dst[take..];
                continue;
            }
            // Bypass staging for large reads directly into the bounded caller buffer.
            if dst.len() >= self.buf.len() {
                match stream.read(dst) {
                    Ok(0) => return Err(ErrorKind::UnexpectedEof.into()),
                    Ok(n) => dst = &mut dst[n..],
                    Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                    Err(err) => return Err(err),
                }
            } else if self.refill(stream)? == 0 {
                return Err(ErrorKind::UnexpectedEof.into());
            }
        }
        Ok(())
    }
}

/// Ensures any exit from `reader_loop`—including a panic unwind—permanently fails the session,
/// shuts down the socket to unblock senders, and wakes every waiter including a reply already
/// removed from `in_flight`.
struct ReaderGuard {
    core: Arc<PipelinedCore>,
    current: Option<(Arc<Waiter>, bool)>,
    clean_exit: bool,
}

impl Drop for ReaderGuard {
    fn drop(&mut self) {
        if !self.clean_exit {
            let err = io::Error::other("NBD reader thread stopped unexpectedly");
            self.core.fail_session(&err);
        }
        if let Some((waiter, is_flush)) = self.current.take() {
            if is_flush {
                self.core.flushed.lock().unwrap_or_else(PoisonError::into_inner).lost = true;
            }
            waiter.complete(WireOutcome::TransportError(gone_error(self.core.mode)));
        }
    }
}

fn reader_loop(core: Arc<PipelinedCore>) {
    let mut guard = ReaderGuard { core: Arc::clone(&core), current: None, clean_exit: false };
    let mut rbuf = ReaderBuffer::new();
    let stream = &core.stream;

    loop {
        if core.dead_fast.load(Ordering::Acquire) {
            guard.clean_exit = true;
            return;
        }
        if !rbuf.has_buffered() {
            match rbuf.refill(stream) {
                Ok(0) => {
                    let clean_close = {
                        let st = core.state.lock().unwrap_or_else(PoisonError::into_inner);
                        st.closing && st.in_flight.is_empty()
                    };
                    if !clean_close {
                        let err = io::Error::new(ErrorKind::UnexpectedEof, "NBD server closed the socket");
                        core.fail_session(&err);
                    }
                    guard.clean_exit = true;
                    return;
                }
                Ok(_) => {}
                Err(err) => {
                    let clean_close = {
                        let st = core.state.lock().unwrap_or_else(PoisonError::into_inner);
                        st.closing && st.in_flight.is_empty()
                    };
                    if !clean_close {
                        core.fail_session(&err);
                    }
                    guard.clean_exit = true;
                    return;
                }
            }
        }

        // Every request is inserted into `in_flight` BEFORE it is written to the socket, so bytes
        // arriving while `in_flight` is empty are strictly unsolicited or excess bytes.
        let unsolicited = {
            let st = core.state.lock().unwrap_or_else(PoisonError::into_inner);
            st.in_flight.is_empty()
        };
        if unsolicited {
            let err = broken(core.mode, "unexpected extra bytes from server");
            core.fail_session(&err);
            guard.clean_exit = true;
            return;
        }

        let mut header = [0u8; SIMPLE_REPLY_HEADER_LEN];
        if let Err(err) = rbuf.read_exact(stream, &mut header) {
            core.fail_session(&err);
            guard.clean_exit = true;
            return;
        }
        let (code, cookie) = match decode_simple_reply(core.mode, header) {
            Ok(pair) => pair,
            Err(err) => {
                core.fail_session(&err);
                guard.clean_exit = true;
                return;
            }
        };

        let entry = {
            let mut st = core.state.lock().unwrap_or_else(PoisonError::into_inner);
            st.in_flight.remove(&cookie)
        };
        let Some(entry) = entry else {
            let err = broken(core.mode, "reply for an unknown or already completed request");
            core.fail_session(&err);
            guard.clean_exit = true;
            return;
        };
        guard.current = Some((Arc::clone(&entry.waiter), entry.is_flush));

        #[cfg(test)]
        if core.panic_reader_on_reply.swap(false, Ordering::AcqRel) {
            panic!("injected NBD reader panic");
        }

        let mut payload = Vec::new();
        if code == 0 && entry.expected_read_len > 0 {
            payload = core.take_read_buf(entry.expected_read_len);
            if let Err(err) = rbuf.read_exact(stream, &mut payload) {
                core.fail_session(&err);
                if let Some((waiter, _)) = guard.current.take() {
                    waiter.complete(WireOutcome::TransportError(io::Error::new(err.kind(), err.to_string())));
                }
                guard.clean_exit = true;
                return;
            }
        }

        // Record a failed flush in wire reply order so a concurrent later flush that succeeds on
        // the wire still observes `Flushed.lost == true`. Write errors go directly to the guest.
        if code != 0 && entry.is_flush {
            core.flushed.lock().unwrap_or_else(PoisonError::into_inner).lost = true;
        }

        let (already_dead, extra_bytes) = {
            let mut st = core.state.lock().unwrap_or_else(PoisonError::into_inner);
            st.reserved_requests = st.reserved_requests.saturating_sub(1);
            st.reserved_bytes = st.reserved_bytes.saturating_sub(entry.reserved_bytes);
            let extra = rbuf.has_buffered() && st.in_flight.is_empty();
            let dead = st.dead.is_some();
            core.state_cv.notify_all();
            (dead, extra)
        };

        if extra_bytes {
            let err = broken(core.mode, "server sent more bytes than requested");
            core.fail_session(&err);
            if let Some((waiter, _)) = guard.current.take() {
                waiter.complete(WireOutcome::TransportError(io::Error::new(err.kind(), err.to_string())));
            }
            guard.clean_exit = true;
            return;
        }
        if already_dead {
            if let Some((waiter, _)) = guard.current.take() {
                waiter.complete(WireOutcome::TransportError(gone_error(core.mode)));
            }
            guard.clean_exit = true;
            return;
        }

        let outcome = if code == 0 { WireOutcome::Ok(payload) } else { WireOutcome::ServerError(code) };
        if let Some((waiter, _)) = guard.current.take() {
            waiter.complete(outcome);
        }
    }
}
