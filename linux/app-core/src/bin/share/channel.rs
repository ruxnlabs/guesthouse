// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Keep a bounded supply of connected sockets ready for the NAT's nonblocking event loop.
//! The net helper needs neither a Unix socket path nor permission to create pairs.

use guesthouse_share_core::{Share, is_shortage, raise_handle_limit, serve_connections};
use rustix::net::{SendAncillaryBuffer, SendAncillaryMessage, SendFlags, sendmsg};
use std::collections::VecDeque;
use std::io::{self, ErrorKind, IoSlice, Read, Write};
use std::mem::MaybeUninit;
use std::os::fd::AsFd;
use std::os::unix::net::UnixStream;

const BACKLOG: usize = 64;

fn offer() -> io::Result<UnixStream> {
    let (here, there) = UnixStream::pair()?;
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
    let mut control = SendAncillaryBuffer::new(&mut space);
    let files = [there.as_fd()];
    if !control.push(SendAncillaryMessage::ScmRights(&files)) {
        return Err(ErrorKind::OutOfMemory.into());
    }
    let flags = SendFlags::NOSIGNAL | SendFlags::DONTWAIT;
    if sendmsg(io::stdin(), &[IoSlice::new(b"+")], &mut control, flags)? != 1 {
        return Err(ErrorKind::WriteZero.into());
    }
    Ok(here)
}

pub(super) fn serve(share: Share) -> io::Result<()> {
    // Before the supply is made, which is more than some sessions allow at first.
    raise_handle_limit();
    let mut waiting = VecDeque::new();
    // What is short may be so because of connections being served, so those that wait go on. The next
    // one taken tries again, and with none left `serve_connections` pauses before it asks again.
    let fill = |waiting: &mut VecDeque<UnixStream>| -> io::Result<()> {
        while waiting.len() < BACKLOG {
            match offer() {
                Err(e) if (e.kind() == ErrorKind::WouldBlock || is_shortage(&e)) && !waiting.is_empty() => {
                    break;
                }
                offered => waiting.push_back(offered?),
            }
        }
        Ok(())
    };
    fill(&mut waiting)?;
    io::stdout().write_all(super::READY)?;
    // The helper takes sockets in order. Only start a worker and its idle timeout once taken.
    let mut next = || {
        fill(&mut waiting)?;
        io::stdin().read_exact(&mut [0])?;
        waiting.pop_front().ok_or_else(|| ErrorKind::UnexpectedEof.into())
    };
    serve_connections(share, std::iter::from_fn(|| Some(next())))
}
