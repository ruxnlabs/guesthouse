//! The connections to QEMU, one for each channel, and sending on them.
//!
//! QEMU sends to the daemon from its main loop and waits there until the frame is out. The daemon
//! has one thread. So a send here that waited for room while QEMU was itself waiting for room on
//! the way in would never end: each side's socket full, neither reading. A burst of frames that
//! QEMU answers one for one, as the window's restores are, gets there. A send that finds no room
//! therefore takes in what QEMU has sent, on every channel, until there is room. What it took in
//! is handled once the frame in hand is done, in the order it came.

use crate::router::{Channel, FrameSink};
use guesthouse_transport::{FrameHeader, FrameStream};
use std::io::{self, ErrorKind};
use std::os::fd::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::ptr;
use std::time::Duration;

pub(crate) struct Connection {
    pub stream: UnixStream,
    pub frames: FrameStream,
}

pub(crate) struct Port {
    pub channel: Channel,
    pub listener: UnixListener,
    pub connection: Option<Connection>,
    /// A send took frames in for this port, and nothing has handled them yet.
    pub backlog: bool,
}

/// Writes through whatever connections are up. Without one the frame has nowhere to go, as when QEMU
/// has left, and is dropped.
pub(crate) struct Connections<'a> {
    pub ports: &'a mut [Port],
    pub scratch: &'a mut Vec<u8>,
}

impl Connections<'_> {
    fn place(&self, channel: Channel) -> usize {
        self.ports.iter().position(|port| port.channel == channel).expect("every channel has a port")
    }
}

impl FrameSink for Connections<'_> {
    fn send(&mut self, channel: Channel, header: FrameHeader, payload: &[u8]) -> io::Result<()> {
        let at = self.place(channel);
        // One buffer, so a frame is one system call when there is room.
        self.scratch.clear();
        self.scratch.extend_from_slice(&header.encode());
        self.scratch.extend_from_slice(payload);
        write_or_close(self.ports, at, self.scratch, None);
        Ok(())
    }

    fn send_with_file(
        &mut self,
        channel: Channel,
        header: FrameHeader,
        payload: &[u8],
        file: std::os::fd::BorrowedFd<'_>,
    ) -> io::Result<()> {
        let at = self.place(channel);
        let mut bytes = header.encode().to_vec();
        bytes.extend_from_slice(payload);
        send_all(self.ports, at, &bytes, Some(file.as_raw_fd()))
    }
}

/// Writes a frame. A connection that can't take it is closed, as a failed read closes one, and the
/// other channels go on.
pub(crate) fn write_or_close(ports: &mut [Port], at: usize, bytes: &[u8], file: Option<i32>) {
    if ports[at].connection.is_none() {
        return;
    }
    if let Err(error) = send_all(ports, at, bytes, file) {
        log::warn!("{:?}: {error}, so the connection closes", ports[at].channel);
        ports[at].connection = None;
    }
}

/// Sends all of `bytes` on the port at `at`, with `file` passed as SCM_RIGHTS on the first byte if
/// given. Without room it takes in what QEMU has sent until there is some.
fn send_all(ports: &mut [Port], at: usize, bytes: &[u8], mut file: Option<i32>) -> io::Result<()> {
    let mut sent = 0;
    while sent < bytes.len() {
        let Some(connection) = &ports[at].connection else { return Err(ErrorKind::BrokenPipe.into()) };
        match send_some(connection.stream.as_raw_fd(), &bytes[sent..], file) {
            Ok(count) => {
                sent += count;
                file = None;
            }
            Err(error) if error.kind() == ErrorKind::WouldBlock => take_in_until_room(ports, at)?,
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

/// One `sendmsg` that doesn't wait. Returns how many bytes went.
fn send_some(socket: i32, bytes: &[u8], file: Option<i32>) -> io::Result<usize> {
    let mut iov = libc::iovec { iov_base: bytes.as_ptr() as *mut libc::c_void, iov_len: bytes.len() };
    // SAFETY: plain arithmetic on a constant.
    let space = unsafe { libc::CMSG_SPACE(size_of::<i32>() as u32) } as usize;
    let mut control = vec![0u8; space];
    // SAFETY: an all-zero msghdr is valid, and every pointer set below outlives the call.
    let mut message: libc::msghdr = unsafe { std::mem::zeroed() };
    message.msg_iov = &raw mut iov;
    message.msg_iovlen = 1;
    if let Some(fd) = file {
        message.msg_control = control.as_mut_ptr().cast();
        message.msg_controllen = space;
        // SAFETY: the control buffer has room for one header with one descriptor, sized above.
        unsafe {
            let header = libc::CMSG_FIRSTHDR(&raw const message);
            (*header).cmsg_level = libc::SOL_SOCKET;
            (*header).cmsg_type = libc::SCM_RIGHTS;
            (*header).cmsg_len = libc::CMSG_LEN(size_of::<i32>() as u32) as usize;
            ptr::write_unaligned(libc::CMSG_DATA(header).cast::<i32>(), fd);
        }
    }
    // SAFETY: the message and what it points to are valid for the call.
    let sent = unsafe { libc::sendmsg(socket, &raw const message, libc::MSG_NOSIGNAL | libc::MSG_DONTWAIT) };
    if sent < 0 { Err(io::Error::last_os_error()) } else { Ok(sent as usize) }
}

/// Waits until the port at `at` can take bytes, reading meanwhile whatever any port has for us.
fn take_in_until_room(ports: &mut [Port], at: usize) -> io::Result<()> {
    let mut descriptors: Vec<libc::pollfd> = ports
        .iter()
        .map(|port| readable(port.connection.as_ref().map_or(-1, |open| open.stream.as_raw_fd())))
        .collect();
    descriptors[at].events |= libc::POLLOUT;
    wait(&mut descriptors, None)?;
    for (port, descriptor) in ports.iter_mut().zip(&descriptors) {
        if descriptor.revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) == 0 {
            continue;
        }
        let Some(connection) = &mut port.connection else { continue };
        match connection.frames.fill_from(&mut connection.stream) {
            Ok(count) if count > 0 => port.backlog = true,
            // The loop that handles frames finds it closed, and says so.
            _ => port.connection = None,
        }
    }
    Ok(())
}

pub(crate) fn readable(fd: i32) -> libc::pollfd {
    libc::pollfd { fd, events: libc::POLLIN, revents: 0 }
}

pub(crate) fn wait(descriptors: &mut [libc::pollfd], timeout: Option<Duration>) -> io::Result<()> {
    let time = timeout.map(|timeout| libc::timespec {
        tv_sec: timeout.as_secs() as libc::time_t,
        tv_nsec: libc::c_long::from(timeout.subsec_nanos() as i32),
    });
    let time = time.as_ref().map_or(ptr::null(), ptr::from_ref);
    // SAFETY: both pointers are valid for the call, and the length is the slice's own.
    let count = unsafe {
        libc::ppoll(descriptors.as_mut_ptr(), descriptors.len() as libc::nfds_t, time, ptr::null())
    };
    if count < 0 {
        let error = io::Error::last_os_error();
        if error.kind() != ErrorKind::Interrupted {
            return Err(error);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::io::{Read, Write};

    fn port(name: &str, stream: UnixStream) -> (Port, std::path::PathBuf) {
        let folder =
            std::env::temp_dir().join(format!("guesthouse-ports-test-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&folder);
        fs::create_dir_all(&folder).unwrap();
        let listener = UnixListener::bind(folder.join("port.sock")).unwrap();
        let connection = Some(Connection { stream, frames: FrameStream::new() });
        (Port { channel: Channel::Vgpu, listener, connection, backlog: false }, folder)
    }

    #[test]
    fn a_connection_that_cant_take_a_frame_is_closed_and_nothing_else() {
        let (stream, peer) = UnixStream::pair().unwrap();
        drop(peer);
        let (port, folder) = port("closed", stream);
        let mut ports = [port];
        write_or_close(&mut ports, 0, b"frame", None);
        assert!(ports[0].connection.is_none());
        write_or_close(&mut ports, 0, b"frame", None);
        fs::remove_dir_all(folder).unwrap();
    }

    /// QEMU's way: it writes all of what it has before it reads anything.
    #[test]
    fn a_send_without_room_takes_in_what_the_peer_is_stuck_sending() {
        const BYTES: usize = 8 << 20;
        let (stream, mut peer) = UnixStream::pair().unwrap();
        let (port, folder) = port("full", stream);
        let mut ports = [port];
        let qemu = std::thread::spawn(move || {
            peer.write_all(&vec![7u8; BYTES]).unwrap();
            let mut got = vec![0u8; BYTES];
            peer.read_exact(&mut got).unwrap();
            got.iter().all(|byte| *byte == 9)
        });
        send_all(&mut ports, 0, &vec![9u8; BYTES], None).unwrap();
        assert!(qemu.join().unwrap());
        assert!(ports[0].backlog);
        let frames = &mut ports[0].connection.as_mut().unwrap().frames;
        // The peer's last bytes may still be in the socket; what was taken in is all its own.
        assert!(!frames.pending().is_empty() && frames.pending().iter().all(|byte| *byte == 7));
        fs::remove_dir_all(folder).unwrap();
    }
}
