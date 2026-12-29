// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Transport traits for talking to a guest's `agent-v2.sock` broker.

use guesthouse_guest_exec::ExecError;
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::time::Duration;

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
