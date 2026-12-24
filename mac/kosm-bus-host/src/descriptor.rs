// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Pass one descriptor with a frame. A short write has already passed the descriptor.

use rustix::net::{RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, ReturnFlags, recvmsg};
use std::io::{self, ErrorKind, IoSliceMut};
use std::mem::MaybeUninit;
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;

#[cfg(test)]
pub(crate) fn send(socket: &UnixStream, frame: &[u8], device: OwnedFd) -> io::Result<usize> {
    use rustix::net::{SendAncillaryBuffer, SendAncillaryMessage, SendFlags, sendmsg};
    use std::io::IoSlice;
    use std::os::fd::AsFd;

    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
    let mut control = SendAncillaryBuffer::new(&mut space);
    let files = [device.as_fd()];
    if !control.push(SendAncillaryMessage::ScmRights(&files)) {
        return Err(ErrorKind::OutOfMemory.into());
    }
    match sendmsg(socket, &[IoSlice::new(frame)], &mut control, SendFlags::NOSIGNAL)? {
        0 => Err(ErrorKind::WriteZero.into()),
        sent => Ok(sent),
    }
}

/// The reader asks for no bytes past the frame. Count rights across all its short reads, too.
pub(crate) fn receive(
    socket: &UnixStream,
    bytes: &mut [u8],
    device: &mut Option<OwnedFd>,
) -> io::Result<usize> {
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
    let mut control = RecvAncillaryBuffer::new(&mut space);
    let msg = recvmsg(socket, &mut [IoSliceMut::new(bytes)], &mut control, RecvFlags::CMSG_CLOEXEC)?;
    let mut received = device.take();
    if msg.flags.contains(ReturnFlags::CTRUNC) {
        return Err(ErrorKind::InvalidData.into());
    }
    for message in control.drain() {
        if let RecvAncillaryMessage::ScmRights(files) = message {
            for file in files {
                if received.replace(file).is_some() {
                    return Err(ErrorKind::InvalidData.into());
                }
            }
        }
    }
    *device = received;
    Ok(msg.bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustix::net::{SendAncillaryBuffer, SendAncillaryMessage, SendFlags, sendmsg};
    use std::fs::File;
    use std::io::IoSlice;
    use std::os::fd::AsFd;

    #[test]
    fn short_reads_do_not_let_an_open_collect_two_devices() {
        let (sender, receiver) = UnixStream::pair().unwrap();
        let other = || File::open("/dev/null").unwrap().into();
        let mut device = None;
        send(&sender, b"a", other()).unwrap();
        assert_eq!(receive(&receiver, &mut [0], &mut device).unwrap(), 1);
        assert!(device.is_some());
        send(&sender, b"b", other()).unwrap();
        let err = receive(&receiver, &mut [0], &mut device).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidData);
        assert!(device.is_none());
    }

    #[test]
    fn truncated_rights_never_supply_a_device() {
        let (sender, receiver) = UnixStream::pair().unwrap();
        let file = File::open("/dev/null").unwrap();
        let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(8))];
        let mut control = SendAncillaryBuffer::new(&mut space);
        let files = [file.as_fd(); 8];
        assert!(control.push(SendAncillaryMessage::ScmRights(&files)));
        sendmsg(&sender, &[IoSlice::new(b"x")], &mut control, SendFlags::empty()).unwrap();
        let mut device = None;
        let err = receive(&receiver, &mut [0], &mut device).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidData);
        assert!(device.is_none());
    }
}
