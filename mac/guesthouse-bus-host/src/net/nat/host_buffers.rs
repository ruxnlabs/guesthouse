// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Size the host's TCP queues for the path to the peer, independently of the short hop to the guest.

use std::io;
use std::mem::size_of_val;
use std::os::fd::RawFd;
use std::time::Duration;

const SMALL: libc::c_int = 32 * 1024;
const MEDIUM: libc::c_int = 256 * 1024;
#[cfg(target_os = "linux")]
const LARGE: libc::c_int = 2 * 1024 * 1024;
#[cfg(target_os = "macos")]
const LARGE: libc::c_int = 1024 * 1024;
// 1,024 small, 48 medium and 16 large pairs: 120 MiB on macOS, 152 doubled to 304 MiB on Linux. For open
// connections: the kernel still holds what a closed one has not sent for a while.
const MAX_MEDIUM: usize = 48;
const MAX_LARGE: usize = 16;
const SAMPLE: Duration = Duration::from_secs(5);
const BURST_PAUSE: Duration = Duration::from_secs(11);

#[derive(Default)]
pub(super) struct Pool {
    large: usize,
    medium: usize,
}

#[cfg(test)]
impl Pool {
    pub(super) fn counts(&self) -> (usize, usize) {
        (self.large, self.medium)
    }
}

#[derive(Default, PartialEq, Eq)]
enum Window {
    #[default]
    Small,
    Medium,
    Large,
}

#[derive(Default)]
pub(super) struct HostBuffers {
    transferred: usize,
    since: Duration,
    burst: bool,
    window: Window,
}

impl HostBuffers {
    pub(super) fn start(fd: RawFd) -> io::Result<()> {
        resize(fd, SMALL)
    }

    pub(super) fn moved(&mut self, fd: RawFd, bytes: usize, now: Duration, pool: &mut Pool) {
        if bytes == 0 {
            return;
        }
        // A trickle of keepalives must neither earn nor renew a large buffer.
        if self.window == Window::Small && now.saturating_sub(self.since) >= SAMPLE {
            self.since = now;
            self.transferred = 0;
        }
        self.transferred = self.transferred.saturating_add(bytes);
        if self.window != Window::Large && self.transferred >= 16 * 1024 {
            self.try_grow(fd, now, pool);
        }
        // A slower stream gets by on the small window, so it must not hold what another needs.
        let enough = if self.contested(pool) { 512 * 1024 } else { 64 * 1024 };
        if self.window != Window::Small && self.transferred >= enough {
            self.transferred = 0;
            self.since = now;
            self.burst = true;
        }
    }

    fn try_grow(&mut self, fd: RawFd, now: Duration, pool: &mut Pool) {
        // Reserve before resizing: even a partially successful setsockopt uses space.
        let size = if pool.large < MAX_LARGE {
            if self.window == Window::Medium {
                pool.medium -= 1;
            }
            pool.large += 1;
            self.window = Window::Large;
            LARGE
        } else if self.window == Window::Small && pool.medium < MAX_MEDIUM {
            pool.medium += 1;
            self.window = Window::Medium;
            MEDIUM
        } else {
            return;
        };
        self.since = now;
        let _ = resize(fd, size);
    }

    pub(super) fn reap(&mut self, fd: RawFd, now: Duration, pool: &mut Pool) {
        // Allow pauses between video chunks unless another transfer needs the space.
        if self.window == Window::Small {
            return;
        }
        let contested = self.contested(pool);
        let grace = if self.burst && !contested { BURST_PAUSE } else { SAMPLE };
        if now.saturating_sub(self.since) < grace {
            return;
        }
        // Shrinking a socket alone does not release data the kernel is still holding.
        if empty(fd) && resize(fd, SMALL).is_ok() {
            self.release(pool);
        }
    }

    fn contested(&self, pool: &Pool) -> bool {
        match self.window {
            Window::Small => false,
            Window::Medium => pool.medium == MAX_MEDIUM,
            Window::Large => pool.medium != 0,
        }
    }

    pub(super) fn release(&mut self, pool: &mut Pool) {
        match self.window {
            Window::Small => return,
            Window::Medium => pool.medium -= 1,
            Window::Large => pool.large -= 1,
        }
        *self = Self::default();
    }
}

fn resize(fd: RawFd, size: libc::c_int) -> io::Result<()> {
    for option in [libc::SO_SNDBUF, libc::SO_RCVBUF] {
        // SAFETY: size holds one readable integer.
        let rc = unsafe {
            libc::setsockopt(fd, libc::SOL_SOCKET, option, (&raw const size).cast(), size_of_val(&size) as _)
        };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

pub(super) fn read_option(fd: RawFd, option: libc::c_int, values: &mut [u32]) -> bool {
    let mut len = size_of_val(values) as libc::socklen_t;
    // SAFETY: values is writable for len bytes. Only trust a complete result.
    let rc = unsafe { libc::getsockopt(fd, libc::SOL_SOCKET, option, values.as_mut_ptr().cast(), &mut len) };
    rc == 0 && len as usize == size_of_val(values)
}

#[cfg(all(test, target_os = "linux"))]
pub(super) fn only_receive_count(fd: RawFd) -> bool {
    // Some emulators return only the receive count. They cannot prove both queues drained.
    let mut counts = [0; 2];
    if read_option(fd, libc::SO_MEMINFO, &mut counts) {
        return false;
    }
    assert!(read_option(fd, libc::SO_MEMINFO, &mut counts[..1]));
    true
}

#[cfg(target_os = "linux")]
fn empty(fd: RawFd) -> bool {
    // The jail allows getsockopt, but not TIOCOUTQ.
    let mut used = [0; libc::SK_MEMINFO_WMEM_QUEUED as usize + 1];
    read_option(fd, libc::SO_MEMINFO, &mut used)
        && used[libc::SK_MEMINFO_RMEM_ALLOC as usize] == 0
        && used[libc::SK_MEMINFO_WMEM_QUEUED as usize] == 0
}

#[cfg(target_os = "macos")]
fn empty(fd: RawFd) -> bool {
    [libc::SO_NREAD, libc::SO_NWRITE].into_iter().all(|option| {
        let mut bytes = [0];
        read_option(fd, option, &mut bytes) && bytes[0] == 0
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::{Ipv4Addr, TcpListener, TcpStream};
    use std::os::fd::AsRawFd;

    #[test]
    fn a_transfer_gets_large_buffers_once_and_can_retry_when_a_slot_returns() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let fd = client.as_raw_fd();
        HostBuffers::start(fd).unwrap();
        let mut used = Pool { large: MAX_LARGE, medium: 0 };
        let mut buffers = HostBuffers::default();
        buffers.moved(fd, 32 * 1024, Duration::ZERO, &mut used);
        buffers.moved(fd, 64 * 1024, Duration::from_secs(4), &mut used);
        buffers.reap(fd, Duration::from_secs(6), &mut used);
        assert_eq!(used.medium, 1);
        used.large -= 1;
        buffers.moved(fd, 16 * 1024, Duration::from_secs(6), &mut used);
        buffers.moved(fd, 1024, Duration::from_secs(6), &mut used);
        assert_eq!(used.medium, 0);
        assert_eq!(used.large, MAX_LARGE);
        buffers.release(&mut used);
        assert_eq!(used.large, MAX_LARGE - 1);
    }

    /// As a file shared among many peers does, each at a pace the small window has room for.
    #[test]
    fn many_slow_steady_streams_leave_room_for_a_fast_one() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let sockets: Vec<_> =
            (0..=64).map(|_| TcpStream::connect(listener.local_addr().unwrap()).unwrap()).collect();
        let mut buffers: Vec<_> = sockets.iter().map(|_| HostBuffers::default()).collect();
        let mut used = Pool::default();
        let mut large = 0;
        for second in 0..120 {
            let now = Duration::from_secs(second);
            let (fast, slow) = buffers.split_first_mut().unwrap();
            for (slow, socket) in slow.iter_mut().zip(&sockets[1..]) {
                slow.moved(socket.as_raw_fd(), 20 * 1024, now, &mut used);
                // Its data comes in between that of the others.
                if second >= 30 {
                    fast.moved(sockets[0].as_raw_fd(), 160 * 1024, now, &mut used);
                }
            }
            large += usize::from(fast.window == Window::Large);
            for (buffers, socket) in buffers.iter_mut().zip(&sockets) {
                buffers.reap(socket.as_raw_fd(), now, &mut used);
            }
        }
        #[cfg(target_os = "linux")]
        if only_receive_count(sockets[0].as_raw_fd()) {
            return;
        }
        assert!(large >= 80, "a large window for {large} of 90 seconds");
    }

    #[test]
    fn an_idle_socket_returns_its_large_buffers_only_after_the_queue_drains() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let mut client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (mut peer, _) = listener.accept().unwrap();
        let fd = client.as_raw_fd();
        let mut buffers = HostBuffers::default();
        let mut used = Pool::default();
        buffers.moved(fd, 16 * 1024, Duration::ZERO, &mut used);
        peer.write_all(b"hi").unwrap();
        let mut data = [0; 2];
        client.peek(&mut data).unwrap();
        buffers.reap(fd, SAMPLE, &mut used);
        assert_eq!(used.large, 1, "the host is still holding data");
        client.read_exact(&mut data).unwrap();
        buffers.reap(fd, SAMPLE, &mut used);
        #[cfg(target_os = "linux")]
        if only_receive_count(fd) {
            assert_eq!(used.large, 1);
            buffers.release(&mut used);
        }
        assert_eq!(used.large, 0);
    }
}
