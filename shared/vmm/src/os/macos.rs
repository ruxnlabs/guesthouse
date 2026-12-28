// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! macOS OS-primitive implementations (`kqueue`, `getpeereid`, POSIX SHM, Mach residency discard,
//! `F_BARRIERFSYNC`/`F_FULLFSYNC`/`F_PUNCHHOLE`, `mach_absolute_time`, Mach latency QoS).

use std::ffi::{CStr, CString};
use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::macos::fs::MetadataExt;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use super::PollEvent;

const STACK_POLL_EVENTS: usize = 64;
const SHM_CREATE_RETRIES: usize = 8;

pub(super) struct PollerInner {
    fd: OwnedFd,
}

impl PollerInner {
    pub(super) fn new() -> io::Result<Self> {
        // SAFETY: `kqueue()` creates a new kernel event queue descriptor.
        let raw = unsafe { libc::kqueue() };
        if raw < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `raw` is a newly created valid kqueue descriptor.
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };
        // SAFETY: `raw` is owned by `fd`; mark it close-on-exec.
        if unsafe { libc::fcntl(raw, libc::F_SETFD, libc::FD_CLOEXEC) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self { fd })
    }

    #[inline]
    pub(super) fn raw_fd(&self) -> RawFd {
        self.fd.as_raw_fd()
    }

    fn kevent_ctl(&self, fd: RawFd, filter: i16, flags: u16, token: u64) -> io::Result<()> {
        let ev = kevent_entry(fd, filter, flags, token);
        // SAFETY: `self.fd` is a valid kqueue descriptor; `ev` is an initialized `kevent`.
        let rc = unsafe {
            libc::kevent(self.raw_fd(), &raw const ev, 1, core::ptr::null_mut(), 0, core::ptr::null())
        };
        if rc < 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
    }

    fn delete_filter(&self, fd: RawFd, filter: i16, ignore_ebadf: bool) -> io::Result<()> {
        if let Err(err) = self.kevent_ctl(fd, filter, libc::EV_DELETE, 0) {
            let raw = err.raw_os_error();
            if raw == Some(libc::ENOENT) || (ignore_ebadf && raw == Some(libc::EBADF)) {
                return Ok(());
            }
            return Err(err);
        }
        Ok(())
    }

    pub(super) fn register(&self, fd: RawFd, token: u64, readable: bool, writable: bool) -> io::Result<()> {
        if readable {
            self.kevent_ctl(fd, libc::EVFILT_READ, libc::EV_ADD, token)?;
        } else if !writable {
            // Keep watching edge-triggered reads so peer hangup (`EV_EOF`) still arrives.
            self.kevent_ctl(fd, libc::EVFILT_READ, libc::EV_ADD | libc::EV_CLEAR, token)?;
        }
        if writable && let Err(err) = self.kevent_ctl(fd, libc::EVFILT_WRITE, libc::EV_ADD, token) {
            if readable {
                let _ = self.delete_filter(fd, libc::EVFILT_READ, true);
            }
            return Err(err);
        }
        Ok(())
    }

    pub(super) fn modify(&self, fd: RawFd, token: u64, readable: bool, writable: bool) -> io::Result<()> {
        if readable {
            self.kevent_ctl(fd, libc::EVFILT_READ, libc::EV_ADD, token)?;
        } else if !writable {
            self.kevent_ctl(fd, libc::EVFILT_READ, libc::EV_ADD | libc::EV_CLEAR, token)?;
        } else {
            self.delete_filter(fd, libc::EVFILT_READ, false)?;
        }
        if writable {
            self.kevent_ctl(fd, libc::EVFILT_WRITE, libc::EV_ADD, token)?;
        } else {
            self.delete_filter(fd, libc::EVFILT_WRITE, false)?;
        }
        Ok(())
    }

    pub(super) fn deregister(&self, fd: RawFd) -> io::Result<()> {
        self.delete_filter(fd, libc::EVFILT_READ, true)?;
        self.delete_filter(fd, libc::EVFILT_WRITE, true)?;
        Ok(())
    }

    pub(super) fn wait(&self, out: &mut [PollEvent], timeout: Option<Duration>) -> io::Result<usize> {
        if out.is_empty() {
            return Ok(0);
        }
        let timeout_ts = timeout.map(|d| {
            let secs = d.as_secs();
            if secs > libc::time_t::MAX as u64 {
                libc::timespec { tv_sec: libc::time_t::MAX, tv_nsec: 0 }
            } else {
                libc::timespec { tv_sec: secs as libc::time_t, tv_nsec: d.subsec_nanos() as _ }
            }
        });
        let timeout_ptr = timeout_ts.as_ref().map_or(core::ptr::null(), |ts| ts as *const libc::timespec);

        let mut stack = [kevent_entry(0, 0, 0, 0); STACK_POLL_EVENTS];
        let mut heap;
        let ev_buf: &mut [libc::kevent] = if out.len() <= stack.len() {
            &mut stack[..out.len()]
        } else {
            let cap = out.len().min(libc::c_int::MAX as usize);
            heap = vec![kevent_entry(0, 0, 0, 0); cap];
            &mut heap[..]
        };

        // SAFETY: `self.fd` is a valid kqueue descriptor; `ev_buf` is valid writable memory and
        // `timeout_ptr` is NULL (wait indefinitely -> 0 idle wakeups/s) or a valid `timespec`.
        let n = unsafe {
            libc::kevent(
                self.raw_fd(),
                core::ptr::null(),
                0,
                ev_buf.as_mut_ptr(),
                ev_buf.len() as libc::c_int,
                timeout_ptr,
            )
        };
        if n < 0 {
            return Err(io::Error::last_os_error());
        }
        let count = n as usize;
        for (dst, ev) in out[..count].iter_mut().zip(&ev_buf[..count]) {
            *dst = PollEvent {
                token: ev.udata as u64,
                readable: ev.filter == libc::EVFILT_READ,
                writable: ev.filter == libc::EVFILT_WRITE,
                error_or_hup: (ev.flags & (libc::EV_EOF | libc::EV_ERROR)) != 0,
            };
        }
        Ok(count)
    }
}

#[inline]
fn kevent_entry(fd: RawFd, filter: i16, flags: u16, token: u64) -> libc::kevent {
    libc::kevent { ident: fd as usize, filter, flags, fflags: 0, data: 0, udata: token as *mut libc::c_void }
}

pub(super) fn disable_sigpipe(fd: RawFd) {
    let on: libc::c_int = 1;
    // SAFETY: `fd` is an open socket descriptor; `on` is a valid `c_int` option value.
    let _ = unsafe {
        libc::setsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_NOSIGPIPE,
            (&raw const on).cast(),
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        )
    };
}

pub(super) fn set_pipe_nosigpipe(fd: RawFd) {
    // SAFETY: `fd` is an open pipe write descriptor; `F_SETNOSIGPIPE` takes an integer flag.
    let _ = unsafe { libc::fcntl(fd, libc::F_SETNOSIGPIPE, 1 as libc::c_int) };
}

pub(super) fn peer_euid(fd: RawFd) -> io::Result<libc::uid_t> {
    let mut euid: libc::uid_t = 0;
    let mut egid: libc::gid_t = 0;
    // SAFETY: `fd` is a connected AF_UNIX stream socket; `euid`/`egid` are writable locals.
    if unsafe { libc::getpeereid(fd, &mut euid, &mut egid) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(euid)
}

pub(super) fn get_random_bytes(buf: &mut [u8]) -> io::Result<()> {
    for chunk in buf.chunks_mut(256) {
        // SAFETY: `chunk` is a valid writable slice of length <= 256 as required by `getentropy(2)`.
        if unsafe { libc::getentropy(chunk.as_mut_ptr().cast(), chunk.len()) } != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

pub(super) fn create_guest_ram_fd(size: usize) -> io::Result<OwnedFd> {
    let len_off = libc::off_t::try_from(size)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "RAM size overflows off_t"))?;
    let mut last_err = io::Error::new(io::ErrorKind::AlreadyExists, "failed to allocate unique SHM name");
    for _ in 0..SHM_CREATE_RETRIES {
        let rnd = super::get_random_u64()?;
        // 20-byte unpredictable name, well within macOS `PSHMNAMLEN` (31 bytes).
        let name = format!("/gh-{rnd:016x}");
        let cname = CString::new(name)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid SHM name"))?;

        // SAFETY: `cname` is a valid NUL-terminated C string; `shm_open` creates a new SHM fd.
        let raw_fd = unsafe {
            libc::shm_open(cname.as_ptr(), libc::O_RDWR | libc::O_CREAT | libc::O_EXCL, 0o600 as libc::c_uint)
        };
        if raw_fd < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::AlreadyExists {
                last_err = err;
                continue;
            }
            return Err(err);
        }
        // SAFETY: `raw_fd` is a valid newly opened file descriptor.
        let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };

        // Immediately unlink the SHM name so no kernel entry leaks if the process terminates;
        // the open `OwnedFd` remains valid for `ftruncate`, `mmap`, and `SCM_RIGHTS`.
        // SAFETY: `cname` is a valid NUL-terminated C string.
        unsafe {
            libc::shm_unlink(cname.as_ptr());
        }

        // Set `FD_CLOEXEC` explicitly (macOS `shm_open` does not accept `O_CLOEXEC`).
        // SAFETY: `raw_fd` is open and owned by `fd`.
        if unsafe { libc::fcntl(raw_fd, libc::F_SETFD, libc::FD_CLOEXEC) } != 0 {
            return Err(io::Error::last_os_error());
        }

        loop {
            // SAFETY: `raw_fd` is open and writable, owned by `fd`.
            if unsafe { libc::ftruncate(raw_fd, len_off) } == 0 {
                break;
            }
            let err = io::Error::last_os_error();
            if err.kind() != io::ErrorKind::Interrupted {
                return Err(err);
            }
        }

        return Ok(fd);
    }
    Err(last_err)
}

pub(super) unsafe fn advise_guest_ram(_ptr: *mut u8, _len: usize) {}

// ---------------------------------------------------------------------------
// macOS Mach page residency query + MADV_FREE_REUSABLE discard
// ---------------------------------------------------------------------------

const VM_PAGE_QUERY_PAGE_PRESENT: i32 = 0x0001;

unsafe extern "C" {
    static mach_task_self_: libc::mach_port_t;
    fn mach_vm_page_range_query(
        target_map: libc::mach_port_t,
        address: u64,
        size: u64,
        dispositions: u64,
        dispositions_count: *mut u64,
    ) -> libc::kern_return_t;
}

pub(super) unsafe fn discard_guest_ram(ptr: *mut u8, len: usize, _fd: RawFd, _file_offset: u64) {
    if len == 0 {
        return;
    }
    const QUERY_PAGES: usize = 1024;
    let page = super::host_page_size();
    let mut disposition = [0i32; QUERY_PAGES];
    let mut done = 0usize;

    // SAFETY: `mach_task_self_` holds the current task's Mach send right (initialized by libSystem).
    let task = unsafe { mach_task_self_ };

    while done < len {
        let span = (len - done).min(QUERY_PAGES * page);
        let mut count = (span / page) as u64;
        // SAFETY: `done + span <= len`.
        let chunk_ptr = unsafe { ptr.add(done) };

        // SAFETY: `disposition` holds at least `count` `i32` entries; `count` is valid writable.
        let kr = unsafe {
            mach_vm_page_range_query(
                task,
                chunk_ptr as usize as u64,
                span as u64,
                disposition.as_mut_ptr() as usize as u64,
                &mut count,
            )
        };
        if kr == libc::KERN_SUCCESS {
            let n = (count as usize).min(QUERY_PAGES);
            for (i, &disp) in disposition[..n].iter().enumerate() {
                if (disp & VM_PAGE_QUERY_PAGE_PRESENT) != 0 {
                    // SAFETY: `i * page < span`, pulling the Stage-2 dirty page into this
                    // process's page table so `MADV_FREE_REUSABLE` cleans it.
                    let _ = unsafe { core::ptr::read_volatile(chunk_ptr.add(i * page)) };
                }
            }
        }
        done += span;
    }

    // SAFETY: `ptr..ptr+len` is a valid shared mmap range owned by the caller.
    unsafe {
        if libc::madvise(ptr.cast(), len, libc::MADV_FREE_REUSABLE) != 0 {
            libc::madvise(ptr.cast(), len, libc::MADV_FREE);
        }
    }
}

pub(super) unsafe fn advise_anon_reclaim(ptr: *mut u8, len: usize) {
    if len == 0 {
        return;
    }
    // SAFETY: caller guarantees `[ptr, ptr + len)` is page-aligned within a valid private
    // anonymous mapping.
    unsafe {
        if libc::madvise(ptr.cast(), len, libc::MADV_FREE_REUSABLE) != 0 {
            libc::madvise(ptr.cast(), len, libc::MADV_FREE);
        }
    }
}

pub(super) unsafe fn advise_anon_reuse(ptr: *mut u8, len: usize) {
    if len == 0 {
        return;
    }
    // SAFETY: caller guarantees `[ptr, ptr + len)` is page-aligned within a valid private
    // anonymous mapping.
    unsafe {
        libc::madvise(ptr.cast(), len, libc::MADV_FREE_REUSE);
    }
}

pub(super) fn configure_disk_nocache(fd: RawFd, nocache: bool) {
    // Said either way, as a descriptor that was handed over may have it set already.
    // SAFETY: valid file descriptor; `F_NOCACHE` takes an integer flag (1 = enabled).
    // Best-effort: some virtual filesystems reject `F_NOCACHE`, so ignore non-fatal errors.
    let _ = unsafe { libc::fcntl(fd, libc::F_NOCACHE, libc::c_int::from(nocache)) };
}

/// Whether a volume (or a device) has no such flush, unlike one whose flush failed.
fn has_no_such_sync(err: &io::Error) -> bool {
    matches!(err.raw_os_error(), Some(libc::ENOTSUP | libc::EINVAL | libc::ENOTTY | libc::ENODEV))
}

/// The most that a volume without `F_FULLFSYNC` can do. `File::sync_all` and `File::sync_data` are both
/// `F_FULLFSYNC` on macOS, so they would only fail in the same way again.
fn plain_fsync(file: &File) -> io::Result<()> {
    loop {
        // SAFETY: valid open file descriptor.
        if unsafe { libc::fsync(file.as_raw_fd()) } == 0 {
            return Ok(());
        }
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::Interrupted {
            return Err(err);
        }
    }
}

pub(super) fn sync_file_barrier(file: &File) -> io::Result<()> {
    loop {
        // SAFETY: valid open file descriptor.
        let r = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_BARRIERFSYNC) };
        if r == 0 {
            return Ok(());
        }
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::Interrupted {
            continue;
        }
        // A non-APFS volume can reject `F_BARRIERFSYNC` and still know the full flush.
        return if has_no_such_sync(&err) { sync_file_full(file) } else { Err(err) };
    }
}

pub(super) fn sync_file_full(file: &File) -> io::Result<()> {
    loop {
        // SAFETY: valid open file descriptor.
        let r = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_FULLFSYNC) };
        if r == 0 {
            return Ok(());
        }
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::Interrupted {
            continue;
        }
        return if has_no_such_sync(&err) { plain_fsync(file) } else { Err(err) };
    }
}

pub(super) fn punch_hole_file(fd: RawFd, offset: u64, len: u64) -> io::Result<bool> {
    if len == 0 {
        return Ok(false);
    }
    let fp_offset = libc::off_t::try_from(offset)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "hole offset overflows off_t"))?;
    let fp_length = libc::off_t::try_from(len)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "hole length overflows off_t"))?;
    let mut arg = libc::fpunchhole_t { fp_flags: 0, reserved: 0, fp_offset, fp_length };
    let ret = loop {
        // SAFETY: `arg` is a valid initialized `fpunchhole_t` matching Darwin `F_PUNCHHOLE`.
        let r = unsafe { libc::fcntl(fd, libc::F_PUNCHHOLE, &mut arg) };
        if r == -1 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
            continue;
        }
        break r;
    };
    if ret == 0 {
        Ok(true)
    } else {
        let err = io::Error::last_os_error();
        if matches!(err.raw_os_error(), Some(libc::ENOTSUP | libc::EINVAL | libc::EOPNOTSUPP)) {
            Ok(false)
        } else {
            Err(err)
        }
    }
}

/// Always `Ok(false)`: macOS clones a file only under a new name, never into one that is open already. See
/// [`clone_unlinked`].
pub(super) fn reflink_file(_src_fd: RawFd, _dst_fd: RawFd) -> io::Result<bool> {
    Ok(false)
}

// From `<sys/clonefile.h>`, which the `libc` crate leaves out.
const CLONE_NOFOLLOW: u32 = 0x1;
const CLONE_NOOWNERCOPY: u32 = 0x2;

/// Clone the file at `src` to `name` inside `dir_fd`. `Ok(false)` if there is something at `name`,
/// or if a clone can't be made there: on another volume, one that isn't APFS, or in a folder we may
/// not write to.
fn clone_to_at(src: RawFd, dir_fd: RawFd, name: &CStr) -> io::Result<bool> {
    loop {
        // SAFETY: `name` ends with a NUL, and the kernel checks both descriptors.
        let rc =
            unsafe { libc::fclonefileat(src, dir_fd, name.as_ptr(), CLONE_NOFOLLOW | CLONE_NOOWNERCOPY) };
        if rc == 0 {
            return Ok(true);
        }
        let err = io::Error::last_os_error();
        return match err.raw_os_error() {
            Some(libc::EINTR) => continue,
            Some(
                libc::EEXIST
                | libc::ENOTSUP
                | libc::EOPNOTSUPP
                | libc::EXDEV
                | libc::EINVAL
                | libc::EACCES
                | libc::EPERM
                | libc::EROFS,
            ) => Ok(false),
            _ => Err(err),
        };
    }
}

fn open_dir_fd(dir: &Path) -> io::Result<OwnedFd> {
    let c_dir = CString::new(dir.as_os_str().as_bytes())?;
    loop {
        // SAFETY: `c_dir` is a valid NUL-terminated path.
        let raw = unsafe { libc::open(c_dir.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC) };
        if raw >= 0 {
            // SAFETY: `raw` is a newly opened directory descriptor.
            return Ok(unsafe { OwnedFd::from_raw_fd(raw) });
        }
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::Interrupted {
            return Err(err);
        }
    }
}

struct StagingDirGuard {
    parent_fd: RawFd,
    stage_name: CString,
    stage_fd: Option<OwnedFd>,
    clone_created: bool,
}

impl Drop for StagingDirGuard {
    fn drop(&mut self) {
        if self.clone_created
            && let Some(ref stage_fd) = self.stage_fd
        {
            // SAFETY: `stage_fd` is open and `c"clone"` is NUL-terminated.
            unsafe {
                libc::unlinkat(stage_fd.as_raw_fd(), c"clone".as_ptr(), 0);
            }
        }
        drop(self.stage_fd.take());
        // SAFETY: `parent_fd` stays open longer than this guard and `stage_name` is NUL-terminated.
        unsafe {
            libc::unlinkat(self.parent_fd, self.stage_name.as_ptr(), libc::AT_REMOVEDIR);
        }
    }
}

fn clone_unlinked_in_dirfd(src: &File, dir_fd: RawFd, on_staged: impl FnOnce()) -> io::Result<Option<File>> {
    /// From `<sys/stat.h>`, which the `libc` crate leaves out.
    const SF_NOUNLINK: u32 = 0x0010_0000;
    /// A clone has these from its source, and could then be neither written nor removed.
    const LOCKED: u32 =
        libc::UF_IMMUTABLE | libc::UF_APPEND | libc::SF_IMMUTABLE | libc::SF_APPEND | SF_NOUNLINK;
    if src.metadata()?.st_flags() & LOCKED != 0 {
        return Ok(None);
    }

    // Create a private 0700 staging directory under `dir_fd` and perform every operation relative
    // to directory descriptors so (1) no other user can reach the clone before its mode is narrowed
    // to 0600, and (2) renaming `dir` concurrently can never strand a named file behind.
    let stage_name = CString::new(format!(".guesthouse-{:016x}", super::get_random_u64()?))?;
    // SAFETY: `dir_fd` is an open directory fd and `stage_name` is NUL-terminated.
    if unsafe { libc::mkdirat(dir_fd, stage_name.as_ptr(), 0o700) } != 0 {
        let err = io::Error::last_os_error();
        return match err.raw_os_error() {
            Some(
                libc::EEXIST
                | libc::ENOTSUP
                | libc::EOPNOTSUPP
                | libc::EXDEV
                | libc::EINVAL
                | libc::EACCES
                | libc::EPERM
                | libc::EROFS,
            ) => Ok(None),
            _ => Err(err),
        };
    }

    let mut guard = StagingDirGuard { parent_fd: dir_fd, stage_name, stage_fd: None, clone_created: false };
    // SAFETY: `dir_fd` is open and `guard.stage_name` was just created with `mkdirat`.
    let raw_stage = unsafe {
        libc::openat(
            dir_fd,
            guard.stage_name.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if raw_stage < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `raw_stage` is a newly opened directory descriptor.
    let stage_fd = unsafe { OwnedFd::from_raw_fd(raw_stage) };
    let stage_raw = stage_fd.as_raw_fd();
    guard.stage_fd = Some(stage_fd);

    if !clone_to_at(src.as_raw_fd(), stage_raw, c"clone")? {
        return Ok(None);
    }
    guard.clone_created = true;
    on_staged();

    // Narrow mode to 0600 relative to `stage_fd` before opening for read/write.
    // SAFETY: `stage_raw` is an open directory fd and `c"clone"` is NUL-terminated.
    if unsafe { libc::fchmodat(stage_raw, c"clone".as_ptr(), 0o600, libc::AT_SYMLINK_NOFOLLOW) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let raw_file = loop {
        // SAFETY: `stage_raw` is an open directory fd and `c"clone"` is NUL-terminated.
        let fd = unsafe {
            libc::openat(stage_raw, c"clone".as_ptr(), libc::O_RDWR | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        };
        if fd >= 0 {
            break fd;
        }
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::Interrupted {
            return Err(err);
        }
    };
    // SAFETY: `raw_file` is a newly opened regular file descriptor.
    let file = File::from(unsafe { OwnedFd::from_raw_fd(raw_file) });

    // Unlink both the clone and the staging directory strictly through open directory fds.
    // SAFETY: `stage_raw` is open and `c"clone"` is NUL-terminated.
    if unsafe { libc::unlinkat(stage_raw, c"clone".as_ptr(), 0) } != 0 {
        return Err(io::Error::last_os_error());
    }
    guard.clone_created = false;
    drop(guard.stage_fd.take());
    // SAFETY: `dir_fd` is open and `guard.stage_name` is an empty directory.
    let rmdir_rc = unsafe { libc::unlinkat(dir_fd, guard.stage_name.as_ptr(), libc::AT_REMOVEDIR) };
    std::mem::forget(guard);
    if rmdir_rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(Some(file))
}

/// A private, writable copy of the open file `src` that shares its blocks and is gone on the last close. It has a
/// name in an owner-only staging directory under `dir` only until it is open. `Ok(None)` if no clone can be made there.
pub(crate) fn clone_unlinked(src: &File, dir: &Path) -> io::Result<Option<File>> {
    let dir_fd = open_dir_fd(dir)?;
    clone_unlinked_in_dirfd(src, dir_fd.as_raw_fd(), || {})
}

// ---------------------------------------------------------------------------
// macOS Mach timebase & vCPU thread QoS tier 0 (matching QEMU patch 0011)
// ---------------------------------------------------------------------------

#[repr(C)]
struct MachTimebaseInfo {
    numer: u32,
    denom: u32,
}

#[repr(C)]
struct ThreadLatencyQosPolicyData {
    thread_latency_qos_tier: i32,
}

#[repr(C)]
struct ThreadPrecedencePolicyData {
    importance: i32,
}

const QOS_CLASS_USER_INTERACTIVE: u32 = 0x21;
const THREAD_PRECEDENCE_POLICY: u32 = 3;
const THREAD_LATENCY_QOS_POLICY: u32 = 7;
const LATENCY_QOS_TIER_0: i32 = (0xFF << 16) | 1;
const LATENCY_QOS_TIER_UNSPECIFIED: i32 = 0;

unsafe extern "C" {
    fn mach_absolute_time() -> u64;
    fn mach_timebase_info(info: *mut MachTimebaseInfo) -> libc::kern_return_t;
    fn pthread_mach_thread_np(thread: libc::pthread_t) -> libc::mach_port_t;
    fn pthread_set_qos_class_self_np(qos_class: u32, relative_priority: i32) -> i32;
    fn thread_policy_set(
        thread: libc::mach_port_t,
        flavor: u32,
        policy_info: *mut i32,
        policy_info_cnt: u32,
    ) -> libc::kern_return_t;
    fn thread_policy_get(
        thread: libc::mach_port_t,
        flavor: u32,
        policy_info: *mut i32,
        policy_info_cnt: *mut u32,
        get_default: *mut i32,
    ) -> libc::kern_return_t;
}

pub(super) fn host_counter_ticks() -> u64 {
    // SAFETY: `mach_absolute_time` takes no pointers and is thread-safe.
    unsafe { mach_absolute_time() }
}

pub(super) fn counter_ticks_to_ns(ticks: u64) -> u64 {
    static TIMEBASE: OnceLock<(u32, u32)> = OnceLock::new();
    let &(numer, denom) = TIMEBASE.get_or_init(|| {
        let mut info = MachTimebaseInfo { numer: 1, denom: 1 };
        // SAFETY: `info` is a valid writable local.
        let kr = unsafe { mach_timebase_info(&mut info) };
        if kr == libc::KERN_SUCCESS && info.denom != 0 { (info.numer, info.denom) } else { (1, 1) }
    });
    ((u128::from(ticks) * u128::from(numer)) / u128::from(denom)) as u64
}

pub(super) fn apply_vcpu_thread_qos() -> bool {
    static QOS_CLASS_WARNED: AtomicBool = AtomicBool::new(false);
    static WARNED: AtomicBool = AtomicBool::new(false);

    // Promote the calling vCPU thread to `QOS_CLASS_USER_INTERACTIVE` before the Mach policy
    // calls so Apple Silicon's 3-tier CLPC scheduler targets Super/Performance cores.
    // SAFETY: `pthread_set_qos_class_self_np` operates on the calling thread with no pointers.
    let qos_rc = unsafe { pthread_set_qos_class_self_np(QOS_CLASS_USER_INTERACTIVE, 0) };
    if qos_rc != 0 && !QOS_CLASS_WARNED.swap(true, Ordering::Relaxed) {
        eprintln!(
            "guesthouse-vmm: pthread_set_qos_class_self_np(QOS_CLASS_USER_INTERACTIVE) failed (rc={qos_rc})"
        );
    }

    // SAFETY: `pthread_self` and `pthread_mach_thread_np` query the current thread's port.
    let mach_thread = unsafe { pthread_mach_thread_np(libc::pthread_self()) };

    let mut want = ThreadLatencyQosPolicyData { thread_latency_qos_tier: LATENCY_QOS_TIER_0 };
    let mut got = ThreadLatencyQosPolicyData { thread_latency_qos_tier: LATENCY_QOS_TIER_UNSPECIFIED };
    let mut precedence = ThreadPrecedencePolicyData { importance: 6 };
    let mut count: u32 = 1;
    let mut get_default: i32 = 0;

    // SAFETY: policy structs are single `i32` fields (`count = 1`) matching Mach ABI.
    let mut kr = unsafe {
        thread_policy_set(mach_thread, THREAD_LATENCY_QOS_POLICY, (&raw mut want).cast::<i32>(), 1)
    };
    if kr == libc::KERN_SUCCESS {
        // SAFETY: valid writable locals.
        kr = unsafe {
            thread_policy_get(
                mach_thread,
                THREAD_LATENCY_QOS_POLICY,
                (&raw mut got).cast::<i32>(),
                &mut count,
                &mut get_default,
            )
        };
    }
    // SAFETY: valid policy struct (`count = 1`).
    let kp = unsafe {
        thread_policy_set(mach_thread, THREAD_PRECEDENCE_POLICY, (&raw mut precedence).cast::<i32>(), 1)
    };

    let ok = kr == libc::KERN_SUCCESS
        && got.thread_latency_qos_tier == LATENCY_QOS_TIER_0
        && kp == libc::KERN_SUCCESS;
    if !ok && !WARNED.swap(true, Ordering::Relaxed) {
        eprintln!(
            "guesthouse-vmm: vCPU latency QoS tier 0 not taken (kr={kr}, tier=0x{:x}, prec_kr={kp})",
            got.thread_latency_qos_tier
        );
    }
    ok
}

fn sysctl_u64(name: &CStr) -> Option<u64> {
    let mut buf = [0u8; 8];
    let mut len = buf.len();
    // SAFETY: `name` is a valid NUL-terminated C string; `buf` has `len` writable bytes.
    let rc = unsafe {
        libc::sysctlbyname(name.as_ptr(), buf.as_mut_ptr().cast(), &mut len, core::ptr::null_mut(), 0)
    };
    if rc != 0 {
        return None;
    }
    match len {
        4 => {
            let val = i32::from_ne_bytes(buf[..4].try_into().ok()?);
            u64::try_from(val).ok()
        }
        8 => {
            let val = i64::from_ne_bytes(buf);
            u64::try_from(val).ok()
        }
        _ => None,
    }
}

pub(super) fn host_cache_geometry() -> crate::acpi::AcpiCacheGeometry {
    let defaults = crate::acpi::AcpiCacheGeometry::default();
    let line_size = sysctl_u64(c"hw.cachelinesize")
        .and_then(|v| u16::try_from(v).ok())
        .filter(|&v| (32..=256).contains(&v) && v.is_power_of_two())
        .unwrap_or(defaults.line_size);
    let line_u32 = u32::from(line_size);
    let valid_size = |raw: Option<u64>| -> Option<u32> {
        let bytes = u32::try_from(raw?).ok()?;
        (bytes > 0 && bytes.is_multiple_of(line_u32)).then_some(bytes)
    };

    let l1d_bytes = valid_size(sysctl_u64(c"hw.perflevel0.l1dcachesize"))
        .or_else(|| valid_size(sysctl_u64(c"hw.l1dcachesize")))
        .unwrap_or(defaults.l1d_bytes);
    let l1i_bytes = valid_size(sysctl_u64(c"hw.perflevel0.l1icachesize"))
        .or_else(|| valid_size(sysctl_u64(c"hw.l1icachesize")))
        .unwrap_or(defaults.l1i_bytes);
    let l2_bytes = valid_size(sysctl_u64(c"hw.perflevel0.l2cachesize"))
        .or_else(|| valid_size(sysctl_u64(c"hw.l2cachesize")))
        .unwrap_or(defaults.l2_bytes);

    crate::acpi::AcpiCacheGeometry { line_size, l1d_bytes, l1i_bytes, l2_bytes }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::{FileExt, MetadataExt, PermissionsExt};

    use super::*;

    /// Where on the volume the file has what is at `offset`.
    fn place_on_disk(file: &File, offset: i64) -> i64 {
        // SAFETY: plain numbers, for which zeros are fine.
        let mut place: libc::log2phys = unsafe { std::mem::zeroed() };
        place.l2p_contigbytes = 4096;
        place.l2p_devoffset = offset;
        // SAFETY: a live descriptor, and the structure this command reads and writes.
        let rc = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_LOG2PHYS_EXT, &raw mut place) };
        assert_eq!(rc, 0, "{}", io::Error::last_os_error());
        place.l2p_devoffset
    }

    #[test]
    fn a_clone_shares_the_blocks_until_it_is_written_and_has_no_name() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("base.raw");
        let data: Vec<u8> = (0..256 * 1024).map(|i| (i % 251) as u8).collect();
        fs::write(&path, &data).unwrap();
        // One that nobody may write to can be cloned as well, and the clone is still ours alone.
        fs::set_permissions(&path, fs::Permissions::from_mode(0o444)).unwrap();
        let base = File::open(&path).unwrap();
        base.sync_all().unwrap();
        let clone = clone_unlinked(&base, dir.path()).unwrap().expect("the temporary folder is on APFS");
        let meta = clone.metadata().unwrap();
        assert_eq!((meta.nlink(), meta.mode() & 0o777, meta.len()), (0, 0o600, data.len() as u64));
        let names: Vec<_> = fs::read_dir(dir.path()).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(names, ["base.raw"]);

        let all = |file: &File| {
            let mut found = vec![0; data.len()];
            file.read_exact_at(&mut found, 0).unwrap();
            found
        };
        assert!(all(&clone) == data);
        assert_eq!(place_on_disk(&clone, 0), place_on_disk(&base, 0), "a copy, not a clone");
        clone.write_all_at(&[0xee; 4096], 8192).unwrap();
        clone.sync_all().unwrap();
        assert_ne!(place_on_disk(&clone, 8192), place_on_disk(&base, 8192));
        assert!(all(&base) == data);
        let mut expected = data.clone();
        expected[8192..8192 + 4096].fill(0xee);
        assert!(all(&clone) == expected);
    }

    #[test]
    fn where_no_clone_can_be_made_nothing_is_changed_or_left() {
        let dir = tempfile::tempdir().unwrap();
        let (path, taken) = (dir.path().join("base.raw"), dir.path().join("taken.raw"));
        fs::write(&path, [0x11; 4096]).unwrap();
        fs::write(&taken, b"someone's").unwrap();
        let base = File::open(&path).unwrap();
        let dir_fd = open_dir_fd(dir.path()).unwrap();
        assert!(!clone_to_at(base.as_raw_fd(), dir_fd.as_raw_fd(), c"taken.raw").unwrap());
        assert_eq!(fs::read(&taken).unwrap(), b"someone's");
        // An open file can't become a clone either.
        let open = File::options().write(true).open(&taken).unwrap();
        assert!(!reflink_file(base.as_raw_fd(), open.as_raw_fd()).unwrap());
        assert_eq!(fs::read(&taken).unwrap(), b"someone's");

        // Renaming the containing directory mid-clone must not strand any file or staging dir.
        let orig_work = dir.path().join("work-orig");
        let moved_work = dir.path().join("work-moved");
        fs::create_dir(&orig_work).unwrap();
        let work_fd = open_dir_fd(&orig_work).unwrap();
        let cloned = clone_unlinked_in_dirfd(&base, work_fd.as_raw_fd(), || {
            fs::rename(&orig_work, &moved_work).unwrap();
        })
        .unwrap()
        .expect("APFS clone survives directory rename");
        let meta = cloned.metadata().unwrap();
        assert_eq!((meta.nlink(), meta.mode() & 0o777), (0, 0o600));
        assert_eq!(fs::read_dir(&moved_work).unwrap().count(), 0);
        drop(cloned);
        drop(work_fd);
        fs::remove_dir(&moved_work).unwrap();

        // `/dev` is another volume, and no APFS.
        assert!(clone_unlinked(&base, Path::new("/dev")).unwrap().is_none());
        assert!(clone_unlinked(&base, &dir.path().join("missing")).is_err());
        let closed = dir.path().join("closed");
        fs::create_dir(&closed).unwrap();
        fs::set_permissions(&closed, fs::Permissions::from_mode(0o500)).unwrap();
        assert!(clone_unlinked(&base, &closed).unwrap().is_none());

        // A clone of a locked file would be locked, too, and stay for good.
        let locked = CString::new(path.as_os_str().as_bytes()).unwrap();
        // SAFETY: a path that ends with a NUL.
        let lock = |flags| assert_eq!(unsafe { libc::chflags(locked.as_ptr(), flags) }, 0);
        lock(libc::UF_IMMUTABLE);
        let cloned = clone_unlinked(&base, dir.path());
        lock(0);
        assert!(cloned.unwrap().is_none());
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 3);
    }

    #[test]
    fn host_cache_geometry_reports_valid_cache_sizes() {
        let geom = host_cache_geometry();
        assert!(geom.line_size.is_power_of_two(), "line_size {} not power of two", geom.line_size);
        assert!((64..=256).contains(&geom.line_size), "unexpected line_size {}", geom.line_size);
        #[cfg(target_arch = "aarch64")]
        assert_eq!(geom.line_size, 128, "Apple Silicon cache line size must be 128 B");

        let line = u32::from(geom.line_size);
        for (label, bytes) in [("l1d", geom.l1d_bytes), ("l1i", geom.l1i_bytes), ("l2", geom.l2_bytes)] {
            assert!(bytes > 0, "{label} cache size must be non-zero");
            assert!(bytes.is_multiple_of(line), "{label} cache size {bytes} not divisible by {line}");
        }
        assert!(geom.l2_bytes >= geom.l1d_bytes);
        assert!(geom.l2_bytes >= geom.l1i_bytes);
    }

    #[test]
    fn apply_vcpu_thread_qos_succeeds_on_spawned_thread() {
        let ok = std::thread::spawn(apply_vcpu_thread_qos).join().expect("vcpu qos test thread panicked");
        assert!(ok, "apply_vcpu_thread_qos should succeed on macOS");
    }

    #[test]
    fn a_file_without_a_full_flush_gets_a_plain_one_and_a_failed_flush_stays_an_error() {
        // `/dev/null` refuses both of macOS's own flushes and takes `fsync`.
        let null = File::options().read(true).write(true).open("/dev/null").unwrap();
        assert!(null.sync_all().is_err(), "or the fallback could go through the standard library");
        sync_file_full(&null).unwrap();
        sync_file_barrier(&null).unwrap();
        // A pipe takes none.
        let (_read, write) = io::pipe().unwrap();
        let pipe = File::from(OwnedFd::from(write));
        assert!(sync_file_full(&pipe).is_err());
        assert!(sync_file_barrier(&pipe).is_err());
        for (code, falls_back) in [
            (libc::ENOTSUP, true),
            (libc::EINVAL, true),
            (libc::ENOTTY, true),
            (libc::EIO, false),
            (libc::ENOSPC, false),
        ] {
            assert_eq!(has_no_such_sync(&io::Error::from_raw_os_error(code)), falls_back, "{code}");
        }
    }

    #[test]
    fn the_cache_can_be_turned_off_and_on_again() {
        /// How XNU marks an open file whose cache is off (`FNOCACHE`), which `F_GETFL` shows.
        const FNOCACHE: libc::c_int = 0x4_0000;
        let file = tempfile::tempfile().unwrap();
        for nocache in [true, false, true] {
            configure_disk_nocache(file.as_raw_fd(), nocache);
            // SAFETY: a live descriptor, and a command without an argument.
            let flags = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETFL) };
            assert_eq!(flags & FNOCACHE != 0, nocache, "{flags:#x}");
        }
    }
}
