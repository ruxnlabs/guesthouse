// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! A run is translated inside one guest RAM span. The hole below 4 GiB
//! need not correspond to a hole in the file. A reservation owns every
//! partial mapping until the last run has succeeded.
use crate::proto::*;
use guesthouse_gpu_worker_proto::WorkerRamSpan;
use std::io;
use std::os::fd::{AsRawFd, OwnedFd};
use std::ptr::NonNull;
use std::sync::{Arc, Mutex};

pub const PAGE: u64 = 4096;
const MAX_COUNT: usize = 1 << 17;

pub struct Mapping {
    base: NonNull<u8>,
    len: usize,
}
// SAFETY: this type owns an mmap and only exposes a raw pointer. Access to
// shared pages is via atomics or explicit copies at the ABI boundary.
unsafe impl Send for Mapping {}
unsafe impl Sync for Mapping {}

impl Mapping {
    pub fn shared(fd: &impl AsRawFd, len: usize) -> io::Result<Self> {
        Self::new(len, libc::PROT_READ | libc::PROT_WRITE, libc::MAP_SHARED, fd.as_raw_fd())
    }
    pub fn reserve(len: usize) -> io::Result<Self> {
        Self::new(len, libc::PROT_NONE, libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE, -1)
    }
    fn new(len: usize, prot: i32, flags: i32, fd: i32) -> io::Result<Self> {
        if len > isize::MAX as usize {
            return Err(io::Error::other("mapping too large"));
        }
        // SAFETY: the kernel chooses a new address, never replacing an existing mapping.
        let p = unsafe { libc::mmap(std::ptr::null_mut(), len, prot, flags, fd, 0) };
        if p == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        let base = NonNull::new(p.cast()).ok_or_else(|| io::Error::other("null mapping"))?;
        Ok(Self { base, len })
    }
    pub fn ptr(&self) -> *mut u8 {
        self.base.as_ptr()
    }
}
impl Drop for Mapping {
    fn drop(&mut self) {
        // SAFETY: this entire range remains owned by this mapping.
        unsafe {
            libc::munmap(self.ptr().cast(), self.len);
        }
    }
}

pub struct Checked {
    pub total: u64,
    pub first: u64,
    runs: Vec<NvfwdRun>,
}
pub fn runs_check(b: &[u8], limit: u64, needed: u64) -> Option<Checked> {
    if b.len() < 16 || needed == 0 {
        return None;
    }
    let count = u32_at(b, 0) as usize;
    let first = u64_at(b, 8);
    if !(1..=MAX_COUNT).contains(&count) || count > (b.len() - 16) / 16 {
        return None;
    }
    let mut total = 0u64;
    let mut runs = Vec::with_capacity(count);
    for row in b[16..].as_chunks::<16>().0.iter().take(count) {
        let gpa = u64_at(row, 0);
        let len = u64_at(row, 8);
        if len == 0 || !(gpa | len).is_multiple_of(PAGE) || len > limit - total {
            return None;
        }
        gpa.checked_add(len - 1)?;
        total += len;
        runs.push(NvfwdRun { gpa, len });
    }
    (first < total && needed <= total - first).then_some(Checked { first, total, runs })
}

pub struct Ram {
    fd: OwnedFd,
    spans: Vec<WorkerRamSpan>,
    limit: u64,
    budget: Arc<Mutex<Budget>>,
}
struct Budget {
    bytes: u64,
    runs: usize,
}
struct Charge {
    budget: Arc<Mutex<Budget>>,
    bytes: u64,
    runs: usize,
}
impl Drop for Charge {
    fn drop(&mut self) {
        let mut b = self.budget.lock().unwrap();
        b.bytes += self.bytes;
        b.runs += self.runs;
    }
}

pub struct Pinned {
    area: Mapping,
    first: usize,
    _charge: Charge,
}
impl Pinned {
    pub fn address(&self) -> u64 {
        self.area.ptr().wrapping_add(self.first) as u64
    }
}
impl Ram {
    pub fn new(fd: OwnedFd, size: u64, mut spans: Vec<WorkerRamSpan>, max_runs: usize) -> io::Result<Self> {
        spans.sort_by_key(|s| s.gpa);
        let mut end = 0;
        let mut limit = 0u64;
        for (i, s) in spans.iter().enumerate() {
            if s.size == 0
                || !(s.gpa | s.mem_offset | s.size).is_multiple_of(PAGE)
                || s.gpa < end
                || s.mem_offset.checked_add(s.size).is_none_or(|e| e > size)
                || spans[..i]
                    .iter()
                    .any(|o| o.mem_offset < s.mem_offset + s.size && s.mem_offset < o.mem_offset + o.size)
            {
                return Err(io::Error::other("invalid guest memory spans"));
            }
            end = s.gpa.checked_add(s.size).ok_or_else(|| io::Error::other("RAM address overflow"))?;
            limit += s.size;
        }
        let budget = Arc::new(Mutex::new(Budget { bytes: limit, runs: max_runs }));
        Ok(Self { fd, spans, limit, budget })
    }
    pub fn map(&self, b: &[u8], needed: u64) -> Option<Pinned> {
        let Checked { total, first, runs } = runs_check(b, self.limit, needed)?;
        let charge = {
            let mut budget = self.budget.lock().unwrap();
            if budget.bytes < total || budget.runs < runs.len() {
                return None;
            }
            budget.bytes -= total;
            budget.runs -= runs.len();
            Charge { budget: self.budget.clone(), bytes: total, runs: runs.len() }
        };
        let area = Mapping::reserve(total.try_into().ok()?).ok()?;
        let mut done = 0usize;
        for run in runs {
            let span = self.spans.iter().find(|s| run.gpa >= s.gpa && run.gpa - s.gpa < s.size)?;
            let within = run.gpa - span.gpa;
            if run.len > span.size - within {
                return None;
            }
            // SAFETY: checked, page-aligned subrange of our PROT_NONE reservation.
            // No other mapping can be displaced. The file is size sealed.
            let p = unsafe {
                libc::mmap(
                    area.ptr().add(done).cast(),
                    run.len as usize,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_SHARED | libc::MAP_FIXED,
                    self.fd.as_raw_fd(),
                    (span.mem_offset + within) as i64,
                )
            };
            if p == libc::MAP_FAILED {
                return None;
            }
            done += run.len as usize;
        }
        Some(Pinned { area, first: first as usize, _charge: charge })
    }
}
