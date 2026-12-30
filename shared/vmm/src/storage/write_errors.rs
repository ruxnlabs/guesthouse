// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Write failures returned to the guest. The guest may retry them, so they say nothing
//! about the success of the final flush.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::io::{self, Write};
use std::sync::{Arc, Mutex};

use super::BlockBackend;
use super::sectors::{Bounce, SectorIo, SectorLocks, write_bounced_in};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

mod space;
#[cfg(target_arch = "x86_64")]
pub(crate) use space::FULL;
pub(crate) use space::{Space, Watch};

#[derive(Clone, serde::Serialize)]
pub(crate) struct WriteError {
    disk: usize,
    serial: String,
    operation: &'static str,
    error: String,
    count: u64,
}

/// One entry per affected disk of this machine, indexed by position in the configuration.
/// Two disks can have the same guest-visible serial.
#[derive(Clone, Default)]
pub(crate) struct DiskErrors {
    errors: Arc<Mutex<BTreeMap<usize, WriteError>>>,
    pub(crate) space: Option<Arc<Space>>,
}

impl DiskErrors {
    pub(crate) fn for_machine(pause: bool) -> Self {
        Self { space: pause.then(Arc::default), ..Self::default() }
    }

    pub(crate) fn watch(&self, disk: usize, inner: Arc<dyn BlockBackend>) -> Arc<dyn BlockBackend> {
        Arc::new(Watched {
            disk,
            parallel: self.space.is_some() && inner.raw_image().is_some_and(|raw| raw.watched.is_none()),
            inner,
            ranges: SectorLocks::default(),
            retry: Mutex::new(()),
            resumed: AtomicU64::new(0),
            errors: self.clone(),
            order: Mutex::default(),
            lost: AtomicBool::new(false),
        })
    }

    pub(crate) fn snapshot(&self) -> Vec<WriteError> {
        self.errors.lock().unwrap().values().cloned().collect()
    }

    pub(crate) fn record(&self, disk: usize, serial: &str, operation: &'static str, cause: &io::Error) {
        // A guest can ask for a write past the end, an unaligned transfer, or a write beside
        // the partitions it was given.
        if matches!(cause.kind(), io::ErrorKind::InvalidInput | io::ErrorKind::PermissionDenied) {
            return;
        }
        let mut errors = self.errors.lock().unwrap();
        let last = errors.entry(disk).or_insert_with(|| WriteError {
            disk,
            serial: serial.chars().take(64).collect(),
            operation,
            error: String::new(),
            count: 0,
        });
        last.operation = operation;
        // A disconnected NBD session can give us just an ErrorKind. Never copy a
        // server's diagnostic into the log or the status reply.
        last.error.clear();
        match cause.raw_os_error() {
            Some(libc::ENOSPC) => last.error.push_str("ENOSPC"),
            Some(libc::EIO) => last.error.push_str("EIO"),
            Some(libc::EDQUOT) => last.error.push_str("EDQUOT"),
            Some(code) => write!(last.error, "errno {code}").unwrap(),
            None => write!(last.error, "{:?}", cause.kind()).unwrap(),
        }
        last.count = last.count.saturating_add(1);

        // At most 64 lines per disk. A slow log must not hold up the status socket.
        if last.count.is_power_of_two() {
            let WriteError { serial: name, error, count, .. } = last.clone();
            drop(errors);
            let _ = writeln!(
                io::stderr(),
                "guesthouse-vmm: disk {disk} ({name:?}) {operation} failed: {error} (write errors: {count})"
            );
        }
    }
}

/// Observe each request at the controller boundary, including the ones a backend splits.
pub(super) struct Watched {
    disk: usize,
    inner: Arc<dyn BlockBackend>,
    errors: DiskErrors,
    // A translated write can touch bytes outside its logical range, for
    // example a cluster copied up from an overlay's base.
    parallel: bool,
    ranges: SectorLocks,
    retry: Mutex<()>,
    resumed: AtomicU64,
    order: Mutex<Bounce>,
    lost: AtomicBool,
}

impl Watched {
    fn change(&self, mut write: impl FnMut() -> io::Result<()>) -> io::Result<()> {
        let before = self.resumed.load(Ordering::Acquire);
        let result = write();
        if space::full(&result)
            && !self.read_only()
            && let Some(space) = &self.errors.space
        {
            return self.retry_full(space, before, write);
        }
        result
    }

    // Only the first full request per disk talks to the control thread.
    // Other requests may have hit ENOSPC before that same continue. Try
    // their pending data once under its grant before asking for another.
    fn retry_full(
        &self,
        space: &Space,
        before: u64,
        mut write: impl FnMut() -> io::Result<()>,
    ) -> io::Result<()> {
        let _turn = self.retry.lock().unwrap();
        if self.resumed.load(Ordering::Acquire) != before {
            let result = write();
            if !space::full(&result) {
                return result;
            }
        }
        let result = space.hold(self, space::Operation::Write, write);
        if !space::full(&result) {
            self.resumed.fetch_add(1, Ordering::Release);
        }
        result
    }

    pub(super) fn ranges(&self) -> Option<&SectorLocks> {
        self.parallel.then_some(&self.ranges)
    }

    pub(super) fn generation(&self) -> u64 {
        self.resumed.load(Ordering::Acquire)
    }

    pub(super) fn complete_write(
        &self,
        before: u64,
        result: io::Result<()>,
        retry: impl FnMut() -> io::Result<()>,
    ) -> io::Result<()> {
        let result = if space::full(&result)
            && let Some(space) = &self.errors.space
        {
            self.retry_full(space, before, retry)
        } else {
            result
        };
        result.inspect_err(|e| self.report("write", e))
    }

    fn flush_image(&self, guest: bool) -> io::Result<()> {
        if let Err(error) = self.inner.flush() {
            if !image_full(&error) {
                return Err(error);
            }
            let full = || io::Error::from_raw_os_error(libc::ENOSPC);
            if let Some(space) = &self.errors.space {
                space.image_flush_failed();
                if guest {
                    // Only one waiter per disk. A flush cannot inherit the retry of a write:
                    // even a successful second fsync says nothing about discarded pages.
                    let _turn = self.retry.lock().unwrap();
                    let _ = space.hold(self, space::Operation::Flush, || match self.inner.flush() {
                        Err(e) if image_full(&e) => Err(full()),
                        other => other,
                    });
                }
                self.report("flush", &full());
            }
            return Err(full());
        }
        if self.lost.load(Ordering::Acquire) {
            return Err(io::Error::other("a write was still waiting for space when the VM ended"));
        }
        Ok(())
    }

    fn report(&self, operation: &'static str, cause: &io::Error) {
        // A request refused because the disk was attached read-only never reached the host.
        if !self.read_only() {
            self.errors.record(self.disk, self.serial(), operation, cause);
        }
    }
}

impl SectorIo for Watched {
    fn read_sectors(&self, offset: u64, buffer: &mut [u8]) -> io::Result<()> {
        // SAFETY: the buffer is writable for this synchronous transfer.
        unsafe { self.inner.readv(offset, &mut [(buffer.as_mut_ptr(), buffer.len())]) }
    }

    fn write_sectors(&self, offset: u64, buffer: &[u8]) -> io::Result<()> {
        self.change(|| {
            // SAFETY: the bounded private copy lives through every attempt.
            unsafe { self.inner.writev(offset, &[(buffer.as_ptr(), buffer.len())]) }
        })
    }
}

impl BlockBackend for Watched {
    fn raw_image(&self) -> Option<super::RawImage<'_>> {
        let mut raw = self.inner.raw_image()?;
        if raw.watched.is_some() {
            return None;
        }
        raw.watched = Some(self);
        Some(raw)
    }

    fn capacity_bytes(&self) -> u64 {
        self.inner.capacity_bytes()
    }
    fn logical_block_size(&self) -> u32 {
        self.inner.logical_block_size()
    }
    fn physical_block_size(&self) -> u32 {
        self.inner.physical_block_size()
    }
    fn discard_granularity(&self) -> u32 {
        self.inner.discard_granularity()
    }
    fn writeback(&self) -> bool {
        self.inner.writeback()
    }
    fn read_only(&self) -> bool {
        self.inner.read_only()
    }
    fn serial(&self) -> &str {
        self.inner.serial()
    }
    unsafe fn readv(&self, offset: u64, slices: &mut [(*mut u8, usize)]) -> io::Result<()> {
        // SAFETY: the caller provided writable slices for this synchronous call.
        unsafe { self.inner.readv(offset, slices) }
    }
    unsafe fn writev(&self, offset: u64, slices: &[(*const u8, usize)]) -> io::Result<()> {
        if self.errors.space.is_some() && !self.read_only() {
            let total = super::checked_len(self.capacity_bytes(), offset, slices)?;
            if self.parallel {
                // A disjoint write needn't wait for this one, even across a
                // short transfer. Take the snapshot before the first attempt.
                let _range = self.ranges.hold(offset, offset + total, true);
                thread_local! { static COPY: std::cell::RefCell<Bounce> = std::cell::RefCell::default(); }
                return COPY
                    .with_borrow_mut(|copy| {
                        // SAFETY: the caller keeps the spans readable through this synchronous transfer.
                        unsafe { write_bounced_in(self, offset, slices, total, copy) }
                    })
                    .inspect_err(|e| self.report("write", e));
            }
            let mut copy = self.order.lock().unwrap();
            // SAFETY: the caller keeps the spans readable. Capture at most 1 MiB per disk
            // before each part, including the first attempt at a partial transfer.
            return unsafe { write_bounced_in(self, offset, slices, total, &mut copy) }
                .inspect_err(|e| self.report("write", e));
        }
        // SAFETY: the caller provided readable slices for this synchronous call.
        unsafe { self.inner.writev(offset, slices) }.inspect_err(|e| self.report("write", e))
    }
    fn flush(&self) -> io::Result<()> {
        self.flush_image(true)
    }
    fn flush_for_host(&self) -> io::Result<()> {
        self.flush_image(false)
    }
    fn discard(&self, offset: u64, len: u64) -> io::Result<()> {
        let _range = self.parallel.then(|| self.ranges.hold(offset, offset.saturating_add(len), true));
        let _order = self.errors.space.as_ref().map(|_| self.order.lock().unwrap());
        self.change(|| self.inner.discard(offset, len)).inspect_err(|e| self.report("discard", e))
    }
    fn write_zeroes(&self, offset: u64, len: u64, unmap: bool) -> io::Result<()> {
        let _range = self.parallel.then(|| self.ranges.hold(offset, offset.saturating_add(len), true));
        let _order = self.errors.space.as_ref().map(|_| self.order.lock().unwrap());
        self.change(|| self.inner.write_zeroes(offset, len, unmap))
            .inspect_err(|e| self.report("write_zeroes", e))
    }
}

fn image_full(error: &io::Error) -> bool {
    error.get_ref().is_some_and(|cause| cause.is::<super::nbd::ImageFlushFull>())
}

#[test]
fn host_write_failures_count_even_when_they_have_no_known_error_number() {
    let errors = DiskErrors::default();
    let record = |err: io::Error| errors.record(0, "disk", "write", &err);
    record(io::ErrorKind::InvalidInput.into());
    record(io::Error::from_raw_os_error(libc::EINVAL));
    record(io::Error::from_raw_os_error(libc::EPERM));
    assert!(errors.snapshot().is_empty());

    record(io::Error::from_raw_os_error(libc::EDQUOT));
    assert_eq!(errors.snapshot().len(), 1);
    assert_eq!(errors.snapshot()[0].error, "EDQUOT");
    for code in [
        libc::EFBIG,
        libc::ENODATA,
        libc::EREMOTEIO,
        libc::ETIMEDOUT,
        libc::ENODEV,
        libc::ENOLINK,
        libc::EROFS,
        libc::ESTALE,
    ] {
        record(io::Error::from_raw_os_error(code));
        assert_eq!(errors.snapshot()[0].error, format!("errno {code}"));
    }
    record(io::ErrorKind::WriteZero.into());
    let last = &errors.snapshot()[0];
    assert_eq!(last.error, "WriteZero");
    assert_eq!(last.count, 10);
}

#[cfg(test)]
pub(crate) mod space_tests;
