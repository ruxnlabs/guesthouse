//! Linux DRM timeline syncobj helpers (`DRM_IOCTL_SYNCOBJ_*`) shared across NVIDIA, AMD, and Intel
//! render nodes for `wp_linux_drm_syncobj_v1` explicit synchronization.

use std::ffi::{c_int, c_ulong};
use std::io;
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd};

const DRM_IOCTL_SYNCOBJ_CREATE: c_ulong = 0xC008_64BF;
const DRM_IOCTL_SYNCOBJ_DESTROY: c_ulong = 0xC008_64C0;
const DRM_IOCTL_SYNCOBJ_HANDLE_TO_FD: c_ulong = 0xC010_64C1;
const DRM_IOCTL_SYNCOBJ_QUERY: c_ulong = 0xC018_64CB;
const DRM_IOCTL_SYNCOBJ_TIMELINE_SIGNAL: c_ulong = 0xC018_64CD;

#[repr(C)]
struct DrmSyncobjCreate {
    handle: u32,
    flags: u32,
}

#[repr(C)]
struct DrmSyncobjDestroy {
    handle: u32,
    pad: u32,
}

#[repr(C)]
struct DrmSyncobjHandle {
    handle: u32,
    flags: u32,
    fd: i32,
    pad: u32,
}

#[repr(C)]
struct DrmSyncobjTimelineArray {
    handles: u64,
    points: u64,
    count_handles: u32,
    flags: u32,
}

unsafe extern "C" {
    fn ioctl(fd: c_int, request: c_ulong, ...) -> c_int;
}

fn drm_ioctl<T>(fd: c_int, req: c_ulong, arg: &mut T) -> io::Result<()> {
    // SAFETY: `fd` is a live DRM render node fd and `arg` matches the kernel ABI struct for `req`.
    let ret = unsafe { ioctl(fd, req, (arg as *mut T).cast::<std::ffi::c_void>()) };
    if ret == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
}

/// A kernel DRM timeline syncobj bound to a card's render node.
#[derive(Debug)]
pub struct SyncTimeline {
    drm: OwnedFd,
    handle: u32,
}

impl SyncTimeline {
    /// Creates a new unsignaled DRM timeline syncobj on `drm_fd`.
    pub fn new(drm_fd: BorrowedFd<'_>) -> io::Result<Self> {
        let drm = drm_fd.try_clone_to_owned()?;
        let mut req = DrmSyncobjCreate { handle: 0, flags: 0 };
        drm_ioctl(drm.as_raw_fd(), DRM_IOCTL_SYNCOBJ_CREATE, &mut req)?;
        Ok(Self { drm, handle: req.handle })
    }

    /// Exports a file descriptor suitable for `wp_linux_drm_syncobj_manager_v1::import_timeline`.
    pub fn export_fd(&self) -> io::Result<OwnedFd> {
        let mut req = DrmSyncobjHandle { handle: self.handle, flags: 0, fd: -1, pad: 0 };
        drm_ioctl(self.drm.as_raw_fd(), DRM_IOCTL_SYNCOBJ_HANDLE_TO_FD, &mut req)?;
        if req.fd < 0 {
            return Err(io::Error::other("DRM_IOCTL_SYNCOBJ_HANDLE_TO_FD returned invalid fd"));
        }
        // SAFETY: The kernel just created `req.fd` for this process and nobody else owns it.
        Ok(unsafe { OwnedFd::from_raw_fd(req.fd) })
    }

    /// Signals timeline point `point` (must be strictly greater than previously signaled points).
    pub fn signal(&self, point: u64) -> io::Result<()> {
        let handle = self.handle;
        let mut pt = point;
        let mut req = DrmSyncobjTimelineArray {
            handles: (&handle as *const u32) as u64,
            points: (&mut pt as *mut u64) as u64,
            count_handles: 1,
            flags: 0,
        };
        drm_ioctl(self.drm.as_raw_fd(), DRM_IOCTL_SYNCOBJ_TIMELINE_SIGNAL, &mut req)
    }

    /// Queries the highest signaled timeline point so far (`0` if unsignaled).
    pub fn queried_point(&self) -> io::Result<u64> {
        let handle = self.handle;
        let mut pt = 0u64;
        let mut req = DrmSyncobjTimelineArray {
            handles: (&handle as *const u32) as u64,
            points: (&mut pt as *mut u64) as u64,
            count_handles: 1,
            flags: 0,
        };
        drm_ioctl(self.drm.as_raw_fd(), DRM_IOCTL_SYNCOBJ_QUERY, &mut req)?;
        Ok(pt)
    }
}

impl Drop for SyncTimeline {
    fn drop(&mut self) {
        let mut req = DrmSyncobjDestroy { handle: self.handle, pad: 0 };
        let _ = drm_ioctl(self.drm.as_raw_fd(), DRM_IOCTL_SYNCOBJ_DESTROY, &mut req);
    }
}

/// Acquire + release DRM timeline syncobj pair attached to a frame ring generation.
#[derive(Debug)]
pub struct RingSyncPair {
    pub acquire: SyncTimeline,
    pub release: SyncTimeline,
}

impl RingSyncPair {
    pub fn new(drm_fd: BorrowedFd<'_>) -> io::Result<Self> {
        let acquire = SyncTimeline::new(drm_fd)?;
        let release = SyncTimeline::new(drm_fd)?;
        Ok(Self { acquire, release })
    }

    pub fn export_fds(&self) -> io::Result<(OwnedFd, OwnedFd)> {
        Ok((self.acquire.export_fd()?, self.release.export_fd()?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::OpenOptions;
    use std::os::fd::AsFd;

    #[test]
    fn syncobj_create_export_signal_query_on_render_node_if_present() {
        let Ok(entries) = std::fs::read_dir("/dev/dri") else { return };
        let Some(path) = entries
            .flatten()
            .map(|e| e.path())
            .find(|p| p.file_name().is_some_and(|n| n.to_string_lossy().starts_with("renderD")))
        else {
            return;
        };
        let Ok(file) = OpenOptions::new().read(true).write(true).open(path) else { return };
        let tl = SyncTimeline::new(file.as_fd()).expect("create syncobj timeline");
        let _fd = tl.export_fd().expect("export syncobj fd");
        assert_eq!(tl.queried_point().expect("query initial"), 0);
        tl.signal(7).expect("signal point 7");
        assert_eq!(tl.queried_point().expect("query after signal"), 7);
    }
}
