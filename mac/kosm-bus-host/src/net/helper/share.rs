// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! The native WebDAV forward takes connected pairs from the server. No path is
//! resolved and the NAT must never wait for the server to supply a connection.

use super::BoundNetHelper;
use crate::descriptor;
use rustix::net::{AddressFamily, SocketType, sockopt};
use std::io::{self, ErrorKind, Write};
use std::net::SocketAddrV4;
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::sync::Arc;

#[derive(Clone)]
pub(in crate::net) struct ShareChannel {
    pub address: SocketAddrV4,
    socket: Arc<UnixStream>,
}

fn checked(fd: OwnedFd) -> io::Result<UnixStream> {
    if sockopt::socket_domain(&fd)? != AddressFamily::UNIX
        || sockopt::socket_type(&fd)? != SocketType::STREAM
        || sockopt::socket_peercred(&fd)?.uid != rustix::process::geteuid()
    {
        return Err(ErrorKind::PermissionDenied.into());
    }
    let stream = UnixStream::from(fd);
    stream.set_nonblocking(true)?;
    Ok(stream)
}

impl BoundNetHelper {
    /// Keep the channel across VMM sessions, just like pre-bound listeners.
    pub fn with_share_channel(mut self, address: SocketAddrV4, fd: OwnedFd) -> io::Result<Self> {
        rustix::io::fcntl_setfd(&fd, rustix::io::FdFlags::CLOEXEC)?;
        self.environment.share = Some(ShareChannel { address, socket: Arc::new(checked(fd)?) });
        Ok(self)
    }
}

impl ShareChannel {
    pub fn take(&self) -> io::Result<OwnedFd> {
        let mut fd = None;
        let mut tag = [0];
        if descriptor::receive(&self.socket, &mut tag, &mut fd)? != 1 || tag != *b"+" {
            return Err(ErrorKind::InvalidData.into());
        }
        let stream = checked(fd.ok_or(ErrorKind::InvalidData)?)?;
        // Each acknowledgement starts the corresponding worker, in receive order.
        self.socket.as_ref().write_all(b"+")?;
        Ok(stream.into())
    }
}

#[test]
fn the_forward_never_waits_or_takes_a_file_in_place_of_a_connection() {
    use std::io::Read;
    let (here, mut there) = UnixStream::pair().unwrap();
    let share = ShareChannel {
        address: "10.0.2.4:80".parse().unwrap(),
        socket: Arc::new(checked(here.into()).unwrap()),
    };
    assert_eq!(share.take().unwrap_err().kind(), ErrorKind::WouldBlock);
    let (socket, mut server) = UnixStream::pair().unwrap();
    descriptor::send(&there, b"+", socket.into()).unwrap();
    let mut client = UnixStream::from(share.take().unwrap());
    assert_eq!(client.read(&mut [0]).unwrap_err().kind(), ErrorKind::WouldBlock);
    there.read_exact(&mut [0]).unwrap();
    server.write_all(b"ok").unwrap();
    let mut reply = [0; 2];
    client.read_exact(&mut reply).unwrap();
    assert_eq!(&reply, b"ok");
    descriptor::send(&there, b"+", std::fs::File::open("/dev/null").unwrap().into()).unwrap();
    assert!(share.take().is_err());
}
