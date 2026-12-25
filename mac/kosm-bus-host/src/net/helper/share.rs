// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! The native WebDAV forward takes connected pairs from the server. No path is
//! resolved and the NAT must never wait for the server to supply a connection.

use super::BoundNetHelper;
use crate::descriptor;
use rustix::net::{AddressFamily, SendFlags, SocketType, send, sockopt};
use std::io::{self, ErrorKind};
use std::net::SocketAddrV4;
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::sync::{Arc, Mutex, PoisonError};

#[derive(Clone)]
pub(in crate::net) struct ShareChannel {
    pub address: SocketAddrV4,
    socket: Arc<UnixStream>,
    /// Received, but the server doesn't know yet.
    unacknowledged: Arc<Mutex<Option<UnixStream>>>,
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
        self.environment.share = Some(ShareChannel::new(address, checked(fd)?));
        Ok(self)
    }
}

impl ShareChannel {
    fn new(address: SocketAddrV4, socket: UnixStream) -> Self {
        Self { address, socket: Arc::new(socket), unacknowledged: Arc::default() }
    }

    pub fn take(&self) -> io::Result<OwnedFd> {
        let mut unacknowledged = self.unacknowledged.lock().unwrap_or_else(PoisonError::into_inner);
        let stream = match unacknowledged.take() {
            Some(stream) => stream,
            None => self.receive()?,
        };
        // Each acknowledgement starts the corresponding worker, in receive order. A connection whose
        // acknowledgement didn't go out stays the next one, or all later ones would get the wrong worker.
        if let Err(error) = send(&self.socket, b"+", SendFlags::NOSIGNAL) {
            *unacknowledged = Some(stream);
            return Err(error.into());
        }
        Ok(stream.into())
    }

    fn receive(&self) -> io::Result<UnixStream> {
        let mut fd = None;
        let mut tag = [0];
        if descriptor::receive(&self.socket, &mut tag, &mut fd)? != 1 || tag != *b"+" {
            return Err(ErrorKind::InvalidData.into());
        }
        checked(fd.ok_or(ErrorKind::InvalidData)?)
    }
}

#[test]
fn the_forward_never_waits_or_takes_a_file_in_place_of_a_connection() {
    use std::io::{Read, Write};
    let (here, mut there) = UnixStream::pair().unwrap();
    let share = ShareChannel::new("10.0.2.4:80".parse().unwrap(), checked(here.into()).unwrap());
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

#[test]
fn a_connection_that_could_not_be_acknowledged_is_the_next_one_taken() {
    use std::io::{Read, Write};
    let (here, mut there) = UnixStream::pair().unwrap();
    let mut filling = here.try_clone().unwrap();
    let share = ShareChannel::new("10.0.2.4:80".parse().unwrap(), checked(here.into()).unwrap());
    let mut servers = Vec::new();
    for _ in 0..2 {
        let (socket, server) = UnixStream::pair().unwrap();
        descriptor::send(&there, b"+", socket.into()).unwrap();
        servers.push(server);
    }
    let mut unread = 0;
    while let Ok(sent) = filling.write(&[0; 4096]) {
        unread += sent;
    }
    for _ in 0..2 {
        assert_eq!(share.take().unwrap_err().kind(), ErrorKind::WouldBlock);
    }
    there.read_exact(&mut vec![0; unread]).unwrap();
    for (server, word) in servers.iter_mut().zip([b"1", b"2"]) {
        let mut client = UnixStream::from(share.take().unwrap());
        server.write_all(word).unwrap();
        let mut said = [0];
        client.read_exact(&mut said).unwrap();
        assert_eq!(&said, word, "the server's connections are taken in the order it offered them");
    }
    there.read_exact(&mut [0; 2]).unwrap();
    there.set_nonblocking(true).unwrap();
    assert_eq!(there.read(&mut [0]).unwrap_err().kind(), ErrorKind::WouldBlock, "one word for each taken");
}
