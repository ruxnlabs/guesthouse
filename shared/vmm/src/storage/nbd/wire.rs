// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! NBD fixed-newstyle handshake, export validation, simple-reply wire framing, and
//! deadline-bounded socket I/O.

use std::io::{self, ErrorKind};
use std::mem;
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

use guesthouse_nbd_server::protocol::*;

/// How long the server gets for the entire handshake.
pub(super) const HANDSHAKE_WAIT: Duration = Duration::from_secs(10);
/// Best-effort send budget for `NBD_CMD_DISC` in `Drop`.
pub(super) const DISC_WAIT: Duration = Duration::from_millis(100);

/// The answers to `NBD_OPT_GO` are two infos and an ack.
const MOST_OPTION_REPLIES: usize = 16;
const MOST_REPLY_BYTES: u32 = 4096;

pub(super) const FLAG_READ_ONLY: u16 = 1 << 1;
pub(super) const FLAG_SEND_TRIM: u16 = 1 << 5;
pub(super) const FLAG_SEND_WRITE_ZEROES: u16 = 1 << 6;
pub(super) const CMD_FLAG_NO_HOLE: u16 = 1 << 1;
pub(super) const NBD_ENOTSUP: i32 = libc::EOPNOTSUPP;
const REP_ERR: u32 = 1 << 31;

pub(super) const GUEST_MIN_BLOCK: u32 = 512;
pub(super) const GUEST_MAX_BLOCK: u32 = 4096;
/// Upper bound on any single data-carrying request payload so one guest I/O cannot force an
/// unbounded host buffer even when the server advertises a 32 MiB maximum block size.
pub(super) const MAX_TRANSFER_BYTES: u32 = 1 << 20;

pub(super) const REQUEST_HEADER_LEN: usize = 28;
pub(super) const SIMPLE_REPLY_HEADER_LEN: usize = 16;

/// How the NBD connection is used.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum NbdMode {
    /// Host drive partitions (`guesthouse-partitions`, one request at a time).
    Partitions,
    /// A disk image served over NBD (for example by a confined `qemu-storage-daemon`).
    Image { read_only: bool },
}

/// Validated export geometry and capabilities negotiated during `NBD_OPT_GO`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Export {
    pub(super) bytes: u64,
    pub(super) flags: u16,
    /// Guest-visible logical block size (512..=4096, power of two).
    pub(super) guest_block: u32,
    pub(super) preferred: u32,
    /// Largest single READ/WRITE chunk we send: aligned to `guest_block` and capped by both the
    /// server's advertised maximum and [`MAX_TRANSFER_BYTES`].
    pub(super) max_transfer: u32,
    /// Largest single payload-less command (`TRIM` / `WRITE_ZEROES`), aligned to `guest_block` and
    /// capped by the server's advertised maximum.
    pub(super) max_cmd: u32,
}

pub(super) fn broken(mode: NbdMode, what: &str) -> io::Error {
    let server = match mode {
        NbdMode::Partitions => "the partitions' server",
        NbdMode::Image { .. } => "the image's NBD server",
    };
    io::Error::new(ErrorKind::InvalidData, format!("{server} broke the protocol: {what}"))
}

fn poll_ready(fd: RawFd, events: i16, deadline: Option<Instant>) -> io::Result<()> {
    let mut pfd = libc::pollfd { fd, events, revents: 0 };
    loop {
        let millis = match deadline {
            None => -1,
            Some(end) => {
                let left = end.checked_duration_since(Instant::now()).ok_or(ErrorKind::TimedOut)?;
                left.as_nanos().div_ceil(1_000_000).min(i32::MAX as u128) as i32
            }
        };
        // SAFETY: `pfd` is a single live `pollfd` referencing an open socket descriptor.
        let rc = unsafe { libc::poll(&raw mut pfd, 1, millis) };
        if rc > 0 {
            return Ok(());
        }
        if rc == 0 {
            if let Some(end) = deadline
                && Instant::now() >= end
            {
                return Err(ErrorKind::TimedOut.into());
            }
            continue;
        }
        let err = io::Error::last_os_error();
        if err.kind() != ErrorKind::Interrupted {
            return Err(err);
        }
    }
}

fn transfer_nonblocking(
    fd: RawFd,
    events: i16,
    deadline: Option<Instant>,
    mut op: impl FnMut() -> isize,
) -> io::Result<usize> {
    loop {
        if let Some(end) = deadline
            && Instant::now() >= end
        {
            return Err(ErrorKind::TimedOut.into());
        }
        let n = op();
        if n >= 0 {
            return Ok(n as usize);
        }
        let err = io::Error::last_os_error();
        match err.kind() {
            ErrorKind::Interrupted => continue,
            ErrorKind::WouldBlock => poll_ready(fd, events, deadline)?,
            _ => return Err(err),
        }
    }
}

/// Sends `header` followed immediately by `payload` over `fd`, coalescing both into a single
/// `sendmsg` on the fast path and honoring a wall-clock `deadline` under backpressure.
pub(super) fn send_frame_deadline(
    fd: RawFd,
    header: &[u8],
    payload: &[u8],
    deadline: Option<Instant>,
) -> io::Result<()> {
    let flags = libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL;
    let mut iov = [
        libc::iovec { iov_base: header.as_ptr().cast_mut().cast(), iov_len: header.len() },
        libc::iovec { iov_base: payload.as_ptr().cast_mut().cast(), iov_len: payload.len() },
    ];
    // SAFETY: zeroed `msghdr` is valid; `iov` pointers remain live through `sendmsg`.
    let mut msg: libc::msghdr = unsafe { mem::zeroed() };
    msg.msg_iov = iov.as_mut_ptr();
    msg.msg_iovlen = if payload.is_empty() { 1 } else { 2 };

    let sent = transfer_nonblocking(fd, libc::POLLOUT, deadline, || {
        // SAFETY: `fd` is a live socket and `msg` points to live `iov` slices.
        unsafe { libc::sendmsg(fd, &raw const msg, flags) }
    })?;
    if sent == 0 {
        return Err(ErrorKind::WriteZero.into());
    }
    let h_skip = sent.min(header.len());
    let p_skip = sent.saturating_sub(header.len());
    for mut tail in [&header[h_skip..], &payload[p_skip..]] {
        while !tail.is_empty() {
            let n = transfer_nonblocking(fd, libc::POLLOUT, deadline, || {
                // SAFETY: `tail` is readable for `tail.len()` bytes and `fd` is a live socket.
                unsafe { libc::send(fd, tail.as_ptr().cast(), tail.len(), flags) }
            })?;
            if n == 0 {
                return Err(ErrorKind::WriteZero.into());
            }
            tail = &tail[n..];
        }
    }
    Ok(())
}

/// Reads exactly `buf.len()` bytes from `fd`, enforcing a single wall-clock `deadline` across
/// short reads and `EINTR` so a trickling server cannot extend the wait indefinitely.
pub(super) fn read_exact_deadline(
    fd: RawFd,
    mut buf: &mut [u8],
    deadline: Option<Instant>,
) -> io::Result<()> {
    while !buf.is_empty() {
        let n = transfer_nonblocking(fd, libc::POLLIN, deadline, || {
            // SAFETY: `buf` is writable for `buf.len()` bytes and `fd` is a live socket.
            unsafe { libc::recv(fd, buf.as_mut_ptr().cast(), buf.len(), libc::MSG_DONTWAIT) }
        })?;
        if n == 0 {
            return Err(ErrorKind::UnexpectedEof.into());
        }
        buf = &mut buf[n..];
    }
    Ok(())
}

fn read_words<const N: usize>(fd: RawFd, deadline: Option<Instant>) -> io::Result<[u8; N]> {
    let mut bytes = [0; N];
    read_exact_deadline(fd, &mut bytes, deadline)?;
    Ok(bytes)
}

fn read_u16(fd: RawFd, deadline: Option<Instant>) -> io::Result<u16> {
    Ok(u16::from_be_bytes(read_words(fd, deadline)?))
}

fn read_u32(fd: RawFd, deadline: Option<Instant>) -> io::Result<u32> {
    Ok(u32::from_be_bytes(read_words(fd, deadline)?))
}

fn read_u64(fd: RawFd, deadline: Option<Instant>) -> io::Result<u64> {
    Ok(u64::from_be_bytes(read_words(fd, deadline)?))
}

pub(super) fn encode_request(
    flags: u16,
    kind: u16,
    cookie: u64,
    offset: u64,
    length: u32,
) -> [u8; REQUEST_HEADER_LEN] {
    let mut request = [0u8; REQUEST_HEADER_LEN];
    request[..4].copy_from_slice(&REQUEST_MAGIC.to_be_bytes());
    request[4..6].copy_from_slice(&flags.to_be_bytes());
    request[6..8].copy_from_slice(&kind.to_be_bytes());
    request[8..16].copy_from_slice(&cookie.to_be_bytes());
    request[16..24].copy_from_slice(&offset.to_be_bytes());
    request[24..28].copy_from_slice(&length.to_be_bytes());
    request
}

pub(super) fn decode_simple_reply(
    mode: NbdMode,
    bytes: [u8; SIMPLE_REPLY_HEADER_LEN],
) -> io::Result<(u32, u64)> {
    let magic = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    if magic != SIMPLE_REPLY_MAGIC {
        return Err(broken(mode, "an answer without its magic"));
    }
    let code = u32::from_be_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
    let cookie = u64::from_be_bytes([
        bytes[8], bytes[9], bytes[10], bytes[11], bytes[12], bytes[13], bytes[14], bytes[15],
    ]);
    Ok((code, cookie))
}

pub(super) fn handshake(stream: &UnixStream, mode: NbdMode, wait: Duration) -> io::Result<Export> {
    // Reject descriptors that are not sockets before attempting socket operations.
    let _ = stream.take_error()?;
    let fd = stream.as_raw_fd();
    let deadline = Some(Instant::now() + wait);

    if read_u64(fd, deadline)? != NBDMAGIC || read_u64(fd, deadline)? != IHAVEOPT {
        return Err(broken(mode, "no greeting"));
    }
    let server_flags = read_u16(fd, deadline)?;
    if server_flags & FLAG_FIXED_NEWSTYLE == 0 {
        return Err(broken(mode, "an old handshake"));
    }
    let mut client_flags = CLIENT_FIXED_NEWSTYLE;
    if server_flags & FLAG_NO_ZEROES != 0 {
        client_flags |= CLIENT_NO_ZEROES;
    }
    let mut hello = client_flags.to_be_bytes().to_vec();
    hello.extend(IHAVEOPT.to_be_bytes());
    hello.extend(OPT_GO.to_be_bytes());
    // The export with no name, and one thing asked of it: its block sizes.
    let mut data = 0u32.to_be_bytes().to_vec();
    data.extend(1u16.to_be_bytes());
    data.extend(INFO_BLOCK_SIZE.to_be_bytes());
    hello.extend((data.len() as u32).to_be_bytes());
    hello.extend(data);
    send_frame_deadline(fd, &hello, &[], deadline)?;

    let mut export = None;
    let mut sizes = None;
    for _ in 0..MOST_OPTION_REPLIES {
        if read_u64(fd, deadline)? != OPTION_REPLY_MAGIC || read_u32(fd, deadline)? != OPT_GO {
            return Err(broken(mode, "an answer to nothing asked"));
        }
        let reply = read_u32(fd, deadline)?;
        let length = read_u32(fd, deadline)?;
        if length > MOST_REPLY_BYTES {
            return Err(broken(mode, "an answer too long"));
        }
        let mut payload = vec![0; length as usize];
        read_exact_deadline(fd, &mut payload, deadline)?;
        match reply {
            REP_ACK => {
                let (bytes, flags) = export.ok_or_else(|| broken(mode, "a disk with no size"))?;
                let (min_block, preferred, max_block) =
                    sizes.ok_or_else(|| broken(mode, "a disk with no block size"))?;
                return validate_export(mode, bytes, flags, min_block, preferred, max_block);
            }
            REP_INFO => match payload.as_slice() {
                [0, 0, rest @ ..] if rest.len() == 10 => {
                    let bytes = u64::from_be_bytes(rest[..8].try_into().expect("eight bytes"));
                    export = Some((bytes, u16::from_be_bytes([rest[8], rest[9]])));
                }
                [0, 3, rest @ ..] if rest.len() == 12 => {
                    let word = |at: usize| {
                        u32::from_be_bytes(rest[at..at + 4].try_into().expect("four bytes of twelve"))
                    };
                    sizes = Some((word(0), word(4), word(8)));
                }
                _ => {}
            },
            _ if reply & REP_ERR != 0 => return Err(broken(mode, "the disk was refused")),
            _ => return Err(broken(mode, "an unknown answer")),
        }
    }
    Err(broken(mode, "answers without end"))
}

fn validate_export(
    mode: NbdMode,
    bytes: u64,
    flags: u16,
    min_block: u32,
    preferred: u32,
    max_block: u32,
) -> io::Result<Export> {
    if flags & FLAG_HAS_FLAGS == 0 {
        return Err(broken(mode, "export flags missing FLAG_HAS_FLAGS"));
    }
    let guest_block = match mode {
        NbdMode::Partitions => {
            if !min_block.is_power_of_two() || !(GUEST_MIN_BLOCK..=GUEST_MAX_BLOCK).contains(&min_block) {
                return Err(broken(mode, "a block size no guest takes"));
            }
            min_block
        }
        // Disk image servers such as `qemu-storage-daemon` advertise a 1-byte minimum block size for
        // qcow2; expose 512-byte sectors to the guest while still accepting 512..=4096 power-of-two sizes.
        NbdMode::Image { .. } => {
            if min_block == 1 {
                GUEST_MIN_BLOCK
            } else if min_block.is_power_of_two() && (GUEST_MIN_BLOCK..=GUEST_MAX_BLOCK).contains(&min_block)
            {
                min_block
            } else {
                return Err(broken(mode, "a block size no guest takes"));
            }
        }
    };
    if bytes == 0 || !bytes.is_multiple_of(u64::from(guest_block)) {
        return Err(broken(mode, "a size that is not whole blocks"));
    }
    match mode {
        NbdMode::Partitions => {
            // Without it a guest would be told its data is safe when it isn't.
            if flags & FLAG_SEND_FLUSH == 0 {
                return Err(broken(mode, "no flush"));
            }
        }
        NbdMode::Image { read_only } => {
            let server_ro = flags & FLAG_READ_ONLY != 0;
            if server_ro != read_only {
                let why = if server_ro {
                    "a read-only export for a writable image"
                } else {
                    "a writable export for a read-only image"
                };
                return Err(broken(mode, why));
            }
            if !read_only && flags & FLAG_SEND_FLUSH == 0 {
                return Err(broken(mode, "no flush"));
            }
        }
    }
    if max_block < guest_block {
        return Err(broken(mode, "a maximum request size smaller than one block"));
    }
    let max_cmd = max_block - (max_block % guest_block);
    let max_transfer = max_cmd.min(MAX_TRANSFER_BYTES);
    Ok(Export { bytes, flags, guest_block, preferred, max_transfer, max_cmd })
}
