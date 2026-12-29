//! The connections to QEMU, one for each channel, and sending on them.
//!
//! QEMU sends to the daemon from its main loop and waits there until the frame is out. The daemon
//! has one thread. So a send here that waited for room while QEMU was itself waiting for room on
//! the way in would never end: each side's socket full, neither reading. A burst of frames that
//! QEMU answers one for one, as the window's restores are, gets there. A send that finds no room
//! therefore takes in what QEMU has sent, on every channel, until there is room. What it took in
//! is handled once the frame in hand is done, in the order it came.
//!
//! It takes in only so much ([`MOST_TAKEN_IN`]), as a guest that doesn't take its answers can go on
//! sending. Past that the connection closes, as neither side would ever read again.
//!
//! None of this is for Guesthouse's own VMM, which never waits to write. It stops taking the guest's
//! packets once its queue for the daemon is full, and always goes on reading, so what it has sent
//! stays in the socket until the send is through.

use crate::router::{Channel, FrameSink};
use guesthouse_transport::{FrameHeader, FrameStream};
use std::io::{self, ErrorKind};
use std::os::fd::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::ptr;
use std::time::Duration;

/// The most bytes a send without room takes in from one of QEMU's channels. QEMU takes no packets of
/// the guest while 16 MiB of answers wait for it, so a guest that takes its answers stays far below
/// this. The frames being handled when a send gets
/// stuck are held as well, and those were taken in under the same limit, so a channel never holds
/// more than twice this.
const MOST_TAKEN_IN: usize = 64 << 20;

pub(crate) struct Connection {
    pub stream: UnixStream,
    pub frames: FrameStream,
    /// The peer never waits to write, so what it has sent can stay in the socket. Unless it has said
    /// so, on this channel or the other, it is taken for QEMU, which does wait.
    pub never_waits: bool,
}

// The VMM keeps room for the answer to each restore of a window as big as this, in parts of this size.
const _: () = assert!(
    guesthouse_backend::WINDOW_SIZE <= guesthouse_transport::WINDOW_SIZE
        && guesthouse_core::GUEST_RANGE_GRAIN >= guesthouse_transport::WINDOW_RANGE_GRAIN
);

impl Connection {
    pub fn new(stream: UnixStream) -> Self {
        Self { stream, frames: FrameStream::new(), never_waits: false }
    }

    /// Whether a send without room has taken in as much from here as it may.
    fn is_full(&self) -> bool {
        self.frames.pending().len() >= MOST_TAKEN_IN
    }
}

pub(crate) struct Port {
    pub channel: Channel,
    pub listener: UnixListener,
    pub connection: Option<Connection>,
    /// A send took frames in for this port, and nothing has handled them yet.
    pub backlog: bool,
    /// The most bytes that have waited here that way, to hold [`MOST_TAKEN_IN`] against.
    pub most_taken_in: usize,
    /// The log has said of the last connection that it closed. A send closes one without a word.
    pub said_closed: bool,
}

impl Port {
    pub fn new(channel: Channel, listener: UnixListener) -> Self {
        Self { channel, listener, connection: None, backlog: false, most_taken_in: 0, said_closed: true }
    }

    /// Says in the log how much a send has had to take in here, if any has.
    pub fn say_most_taken_in(&self) {
        if self.most_taken_in > 0 {
            log::info!(
                "{:?}: at most {} KiB of {} waited while a send had no room",
                self.channel,
                self.most_taken_in >> 10,
                MOST_TAKEN_IN >> 10
            );
        }
    }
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

/// Waits until the port at `at` can take bytes, reading meanwhile whatever any port has for us, up to
/// [`MOST_TAKEN_IN`].
fn take_in_until_room(ports: &mut [Port], at: usize) -> io::Result<()> {
    let mut descriptors: Vec<libc::pollfd> = ports
        .iter()
        .map(|port| {
            let Some(open) = &port.connection else { return readable(-1) };
            let mut descriptor = readable(open.stream.as_raw_fd());
            if open.never_waits {
                // A peer that has gone still shows, as no one asks for that.
                descriptor.events = 0;
            }
            descriptor
        })
        .collect();
    descriptors[at].events |= libc::POLLOUT;
    wait(&mut descriptors, None)?;
    for (port, descriptor) in ports.iter_mut().zip(&descriptors) {
        if descriptor.revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) == 0 {
            continue;
        }
        let Some(connection) = &mut port.connection else { continue };
        if connection.is_full() {
            log::warn!(
                "{:?}: the guest doesn't take its answers and has {} MiB more to handle, so the connection closes",
                port.channel,
                connection.frames.pending().len() >> 20
            );
            port.connection = None;
            continue;
        }
        match connection.frames.fill_from(&mut connection.stream) {
            Ok(count) if count > 0 => {
                port.backlog = true;
                port.most_taken_in = port.most_taken_in.max(connection.frames.pending().len());
            }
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
        let connection = Some(Connection::new(stream));
        (Port { connection, ..Port::new(Channel::Vgpu, listener) }, folder)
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
    /// Reads until the answer at hand is whole, and says whether it was.
    fn takes_its_answer(peer: &mut UnixStream, bytes: usize) -> bool {
        let mut got = vec![0u8; bytes];
        peer.read_exact(&mut got).is_ok() && got.iter().all(|byte| *byte == 9)
    }

    /// The VMM's way: it never waits to write, and reads on once the guest takes the answer.
    #[test]
    fn a_send_takes_nothing_in_from_a_peer_that_never_waits_to_write() {
        const ANSWER: usize = 4 << 20;
        let (stream, mut peer) = UnixStream::pair().unwrap();
        let (mut port, folder) = port("limited", stream);
        port.connection.as_mut().unwrap().never_waits = true;
        let vmm = std::thread::spawn(move || {
            peer.set_nonblocking(true).unwrap();
            let chunk = vec![7u8; 1 << 20];
            let (mut sent, mut refused) = (0, 0);
            // Full for this long means the daemon doesn't read, and not that it is slow.
            while sent < MOST_TAKEN_IN && refused < 500 {
                match peer.write(&chunk) {
                    Ok(count) => (sent, refused) = (sent + count, 0),
                    Err(error) if error.kind() == ErrorKind::WouldBlock => {
                        refused += 1;
                        std::thread::sleep(Duration::from_millis(1));
                    }
                    Err(error) => panic!("{error}"),
                }
            }
            peer.set_nonblocking(false).unwrap();
            (sent, takes_its_answer(&mut peer, ANSWER), peer)
        });
        let mut ports = [port];
        send_all(&mut ports, 0, &vec![9u8; ANSWER], None).unwrap();
        let (sent, answered, mut peer) = vmm.join().unwrap();
        assert!(answered, "the answer goes out whole once the guest takes it");
        let connection = ports[0].connection.as_mut().unwrap();
        assert!(connection.frames.pending().is_empty() && !ports[0].backlog);
        assert!(sent < 8 << 20, "{sent} bytes fit in the socket");
        connection.stream.set_nonblocking(true).unwrap();
        while connection.frames.fill_from(&mut connection.stream).is_ok() {}
        assert_eq!(connection.frames.pending().len(), sent, "nothing the peer sent is lost");
        send_all(&mut ports, 0, &[9; 100], None).unwrap();
        assert!(takes_its_answer(&mut peer, 100));
        fs::remove_dir_all(folder).unwrap();
    }

    /// QEMU's way: it waits to write, so with neither side reading both would wait for ever.
    #[test]
    fn a_peer_that_waits_to_write_past_the_limit_is_closed() {
        let (stream, mut peer) = UnixStream::pair().unwrap();
        let (port, folder) = port("past-the-limit", stream);
        let mut ports = [port];
        let qemu = std::thread::spawn(move || {
            let chunk = vec![7u8; 1 << 20];
            (0..4 * MOST_TAKEN_IN / chunk.len()).try_for_each(|_| peer.write_all(&chunk))
        });
        write_or_close(&mut ports, 0, &vec![9u8; 4 << 20], None);
        assert!(ports[0].connection.is_none());
        let most = ports[0].most_taken_in;
        assert!((MOST_TAKEN_IN..=MOST_TAKEN_IN + (1 << 20)).contains(&most), "{most} bytes were held");
        assert!(qemu.join().unwrap().is_err(), "QEMU hears of it and doesn't wait on");
        fs::remove_dir_all(folder).unwrap();
    }
}
