// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! While a read is with the kernel, a new doorbell and a CQE can both bring
//! the queue worker back. With no outstanding I/O the usual idle protocol
//! (including the pause check) is unchanged.

use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Default)]
pub(crate) struct RingKick {
    event: OnceLock<File>,
    armed: AtomicBool,
}

impl RingKick {
    pub(super) fn prepare(&self) -> io::Result<()> {
        if self.event.get().is_none() {
            let _ = self.event.set(crate::devices::vmbus::synic::new_eventfd()?);
        }
        Ok(())
    }

    pub(crate) fn signal(&self) {
        if self.armed.load(Ordering::Acquire)
            && self.armed.swap(false, Ordering::SeqCst)
            && let Some(mut event) = self.event.get()
        {
            // Nonblocking. A full event counter already wakes the waiter.
            let _ = event.write_all(&1u64.to_ne_bytes());
        }
    }

    #[cfg(test)]
    pub(crate) fn check_signal(&self, kick: impl FnOnce()) {
        self.prepare().unwrap();
        self.armed.store(true, Ordering::SeqCst);
        kick();
        // A nonblocking read fails the test instead of hanging on a missed kick.
        self.event.get().unwrap().read_exact(&mut [0; 8]).unwrap();
    }

    pub(super) fn wait(&self, ring: &io_uring::IoUring, work: impl FnOnce() -> bool) -> io::Result<()> {
        let mut event = self.event.get().unwrap();
        let poll = |fd| libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
        let mut fds = [poll(ring.as_raw_fd()), poll(event.as_raw_fd())];
        // Arm before the fenced guest-index recheck. Kicks between that
        // check and poll remain readable even if we haven't slept yet.
        self.armed.store(true, Ordering::SeqCst);
        if !work() {
            // SAFETY: both descriptors and the array stay live across poll.
            let n = unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) };
            self.armed.store(false, Ordering::Release);
            if n < 0 {
                return Err(io::Error::last_os_error());
            }
            if fds[1].revents != 0 {
                let _ = event.read_exact(&mut [0; 8]);
            }
        } else {
            self.armed.store(false, Ordering::Release);
        }
        Ok(())
    }
}

#[test]
fn a_kick_between_the_final_check_and_poll_wakes_the_ring_waiter() {
    let Some(ring) = super::try_setup().unwrap() else {
        return crate::skipped::skipped("io_uring is unavailable");
    };
    let kick = RingKick::default();
    kick.prepare().unwrap();
    kick.wait(&ring, || {
        kick.signal();
        false
    })
    .unwrap();
    assert!(!kick.armed.load(Ordering::Acquire));
}

#[test]
fn a_completion_without_a_kick_wakes_the_same_waiter() {
    use io_uring::{opcode, types};

    let Some(mut ring) = super::try_setup().unwrap() else {
        return crate::skipped::skipped("io_uring is unavailable");
    };
    let kick = RingKick::default();
    kick.prepare().unwrap();
    let file = tempfile::tempfile().unwrap();
    let fsync = opcode::Fsync::new(types::Fd(file.as_raw_fd())).build();
    // SAFETY: fsync takes no buffer and this test owns the file until its CQE.
    unsafe { ring.submission().push(&fsync) }.unwrap();
    ring.submit().unwrap();
    kick.wait(&ring, || false).unwrap();
    assert_eq!(ring.completion().next().unwrap().result(), 0);
}
