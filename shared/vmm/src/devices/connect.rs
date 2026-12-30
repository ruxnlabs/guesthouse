// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Opening a device socket on Linux within the caller's deadline.

use std::io::{self, ErrorKind};
use std::os::fd::FromRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::UnixStream;
use std::path::Path;

/// A blocking AF_UNIX connect can outlive the retry deadline when the daemon's
/// listen queue is full. On Linux a nonblocking attempt returns EAGAIN then.
pub(super) fn connect_once(path: &Path) -> io::Result<UnixStream> {
    let bytes = path.as_os_str().as_bytes();
    // SAFETY: An all-zero sockaddr_un is valid and supplies the trailing NUL.
    let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    if bytes.is_empty() || bytes.contains(&0) || bytes.len() >= addr.sun_path.len() {
        return Err(io::Error::new(ErrorKind::InvalidInput, "invalid Unix socket path"));
    }
    addr.sun_family = libc::AF_UNIX as _;
    for (dst, &src) in addr.sun_path.iter_mut().zip(bytes) {
        *dst = src as libc::c_char;
    }
    let len = std::mem::offset_of!(libc::sockaddr_un, sun_path) + bytes.len() + 1;
    let flags = libc::SOCK_STREAM | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC;
    // SAFETY: socket returns a new descriptor or -1.
    let fd = unsafe { libc::socket(libc::AF_UNIX, flags, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: The new descriptor has a single owner, and the address covers len bytes.
    let stream = unsafe { UnixStream::from_raw_fd(fd) };
    if unsafe { libc::connect(fd, (&raw const addr).cast(), len as _) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(stream)
}
