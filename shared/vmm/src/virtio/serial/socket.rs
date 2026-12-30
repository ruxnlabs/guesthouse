// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! A port's end on the host: a Unix socket with one client at a time. Who comes while another is there
//! is taken once that one has gone, as with QEMU.

use std::fs;
use std::io::{self, ErrorKind, Read, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use super::guest::HostEnd;
use crate::arch::x86_64::serial::bind_socket_0600;
use crate::os::{EventPoller, PollEvent, disable_sigpipe, verify_peer_euid};

/// How long to leave a listener alone that has a client and can't give it to us, as when this process
/// has too many files open.
const ACCEPT_AGAIN: Duration = Duration::from_secs(1);

struct Client {
    stream: UnixStream,
    /// It hung up. What it wrote before is still the guest's to read, until another client comes.
    gone: bool,
    readable: bool,
    writable: bool,
    /// What the poller watches it for, reading and writing. It reports a hang-up whatever that is.
    watched: (bool, bool),
}

pub(super) struct PortSocket {
    path: PathBuf,
    inode: u64,
    listener: UnixListener,
    listening: bool,
    retry: Option<Instant>,
    client: Option<Client>,
    /// One whose end was read. It's taken off the poller before it's closed: a child that is just being
    /// started may have a copy of it, and with that Linux would tell its end as the next client's.
    ended: Option<UnixStream>,
}

/// The poller's name for the listener or the client of the port at `at`.
fn token(at: usize, client: bool) -> u64 {
    2 * at as u64 + u64::from(client)
}

impl PortSocket {
    pub fn bind(path: &Path) -> io::Result<Self> {
        let (listener, inode) = bind_socket_0600(path, true, |stage| UnixListener::bind(stage))?;
        let socket = Self {
            path: path.to_owned(),
            inode,
            listener,
            listening: false,
            retry: None,
            client: None,
            ended: None,
        };
        socket.listener.set_nonblocking(true)?;
        Ok(socket)
    }

    pub fn has_client(&self) -> bool {
        self.client.is_some()
    }

    /// Whether the client only waits for the guest to read its last words.
    pub fn client_is_gone(&self) -> bool {
        self.client.as_ref().is_some_and(|client| client.gone)
    }

    /// Whether one that is gone keeps the next one out. Here that one waits at the listener, and is seen.
    pub fn is_overdue(&self) -> bool {
        false
    }

    /// Whether nothing of the client's is left to drop. On a Unix socket nothing is dropped.
    pub fn drop_input(&mut self, _chunk: &mut [u8]) -> bool {
        true
    }

    /// When a listener that failed is tried again.
    pub fn retry(&self) -> Option<Instant> {
        self.retry
    }

    pub fn hang_up(&mut self, poller: &EventPoller) {
        // One that is gone may not be off it yet.
        if let Some(client) = self.client.take() {
            let _ = poller.deregister(client.stream.as_raw_fd());
        }
    }

    /// Takes note of what the poller saw at the port's client.
    pub fn client_event(&mut self, event: &PollEvent, at: usize) {
        if event.token == token(at, true)
            && let Some(client) = &mut self.client
        {
            // The rest of its words is read until the end, as nothing else can come.
            client.readable |= event.readable || event.error_or_hup;
            client.writable |= event.writable;
            client.gone |= event.error_or_hup;
        }
    }

    /// Whether a new client may be waiting.
    pub fn is_called(&self, event: &PollEvent, at: usize) -> bool {
        event.token == token(at, false) && self.listening
    }

    /// Takes the next client, if one of this user's is still there. Any other hears nothing.
    pub fn accept(&mut self, poller: &EventPoller, at: usize) {
        let stream = match self.listener.accept() {
            Ok((stream, _)) => stream,
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => return,
            Err(_) => {
                self.retry = Some(Instant::now() + ACCEPT_AGAIN);
                return;
            }
        };
        let fd = stream.as_raw_fd();
        let usable = verify_peer_euid(fd)
            .and_then(|()| stream.set_nonblocking(true))
            .and_then(|()| poller.register(fd, token(at, true), false, false));
        if usable.is_ok() {
            disable_sigpipe(fd);
            self.client = Some(Client {
                stream,
                gone: false,
                readable: false,
                writable: true,
                watched: (false, false),
            });
        }
    }

    /// Has the poller watch what can move the port on: its client for what the guest would read or has
    /// written, or the listener for another one.
    pub fn watch(&mut self, poller: &EventPoller, at: usize, read: bool, write: bool) -> io::Result<()> {
        if self.retry.is_some_and(|retry| retry <= Instant::now()) {
            self.retry = None;
        }
        if let Some(ended) = self.ended.take() {
            poller.deregister(ended.as_raw_fd())?;
        }
        if let Some(client) = &mut self.client {
            let fd = client.stream.as_raw_fd();
            if client.gone {
                poller.deregister(fd)?;
            } else if client.watched != (read, write) {
                poller.modify(fd, token(at, true), read, write)?;
                client.watched = (read, write);
            }
        }
        let listens = self.retry.is_none() && self.client.as_ref().is_none_or(|client| client.gone);
        if listens != self.listening {
            let fd: RawFd = self.listener.as_raw_fd();
            if listens {
                poller.register(fd, token(at, false), true, false)?;
            } else {
                poller.deregister(fd)?;
            }
            self.listening = listens;
        }
        Ok(())
    }
}

impl HostEnd for PortSocket {
    fn listens(&self) -> bool {
        self.client.as_ref().is_some_and(|client| !client.gone)
    }

    fn write(&mut self, bytes: &[u8]) -> Option<usize> {
        let client = self.client.as_mut().filter(|client| client.writable && !client.gone)?;
        loop {
            match client.stream.write(bytes) {
                Ok(taken) => return Some(taken),
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(e) if e.kind() == ErrorKind::WouldBlock => {
                    client.writable = false;
                    return None;
                }
                Err(_) => {
                    client.gone = true;
                    client.readable = true;
                    return None;
                }
            }
        }
    }

    fn has_input(&self) -> bool {
        self.client.as_ref().is_some_and(|client| client.readable)
    }

    fn read(&mut self, bytes: &mut [u8]) -> Option<usize> {
        let client = self.client.as_mut()?;
        loop {
            match client.stream.read(bytes) {
                Ok(0) => break,
                Ok(read) => return Some(read),
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(e) if e.kind() == ErrorKind::WouldBlock => {
                    client.readable = false;
                    // Nothing more can come from one that is gone.
                    if client.gone {
                        break;
                    }
                    return None;
                }
                Err(_) => break,
            }
        }
        self.ended = self.client.take().map(|client| client.stream);
        None
    }
}

impl Drop for PortSocket {
    fn drop(&mut self) {
        if fs::symlink_metadata(&self.path).is_ok_and(|found| found.ino() == self.inode) {
            let _ = fs::remove_file(&self.path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const AT: usize = 0;

    struct Port {
        _folder: tempfile::TempDir,
        socket: PortSocket,
        poller: EventPoller,
    }

    impl Port {
        fn new() -> Self {
            let folder = tempfile::tempdir().unwrap();
            let socket = PortSocket::bind(&folder.path().join("port.sock")).unwrap();
            Self { _folder: folder, socket, poller: EventPoller::new().unwrap() }
        }

        /// One look of the worker at what happened, up to where the guest would read.
        fn look(&mut self, patience: Duration) {
            self.socket.watch(&self.poller, AT, true, false).unwrap();
            let mut events = [PollEvent::default(); 4];
            let seen = self.poller.wait(&mut events, Some(patience)).unwrap();
            for event in &events[..seen] {
                self.socket.client_event(event, AT);
            }
            if events[..seen].iter().any(|event| self.socket.is_called(event, AT)) {
                self.socket.hang_up(&self.poller);
                self.socket.accept(&self.poller, AT);
            }
        }

        fn connect(&mut self) -> UnixStream {
            let client = UnixStream::connect(&self.socket.path).unwrap();
            self.look(Duration::from_secs(10));
            assert!(self.socket.has_client() && !self.socket.client_is_gone());
            client
        }

        /// What a child has of the client's connection from when it is forked until its program runs.
        fn copy_in_a_child(&self) -> UnixStream {
            self.socket.client.as_ref().unwrap().stream.try_clone().unwrap()
        }

        /// The next client stays, whatever still comes of the one before it.
        fn takes_another(&mut self) {
            let _next = self.connect();
            for _ in 0..3 {
                self.look(Duration::from_millis(20));
                assert!(
                    self.socket.has_client() && !self.socket.client_is_gone(),
                    "it got the end of the one before"
                );
            }
        }
    }

    /// Ends a client whatever copies of its own end the children of other tests have.
    fn leave(client: UnixStream) {
        client.shutdown(std::net::Shutdown::Both).unwrap();
    }

    #[test]
    fn a_client_whose_end_was_read_does_not_take_the_next_one_with_it() {
        for is_seen_first in [true, false] {
            let mut port = Port::new();
            let client = port.connect();
            let _copy = port.copy_in_a_child();
            leave(client);
            if is_seen_first {
                port.look(Duration::from_secs(10));
                assert!(port.socket.client_is_gone());
            }
            assert_eq!(port.socket.read(&mut [0; 8]), None);
            assert!(!port.socket.has_client());
            port.takes_another();
        }
    }

    #[test]
    fn a_client_that_was_gone_when_it_was_hung_up_on_does_not_take_the_next_one_with_it() {
        let mut port = Port::new();
        let client = port.connect();
        let _copy = port.copy_in_a_child();
        leave(client);
        port.look(Duration::from_secs(10));
        assert!(port.socket.client_is_gone());
        port.socket.hang_up(&port.poller);
        port.takes_another();
    }
}
