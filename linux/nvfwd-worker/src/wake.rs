// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! One edge-triggered watch per blocking open. epoll can consume a
//! driver's readiness, so save its revents until POLL or POLL_ARM.
use crate::{proto::*, runs::Mapping};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicU64, Ordering},
};
use std::thread::{self, JoinHandle};

#[derive(Default, Clone, Copy)]
struct Watch {
    generation: u32,
    watched: bool,
    armed: bool,
    ready: u32,
}
struct Inner {
    epoll: OwnedFd,
    watches: Mutex<Vec<Watch>>,
    bits: Mapping,
    event: OwnedFd,
    enabled: AtomicBool,
}
pub struct Wake {
    inner: Arc<Inner>,
    stop: OwnedFd,
    thread: Option<JoinHandle<()>>,
}

pub fn eventfd() -> io::Result<OwnedFd> {
    // SAFETY: eventfd returns a fresh descriptor on success.
    let fd = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}
pub fn signal(fd: RawFd) {
    let one = 1u64;
    loop {
        // SAFETY: eventfd takes one native u64. EAGAIN means already pending.
        let rc = unsafe { libc::write(fd, (&raw const one).cast(), 8) };
        if rc >= 0 || io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
            break;
        }
    }
}
impl Inner {
    fn word(&self, index: usize) -> &AtomicU64 {
        assert!(index < NVFWD_WAKE_FILES as usize / 64);
        // SAFETY: page-aligned shared mapping, one aligned word per 64 ids.
        unsafe { AtomicU64::from_ptr(self.bits.ptr().cast::<u64>().add(index)) }
    }
    fn watch(&self, fd: RawFd, key: u64, mask: i32) -> io::Result<()> {
        let mut event = libc::epoll_event { events: mask as u32, u64: key };
        // SAFETY: the kernel copies event before returning.
        if unsafe { libc::epoll_ctl(self.epoll.as_raw_fd(), libc::EPOLL_CTL_ADD, fd, &mut event) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
    fn run(&self) {
        let mut events = [libc::epoll_event { events: 0, u64: 0 }; 64];
        loop {
            // SAFETY: events has room for the entire requested batch.
            let n = unsafe {
                libc::epoll_wait(self.epoll.as_raw_fd(), events.as_mut_ptr(), events.len() as i32, -1)
            };
            if n < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                eprintln!("nvfwd epoll_wait failed ({err})");
                return;
            }
            let mut watches = self.watches.lock().unwrap();
            let mut tell = false;
            for e in &events[..n as usize] {
                if e.u64 == 0 {
                    return;
                }
                let id = e.u64 as u32 as usize;
                let Some(w) = watches.get_mut(id) else { continue };
                if !w.watched || w.generation != (e.u64 >> 32) as u32 {
                    continue;
                }
                w.ready |= e.events;
                if std::mem::take(&mut w.armed) {
                    self.word(id / 64).fetch_or(1u64 << (id % 64), Ordering::SeqCst);
                    tell = true
                }
            }
            if tell && self.enabled.load(Ordering::Acquire) {
                signal(self.event.as_raw_fd())
            }
        }
    }
}

impl Wake {
    pub fn new(bits: &OwnedFd, event: OwnedFd) -> io::Result<Self> {
        let bits = Mapping::shared(bits, NVFWD_WAKE_BAR_SIZE as usize)?;
        // SAFETY: create a private epoll set and take ownership on success.
        let ep = unsafe { libc::epoll_create1(libc::EPOLL_CLOEXEC) };
        if ep < 0 {
            return Err(io::Error::last_os_error());
        }
        let epoll = unsafe { OwnedFd::from_raw_fd(ep) };
        let inner = Arc::new(Inner {
            epoll,
            bits,
            event,
            enabled: AtomicBool::new(false),
            watches: Mutex::new(vec![Watch::default(); NVFWD_WAKE_FILES as usize]),
        });
        let stop = eventfd()?;
        inner.watch(stop.as_raw_fd(), 0, libc::EPOLLIN)?;
        let worker = inner.clone();
        let thread = thread::Builder::new().name("nvfwd-wake".into()).spawn(move || worker.run())?;
        Ok(Self { inner, stop, thread: Some(thread) })
    }
    pub fn set_msi(&self, enabled: bool) {
        self.inner.enabled.store(enabled, Ordering::Release)
    }
    pub fn reset(&self) {
        let _lock = self.inner.watches.lock().unwrap();
        self.set_msi(false);
        for i in 0..NVFWD_WAKE_FILES as usize / 64 {
            self.inner.word(i).store(0, Ordering::Release)
        }
    }
    pub fn open(&self, id: u32, fd: RawFd, nonblocking: bool) {
        let mut all = self.inner.watches.lock().unwrap();
        let w = &mut all[id as usize];
        *w = Watch { generation: w.generation.wrapping_add(1), ..Watch::default() };
        if nonblocking || !self.inner.enabled.load(Ordering::Acquire) {
            return;
        }
        let key = u64::from(id) | (u64::from(w.generation) << 32);
        w.watched = self
            .inner
            .watch(fd, key, libc::EPOLLIN | libc::EPOLLPRI | libc::EPOLLOUT | libc::EPOLLET)
            .is_ok();
    }
    pub fn forget(&self, id: u32, fd: RawFd) {
        let mut all = self.inner.watches.lock().unwrap();
        let w = &mut all[id as usize];
        if std::mem::take(&mut w.watched) {
            // SAFETY: DEL ignores the event pointer.
            unsafe {
                libc::epoll_ctl(self.inner.epoll.as_raw_fd(), libc::EPOLL_CTL_DEL, fd, std::ptr::null_mut());
            }
        }
    }
    pub fn poll(&self, id: u32, fd: RawFd, events: u64, arm: bool) -> i32 {
        let (watched, mut ready) = {
            let mut all = self.inner.watches.lock().unwrap();
            let w = &mut all[id as usize];
            if arm && w.watched {
                w.armed = true
            }
            (w.watched, std::mem::take(&mut w.ready))
        };
        let mut p = libc::pollfd { fd, events: events as i16, revents: 0 };
        // SAFETY: a single, live pollfd for the held descriptor.
        if unsafe { libc::poll(&mut p, 1, 0) } > 0 {
            ready |= p.revents as u32
        }
        ready &= events as u32 | (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) as u32;
        if arm && !watched && ready == 0 { -libc::EOPNOTSUPP } else { ready as i32 }
    }
}
impl Drop for Wake {
    fn drop(&mut self) {
        signal(self.stop.as_raw_fd());
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}
