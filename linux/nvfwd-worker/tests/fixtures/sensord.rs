// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! A single executable for the sensor protocol test. No shell or subprocesses.
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::FromRawFd;
use std::os::unix::net::UnixStream;

fn main() -> io::Result<()> {
    let mut args = std::env::args().skip(1);
    assert!(args.by_ref().take(2).eq(["1", "0x300"]));
    let instance = args.next().unwrap();
    assert!(args.next().is_none());
    assert_eq!(UnixStream::pair().unwrap_err().kind(), io::ErrorKind::PermissionDenied);
    if cfg!(landlock) {
        assert_eq!(File::open("/proc/self/status").unwrap_err().kind(), io::ErrorKind::PermissionDenied);
    }

    // SAFETY: the worker passes ownership of the socket and shadow page on 3 and 4.
    let (mut socket, mut page) = unsafe { (File::from_raw_fd(3), File::from_raw_fd(4)) };
    if instance == "3" {
        page.write_all(&std::process::id().to_le_bytes())?;
        socket.write_all(&1u32.to_le_bytes())?;
        std::thread::sleep(std::time::Duration::from_secs(10));
        return Ok(());
    }
    assert_eq!(instance, "2");
    socket.write_all(&1u32.to_le_bytes())?;
    let mut mask = [0; 8];
    socket.read_exact(&mut mask)?;
    page.write_all(&mask)?;
    socket.write_all(&0u32.to_le_bytes())
}
