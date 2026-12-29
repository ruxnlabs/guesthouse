// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Transport traits for talking to a guest's `agent-v2.sock` broker.

use guesthouse_guest_exec::v2::{CLIENT_STREAM_ID, V2FrameDecoder, decode_exec_result_v2};
use guesthouse_guest_exec::{CreditPayload, ExecError, Frame, FrameType};
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::time::Duration;

/// Non-destructive peek of unread bytes and hangup status on a backpressured guest stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PeerPeek {
    /// Transport does not support peeking unread bytes.
    Unsupported,
    /// Socket reported a fatal error condition (`POLLERR` / `POLLNVAL` / recv error).
    PeerError,
    /// Unread bytes currently queued in the socket buffer alongside peer hangup status.
    Ready { bytes: Vec<u8>, peer_hup: bool, all_available: bool },
}

/// A bidirectional byte stream speaking the `guesthouse-guest-exec` v2 broker protocol.
pub trait GuestStream: Read + Write + Send {
    /// Sets per-call read and write timeouts.
    fn set_timeouts(&mut self, read: Duration, write: Duration) -> io::Result<()>;
    /// Shuts down both directions of the stream.
    fn shutdown_both(&mut self) -> io::Result<()>;
    /// Non-blocking readiness check returning `true` when the peer has data or EOF/error pending.
    fn has_readable(&self) -> bool {
        false
    }
    /// Non-blocking readiness check returning `true` when the stream can accept outgoing bytes.
    fn is_writable(&self) -> bool {
        true
    }
    /// Waits up to `timeout` until the stream is readable (`want_read`) or writable (`want_write`).
    /// Returns `true` when polling is supported; fallback transports return `false`.
    fn wait_ready(&self, _want_read: bool, _want_write: bool, _timeout: Duration) -> bool {
        false
    }
    /// Non-destructively peeks up to `max_bytes` unread bytes plus hangup status.
    fn peek_unread(&self, _max_bytes: usize) -> PeerPeek {
        PeerPeek::Unsupported
    }
}

const BACKPRESSURE_PEEK_BYTES: usize = 512 * 1024;

/// Non-destructive outcome of inspecting a backpressured live-output exec stream.
pub(crate) enum BackpressureEvent {
    None,
    Credit,
    ErrorResult(Frame),
    Lost(String),
}

/// Scans already-buffered bytes plus unread socket frames without consuming them so peer
/// disconnects or terminal error `RESULT` frames are observed even while live output is blocked.
pub(crate) fn scan_backpressured_peer(stream: &dyn GuestStream, buffered: &[u8]) -> BackpressureEvent {
    let (peeked, peer_hup, all_available) = match stream.peek_unread(BACKPRESSURE_PEEK_BYTES) {
        PeerPeek::Unsupported => (Vec::new(), false, false),
        PeerPeek::PeerError => return BackpressureEvent::Lost("The peer connection failed.".into()),
        PeerPeek::Ready { bytes, peer_hup, all_available } => (bytes, peer_hup, all_available),
    };
    let mut scanner = V2FrameDecoder::new();
    let mut saw_normal_result = false;
    let mut saw_credit = false;
    for mut slice in [buffered, peeked.as_slice()] {
        while !slice.is_empty() {
            let frame = match scanner.next_frame(&mut slice) {
                Ok(Some(frame)) => frame,
                Ok(None) => break,
                Err(err) => return BackpressureEvent::Lost(err.to_string()),
            };
            if frame.stream_id != CLIENT_STREAM_ID {
                return BackpressureEvent::Lost(format!(
                    "Unexpected frame for stream {} (expected {}).",
                    frame.stream_id, CLIENT_STREAM_ID
                ));
            }
            match frame.kind {
                FrameType::Stdout | FrameType::Stderr => {}
                FrameType::Credit => match CreditPayload::decode(&frame.payload) {
                    Ok(CreditPayload(bytes)) if bytes > 0 => saw_credit = true,
                    Ok(_) => return BackpressureEvent::Lost("Invalid zero credit grant from broker.".into()),
                    Err(err) => return BackpressureEvent::Lost(err.to_string()),
                },
                FrameType::Result => {
                    let decoded = match decode_exec_result_v2(&frame.payload) {
                        Ok(decoded) => decoded,
                        Err(err) => return BackpressureEvent::Lost(err.to_string()),
                    };
                    if decoded.payload.error.is_some() {
                        return BackpressureEvent::ErrorResult(frame);
                    }
                    saw_normal_result = true;
                    break;
                }
                other => {
                    return BackpressureEvent::Lost(format!("Unexpected {other:?} frame on v2 exec stream."));
                }
            }
        }
        if saw_normal_result {
            break;
        }
    }
    if !saw_normal_result && peer_hup && all_available {
        return BackpressureEvent::Lost("The other end closed the connection.".into());
    }
    if saw_credit { BackpressureEvent::Credit } else { BackpressureEvent::None }
}

impl GuestStream for UnixStream {
    fn set_timeouts(&mut self, read: Duration, write: Duration) -> io::Result<()> {
        // On macOS, `setsockopt(SO_RCVTIMEO)` returns EINVAL once the peer has closed a Unix
        // socket even if buffered bytes remain to be read.
        let ignore_einval = |res: io::Result<()>| match res {
            Err(err) if err.kind() == io::ErrorKind::InvalidInput => Ok(()),
            other => other,
        };
        ignore_einval(self.set_read_timeout(Some(read)))?;
        ignore_einval(self.set_write_timeout(Some(write)))
    }

    fn shutdown_both(&mut self) -> io::Result<()> {
        self.shutdown(Shutdown::Both)
    }

    fn has_readable(&self) -> bool {
        let mut pfd = libc::pollfd { fd: self.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        loop {
            // SAFETY: `pfd` points to one valid `pollfd` entry for the duration of `poll`.
            let rc = unsafe { libc::poll(&raw mut pfd, 1, 0) };
            if rc > 0 {
                return (pfd.revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR | libc::POLLNVAL)) != 0;
            }
            if rc == 0 {
                return false;
            }
            if io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
                return false;
            }
        }
    }

    fn is_writable(&self) -> bool {
        let mut pfd = libc::pollfd { fd: self.as_raw_fd(), events: libc::POLLOUT, revents: 0 };
        loop {
            // SAFETY: `pfd` points to one valid `pollfd` entry for the duration of `poll`.
            let rc = unsafe { libc::poll(&raw mut pfd, 1, 0) };
            if rc > 0 {
                return (pfd.revents & (libc::POLLOUT | libc::POLLHUP | libc::POLLERR | libc::POLLNVAL)) != 0;
            }
            if rc == 0 {
                return false;
            }
            if io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
                return false;
            }
        }
    }

    fn wait_ready(&self, want_read: bool, want_write: bool, timeout: Duration) -> bool {
        let mut events: libc::c_short = 0;
        if want_read {
            events |= libc::POLLIN;
        }
        if want_write {
            events |= libc::POLLOUT;
        }
        let mut pfd = libc::pollfd { fd: self.as_raw_fd(), events, revents: 0 };
        let ms = timeout.min(Duration::from_secs(60)).as_millis().clamp(0, i32::MAX as u128) as libc::c_int;
        // SAFETY: `pfd` points to one valid `pollfd` entry for the duration of `poll`.
        let _ = unsafe { libc::poll(&raw mut pfd, 1, ms) };
        true
    }

    fn peek_unread(&self, max_bytes: usize) -> PeerPeek {
        let mut pfd = libc::pollfd { fd: self.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        // SAFETY: `pfd` points to one valid `pollfd` entry for the duration of `poll`.
        let rc = unsafe { libc::poll(&raw mut pfd, 1, 0) };
        if rc < 0 {
            return PeerPeek::Ready { bytes: Vec::new(), peer_hup: false, all_available: false };
        }
        if (pfd.revents & (libc::POLLERR | libc::POLLNVAL)) != 0 {
            return PeerPeek::PeerError;
        }
        let peer_hup = (pfd.revents & libc::POLLHUP) != 0;
        if (pfd.revents & libc::POLLIN) == 0 && !peer_hup {
            return PeerPeek::Ready { bytes: Vec::new(), peer_hup: false, all_available: true };
        }
        let mut avail: libc::c_int = 0;
        // SAFETY: `FIONREAD` writes one `c_int` readable-byte count for a valid socket fd.
        let ioctl_rc = unsafe { libc::ioctl(self.as_raw_fd(), libc::FIONREAD, &raw mut avail) };
        if ioctl_rc == 0 && avail <= 0 {
            return PeerPeek::Ready { bytes: Vec::new(), peer_hup, all_available: true };
        }
        let want = if ioctl_rc == 0 { (avail as usize).min(max_bytes) } else { max_bytes.min(64 * 1024) };
        let mut buf = vec![0u8; want];
        // SAFETY: `buf` is valid for `want` bytes and `self` is a live Unix socket.
        let n = unsafe {
            libc::recv(
                self.as_raw_fd(),
                buf.as_mut_ptr().cast(),
                buf.len(),
                libc::MSG_PEEK | libc::MSG_DONTWAIT,
            )
        };
        if n == 0 {
            return PeerPeek::Ready { bytes: Vec::new(), peer_hup: true, all_available: true };
        }
        if n < 0 {
            let err = io::Error::last_os_error();
            return if matches!(err.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted) {
                PeerPeek::Ready { bytes: Vec::new(), peer_hup, all_available: false }
            } else {
                PeerPeek::PeerError
            };
        }
        let read = n as usize;
        buf.truncate(read);
        let all_available = ioctl_rc == 0 && read >= avail as usize;
        PeerPeek::Ready { bytes: buf, peer_hup, all_available }
    }
}

/// Failure establishing a connection to a VM's v2 broker socket.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectError {
    pub error: ExecError,
    pub message: String,
}

impl From<io::Error> for ConnectError {
    fn from(error: io::Error) -> Self {
        Self { error: ExecError::AgentUnreachable, message: error.to_string() }
    }
}

/// Path separator convention used by the guest OS.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GuestPathStyle {
    /// Linux / POSIX guests: `'/'` is the only separator.
    Posix,
    /// Windows guests: both `'/'` and `'\\'` separate directory components.
    Windows,
}

/// Opens a fresh v2 broker stream for one machine.
pub trait GuestConnector {
    fn connect(&self) -> Result<Box<dyn GuestStream>, ConnectError>;

    fn path_style(&self) -> GuestPathStyle {
        GuestPathStyle::Posix
    }
}
