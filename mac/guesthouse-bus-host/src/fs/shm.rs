// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Anonymous SHM, host-private `ghfs_ctrl_shm`,
//! BAR 4 `ghfs_shm` wire layout, and Guesthouse-FS ring initialization / restoration.

#[cfg(target_os = "macos")]
use crate::shm::set_cloexec;
use guesthouse_bus_proto::{
    GH_BUS_BAR4_FS_SIZE, GH_BUS_MSIX_FS_NOTIFY, GH_BUS_MSIX_FS_REP, GH_BUS_MSIX_NONE, GH_BUS_PAGE_SIZE,
    GH_BUS_RING_F_GUEST_TO_HOST, GH_BUS_RING_F_HOST_TO_GUEST, GH_BUS_RING_F_IRQ_COALESCE, GH_BUS_RING_MAGIC,
    GH_BUS_RING_VERSION, GH_BUS_SVC_FS, GH_FS_CTRL_MAGIC, GH_FS_CTRL_OFF, GH_FS_CTRL_VERSION, GH_FS_DEPTH,
    GH_FS_GHFS_HDR_OFF, GH_FS_GHFS_JUMBO_OFF, GH_FS_GHFS_NOTIFY_BUFS_OFF, GH_FS_GHFS_SHM_MAGIC,
    GH_FS_GHFS_SHM_VERSION, GH_FS_GHFS_SLOTS_OFF, GH_FS_INVAL_PATH_MAX, GH_FS_INVAL_RING, GH_FS_JUMBO_BYTES,
    GH_FS_MAX_READ, GH_FS_MAX_WRITE, GH_FS_NOTIFY_RING_OFF, GH_FS_QUEUE_NOTIFY, GH_FS_QUEUE_REQ,
    GH_FS_REP_RING_OFF, GH_FS_REQ_RING_OFF, GH_FS_RING_CAPACITY, GH_FS_RING_DESC_OFF, GH_FS_RING_REGION_SIZE,
    GH_FS_SLOT_BYTES, GH_IRQ_ALWAYS, GH_IRQ_ARMED, GhFsCtrlHeader, GhFsNotifyDesc, GhFsRepDesc, GhFsReqDesc,
    GhRingHdr, RingGeometry, doorbell_offset, fs_slot_offset,
};
#[cfg(target_os = "macos")]
use std::ffi::OsStr;
use std::ffi::{CString, c_int};
use std::io;
use std::mem::{align_of, offset_of, size_of};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::ptr::NonNull;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

// ---------------------------------------------------------------------------
// Wire constants mirroring mac/fsd/src/wire.h
// ---------------------------------------------------------------------------

pub(super) const GHFS_SHM_FD: c_int = 3;
pub(super) const GHFS_CTRL_FD: c_int = 4;
pub(super) const GHFS_MAX_CACHE_MS: u32 = 5_000;

/// Exact `sizeof(struct ghfs_ctrl_shm)` from `mac/fsd/src/wire.h` (80 KiB).
pub(super) const GHFS_CTRL_SHM_SIZE: usize =
    (GH_BUS_PAGE_SIZE + GH_FS_INVAL_RING * GH_FS_INVAL_PATH_MAX) as usize;

pub(super) const FUSE_IN_HEADER_LEN: u32 = 40;
pub(super) const FUSE_OUT_HEADER_LEN: u32 = 16;
const FUSE_WRITE_IN_LEN: u32 = 40;
/// Exact `sizeof(struct ghfs_request)` from `mac/fsd/src/wire.h`.
pub(super) const GHFS_MAX_REQ_LEN: u32 = FUSE_IN_HEADER_LEN + FUSE_WRITE_IN_LEN + GH_FS_MAX_WRITE;

pub(super) const FUSE_FORGET_OP: u32 = 2;
pub(super) const FUSE_BATCH_FORGET_OP: u32 = 42;

pub(super) const GHFS_DB_REQ: u8 = 1;
pub(super) const GHFS_DB_REP: u8 = 2;
pub(super) const GHFS_DB_INVAL: u8 = 3;
pub(super) const GHFS_DB_NOTIFY: u8 = 4;

pub(super) const GHFS_DB_FLAG_JUMBO: u8 = 1 << 0;
pub(super) const GHFS_DB_FLAG_FORGET: u8 = 1 << 1;
pub(super) const GHFS_DB_FLAG_FULL_INVAL: u8 = 1 << 2;
pub(super) const GHFS_DB_FLAG_REMOVED: u8 = 1 << 3;

// Linux wire errnos (negative values returned in GhFsRepDesc::error).
pub(super) const LINUX_EBUSY: i32 = -16;
pub(super) const LINUX_ENODEV: i32 = -19;
pub(super) const LINUX_EINVAL: i32 = -22;
pub(super) const LINUX_ECONNRESET: i32 = -104;

/// Exact mirror of `struct ghfs_doorbell` in `mac/fsd/src/wire.h` (24 bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct GhfsDoorbell {
    pub(super) token: u64,
    pub(super) len: u32,
    pub(super) error: i32,
    pub(super) slot: u16,
    pub(super) kind: u8,
    pub(super) flags: u8,
    pub(super) aux: u32,
}

/// Exact mirror of `struct ghfs_shm_header` in `mac/fsd/src/wire.h`.
#[repr(C)]
pub(super) struct GhfsShmHeader {
    pub(super) magic: AtomicU64,
    pub(super) version: AtomicU32,
    pub(super) depth: AtomicU32,
    pub(super) slot_bytes: AtomicU32,
    pub(super) jumbo_bytes: AtomicU32,
    pub(super) host_epoch: AtomicU64,
    pub(super) fsd_epoch: AtomicU64,
    pub(super) inval_consumed: AtomicU64,
    pub(super) inval_dropped: AtomicU64,
    pub(super) notify_consumed: AtomicU64,
    pub(super) notify_emitted: AtomicU64,
    pub(super) notify_dropped: AtomicU64,
}

/// Exact mirror of `struct fuse_out_header` (16 bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct FuseOutHeader {
    pub(super) len: u32,
    pub(super) error: i32,
    pub(super) unique: u64,
}

const _: () = {
    assert!(size_of::<GhfsDoorbell>() == 24);
    assert!(align_of::<GhfsDoorbell>() == 8);
    assert!(offset_of!(GhfsDoorbell, token) == 0);
    assert!(offset_of!(GhfsDoorbell, len) == 8);
    assert!(offset_of!(GhfsDoorbell, error) == 12);
    assert!(offset_of!(GhfsDoorbell, slot) == 16);
    assert!(offset_of!(GhfsDoorbell, kind) == 18);
    assert!(offset_of!(GhfsDoorbell, flags) == 19);
    assert!(offset_of!(GhfsDoorbell, aux) == 20);

    assert!(size_of::<GhfsShmHeader>() == 80);
    assert!(align_of::<GhfsShmHeader>() == 8);
    assert!(offset_of!(GhfsShmHeader, magic) == 0);
    assert!(offset_of!(GhfsShmHeader, version) == 8);
    assert!(offset_of!(GhfsShmHeader, depth) == 12);
    assert!(offset_of!(GhfsShmHeader, slot_bytes) == 16);
    assert!(offset_of!(GhfsShmHeader, jumbo_bytes) == 20);
    assert!(offset_of!(GhfsShmHeader, host_epoch) == 24);
    assert!(offset_of!(GhfsShmHeader, fsd_epoch) == 32);
    assert!(offset_of!(GhfsShmHeader, inval_consumed) == 40);
    assert!(offset_of!(GhfsShmHeader, inval_dropped) == 48);
    assert!(offset_of!(GhfsShmHeader, notify_consumed) == 56);
    assert!(offset_of!(GhfsShmHeader, notify_emitted) == 64);
    assert!(offset_of!(GhfsShmHeader, notify_dropped) == 72);

    assert!(size_of::<FuseOutHeader>() == FUSE_OUT_HEADER_LEN as usize);
    assert!(GHFS_MAX_REQ_LEN <= GH_FS_SLOT_BYTES);
    assert!(GHFS_CTRL_SHM_SIZE == 0x14000);
};

// ---------------------------------------------------------------------------
// Path Canonicalization & FD Helpers
// ---------------------------------------------------------------------------

/// Moves `fd` to an available descriptor `>= min_fd` with `FD_CLOEXEC` set and
/// closes the original descriptor.
pub(super) fn move_fd_above(fd: OwnedFd, min_fd: c_int) -> io::Result<OwnedFd> {
    // SAFETY: `fd` is a valid open descriptor owned by this function.
    let duped = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_DUPFD_CLOEXEC, min_fd) };
    if duped < 0 {
        return Err(io::Error::last_os_error());
    }
    drop(fd);
    // SAFETY: `duped` was just created by `fcntl(F_DUPFD_CLOEXEC)`.
    Ok(unsafe { OwnedFd::from_raw_fd(duped) })
}

/// Canonicalizes `share_path` once via `open(O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC)`
/// and checks that the resolved path identifies that directory without relying on procfs.
/// The child and watcher observe the same on-disk root, while refusing a
/// share path whose final component is a symlink.
pub(super) fn canonicalize_share_path(path: &Path) -> io::Result<PathBuf> {
    let raw_bytes = path.as_os_str().as_bytes();
    if raw_bytes.len() < 2 || raw_bytes[0] != b'/' {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("guesthouse-fs share_path {} must be an absolute directory", path.display()),
        ));
    }
    let c_share = CString::new(raw_bytes)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "share_path contains NUL"))?;
    // SAFETY: `c_share` is a valid NUL-terminated path.
    let dir_fd = unsafe {
        libc::open(c_share.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
    };
    if dir_fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `dir_fd` was returned by `open`.
    let dir_fd = unsafe { OwnedFd::from_raw_fd(dir_fd) };
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::MetadataExt;

        // The helper may already be confined to the launcher-resolved share.
        // Resolve parent aliases for direct callers, keeping the no-follow open
        // live until we have ruled out a different directory at the resolved path.
        let directory = std::fs::File::from(dir_fd);
        let canonical = std::fs::canonicalize(path)?;
        let opened = directory.metadata()?;
        let resolved = std::fs::symlink_metadata(&canonical)?;
        if (opened.dev(), opened.ino()) != (resolved.dev(), resolved.ino()) {
            return Err(io::Error::other("guesthouse-fs share directory changed during validation"));
        }
        Ok(canonical)
    }
    #[cfg(target_os = "macos")]
    {
        let mut path_buf = [0u8; libc::PATH_MAX as usize];
        // SAFETY: `path_buf` has size `PATH_MAX` as required by Darwin `F_GETPATH`.
        if unsafe { libc::fcntl(dir_fd.as_raw_fd(), libc::F_GETPATH, path_buf.as_mut_ptr()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        drop(dir_fd);

        let nul_pos = path_buf
            .iter()
            .position(|&b| b == 0)
            .ok_or_else(|| io::Error::other("F_GETPATH returned unterminated path"))?;
        let mut canonical = path_buf[..nul_pos].to_vec();
        while canonical.len() > 1 && canonical.last() == Some(&b'/') {
            canonical.pop();
        }
        Ok(PathBuf::from(OsStr::from_bytes(&canonical)))
    }
}

#[cfg(target_os = "macos")]
fn random_shm_name() -> io::Result<CString> {
    let mut rnd = [0u8; 8];
    // SAFETY: `rnd` is an 8-byte writable buffer (`<= 256` bytes required by `getentropy`).
    if unsafe { libc::getentropy(rnd.as_mut_ptr().cast(), rnd.len()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let token = u64::from_ne_bytes(rnd);
    // 21 bytes ("/kfs_" + 16 hex chars), well within Darwin PSHMNAMLEN (31 bytes).
    CString::new(format!("/kfs_{token:016x}"))
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid shm name"))
}

// ---------------------------------------------------------------------------
// Shared file data and control slabs
// ---------------------------------------------------------------------------

/// Fixed-size anonymous memory backed by unlinked POSIX SHM on Darwin or
/// a size-sealed memfd on Linux.
pub(super) struct PshmRegion {
    fd: OwnedFd,
    base: NonNull<u8>,
    size: usize,
}

// SAFETY: `PshmRegion` owns its shared mapping and FD; shared headers and ring
// indices use atomic operations or SPSC acquire/release synchronization.
unsafe impl Send for PshmRegion {}
unsafe impl Sync for PshmRegion {}

impl PshmRegion {
    pub(super) fn create_unlinked(size: usize) -> io::Result<Self> {
        let page = GH_BUS_PAGE_SIZE as usize;
        if size == 0 || !size.is_multiple_of(page) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "POSIX SHM size must be non-zero and 16 KiB aligned",
            ));
        }

        #[cfg(target_os = "linux")]
        let fd = move_fd_above(crate::shm::sealed_memfd(c"gh-fs", size)?, GHFS_CTRL_FD + 1)?;
        #[cfg(target_os = "macos")]
        let fd = Self::create_darwin_fd(size)?;

        Self::map(fd, size)
    }

    #[cfg(target_os = "macos")]
    fn create_darwin_fd(size: usize) -> io::Result<OwnedFd> {
        let mut raw_fd = -1;
        let mut last_err = None;

        for _ in 0u32..32 {
            let c_name = random_shm_name()?;
            // SAFETY: `c_name` is a valid NUL-terminated POSIX shm name (< 31 bytes);
            // on Darwin `shm_open` takes `(const char *, int, mode_t)` via varargs (`c_uint` promoted).
            let fd = unsafe {
                libc::shm_open(
                    c_name.as_ptr(),
                    libc::O_RDWR | libc::O_CREAT | libc::O_EXCL,
                    0o600 as libc::c_uint,
                )
            };
            if fd >= 0 {
                // Immediately unlink so no name remains in the global POSIX shm namespace.
                // SAFETY: `c_name` was just created by `shm_open`.
                let _ = unsafe { libc::shm_unlink(c_name.as_ptr()) };
                raw_fd = fd;
                break;
            }
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EEXIST) {
                last_err = Some(err);
                continue;
            }
            return Err(err);
        }

        if raw_fd < 0 {
            return Err(last_err.unwrap_or_else(|| io::Error::other("shm_open failed")));
        }

        // SAFETY: `raw_fd` was returned by `shm_open`.
        let initial_fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };
        set_cloexec(initial_fd.as_raw_fd())?;
        // Keep all host SHM FDs strictly above GHFS_CTRL_FD (4) so posix_spawn dup2 never collides.
        let fd = move_fd_above(initial_fd, GHFS_CTRL_FD + 1)?;

        // SAFETY: `fd` is a newly created writable POSIX shm fd; Darwin allows one `ftruncate`.
        if unsafe { libc::ftruncate(fd.as_raw_fd(), size as libc::off_t) } < 0 {
            return Err(io::Error::last_os_error());
        }

        Ok(fd)
    }

    fn map(fd: OwnedFd, size: usize) -> io::Result<Self> {
        // SAFETY: `fd` is truncated to `size` bytes; unmapped in Drop.
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                size,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd.as_raw_fd(),
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        let base = NonNull::new(ptr.cast::<u8>()).ok_or_else(|| {
            // SAFETY: `ptr` was returned by `mmap`.
            unsafe { libc::munmap(ptr, size) };
            io::Error::other("mmap returned null")
        })?;

        Ok(Self { fd, base, size })
    }

    #[inline]
    pub(super) fn as_raw_fd(&self) -> RawFd {
        self.fd.as_raw_fd()
    }

    #[inline]
    fn ptr_at(&self, offset: usize, len: usize) -> Option<*mut u8> {
        let end = offset.checked_add(len)?;
        if end > self.size {
            return None;
        }
        // SAFETY: `offset <= end <= self.size` within the mapped region.
        Some(unsafe { self.base.as_ptr().add(offset) })
    }

    pub(super) fn zero_range(&self, offset: usize, len: usize) {
        let ptr = self.ptr_at(offset, len).expect("zero_range offset+len exceeds FS SHM region");
        // SAFETY: `ptr` is valid for `len` writable bytes inside this mapping.
        unsafe { std::ptr::write_bytes(ptr, 0, len) };
    }

    /// Writes ONLY static informational geometry fields at BAR-4 offset 0 while
    /// keeping all runtime control counters zeroed. Authoritative control state
    /// and FSEvents paths live exclusively in [`CtrlShmRegion`].
    pub(super) fn write_informational_ghfs_geom(&self) {
        let ptr = self
            .ptr_at(GH_FS_GHFS_HDR_OFF as usize, size_of::<GhfsShmHeader>())
            .expect("FS SHM smaller than GhfsShmHeader");
        // SAFETY: offset 0 is page-aligned (>= 8 B), stays mapped for `&self`, fields are atomic.
        let hdr = unsafe { &*ptr.cast::<GhfsShmHeader>() };
        hdr.version.store(GH_FS_GHFS_SHM_VERSION, Ordering::Relaxed);
        hdr.depth.store(GH_FS_DEPTH, Ordering::Relaxed);
        hdr.slot_bytes.store(GH_FS_SLOT_BYTES, Ordering::Relaxed);
        hdr.jumbo_bytes.store(GH_FS_JUMBO_BYTES, Ordering::Relaxed);
        hdr.host_epoch.store(0, Ordering::Relaxed);
        hdr.fsd_epoch.store(0, Ordering::Relaxed);
        hdr.inval_consumed.store(0, Ordering::Relaxed);
        hdr.inval_dropped.store(0, Ordering::Relaxed);
        hdr.notify_consumed.store(0, Ordering::Relaxed);
        hdr.notify_emitted.store(0, Ordering::Relaxed);
        hdr.notify_dropped.store(0, Ordering::Relaxed);
        hdr.magic.store(GH_FS_GHFS_SHM_MAGIC, Ordering::Release);
    }

    #[inline]
    pub(super) fn ctrl_hdr(&self) -> &GhFsCtrlHeader {
        let ptr = self
            .ptr_at(GH_FS_CTRL_OFF as usize, size_of::<GhFsCtrlHeader>())
            .expect("FS SHM smaller than GhFsCtrlHeader");
        // SAFETY: `GH_FS_CTRL_OFF` is 16 KiB aligned (>= 8 B), stays mapped for `&self`.
        unsafe { &*ptr.cast::<GhFsCtrlHeader>() }
    }

    #[inline]
    pub(super) fn ring_hdr_at(&self, offset: u32) -> &GhRingHdr {
        let off = offset as usize;
        assert!(off.is_multiple_of(align_of::<GhRingHdr>()));
        let ptr = self.ptr_at(off, size_of::<GhRingHdr>()).expect("FS ring header offset out of bounds");
        // SAFETY: `offset` is 16 KiB aligned (>= 8 B), stays mapped for `&self`.
        unsafe { &*ptr.cast::<GhRingHdr>() }
    }

    #[inline]
    pub(super) fn req_desc_at(&self, idx: u64) -> *const GhFsReqDesc {
        let slot = (idx & u64::from(GH_FS_RING_CAPACITY - 1)) as usize;
        let off =
            GH_FS_REQ_RING_OFF as usize + GH_FS_RING_DESC_OFF as usize + slot * size_of::<GhFsReqDesc>();
        self.ptr_at(off, size_of::<GhFsReqDesc>()).expect("req desc out of bounds").cast()
    }

    #[inline]
    pub(super) fn rep_desc_at(&self, idx: u64) -> *mut GhFsRepDesc {
        let slot = (idx & u64::from(GH_FS_RING_CAPACITY - 1)) as usize;
        let off =
            GH_FS_REP_RING_OFF as usize + GH_FS_RING_DESC_OFF as usize + slot * size_of::<GhFsRepDesc>();
        self.ptr_at(off, size_of::<GhFsRepDesc>()).expect("rep desc out of bounds").cast()
    }

    #[inline]
    pub(super) fn notify_desc_at(&self, idx: u64) -> *mut GhFsNotifyDesc {
        let slot = (idx & u64::from(GH_FS_RING_CAPACITY - 1)) as usize;
        let off = GH_FS_NOTIFY_RING_OFF as usize
            + GH_FS_RING_DESC_OFF as usize
            + slot * size_of::<GhFsNotifyDesc>();
        self.ptr_at(off, size_of::<GhFsNotifyDesc>()).expect("notify desc out of bounds").cast()
    }

    #[inline]
    pub(super) fn slot_ptr(&self, slot: u16) -> Option<*mut u8> {
        let off = fs_slot_offset(slot)? as usize;
        self.ptr_at(off, GH_FS_SLOT_BYTES as usize)
    }
}

impl Drop for PshmRegion {
    fn drop(&mut self) {
        // SAFETY: `self.base` and `self.size` were returned by `mmap`.
        unsafe {
            libc::munmap(self.base.as_ptr().cast(), self.size);
        }
    }
}

// ---------------------------------------------------------------------------
// Host-Private Control & Invalidation SHM (FD 4 — NEVER Mapped Into BAR 4)
// ---------------------------------------------------------------------------

/// Host-private 80 KiB SHM shared ONLY between `FsService` and
/// `guesthouse-fsd` (`GHFS_CTRL_FD = 4`). Never mapped into guest memory.
pub(super) struct CtrlShmRegion {
    inner: PshmRegion,
}

impl CtrlShmRegion {
    pub(super) fn create() -> io::Result<Self> {
        let inner = PshmRegion::create_unlinked(GHFS_CTRL_SHM_SIZE)?;
        inner.zero_range(0, GHFS_CTRL_SHM_SIZE);
        let region = Self { inner };
        region.init_header();
        Ok(region)
    }

    #[inline]
    pub(super) fn as_raw_fd(&self) -> RawFd {
        self.inner.as_raw_fd()
    }

    #[inline]
    pub(super) fn hdr(&self) -> &GhfsShmHeader {
        let ptr = self
            .inner
            .ptr_at(0, size_of::<GhfsShmHeader>())
            .expect("CtrlShmRegion smaller than GhfsShmHeader");
        // SAFETY: offset 0 is page-aligned (>= 8 B), stays mapped for `&self`, fields are atomic.
        unsafe { &*ptr.cast::<GhfsShmHeader>() }
    }

    #[inline]
    pub(super) fn inval_path_ptr(&self, slot: u16) -> Option<*mut u8> {
        if u32::from(slot) >= GH_FS_INVAL_RING {
            return None;
        }
        let off = GH_BUS_PAGE_SIZE as usize + usize::from(slot) * GH_FS_INVAL_PATH_MAX as usize;
        self.inner.ptr_at(off, GH_FS_INVAL_PATH_MAX as usize)
    }

    fn init_header(&self) {
        let hdr = self.hdr();
        hdr.version.store(GH_FS_GHFS_SHM_VERSION, Ordering::Relaxed);
        hdr.depth.store(GH_FS_DEPTH, Ordering::Relaxed);
        hdr.slot_bytes.store(GH_FS_SLOT_BYTES, Ordering::Relaxed);
        hdr.jumbo_bytes.store(GH_FS_JUMBO_BYTES, Ordering::Relaxed);
        hdr.host_epoch.store(0, Ordering::Relaxed);
        hdr.fsd_epoch.store(0, Ordering::Relaxed);
        hdr.inval_consumed.store(0, Ordering::Relaxed);
        hdr.inval_dropped.store(0, Ordering::Relaxed);
        hdr.notify_consumed.store(0, Ordering::Relaxed);
        hdr.notify_emitted.store(0, Ordering::Relaxed);
        hdr.notify_dropped.store(0, Ordering::Relaxed);
        hdr.magic.store(GH_FS_GHFS_SHM_MAGIC, Ordering::Release);
    }

    /// Resets per-child counters and restores immutable geometry on `fsd` restart
    /// while preserving monotonic `host_epoch`.
    pub(super) fn reset_for_restart(&self) {
        let hdr = self.hdr();
        hdr.version.store(GH_FS_GHFS_SHM_VERSION, Ordering::Relaxed);
        hdr.depth.store(GH_FS_DEPTH, Ordering::Relaxed);
        hdr.slot_bytes.store(GH_FS_SLOT_BYTES, Ordering::Relaxed);
        hdr.jumbo_bytes.store(GH_FS_JUMBO_BYTES, Ordering::Relaxed);
        hdr.fsd_epoch.store(0, Ordering::Relaxed);
        hdr.inval_consumed.store(0, Ordering::Relaxed);
        hdr.inval_dropped.store(0, Ordering::Relaxed);
        hdr.notify_consumed.store(0, Ordering::Relaxed);
        hdr.notify_emitted.store(0, Ordering::Relaxed);
        hdr.notify_dropped.store(0, Ordering::Relaxed);
        hdr.magic.store(GH_FS_GHFS_SHM_MAGIC, Ordering::Release);
    }
}

// ---------------------------------------------------------------------------
// Host-Private Guest Header Authority & Ring Initialization Helpers
// ---------------------------------------------------------------------------

/// Immutable host-side copy of guest-visible `GhFsCtrlHeader` fields so every
/// `fsd` restart restores guest BAR-4 headers even if the guest corrupted them.
#[derive(Clone, Debug)]
pub(super) struct FsCtrlAuthority {
    pub(super) flags: u32,
    pub(super) cache_ms: u32,
    pub(super) tag: Vec<u8>,
}

impl FsCtrlAuthority {
    pub(super) fn publish(&self, shm: &PshmRegion, fsd_epoch: u64, host_restarts: u64) {
        let ctrl = shm.ctrl_hdr();
        ctrl.version.store(GH_FS_CTRL_VERSION, Ordering::Relaxed);
        ctrl.flags.store(self.flags, Ordering::Relaxed);
        ctrl.cache_ms.store(self.cache_ms, Ordering::Relaxed);
        ctrl.max_read.store(GH_FS_MAX_READ, Ordering::Relaxed);
        ctrl.max_write.store(GH_FS_MAX_WRITE, Ordering::Relaxed);
        ctrl.depth.store(GH_FS_DEPTH, Ordering::Relaxed);
        ctrl.fsd_epoch.store(fsd_epoch, Ordering::Relaxed);
        ctrl.host_restarts.store(host_restarts, Ordering::Relaxed);
        ctrl.req_ring_off.store(GH_FS_REQ_RING_OFF, Ordering::Relaxed);
        ctrl.rep_ring_off.store(GH_FS_REP_RING_OFF, Ordering::Relaxed);
        ctrl.notify_ring_off.store(GH_FS_NOTIFY_RING_OFF, Ordering::Relaxed);
        ctrl.slots_off.store(GH_FS_GHFS_SLOTS_OFF, Ordering::Relaxed);
        ctrl.jumbo_off.store(GH_FS_GHFS_JUMBO_OFF, Ordering::Relaxed);
        ctrl.notify_bufs_off.store(GH_FS_GHFS_NOTIFY_BUFS_OFF, Ordering::Relaxed);
        ctrl.set_tag(&self.tag);
        ctrl.magic.store(GH_FS_CTRL_MAGIC, Ordering::Release);
    }
}

fn fs_ring_geometries() -> (RingGeometry, RingGeometry, RingGeometry) {
    let req_geom = RingGeometry {
        magic: GH_BUS_RING_MAGIC,
        version: GH_BUS_RING_VERSION,
        service_id: GH_BUS_SVC_FS,
        queue_id: GH_FS_QUEUE_REQ,
        capacity: GH_FS_RING_CAPACITY,
        entry_size: size_of::<GhFsReqDesc>() as u32,
        desc_offset: GH_FS_RING_DESC_OFF,
        data_offset: 0,
        data_size: 0,
        flags: GH_BUS_RING_F_IRQ_COALESCE | GH_BUS_RING_F_GUEST_TO_HOST,
        msix_vector: GH_BUS_MSIX_NONE,
        doorbell_offset: doorbell_offset(GH_BUS_SVC_FS, GH_FS_QUEUE_REQ).expect("fs req doorbell offset"),
        region_size: u64::from(GH_FS_RING_REGION_SIZE),
    };

    let rep_geom = RingGeometry {
        magic: GH_BUS_RING_MAGIC,
        version: GH_BUS_RING_VERSION,
        service_id: GH_BUS_SVC_FS,
        queue_id: GH_FS_QUEUE_REQ,
        capacity: GH_FS_RING_CAPACITY,
        entry_size: size_of::<GhFsRepDesc>() as u32,
        desc_offset: GH_FS_RING_DESC_OFF,
        data_offset: 0,
        data_size: 0,
        flags: GH_BUS_RING_F_IRQ_COALESCE | GH_BUS_RING_F_HOST_TO_GUEST,
        msix_vector: u32::from(GH_BUS_MSIX_FS_REP),
        doorbell_offset: doorbell_offset(GH_BUS_SVC_FS, GH_FS_QUEUE_REQ).expect("fs rep doorbell offset"),
        region_size: u64::from(GH_FS_RING_REGION_SIZE),
    };

    let notify_geom = RingGeometry {
        magic: GH_BUS_RING_MAGIC,
        version: GH_BUS_RING_VERSION,
        service_id: GH_BUS_SVC_FS,
        queue_id: GH_FS_QUEUE_NOTIFY,
        capacity: GH_FS_RING_CAPACITY,
        entry_size: size_of::<GhFsNotifyDesc>() as u32,
        desc_offset: GH_FS_RING_DESC_OFF,
        data_offset: 0,
        data_size: 0,
        flags: GH_BUS_RING_F_IRQ_COALESCE | GH_BUS_RING_F_HOST_TO_GUEST,
        msix_vector: u32::from(GH_BUS_MSIX_FS_NOTIFY),
        doorbell_offset: doorbell_offset(GH_BUS_SVC_FS, GH_FS_QUEUE_NOTIFY)
            .expect("fs notify doorbell offset"),
        region_size: u64::from(GH_FS_RING_REGION_SIZE),
    };

    (req_geom, rep_geom, notify_geom)
}

pub(super) fn init_fs_rings(shm: &PshmRegion) {
    let (req_geom, rep_geom, notify_geom) = fs_ring_geometries();
    init_one_fs_ring(shm.ring_hdr_at(GH_FS_REQ_RING_OFF), req_geom, 1, GH_IRQ_ARMED);
    init_one_fs_ring(shm.ring_hdr_at(GH_FS_REP_RING_OFF), rep_geom, 0, GH_IRQ_ALWAYS);
    init_one_fs_ring(shm.ring_hdr_at(GH_FS_NOTIFY_RING_OFF), notify_geom, 0, GH_IRQ_ALWAYS);
}

/// Restores immutable geometry fields and host-owned ring cursors on `fsd` restart
/// without overwriting guest-owned ring indices.
pub(super) fn restore_fs_ring_headers(shm: &PshmRegion, req_tail: u64, rep_head: u64, notify_head: u64) {
    let (req_geom, rep_geom, notify_geom) = fs_ring_geometries();

    let req_hdr = shm.ring_hdr_at(GH_FS_REQ_RING_OFF);
    req_hdr.tail.store(req_tail, Ordering::Relaxed);
    req_hdr.publish_geometry(&req_geom);

    let rep_hdr = shm.ring_hdr_at(GH_FS_REP_RING_OFF);
    rep_hdr.head.store(rep_head, Ordering::Relaxed);
    rep_hdr.publish_geometry(&rep_geom);

    let notify_hdr = shm.ring_hdr_at(GH_FS_NOTIFY_RING_OFF);
    notify_hdr.head.store(notify_head, Ordering::Relaxed);
    notify_hdr.publish_geometry(&notify_geom);
}

/// Empties the rings at the host's cursors for a guest that starts anew. The last guest may have left
/// anything in its own indices, and the next guest's driver goes on from what it finds there. Only
/// once the last guest is gone, as what it had queued is dropped.
pub(super) fn empty_fs_rings(shm: &PshmRegion, req_tail: u64, rep_head: u64, notify_head: u64) {
    let empty = |offset: u32, cursor: u64, cons_sleeping: u32, irq_state: u32| {
        let hdr = shm.ring_hdr_at(offset);
        hdr.cons_sleeping.store(cons_sleeping, Ordering::Relaxed);
        hdr.irq_state.store(irq_state, Ordering::Relaxed);
        // Whoever finds a ring empty finds the rest of it, and the rings before it, as they are here.
        hdr.head.store(cursor, Ordering::Release);
        hdr.tail.store(cursor, Ordering::Release);
    };
    empty(GH_FS_REQ_RING_OFF, req_tail, 1, GH_IRQ_ARMED);
    empty(GH_FS_REP_RING_OFF, rep_head, 0, GH_IRQ_ALWAYS);
    empty(GH_FS_NOTIFY_RING_OFF, notify_head, 0, GH_IRQ_ALWAYS);
}

fn init_one_fs_ring(hdr: &GhRingHdr, geom: RingGeometry, cons_sleeping: u32, irq_state: u32) {
    debug_assert_eq!(geom.validate_in_slice(GH_BUS_BAR4_FS_SIZE), Ok(()));
    hdr.head.store(0, Ordering::Relaxed);
    hdr.prod_sleeping.store(0, Ordering::Relaxed);
    hdr.prod_epoch.store(0, Ordering::Relaxed);
    hdr.prod_kicks.store(0, Ordering::Relaxed);
    hdr.prod_full.store(0, Ordering::Relaxed);

    hdr.tail.store(0, Ordering::Relaxed);
    hdr.cons_sleeping.store(cons_sleeping, Ordering::Relaxed);
    hdr.irq_state.store(irq_state, Ordering::Relaxed);
    hdr.epoch.store(1, Ordering::Relaxed);
    hdr.cons_flags.store(0, Ordering::Relaxed);
    hdr.cons_irqs.store(0, Ordering::Relaxed);
    hdr.cons_batches.store(0, Ordering::Relaxed);

    hdr.publish_geometry(&geom);
}
