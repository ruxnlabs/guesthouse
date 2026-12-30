// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! One restricted ring stays with the queue worker. Each slot owns both its
//! DMA guard and its private iovec array until the matching CQE is consumed.

use super::*;
use crate::mem::DmaGuard;
use crate::storage::sectors::{BOUNCE_BYTES, SectorsHeld};
use crate::storage::write_errors::Watched;
use crate::virtio::blk::pool::WriteTicket;

const DEPTH: usize = 32;
// Large cache hits copy in the submitting thread. Keep that work
// distributed over the pool. This also bounds stable retry data per queue.
const MAX_INLINE: usize = BOUNCE_BYTES / DEPTH;
// Even without disk-full retries, a reused buffer cuts context switches
// for small writes. Leave larger transfers in guest memory when possible.
const SMALL_WRITE: usize = 4096;
const _: () = assert!(DEPTH <= RING_ENTRIES as usize);

pub(crate) enum Spans<'a> {
    Read(&'a [(*mut u8, usize)]),
    Write { src: &'a [(*const u8, usize)], ticket: WriteTicket, flush: bool },
}

pub(crate) struct Done<T> {
    pub tag: T,
    pub write: bool,
    pub bytes: usize,
    pub ok: bool,
}

struct Request<'a, T> {
    tag: T,
    _dma: DmaGuard<'static>,
    ticket: Option<WriteTicket>,
    flush: bool,
    _range: Option<SectorsHeld<'a>>,
    generation: u64,
    bytes: usize,
}

struct Slot<'a, T> {
    request: Option<Request<'a, T>>,
    iovs: Vec<libc::iovec>,
    copy: Vec<u8>,
    offset: u64,
    first: usize,
}

impl<T> Slot<'_, T> {
    fn remaining(&self) -> &[libc::iovec] {
        let left = &self.iovs[self.first..];
        &left[..left.len().min(super::super::IOV_CAP)]
    }

    fn advance(&mut self, mut n: usize) {
        self.offset += n as u64;
        while n > 0 {
            let v = &mut self.iovs[self.first];
            if n < v.iov_len {
                v.iov_base = v.iov_base.wrapping_byte_add(n);
                v.iov_len -= n;
                break;
            }
            n -= v.iov_len;
            self.first += 1;
        }
    }

    // Only the suffix is retried, including after a partially successful
    // write followed by ENOSPC. No submitted prefix is ever replayed.
    fn finish(&mut self, fd: i32, write: bool, result: Option<i32>) -> io::Result<()> {
        if let Some(rc) = result {
            if rc == 0 {
                return Err(short(write));
            }
            if rc < 0 && !matches!(-rc, libc::EINTR | libc::EAGAIN) {
                return Err(io::Error::from_raw_os_error(-rc));
            }
            if rc > 0 {
                self.advance(rc as usize);
            }
        }
        while self.first < self.iovs.len() {
            // SAFETY: the queue owns the fd and the request still holds the
            // validated guest spans or the stable copy. No SQE owns them now.
            match unsafe { positioned_rw_iov(fd, self.offset, self.remaining(), write) } {
                Ok(0) => return Err(short(write)),
                Ok(n) => self.advance(n),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }
}

fn short(write: bool) -> io::Error {
    if write { io::ErrorKind::WriteZero } else { io::ErrorKind::UnexpectedEof }.into()
}

pub(crate) struct Batch<'a, T> {
    backend: &'a dyn BlockBackend,
    notify: &'a dyn Fn(),
    disk: &'a IoUringBlockBackend,
    watch: Option<&'a Watched>,
    guard: CheckoutGuard<'a>,
    slots: Vec<Slot<'a, T>>,
    free: Vec<usize>,
    staged: Vec<usize>,
    need_flush: Vec<Done<T>>,
    in_kernel: usize,
    broken: bool,
}

impl<'a, T> Batch<'a, T> {
    pub(crate) fn new(backend: &'a dyn BlockBackend, kick: &RingKick, notify: &'a dyn Fn()) -> Option<Self> {
        let image = backend.raw_image()?;
        let disk = image.backend?;
        kick.prepare().ok()?;
        Some(Self {
            backend,
            notify,
            disk,
            watch: image.watched,
            guard: disk.pool.checkout_guard()?,
            slots: (0..DEPTH)
                .map(|_| Slot { request: None, iovs: Vec::new(), copy: Vec::new(), offset: 0, first: 0 })
                .collect(),
            free: (0..DEPTH).rev().collect(),
            staged: Vec::with_capacity(DEPTH),
            need_flush: Vec::new(),
            in_kernel: 0,
            broken: false,
        })
    }

    pub(crate) fn idle(&self) -> bool {
        self.free.len() == DEPTH
    }

    pub(crate) fn accepts(&self, bytes: usize) -> bool {
        !self.broken && (1..=MAX_INLINE).contains(&bytes)
    }

    /// # Safety
    /// The caller resolved these spans under this guard, writable for
    /// reads and readable for writes, and checked their disk range.
    pub(crate) unsafe fn push(
        &mut self,
        tag: T,
        dma: DmaGuard<'static>,
        offset: u64,
        bytes: usize,
        spans: Spans<'_>,
        done: &impl Fn(Done<T>),
    ) {
        if self.free.is_empty() {
            self.submit(done);
            if self.free.is_empty() {
                self.wait_one(done);
            }
        }
        let write = matches!(spans, Spans::Write { .. });
        let mut generation = 0;
        let mut range = None;
        if write
            && let Some(watch) = self.watch
            && let Some(locks) = watch.ranges()
        {
            let end = offset + bytes as u64;
            range = Some(locks.try_hold(offset, end).unwrap_or_else(|| {
                self.drain(done);
                locks.hold(offset, end, true)
            }));
            generation = watch.generation();
        }
        let index = self.free.pop().unwrap();
        let slot = &mut self.slots[index];
        slot.iovs.clear();
        slot.first = 0;
        slot.offset = offset;
        match spans {
            Spans::Read(src) => slot
                .iovs
                .extend(src.iter().map(|&(ptr, len)| libc::iovec { iov_base: ptr.cast(), iov_len: len })),
            Spans::Write { src, .. } if range.is_some() || bytes <= SMALL_WRITE => {
                if slot.copy.len() < bytes {
                    slot.copy = vec![0; bytes];
                }
                let mut at = 0;
                for &(ptr, len) in src {
                    // SAFETY: readable under dma. The guest can change
                    // these bytes at any time, including between attempts.
                    unsafe { crate::mem::volatile_copy_from_guest(ptr, &mut slot.copy[at..at + len]) };
                    at += len;
                }
                slot.iovs.push(libc::iovec { iov_base: slot.copy.as_mut_ptr().cast(), iov_len: bytes });
            }
            Spans::Write { src, .. } => slot.iovs.extend(
                src.iter().map(|&(ptr, len)| libc::iovec { iov_base: ptr.cast_mut().cast(), iov_len: len }),
            ),
        }
        let (ticket, flush) = match spans {
            Spans::Write { ticket, flush, .. } => (Some(ticket), flush),
            Spans::Read(_) => (None, false),
        };
        slot.request = Some(Request { tag, _dma: dma, ticket, flush, _range: range, generation, bytes });
        self.staged.push(index);
    }

    pub(crate) fn submit(&mut self, done: &impl Fn(Done<T>)) {
        let taken = self.enter();
        #[cfg(test)]
        if taken != 0 {
            self.disk.batches.request();
        }
        // Never enter with a nonzero submit count on a retired ring.
        for i in taken..self.staged.len() {
            self.complete(self.staged[i], None, done);
        }
        let synchronous = self.staged.len() - taken;
        self.staged.clear();
        self.reap(done, synchronous);
    }

    fn enter(&mut self) -> usize {
        let fd = types::Fd(self.disk.file.as_raw_fd());
        let ring = self.guard.ring_mut().unwrap();
        let mut taken = 0;
        if !self.staged.is_empty() && !self.broken {
            let mut sq = ring.submission();
            for &index in &self.staged {
                let slot = &self.slots[index];
                let iov = slot.remaining();
                let len = iov.len() as u32;
                let entry = if slot.request.as_ref().unwrap().ticket.is_some() {
                    opcode::Writev::new(fd, iov.as_ptr(), len).offset(slot.offset).build()
                } else {
                    opcode::Readv::new(fd, iov.as_ptr(), len).offset(slot.offset).build()
                }
                .user_data(index as u64);
                // SAFETY: each slot has its own iovec allocation, never
                // touched until its CQE. Drop drains on every exit.
                if unsafe { sq.push(&entry) }.is_err() {
                    self.broken = true;
                    break;
                }
            }
            drop(sq);
            while !self.broken && taken < self.staged.len() {
                let status = ring.submit();
                // No SQPOLL. Even an interrupted enter may have consumed
                // a prefix. The kernel head, not errno, decides ownership.
                let now = self.staged.len() - ring.submission().len();
                self.in_kernel += now - taken;
                let progress = now != taken;
                taken = now;
                match status {
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Ok(_) if progress => {}
                    _ => self.broken = true,
                }
            }
        }
        taken
    }

    fn complete(&mut self, index: usize, rc: Option<i32>, done: &impl Fn(Done<T>)) {
        let slot = &mut self.slots[index];
        let Request { tag, _dma, ticket, flush, _range, generation, bytes } = slot.request.take().unwrap();
        let write = ticket.is_some();
        let fd = self.disk.file.as_raw_fd();
        let mut result = slot.finish(fd, write, rc);
        if write {
            if let Some(watch) = self.watch
                && result.is_err()
            {
                result = watch.complete_write(generation, result, || slot.finish(fd, true, None));
            }
            // Even a failed command may have written a prefix.
            self.disk.mark_dirty();
        }
        drop((_dma, _range, ticket));
        self.free.push(index);
        let c = Done { tag, write, bytes, ok: result.is_ok() };
        if flush && c.ok {
            self.need_flush.push(c);
        } else {
            done(c);
        }
    }

    fn reap(&mut self, done: &impl Fn(Done<T>), mut completed: usize) {
        if self.in_kernel != 0 {
            let mut entries = [const { std::mem::MaybeUninit::uninit() }; DEPTH];
            let ready = self.guard.ring_mut().unwrap().completion().fill(&mut entries);
            completed += ready.len();
            // Account for the entire snapshot before any callback can unwind.
            self.in_kernel -= ready.len();
            for cqe in ready {
                self.complete(cqe.user_data() as usize, Some(cqe.result()), done);
            }
        }
        // Wake the guest for posted completions before a slow sync can
        // hold them up. A group of only write-through requests waits.
        if completed > self.need_flush.len() {
            (self.notify)();
        }
        // All successful FUA or write-through transfers in this snapshot
        // (including synchronous retries) are already marked dirty. Keep
        // their CQ reservations until the same flush covers all of them.
        if !self.need_flush.is_empty() {
            let ok = self.backend.flush().is_ok();
            for c in self.need_flush.drain(..) {
                done(Done { ok, ..c });
            }
            (self.notify)();
        }
    }

    pub(crate) fn wait(&mut self, kick: &RingKick, work: impl FnOnce() -> bool, done: &impl Fn(Done<T>)) {
        if self.free.is_empty() || self.broken || kick.wait(self.guard.ring.as_ref().unwrap(), work).is_err()
        {
            self.wait_one(done);
        } else {
            self.reap(done, 0);
        }
    }

    fn wait_one(&mut self, done: &impl Fn(Done<T>)) {
        if self.in_kernel != 0 {
            wait_cqe(self.guard.ring_mut().unwrap());
            self.reap(done, 0);
        }
    }

    pub(crate) fn drain(&mut self, done: &impl Fn(Done<T>)) {
        self.submit(done);
        while self.in_kernel != 0 {
            self.wait_one(done);
        }
    }
}

fn wait_cqe(ring: &mut IoUring) {
    while ring.completion().is_empty() {
        // SAFETY: GETEVENTS with no argument or submissions, including
        // when an earlier enter left stale SQEs on a broken ring.
        const GETEVENTS: u32 = 1;
        if let Err(e) = unsafe { ring.submitter().enter::<libc::sigset_t>(0, 1, GETEVENTS, None) }
            && e.kind() != io::ErrorKind::Interrupted
        {
            std::thread::yield_now();
        }
    }
}

impl<T> Drop for Batch<'_, T> {
    fn drop(&mut self) {
        let ring = self.guard.ring_mut().unwrap();
        // Normally the worker drained and posted everything. Even an
        // unwinding worker can't release DMA before the kernel is done.
        while self.in_kernel != 0 {
            wait_cqe(ring);
            self.in_kernel -= ring.completion().count();
        }
        if !self.idle() {
            self.disk.mark_dirty();
            self.guard.retire();
        } else if self.broken {
            self.guard.retire();
        }
    }
}

#[cfg(test)]
mod tests;
