// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Dynamic `hostfwd` control channel (`<run_dir>/net-ctl.sock`) for `BoundNetHelper`.
//!
//! Lets the trusted Mac host dynamically add or remove loopback `hostfwd` rules on a running
//! VM without relaxing `(deny network-bind)` inside `net-helper`'s Seatbelt sandbox:
//! - On `ADD`, the trusted host binds `127.0.0.1:<host_port>` and passes the listening FD over
//!   `<run_dir>/net-ctl.sock` via `SCM_RIGHTS`.
//! - `net-helper` validates the FD (`AF_INET` + `127.0.0.1` + matching `SOCK_STREAM`/`SOCK_DGRAM`),
//!   sets `O_NONBLOCK`/`FD_CLOEXEC`, and installs it live in `NetEngine` (or `PreboundHostFwds`).
//! - On `REMOVE`, `NetEngine` unregisters the FD from its `Poller` and closes it immediately.

use super::helper_proto::{
    NET_SUP_MSG_BYTES, RecvMsgOutcome, recv_frame_timeout, recv_msg_with_fds, reject_symlink_socket_path,
    send_frame_timeout, set_sock_nosigpipe,
};
use super::nat::PreboundHostFwds;
use crate::shm::{PipePair, UnixStreamListener, set_cloexec, set_nonblock};
use std::io;
use std::net::{Ipv4Addr, SocketAddrV4};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::Path;
use std::sync::mpsc;
use std::time::Duration;

pub const FWD_CTL_MAGIC: u32 = u32::from_le_bytes(*b"FCTL");
pub const FWD_CTL_VERSION: u16 = 1;
pub const FWD_CTL_OP_ADD: u16 = 1;
pub const FWD_CTL_OP_REMOVE: u16 = 2;
pub const FWD_CTL_STATUS_OK: u16 = 1;
pub const FWD_CTL_STATUS_ERR: u16 = 2;

const CTL_IO_TIMEOUT: Duration = Duration::from_secs(2);

/// Fixed 32-byte dynamic port-forward control request (`FCTL` v1).
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FwdCtlReq {
    pub magic: u32,
    pub version: u16,
    pub op: u16,
    pub udp: u8,
    pub pad0: u8,
    pub host_port: u16,
    pub guest_port: u16,
    pub pad1: u16,
    pub seq: u64,
    pub reserved: u64,
}

/// Fixed 32-byte dynamic port-forward control reply (`FCTL` v1).
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FwdCtlRep {
    pub magic: u32,
    pub version: u16,
    pub status: u16,
    pub errno: i32,
    pub op: u16,
    pub host_port: u16,
    pub guest_port: u16,
    pub pad: u16,
    pub pad2: u32,
    pub seq: u64,
}

const _: () = {
    assert!(std::mem::size_of::<FwdCtlReq>() == NET_SUP_MSG_BYTES);
    assert!(std::mem::size_of::<FwdCtlRep>() == NET_SUP_MSG_BYTES);
};

impl FwdCtlReq {
    pub fn add(udp: bool, host_port: u16, guest_port: u16, seq: u64) -> Self {
        Self {
            magic: FWD_CTL_MAGIC,
            version: FWD_CTL_VERSION,
            op: FWD_CTL_OP_ADD,
            udp: u8::from(udp),
            pad0: 0,
            host_port,
            guest_port,
            pad1: 0,
            seq,
            reserved: 0,
        }
    }

    pub fn remove(udp: bool, host_port: u16, guest_port: u16, seq: u64) -> Self {
        Self {
            magic: FWD_CTL_MAGIC,
            version: FWD_CTL_VERSION,
            op: FWD_CTL_OP_REMOVE,
            udp: u8::from(udp),
            pad0: 0,
            host_port,
            guest_port,
            pad1: 0,
            seq,
            reserved: 0,
        }
    }

    pub fn to_bytes(self) -> [u8; NET_SUP_MSG_BYTES] {
        let mut out = [0u8; NET_SUP_MSG_BYTES];
        out[0..4].copy_from_slice(&self.magic.to_le_bytes());
        out[4..6].copy_from_slice(&self.version.to_le_bytes());
        out[6..8].copy_from_slice(&self.op.to_le_bytes());
        out[8] = self.udp;
        out[9] = self.pad0;
        out[10..12].copy_from_slice(&self.host_port.to_le_bytes());
        out[12..14].copy_from_slice(&self.guest_port.to_le_bytes());
        out[14..16].copy_from_slice(&self.pad1.to_le_bytes());
        out[16..24].copy_from_slice(&self.seq.to_le_bytes());
        out[24..32].copy_from_slice(&self.reserved.to_le_bytes());
        out
    }

    pub fn from_bytes(raw: &[u8; NET_SUP_MSG_BYTES]) -> Self {
        Self {
            magic: u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]),
            version: u16::from_le_bytes([raw[4], raw[5]]),
            op: u16::from_le_bytes([raw[6], raw[7]]),
            udp: raw[8],
            pad0: raw[9],
            host_port: u16::from_le_bytes([raw[10], raw[11]]),
            guest_port: u16::from_le_bytes([raw[12], raw[13]]),
            pad1: u16::from_le_bytes([raw[14], raw[15]]),
            seq: u64::from_le_bytes(raw[16..24].try_into().unwrap()),
            reserved: u64::from_le_bytes(raw[24..32].try_into().unwrap()),
        }
    }

    pub fn valid(&self) -> bool {
        self.magic == FWD_CTL_MAGIC && self.version == FWD_CTL_VERSION && self.udp <= 1
    }
}

impl FwdCtlRep {
    pub fn ok(op: u16, host_port: u16, guest_port: u16, seq: u64) -> Self {
        Self {
            magic: FWD_CTL_MAGIC,
            version: FWD_CTL_VERSION,
            status: FWD_CTL_STATUS_OK,
            errno: 0,
            op,
            host_port,
            guest_port,
            pad: 0,
            pad2: 0,
            seq,
        }
    }

    pub fn err(op: u16, errno: i32, seq: u64) -> Self {
        Self {
            magic: FWD_CTL_MAGIC,
            version: FWD_CTL_VERSION,
            status: FWD_CTL_STATUS_ERR,
            errno,
            op,
            host_port: 0,
            guest_port: 0,
            pad: 0,
            pad2: 0,
            seq,
        }
    }

    pub fn to_bytes(self) -> [u8; NET_SUP_MSG_BYTES] {
        let mut out = [0u8; NET_SUP_MSG_BYTES];
        out[0..4].copy_from_slice(&self.magic.to_le_bytes());
        out[4..6].copy_from_slice(&self.version.to_le_bytes());
        out[6..8].copy_from_slice(&self.status.to_le_bytes());
        out[8..12].copy_from_slice(&self.errno.to_le_bytes());
        out[12..14].copy_from_slice(&self.op.to_le_bytes());
        out[14..16].copy_from_slice(&self.host_port.to_le_bytes());
        out[16..18].copy_from_slice(&self.guest_port.to_le_bytes());
        out[18..20].copy_from_slice(&self.pad.to_le_bytes());
        out[20..24].copy_from_slice(&self.pad2.to_le_bytes());
        out[24..32].copy_from_slice(&self.seq.to_le_bytes());
        out
    }

    pub fn from_bytes(raw: &[u8; NET_SUP_MSG_BYTES]) -> Self {
        Self {
            magic: u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]),
            version: u16::from_le_bytes([raw[4], raw[5]]),
            status: u16::from_le_bytes([raw[6], raw[7]]),
            errno: i32::from_le_bytes([raw[8], raw[9], raw[10], raw[11]]),
            op: u16::from_le_bytes([raw[12], raw[13]]),
            host_port: u16::from_le_bytes([raw[14], raw[15]]),
            guest_port: u16::from_le_bytes([raw[16], raw[17]]),
            pad: u16::from_le_bytes([raw[18], raw[19]]),
            pad2: u32::from_le_bytes([raw[20], raw[21], raw[22], raw[23]]),
            seq: u64::from_le_bytes(raw[24..32].try_into().unwrap()),
        }
    }
}

/// Live forwarding command sent from `HelperLoop` into the running `NetEngine` thread.
pub(crate) enum NetEngineCmd {
    Add { fd: OwnedFd, udp: bool, host_port: u16, guest_port: u16, reply: mpsc::Sender<io::Result<u16>> },
    Remove { udp: bool, host_port: u16, guest_port: u16, reply: mpsc::Sender<io::Result<()>> },
}

/// Validates an incoming `SCM_RIGHTS` forward FD: must be `AF_INET` bound to `127.0.0.1`
/// with socket type matching `udp` (`SOCK_DGRAM` vs `SOCK_STREAM`). Returns its bound port.
pub(crate) fn validate_fwd_fd(fd: RawFd, udp: bool, expected_port: u16) -> io::Result<u16> {
    let mut sock_type: libc::c_int = 0;
    let mut optlen = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
    // SAFETY: valid `sock_type` out-pointer.
    if unsafe {
        libc::getsockopt(fd, libc::SOL_SOCKET, libc::SO_TYPE, (&raw mut sock_type).cast(), &raw mut optlen)
    } != 0
    {
        return Err(io::Error::last_os_error());
    }
    let want_type = if udp { libc::SOCK_DGRAM } else { libc::SOCK_STREAM };
    if sock_type != want_type {
        return Err(io::Error::from_raw_os_error(libc::EINVAL));
    }

    // SAFETY: zeroed `sockaddr_in` populated by `getsockname`.
    let mut sa: libc::sockaddr_in = unsafe { std::mem::zeroed() };
    let mut salen = std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t;
    if unsafe { libc::getsockname(fd, (&raw mut sa).cast::<libc::sockaddr>(), &raw mut salen) } != 0 {
        return Err(io::Error::last_os_error());
    }
    if i32::from(sa.sin_family) != libc::AF_INET {
        return Err(io::Error::from_raw_os_error(libc::EINVAL));
    }
    let ip = Ipv4Addr::from(u32::from_be(sa.sin_addr.s_addr));
    let port = u16::from_be(sa.sin_port);
    if ip != Ipv4Addr::LOCALHOST || port == 0 {
        return Err(io::Error::from_raw_os_error(libc::EACCES));
    }
    if expected_port != 0 && port != expected_port {
        return Err(io::Error::from_raw_os_error(libc::EINVAL));
    }
    set_cloexec(fd)?;
    set_nonblock(fd)?;
    Ok(port)
}

/// Handles one connection accepted on `<run_dir>/net-ctl.sock`.
pub(crate) fn serve_ctl_peer(
    peer: OwnedFd,
    engine_tx: Option<(&mpsc::Sender<NetEngineCmd>, &PipePair)>,
    prebound: Option<&mut PreboundHostFwds>,
    bound_ports: &std::sync::Mutex<Vec<(u16, bool)>>,
) {
    let fd = peer.as_raw_fd();
    if set_sock_nosigpipe(fd).is_err() {
        return;
    }
    let mut buf = [0u8; NET_SUP_MSG_BYTES];
    let mut used = 0usize;
    let mut fds = Vec::new();
    let deadline = std::time::Instant::now() + CTL_IO_TIMEOUT;
    while used < NET_SUP_MSG_BYTES {
        let rem = deadline.saturating_duration_since(std::time::Instant::now());
        if rem.is_zero() || !super::helper_proto::poll_fd(fd, libc::POLLIN, rem).unwrap_or(false) {
            return;
        }
        match recv_msg_with_fds(fd, &mut buf[used..], 1usize.saturating_sub(fds.len())) {
            Ok(RecvMsgOutcome::WouldBlock) => continue,
            Ok(RecvMsgOutcome::Data { bytes, fds: got }) => {
                used += bytes;
                fds.extend(got);
            }
            _ => return,
        }
    }
    let req = FwdCtlReq::from_bytes(&buf);
    if !req.valid() || req.guest_port == 0 {
        let _ = send_frame_timeout(
            fd,
            &FwdCtlRep::err(req.op, libc::EINVAL, req.seq).to_bytes(),
            &[],
            CTL_IO_TIMEOUT,
        );
        return;
    }
    let udp = req.udp != 0;
    let rep = match req.op {
        FWD_CTL_OP_ADD => {
            if fds.len() != 1 {
                FwdCtlRep::err(req.op, libc::EINVAL, req.seq)
            } else {
                let fwd_fd = fds.pop().expect("len == 1");
                match validate_fwd_fd(fwd_fd.as_raw_fd(), udp, req.host_port) {
                    Ok(bound_port) => {
                        let res = apply_add(fwd_fd, udp, bound_port, req.guest_port, engine_tx, prebound);
                        match res {
                            Ok(port) => {
                                if let Ok(mut g) = bound_ports.lock()
                                    && !g.contains(&(port, udp))
                                {
                                    g.push((port, udp));
                                }
                                FwdCtlRep::ok(req.op, port, req.guest_port, req.seq)
                            }
                            Err(e) => FwdCtlRep::err(req.op, e.raw_os_error().unwrap_or(libc::EIO), req.seq),
                        }
                    }
                    Err(e) => FwdCtlRep::err(req.op, e.raw_os_error().unwrap_or(libc::EINVAL), req.seq),
                }
            }
        }
        FWD_CTL_OP_REMOVE => {
            if !fds.is_empty() || req.host_port == 0 {
                FwdCtlRep::err(req.op, libc::EINVAL, req.seq)
            } else {
                match apply_remove(udp, req.host_port, req.guest_port, engine_tx, prebound) {
                    Ok(()) => {
                        if let Ok(mut g) = bound_ports.lock() {
                            g.retain(|&(p, u)| !(p == req.host_port && u == udp));
                        }
                        FwdCtlRep::ok(req.op, req.host_port, req.guest_port, req.seq)
                    }
                    Err(e) => FwdCtlRep::err(req.op, e.raw_os_error().unwrap_or(libc::ENOENT), req.seq),
                }
            }
        }
        _ => FwdCtlRep::err(req.op, libc::ENOSYS, req.seq),
    };
    let _ = send_frame_timeout(fd, &rep.to_bytes(), &[], CTL_IO_TIMEOUT);
}

fn apply_add(
    fd: OwnedFd,
    udp: bool,
    host_port: u16,
    guest_port: u16,
    engine_tx: Option<(&mpsc::Sender<NetEngineCmd>, &PipePair)>,
    prebound: Option<&mut PreboundHostFwds>,
) -> io::Result<u16> {
    if let Some((tx, pipe)) = engine_tx {
        let (rtx, rrx) = mpsc::channel();
        tx.send(NetEngineCmd::Add { fd, udp, host_port, guest_port, reply: rtx })
            .map_err(|_| io::Error::from_raw_os_error(libc::EPIPE))?;
        pipe.kick();
        rrx.recv_timeout(CTL_IO_TIMEOUT).map_err(|_| io::Error::from_raw_os_error(libc::ETIMEDOUT))?
    } else if let Some(prebound) = prebound {
        prebound.add_dynamic(fd, udp, host_port, guest_port)
    } else {
        Err(io::Error::from_raw_os_error(libc::ENOTSUP))
    }
}

fn apply_remove(
    udp: bool,
    host_port: u16,
    guest_port: u16,
    engine_tx: Option<(&mpsc::Sender<NetEngineCmd>, &PipePair)>,
    prebound: Option<&mut PreboundHostFwds>,
) -> io::Result<()> {
    if let Some((tx, pipe)) = engine_tx {
        let (rtx, rrx) = mpsc::channel();
        tx.send(NetEngineCmd::Remove { udp, host_port, guest_port, reply: rtx })
            .map_err(|_| io::Error::from_raw_os_error(libc::EPIPE))?;
        pipe.kick();
        rrx.recv_timeout(CTL_IO_TIMEOUT).map_err(|_| io::Error::from_raw_os_error(libc::ETIMEDOUT))?
    } else if let Some(prebound) = prebound {
        prebound.remove_dynamic(udp, host_port, guest_port)
    } else {
        Err(io::Error::from_raw_os_error(libc::ENOTSUP))
    }
}

/// Binds a `0600` control listener for dynamic port forwards before Seatbelt entry.
pub(crate) fn bind_ctl_listener(path: &Path) -> io::Result<UnixStreamListener> {
    reject_symlink_socket_path(path, true)?;
    let listener = UnixStreamListener::bind(path.to_path_buf())?;
    set_sock_nosigpipe(listener.as_raw_fd())?;
    Ok(listener)
}

/// Client helper: binds `127.0.0.1:<host_port>` and installs it live on `ctl_sock`.
pub fn add_forward(ctl_sock: &Path, udp: bool, host_port: u16, guest_port: u16) -> io::Result<u16> {
    let (fwd_fd, bound_port) = bind_loopback_socket(udp, host_port)?;
    let req = FwdCtlReq::add(udp, bound_port, guest_port, 1);
    let rep = send_ctl_request(ctl_sock, req, &[fwd_fd.as_raw_fd()])?;
    Ok(rep.host_port)
}

/// Client helper: removes `(udp, host_port, guest_port)` live from `ctl_sock`.
pub fn remove_forward(ctl_sock: &Path, udp: bool, host_port: u16, guest_port: u16) -> io::Result<()> {
    let req = FwdCtlReq::remove(udp, host_port, guest_port, 1);
    let _ = send_ctl_request(ctl_sock, req, &[])?;
    Ok(())
}

fn bind_loopback_socket(udp: bool, host_port: u16) -> io::Result<(OwnedFd, u16)> {
    let addr = SocketAddrV4::new(Ipv4Addr::LOCALHOST, host_port);
    if udp {
        let sock = std::net::UdpSocket::bind(addr)?;
        let port = sock.local_addr()?.port();
        sock.set_nonblocking(true)?;
        // SAFETY: transferring ownership of valid socket descriptor.
        let fd = unsafe { OwnedFd::from_raw_fd(std::os::fd::IntoRawFd::into_raw_fd(sock)) };
        set_cloexec(fd.as_raw_fd())?;
        Ok((fd, port))
    } else {
        let sock = std::net::TcpListener::bind(addr)?;
        let port = sock.local_addr()?.port();
        sock.set_nonblocking(true)?;
        // SAFETY: transferring ownership of valid socket descriptor.
        let fd = unsafe { OwnedFd::from_raw_fd(std::os::fd::IntoRawFd::into_raw_fd(sock)) };
        set_cloexec(fd.as_raw_fd())?;
        Ok((fd, port))
    }
}

fn send_ctl_request(ctl_sock: &Path, req: FwdCtlReq, fds: &[RawFd]) -> io::Result<FwdCtlRep> {
    reject_symlink_socket_path(ctl_sock, false)?;
    let stream = std::os::unix::net::UnixStream::connect(ctl_sock)?;
    set_nonblock(stream.as_raw_fd())?;
    set_sock_nosigpipe(stream.as_raw_fd())?;
    send_frame_timeout(stream.as_raw_fd(), &req.to_bytes(), fds, CTL_IO_TIMEOUT)?;
    let (raw, _rep_fds) = recv_frame_timeout(stream.as_raw_fd(), 0, CTL_IO_TIMEOUT)?;
    let rep = FwdCtlRep::from_bytes(&raw);
    if rep.magic != FWD_CTL_MAGIC || rep.version != FWD_CTL_VERSION {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid net-ctl reply"));
    }
    if rep.status != FWD_CTL_STATUS_OK {
        return Err(io::Error::from_raw_os_error(if rep.errno != 0 { rep.errno } else { libc::EIO }));
    }
    Ok(rep)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::NetConfig;
    use crate::net::helper::{NetHelperConfig, NetHelperServer};

    #[test]
    fn dynamic_hostfwd_add_remove_and_fd_validation() {
        let dir = std::env::temp_dir().join(format!("gh-fwd-ctl-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let sup_sock = dir.join("net-sup.sock");
        let ctl_sock = dir.join("net-ctl.sock");

        let server = NetHelperServer::start_with_ctl(
            NetHelperConfig { socket_path: sup_sock, net: NetConfig::default(), bridge_interface: None },
            Some(ctl_sock.clone()),
        )
        .unwrap();

        assert!(server.bound_hostfwd_ports().is_empty());

        // Dynamically add TCP and UDP forwards with ephemeral host ports.
        let tcp_port = add_forward(&ctl_sock, false, 0, 22).unwrap();
        assert!(tcp_port >= 1024);
        assert!(server.bound_hostfwd_ports().contains(&(tcp_port, false)));

        let udp_port = add_forward(&ctl_sock, true, 0, 5353).unwrap();
        assert!(udp_port >= 1024);
        assert!(server.bound_hostfwd_ports().contains(&(udp_port, true)));

        // Duplicate host port on same protocol is rejected.
        assert!(add_forward(&ctl_sock, false, tcp_port, 8080).is_err());

        // Remove TCP forward and verify it leaves bound_hostfwd_ports cleanly.
        remove_forward(&ctl_sock, false, tcp_port, 22).unwrap();
        assert!(!server.bound_hostfwd_ports().contains(&(tcp_port, false)));
        // Removing again returns ENOENT.
        assert!(remove_forward(&ctl_sock, false, tcp_port, 22).is_err());

        remove_forward(&ctl_sock, true, udp_port, 5353).unwrap();
        assert!(server.bound_hostfwd_ports().is_empty());

        // Non-loopback FD validation must fail.
        let non_lo = std::net::TcpListener::bind("0.0.0.0:0").unwrap();
        assert!(validate_fwd_fd(non_lo.as_raw_fd(), false, 0).is_err());
        // Mismatched socket type validation must fail.
        let lo_udp = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        assert!(validate_fwd_fd(lo_udp.as_raw_fd(), false, 0).is_err());

        drop(server);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
