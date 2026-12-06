//! The eventfd sync objects post to when a video run retires.

use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

/// A fresh eventfd that doesn't block, for sync objects to post to.
pub(crate) fn make_wake() -> io::Result<OwnedFd> {
    // SAFETY: eventfd returns a fresh descriptor or -1.
    let raw = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
    if raw < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the descriptor is fresh and owned here.
    Ok(unsafe { OwnedFd::from_raw_fd(raw) })
}

/// Empties an eventfd that doesn't block, so it sleeps again until something new is posted.
pub(crate) fn drain_wake(event: &OwnedFd) {
    let mut count = [0u8; 8];
    // SAFETY: the buffer is eight bytes, as an eventfd's read wants. One read empties it.
    unsafe { libc::read(event.as_raw_fd(), count.as_mut_ptr().cast(), count.len()) };
}
