//! The presenter's calls on ghkms, as `windows/host/guest/linux/ghkms/ghkms_uapi.h` has them.

use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::fs::OpenOptionsExt;

pub const PATH: &str = "/dev/dri/ghkms";
pub const VERSION: u32 = 1;
pub const BUFFER_D3D12: u32 = 1;
pub const BUFFER_MEMORY: u32 = 2;
const PRESENTER_HOLD: u32 = 1;
const PRESENTER_DETACH: i32 = -1;

#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
pub struct Plane {
    pub buffer_id: u64,
    pub kind: u32,
    pub handle: u32,
    pub width: u32,
    pub height: u32,
    pub format: u32,
    pub pitch: u32,
    pub modifier: u64,
    pub x: i32,
    pub y: i32,
    pub hot_x: i32,
    pub hot_y: i32,
}

#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
pub struct Scanout {
    pub sequence: u64,
    pub width: u32,
    pub height: u32,
    pub primary: Plane,
    pub cursor: Plane,
}

#[repr(C)]
#[derive(Default)]
struct Info {
    version: u32,
    flags: u32,
    adapter_luid: u64,
}

#[repr(C)]
struct Presenter {
    event_fd: i32,
    flags: u32,
    adapter_luid: u64,
}

#[repr(C)]
struct Export {
    handle: u32,
    fd: i32,
}

#[repr(C)]
struct ReleaseArgs {
    buffer_id: u64,
}

#[repr(C)]
struct ModeArgs {
    width: u32,
    height: u32,
    refresh: u32,
    pad: u32,
}

#[repr(C)]
struct GemClose {
    handle: u32,
    pad: u32,
}

#[repr(C)]
struct PrimeHandle {
    handle: u32,
    flags: u32,
    fd: i32,
}

const fn ioc(direction: u64, number: u64, size: usize) -> u64 {
    (direction << 30) | ((size as u64) << 16) | ((b'd' as u64) << 8) | number
}
const WRITE: u64 = 1;
const READ: u64 = 2;
const COMMAND: u64 = 0x40;
const IMPORT_EXPORT_SIZE: usize = std::mem::size_of::<Export>();
const IOCTL_EXPORT: u64 = ioc(READ | WRITE, COMMAND + 1, IMPORT_EXPORT_SIZE);
const IOCTL_PRESENTER: u64 = ioc(WRITE, COMMAND + 2, std::mem::size_of::<Presenter>());
const IOCTL_SCANOUT: u64 = ioc(READ, COMMAND + 3, std::mem::size_of::<Scanout>());
const IOCTL_MODE: u64 = ioc(WRITE, COMMAND + 4, std::mem::size_of::<ModeArgs>());
const IOCTL_INFO: u64 = ioc(READ, COMMAND + 5, std::mem::size_of::<Info>());
const IOCTL_RELEASE: u64 = ioc(WRITE, COMMAND + 6, std::mem::size_of::<ReleaseArgs>());
/// DRM_IOCTL_DROP_MASTER, _IO('d', 0x1f).
const IOCTL_DROP_MASTER: u64 = 0x641f;
const IOCTL_GEM_CLOSE: u64 = ioc(WRITE, 0x09, std::mem::size_of::<GemClose>());
const IOCTL_PRIME_HANDLE_TO_FD: u64 = ioc(READ | WRITE, 0x2d, std::mem::size_of::<PrimeHandle>());

fn ioctl<T>(fd: RawFd, request: u64, argument: &mut T) -> io::Result<()> {
    loop {
        // SAFETY: `argument` is the repr(C) struct this request's number was made from.
        let result = unsafe { libc::ioctl(fd, request as _, argument as *mut T) };
        if result == 0 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

pub struct Ghkms {
    file: File,
}

impl Ghkms {
    pub fn open() -> io::Result<Self> {
        let file = OpenOptions::new().read(true).write(true).custom_flags(libc::O_CLOEXEC).open(PATH)?;
        // Root's first open of a card with no master makes it the master, and then the compositor
        // can't be: the presenter needs none of a master's rights, so it gives them up at once.
        // SAFETY: an ioctl with no argument on our own file; it fails harmlessly when not master.
        unsafe { libc::ioctl(file.as_raw_fd(), IOCTL_DROP_MASTER as _) };
        let mut info = Info::default();
        ioctl(file.as_raw_fd(), IOCTL_INFO, &mut info)?;
        if info.version != VERSION {
            return Err(io::Error::other(format!("ghkms speaks version {}, this {VERSION}", info.version)));
        }
        Ok(Self { file })
    }

    /// Becomes the presenter: `event` is signalled after each commit, and flips wait for releases.
    pub fn present(&self, event: RawFd, adapter_luid: u64) -> io::Result<()> {
        let mut args = Presenter { event_fd: event, flags: PRESENTER_HOLD, adapter_luid };
        ioctl(self.file.as_raw_fd(), IOCTL_PRESENTER, &mut args)
    }

    pub fn stop_presenting(&self) {
        let mut args = Presenter { event_fd: PRESENTER_DETACH, flags: 0, adapter_luid: 0 };
        let _ = ioctl(self.file.as_raw_fd(), IOCTL_PRESENTER, &mut args);
    }

    /// What is on the screen. The planes' handles are this file's, and [`Ghkms::close`] lets them go.
    pub fn scanout(&self) -> io::Result<Scanout> {
        let mut scanout = Scanout::default();
        ioctl(self.file.as_raw_fd(), IOCTL_SCANOUT, &mut scanout)?;
        Ok(scanout)
    }

    pub fn close(&self, handle: u32) {
        if handle != 0 {
            let _ = ioctl(self.file.as_raw_fd(), IOCTL_GEM_CLOSE, &mut GemClose { handle, pad: 0 });
        }
    }

    /// A D3D12 buffer's dxg resource fd.
    pub fn export(&self, handle: u32) -> io::Result<OwnedFd> {
        let mut args = Export { handle, fd: -1 };
        ioctl(self.file.as_raw_fd(), IOCTL_EXPORT, &mut args)?;
        // SAFETY: the kernel made this fd for us.
        Ok(unsafe { OwnedFd::from_raw_fd(args.fd) })
    }

    /// A memory buffer as a dma-buf, which can be mapped.
    pub fn prime(&self, handle: u32) -> io::Result<OwnedFd> {
        let mut args = PrimeHandle { handle, flags: libc::O_CLOEXEC as u32, fd: -1 };
        ioctl(self.file.as_raw_fd(), IOCTL_PRIME_HANDLE_TO_FD, &mut args)?;
        // SAFETY: the kernel made this fd for us.
        Ok(unsafe { OwnedFd::from_raw_fd(args.fd) })
    }

    pub fn release(&self, buffer_id: u64) -> io::Result<()> {
        ioctl(self.file.as_raw_fd(), IOCTL_RELEASE, &mut ReleaseArgs { buffer_id })
    }

    pub fn mode(&self, width: u32, height: u32, refresh: u32) -> io::Result<()> {
        ioctl(self.file.as_raw_fd(), IOCTL_MODE, &mut ModeArgs { width, height, refresh, pad: 0 })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The numbers the C header's DRM_IOWR/IOW/IOR make, as the kernel module was built with.
    #[test]
    fn ioctl_numbers_match_the_header() {
        assert_eq!(std::mem::size_of::<Plane>(), 56);
        assert_eq!(std::mem::size_of::<Scanout>(), 128);
        assert_eq!(IOCTL_SCANOUT, 0x8080_6443);
        assert_eq!(IOCTL_PRESENTER, 0x4010_6442);
        assert_eq!(IOCTL_RELEASE, 0x4008_6446);
        assert_eq!(IOCTL_EXPORT, 0xc008_6441);
        assert_eq!(IOCTL_MODE, 0x4010_6444);
        assert_eq!(IOCTL_INFO, 0x8010_6445);
    }
}
