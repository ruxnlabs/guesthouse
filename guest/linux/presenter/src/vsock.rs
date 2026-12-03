//! A vsock listener, which the host reaches as a Hyper-V socket service, and its stream.

use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};

pub struct Listener(OwnedFd);
pub struct Stream(OwnedFd);

fn check(result: libc::c_int) -> io::Result<libc::c_int> {
    if result < 0 { Err(io::Error::last_os_error()) } else { Ok(result) }
}

impl Listener {
    pub fn bind(port: u32) -> io::Result<Self> {
        // SAFETY: plain socket calls on a descriptor this owns.
        unsafe {
            let fd = check(libc::socket(libc::AF_VSOCK, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0))?;
            let socket = OwnedFd::from_raw_fd(fd);
            let mut address: libc::sockaddr_vm = std::mem::zeroed();
            address.svm_family = libc::AF_VSOCK as libc::sa_family_t;
            address.svm_cid = libc::VMADDR_CID_ANY;
            address.svm_port = port;
            let size = std::mem::size_of::<libc::sockaddr_vm>() as libc::socklen_t;
            check(libc::bind(fd, (&raw const address).cast(), size))?;
            check(libc::listen(fd, 1))?;
            Ok(Self(socket))
        }
    }

    /// Its descriptor, which polls readable while a newer viewer waits.
    pub fn raw(&self) -> RawFd {
        self.0.as_raw_fd()
    }

    pub fn accept(&self) -> io::Result<Stream> {
        // SAFETY: accept on the listener; the new descriptor is owned at once.
        let fd = check(unsafe {
            libc::accept4(self.0.as_raw_fd(), std::ptr::null_mut(), std::ptr::null_mut(), libc::SOCK_CLOEXEC)
        })?;
        // SAFETY: the kernel made this descriptor for us.
        Ok(Stream(unsafe { OwnedFd::from_raw_fd(fd) }))
    }
}

impl Stream {
    pub fn raw(&self) -> RawFd {
        self.0.as_raw_fd()
    }
}

impl Read for Stream {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        // SAFETY: reads into a buffer of its own length.
        let read = unsafe { libc::read(self.0.as_raw_fd(), bytes.as_mut_ptr().cast(), bytes.len()) };
        if read < 0 { Err(io::Error::last_os_error()) } else { Ok(read as usize) }
    }
}

impl Write for Stream {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        // SAFETY: writes from a buffer of its own length; MSG_NOSIGNAL keeps a gone host from killing us.
        let written =
            unsafe { libc::send(self.0.as_raw_fd(), bytes.as_ptr().cast(), bytes.len(), libc::MSG_NOSIGNAL) };
        if written < 0 { Err(io::Error::last_os_error()) } else { Ok(written as usize) }
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
