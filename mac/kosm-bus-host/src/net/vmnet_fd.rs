// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Unprivileged `vmnet` bridged networking via `SCM_RIGHTS` `SOCK_DGRAM` FD passing.
//!
//! A minimal privileged helper (`guesthouse-kosm-helper vmnet-bridge`) opens
//! `VMNET_BRIDGED_MODE` on a host interface and hands one end of a `SOCK_DGRAM` Unix socketpair
//! to an unprivileged `net-helper` over `SCM_RIGHTS`. Once `net-helper` receives the pre-opened
//! data socket, it enters the macOS Seatbelt sandbox and relays raw L2 Ethernet frames without
//! holding root privileges, `com.apple.vm.networking`, or `vmnet.framework` XPC access.

use std::ffi::c_int;
use std::fs;
use std::io::{self, ErrorKind};
use std::mem::size_of;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use super::bridged::{BridgedBackend, MIN_RX_BUF_LEN};
use super::vmnet::VmnetBridgedBackend;
use crate::os_fd::set_sock_nosigpipe;
use crate::os_poll::{Event, Poller};
use crate::shm::PipePair;

/// Default control socket path for the optional privileged `vmnet-bridge` LaunchDaemon.
pub const DEFAULT_VMNET_HELPER_SOCK: &str = "/var/run/guesthouse-vmnet.sock";
/// Environment variable overriding the `vmnet-bridge` control socket path.
pub const VMNET_HELPER_SOCK_ENV: &str = "GUESTHOUSE_VMNET_HELPER_SOCK";

const MAGIC: [u8; 4] = *b"VMB1";
const FRAME_LEN: usize = 32;
const MAX_IFNAME_LEN: usize = 16;
const MAX_BRIDGE_SESSIONS: usize = 32;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);

const STATUS_OK: u32 = 0;
const STATUS_BAD_REQUEST: u32 = 1;
const STATUS_DENIED: u32 = 2;
const STATUS_BUSY: u32 = 3;
const STATUS_FAILED: u32 = 4;

const TAG_STOP: usize = 1;
const TAG_BACKEND: usize = 2;
const TAG_PEER: usize = 3;

/// Validates a macOS network interface name (e.g. `en0`, `bridge100`).
pub fn is_valid_ifname(name: &str) -> bool {
    let bytes = name.as_bytes();
    if bytes.is_empty() || bytes.len() > MAX_IFNAME_LEN {
        return false;
    }
    if bytes[0] == b'.' || bytes[0] == b'-' {
        return false;
    }
    bytes.iter().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
}

fn encode_req(ifname: &str) -> io::Result<[u8; FRAME_LEN]> {
    if !is_valid_ifname(ifname) {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            format!("invalid bridge interface name '{ifname}'"),
        ));
    }
    let mut frame = [0u8; FRAME_LEN];
    frame[0..4].copy_from_slice(&MAGIC);
    frame[4..6].copy_from_slice(&(ifname.len() as u16).to_le_bytes());
    frame[8..8 + ifname.len()].copy_from_slice(ifname.as_bytes());
    Ok(frame)
}

fn decode_req(frame: &[u8; FRAME_LEN]) -> Result<String, u32> {
    if frame[0..4] != MAGIC {
        return Err(STATUS_BAD_REQUEST);
    }
    let len = usize::from(u16::from_le_bytes([frame[4], frame[5]]));
    if len == 0 || len > MAX_IFNAME_LEN {
        return Err(STATUS_BAD_REQUEST);
    }
    let Ok(name) = std::str::from_utf8(&frame[8..8 + len]) else {
        return Err(STATUS_BAD_REQUEST);
    };
    if !is_valid_ifname(name) {
        return Err(STATUS_BAD_REQUEST);
    }
    Ok(name.to_owned())
}

fn encode_reply(status: u32, mtu: u32, max_pkt: u32) -> [u8; FRAME_LEN] {
    let mut frame = [0u8; FRAME_LEN];
    frame[0..4].copy_from_slice(&MAGIC);
    frame[4..8].copy_from_slice(&status.to_le_bytes());
    frame[8..12].copy_from_slice(&mtu.to_le_bytes());
    frame[12..16].copy_from_slice(&max_pkt.to_le_bytes());
    frame
}

fn decode_reply(frame: &[u8; FRAME_LEN]) -> io::Result<(u32, u32, u32)> {
    if frame[0..4] != MAGIC {
        return Err(io::Error::new(ErrorKind::InvalidData, "invalid vmnet-bridge reply magic"));
    }
    let status = u32::from_le_bytes(frame[4..8].try_into().unwrap());
    let mtu = u32::from_le_bytes(frame[8..12].try_into().unwrap());
    let max_pkt = u32::from_le_bytes(frame[12..16].try_into().unwrap());
    Ok((status, mtu, max_pkt))
}

fn send_frame_with_opt_fd(sock: RawFd, frame: &[u8; FRAME_LEN], fd: Option<RawFd>) -> io::Result<()> {
    let mut iov = libc::iovec { iov_base: frame.as_ptr() as *mut libc::c_void, iov_len: frame.len() };
    // SAFETY: `CMSG_SPACE` is a pure size calculation.
    let cmsg_space = unsafe { libc::CMSG_SPACE(size_of::<c_int>() as libc::c_uint) } as usize;
    let mut cbuf = vec![0u8; cmsg_space];

    // SAFETY: zero-initialized msghdr populated with valid pointers for the duration of sendmsg.
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &raw mut iov;
    msg.msg_iovlen = 1;
    if let Some(raw_fd) = fd {
        msg.msg_control = cbuf.as_mut_ptr().cast();
        msg.msg_controllen = cmsg_space as libc::socklen_t;
        // SAFETY: `msg_control` has `CMSG_SPACE(sizeof(int))` bytes aligned via Vec.
        unsafe {
            let cmsg = libc::CMSG_FIRSTHDR(&raw const msg);
            (*cmsg).cmsg_level = libc::SOL_SOCKET;
            (*cmsg).cmsg_type = libc::SCM_RIGHTS;
            (*cmsg).cmsg_len = libc::CMSG_LEN(size_of::<c_int>() as libc::c_uint) as _;
            std::ptr::copy_nonoverlapping(
                (&raw const raw_fd).cast::<u8>(),
                libc::CMSG_DATA(cmsg),
                size_of::<c_int>(),
            );
        }
    }
    loop {
        // SAFETY: `sock` is a valid connected Unix stream and `msg` points to live stack/vec buffers.
        let n = unsafe { libc::sendmsg(sock, &raw const msg, 0) };
        if n < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        if n as usize != frame.len() {
            return Err(io::Error::new(ErrorKind::WriteZero, "short vmnet-bridge control send"));
        }
        return Ok(());
    }
}

fn recv_frame_with_opt_fd(sock: RawFd) -> io::Result<([u8; FRAME_LEN], Option<OwnedFd>)> {
    let mut frame = [0u8; FRAME_LEN];
    let mut iov = libc::iovec { iov_base: frame.as_mut_ptr().cast(), iov_len: frame.len() };
    const MAX_RECV_FDS: usize = 8;
    // SAFETY: `CMSG_SPACE` is a pure size calculation; room for 8 FDs catches unexpected extras cleanly.
    let cmsg_space =
        unsafe { libc::CMSG_SPACE((MAX_RECV_FDS * size_of::<c_int>()) as libc::c_uint) } as usize;
    let mut cbuf = vec![0u8; cmsg_space];

    // SAFETY: zero-initialized msghdr populated with live buffers for recvmsg.
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &raw mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = cbuf.as_mut_ptr().cast();
    msg.msg_controllen = cmsg_space as libc::socklen_t;

    let n = loop {
        // SAFETY: `sock` is a valid connected Unix stream.
        let rc = unsafe { libc::recvmsg(sock, &raw mut msg, 0) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        break rc as usize;
    };

    let mut received: Vec<OwnedFd> = Vec::new();
    // SAFETY: iterating valid cmsg headers returned by `recvmsg`.
    unsafe {
        let mut cmsg = libc::CMSG_FIRSTHDR(&raw const msg);
        let hdr_len = libc::CMSG_LEN(0) as usize;
        while !cmsg.is_null() {
            if (*cmsg).cmsg_level == libc::SOL_SOCKET
                && (*cmsg).cmsg_type == libc::SCM_RIGHTS
                && ((*cmsg).cmsg_len as usize) >= hdr_len
            {
                let count = ((*cmsg).cmsg_len as usize - hdr_len) / size_of::<c_int>();
                let data = libc::CMSG_DATA(cmsg);
                for i in 0..count {
                    let mut raw: c_int = -1;
                    std::ptr::copy_nonoverlapping(
                        data.add(i * size_of::<c_int>()),
                        (&raw mut raw).cast::<u8>(),
                        size_of::<c_int>(),
                    );
                    if raw >= 0 {
                        let owned = OwnedFd::from_raw_fd(raw);
                        let _ = set_cloexec(owned.as_raw_fd());
                        received.push(owned);
                    }
                }
            }
            cmsg = libc::CMSG_NXTHDR(&raw const msg, cmsg);
        }
    }

    if (msg.msg_flags & libc::MSG_CTRUNC) != 0 {
        return Err(io::Error::new(ErrorKind::InvalidData, "vmnet-bridge SCM_RIGHTS truncated"));
    }
    if n != frame.len() {
        return Err(io::Error::new(ErrorKind::UnexpectedEof, "short vmnet-bridge control read"));
    }
    if received.len() > 1 {
        return Err(io::Error::new(ErrorKind::InvalidData, "vmnet-bridge sent too many FDs"));
    }
    Ok((frame, received.pop()))
}

fn set_cloexec(fd: RawFd) -> io::Result<()> {
    // SAFETY: `fcntl(F_GETFD/F_SETFD)` on a live descriptor.
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFD);
        if flags < 0 || libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

fn set_nonblocking(fd: RawFd) -> io::Result<()> {
    // SAFETY: `fcntl(F_GETFL/F_SETFL)` on a live descriptor.
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        if flags < 0 || libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

fn configure_dgram_sock(fd: RawFd) -> io::Result<()> {
    set_cloexec(fd)?;
    set_nonblocking(fd)?;
    set_sock_nosigpipe(fd)?;
    for &sz in &[2 * 1024 * 1024i32, 512 * 1024i32] {
        // SAFETY: `sz` is a valid `c_int` for `SO_SNDBUF`/`SO_RCVBUF`.
        let r1 = unsafe {
            libc::setsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_SNDBUF,
                (&raw const sz).cast(),
                size_of::<c_int>() as libc::socklen_t,
            )
        };
        // SAFETY: `sz` is a valid `c_int` for `SO_RCVBUF`.
        let r2 = unsafe {
            libc::setsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_RCVBUF,
                (&raw const sz).cast(),
                size_of::<c_int>() as libc::socklen_t,
            )
        };
        if r1 == 0 && r2 == 0 {
            break;
        }
    }
    Ok(())
}

fn dgram_socketpair() -> io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [-1 as c_int; 2];
    // SAFETY: `fds` points to 2 writable `c_int` slots.
    if unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_DGRAM, 0, fds.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `socketpair` succeeded and returned two freshly created file descriptors.
    let a = unsafe { OwnedFd::from_raw_fd(fds[0]) };
    // SAFETY: `fds[1]` is the peer descriptor from `socketpair`.
    let b = unsafe { OwnedFd::from_raw_fd(fds[1]) };
    configure_dgram_sock(a.as_raw_fd())?;
    configure_dgram_sock(b.as_raw_fd())?;
    Ok((a, b))
}

fn peer_uid(fd: RawFd) -> io::Result<libc::uid_t> {
    let mut euid: libc::uid_t = 0;
    let mut egid: libc::gid_t = 0;
    // SAFETY: `euid` and `egid` are valid stack locals.
    if unsafe { libc::getpeereid(fd, &raw mut euid, &raw mut egid) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(euid)
}

/// Unprivileged client-side bridged backend communicating over a pre-opened `SOCK_DGRAM` FD
/// received via `SCM_RIGHTS` from `vmnet-bridge`. Safe inside macOS Seatbelt.
pub struct FdBridgedBackend {
    sock: OwnedFd,
    mtu: u32,
    max_packet_size: usize,
    gone: AtomicBool,
}

impl FdBridgedBackend {
    /// Connects to a running `vmnet-bridge` control socket before Seatbelt entry and receives
    /// a dedicated `SOCK_DGRAM` L2 frame socket via `SCM_RIGHTS`.
    pub fn connect(helper_sock: &Path, ifname: &str) -> io::Result<Self> {
        let req = encode_req(ifname)?;
        let stream = UnixStream::connect(helper_sock)?;
        set_sock_nosigpipe(stream.as_raw_fd())?;
        stream.set_read_timeout(Some(HANDSHAKE_TIMEOUT))?;
        stream.set_write_timeout(Some(HANDSHAKE_TIMEOUT))?;

        send_frame_with_opt_fd(stream.as_raw_fd(), &req, None)?;
        let (reply, fd) = recv_frame_with_opt_fd(stream.as_raw_fd())?;
        let (status, mtu, max_pkt) = decode_reply(&reply)?;
        match status {
            STATUS_OK => {
                let sock = fd.ok_or_else(|| {
                    io::Error::new(ErrorKind::InvalidData, "vmnet-bridge returned OK without socket FD")
                })?;
                configure_dgram_sock(sock.as_raw_fd())?;
                Ok(Self {
                    sock,
                    mtu: mtu.max(576),
                    max_packet_size: (max_pkt as usize).max(MIN_RX_BUF_LEN),
                    gone: AtomicBool::new(false),
                })
            }
            STATUS_DENIED => Err(io::Error::new(
                ErrorKind::PermissionDenied,
                format!("vmnet-bridge denied bridged access to interface '{ifname}'"),
            )),
            STATUS_BUSY => Err(io::Error::new(
                ErrorKind::ResourceBusy,
                "vmnet-bridge reached maximum active bridged sessions",
            )),
            STATUS_BAD_REQUEST => Err(io::Error::new(
                ErrorKind::InvalidInput,
                format!("vmnet-bridge rejected interface name '{ifname}'"),
            )),
            _ => Err(io::Error::other(format!("vmnet-bridge failed to open interface '{ifname}'"))),
        }
    }

    /// Opens macOS bridged networking directly via `vmnet.framework` when entitled/root, or falls
    /// back to `vmnet-bridge` (`SCM_RIGHTS` FD passing) when configured or present at
    /// [`DEFAULT_VMNET_HELPER_SOCK`]. Returns `(backend, sandboxable)` where `sandboxable` is
    /// `true` when the backend only touches its pre-opened `SOCK_DGRAM` FD.
    pub fn open_with_fallback(
        ifname: &str,
        helper_sock: Option<&Path>,
    ) -> io::Result<(Box<dyn BridgedBackend>, bool)> {
        if let Some(sock) = helper_sock {
            let fd_backend = Self::connect(sock, ifname)?;
            return Ok((Box::new(fd_backend), true));
        }
        if let Some(env_sock) = std::env::var_os(VMNET_HELPER_SOCK_ENV).filter(|s| !s.is_empty()) {
            let fd_backend = Self::connect(Path::new(&env_sock), ifname)?;
            return Ok((Box::new(fd_backend), true));
        }
        match VmnetBridgedBackend::open(ifname) {
            Ok(direct) => Ok((Box::new(direct), false)),
            Err(err) if err.kind() == ErrorKind::PermissionDenied => {
                let default_sock = Path::new(DEFAULT_VMNET_HELPER_SOCK);
                if fs::symlink_metadata(default_sock).is_ok_and(|m| m.file_type().is_socket()) {
                    let fd_backend = Self::connect(default_sock, ifname)?;
                    return Ok((Box::new(fd_backend), true));
                }
                Err(io::Error::new(
                    ErrorKind::PermissionDenied,
                    format!(
                        "{err}; install the optional vmnet-bridge helper at {DEFAULT_VMNET_HELPER_SOCK} \
                         for unprivileged bridged networking"
                    ),
                ))
            }
            Err(err) => Err(err),
        }
    }
}

impl BridgedBackend for FdBridgedBackend {
    #[inline]
    fn wake_fd(&self) -> RawFd {
        self.sock.as_raw_fd()
    }

    #[inline]
    fn drain_wake(&self) {}

    fn read_packet(&mut self, buf: &mut [u8]) -> io::Result<Option<usize>> {
        // SAFETY: `self.sock` is a valid non-blocking SOCK_DGRAM descriptor and `buf` is writable.
        let n = unsafe { libc::recv(self.sock.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len(), 0) };
        if n > 0 {
            return Ok(Some(n as usize));
        }
        if n == 0 {
            self.gone.store(true, Ordering::Release);
            return Ok(None);
        }
        let err = io::Error::last_os_error();
        match err.raw_os_error() {
            Some(libc::EAGAIN) | Some(libc::EINTR) => Ok(None),
            Some(libc::ECONNRESET) | Some(libc::EPIPE) | Some(libc::ENOTCONN) => {
                self.gone.store(true, Ordering::Release);
                Ok(None)
            }
            _ => Err(err),
        }
    }

    fn write_packet(&mut self, frame: &[u8]) -> io::Result<()> {
        // SAFETY: `self.sock` is a valid non-blocking SOCK_DGRAM descriptor and `frame` is readable.
        let n = unsafe { libc::send(self.sock.as_raw_fd(), frame.as_ptr().cast(), frame.len(), 0) };
        if n >= 0 {
            return Ok(());
        }
        let err = io::Error::last_os_error();
        match err.raw_os_error() {
            Some(libc::EAGAIN) | Some(libc::ENOBUFS) | Some(libc::EINTR) => Ok(()),
            Some(libc::EPIPE) | Some(libc::ECONNRESET) | Some(libc::ENOTCONN) => {
                self.gone.store(true, Ordering::Release);
                Err(err)
            }
            _ => Err(err),
        }
    }

    #[inline]
    fn max_packet_size(&self) -> usize {
        self.max_packet_size
    }

    #[inline]
    fn mtu(&self) -> u32 {
        self.mtu
    }

    #[inline]
    fn gone(&self) -> bool {
        self.gone.load(Ordering::Acquire)
    }
}

/// Access policy for [`VmnetBridgeServer`].
#[derive(Clone, Debug, Default)]
pub struct VmnetBridgePolicy {
    /// When non-empty, only these host interface names may be bridged.
    pub allowed_ifaces: Vec<String>,
    /// When non-empty, only peers with one of these UIDs (or root 0) may connect.
    pub allowed_uids: Vec<u32>,
    /// File mode applied to the listening Unix socket (default `0o660`).
    pub socket_mode: Option<u32>,
}

/// Stop handle for [`VmnetBridgeServer`].
#[derive(Clone)]
pub struct VmnetBridgeStop {
    stop_pipe: Arc<PipePair>,
    stopping: Arc<AtomicBool>,
}

impl VmnetBridgeStop {
    pub fn stop(&self) {
        self.stopping.store(true, Ordering::Release);
        self.stop_pipe.kick();
    }
}

/// Privileged `vmnet-bridge` server accepting control requests and pumping L2 frames over
/// per-session `SOCK_DGRAM` socketpairs handed to unprivileged `net-helper` clients.
pub struct VmnetBridgeServer {
    stop: VmnetBridgeStop,
    thread: Option<JoinHandle<io::Result<()>>>,
}

type BackendFactory = Arc<dyn Fn(&str) -> io::Result<Box<dyn BridgedBackend>> + Send + Sync>;

impl VmnetBridgeServer {
    /// Starts the production `vmnet-bridge` server backed by `vmnet.framework`.
    pub fn start(sock_path: &Path, policy: VmnetBridgePolicy) -> io::Result<Self> {
        let factory: BackendFactory = Arc::new(|ifname| {
            let b = VmnetBridgedBackend::open(ifname)?;
            Ok(Box::new(b) as Box<dyn BridgedBackend>)
        });
        Self::start_with_factory(sock_path, policy, factory)
    }

    /// Starts the server with a custom backend factory (used by unit tests without root).
    pub fn start_with_factory(
        sock_path: &Path,
        policy: VmnetBridgePolicy,
        factory: BackendFactory,
    ) -> io::Result<Self> {
        if let Ok(meta) = fs::symlink_metadata(sock_path) {
            if !meta.file_type().is_socket() {
                return Err(io::Error::new(
                    ErrorKind::PermissionDenied,
                    format!("refusing non-socket path {}", sock_path.display()),
                ));
            }
            let _ = fs::remove_file(sock_path);
        }
        let listener = UnixListener::bind(sock_path)?;
        let mode = policy.socket_mode.unwrap_or(0o660);
        fs::set_permissions(sock_path, fs::Permissions::from_mode(mode))?;
        set_cloexec(listener.as_raw_fd())?;
        set_nonblocking(listener.as_raw_fd())?;

        let stop_pipe = Arc::new(PipePair::new()?);
        let stopping = Arc::new(AtomicBool::new(false));
        let stop = VmnetBridgeStop { stop_pipe: Arc::clone(&stop_pipe), stopping: Arc::clone(&stopping) };
        let sock_owned = sock_path.to_path_buf();

        let thread = thread::Builder::new().name("vmnet-bridge-srv".into()).spawn(move || {
            let res = serve_loop(listener, policy, factory, stop_pipe, stopping);
            let _ = fs::remove_file(&sock_owned);
            res
        })?;
        Ok(Self { stop, thread: Some(thread) })
    }

    pub fn stop_handle(&self) -> VmnetBridgeStop {
        self.stop.clone()
    }

    /// Blocks until the server thread stops (e.g. after [`VmnetBridgeStop::stop`]).
    pub fn wait(mut self) -> io::Result<()> {
        match self.thread.take() {
            Some(h) => h.join().unwrap_or(Ok(())),
            None => Ok(()),
        }
    }

    pub fn shutdown(&mut self) {
        self.stop.stop();
        if let Some(h) = self.thread.take() {
            let _ = h.join();
        }
    }
}

impl Drop for VmnetBridgeServer {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn serve_loop(
    listener: UnixListener,
    policy: VmnetBridgePolicy,
    factory: BackendFactory,
    stop_pipe: Arc<PipePair>,
    stopping: Arc<AtomicBool>,
) -> io::Result<()> {
    let poller = Poller::new()?;
    poller.add_read(stop_pipe.read_fd(), TAG_STOP)?;
    poller.add_read(listener.as_raw_fd(), TAG_PEER)?;
    let active = Arc::new(AtomicUsize::new(0));
    let policy = Arc::new(policy);
    let mut sessions: Vec<JoinHandle<()>> = Vec::new();
    let mut events = [Event::default(); 8];

    while !stopping.load(Ordering::Acquire) {
        let n = poller.wait(&mut events, Some(Duration::from_millis(250)))?;
        if events[..n].iter().any(|e| e.tag == TAG_STOP) {
            break;
        }
        loop {
            match listener.accept() {
                Ok((stream, _)) => {
                    if active.fetch_add(1, Ordering::AcqRel) >= MAX_BRIDGE_SESSIONS {
                        active.fetch_sub(1, Ordering::AcqRel);
                        let _ = send_frame_with_opt_fd(
                            stream.as_raw_fd(),
                            &encode_reply(STATUS_BUSY, 0, 0),
                            None,
                        );
                        continue;
                    }
                    let pol_c = Arc::clone(&policy);
                    let fac_c = Arc::clone(&factory);
                    let act_c = Arc::clone(&active);
                    let sp_c = Arc::clone(&stop_pipe);
                    let st_c = Arc::clone(&stopping);
                    match thread::Builder::new().name("vmnet-client".into()).spawn(move || {
                        run_client_session(stream, &pol_c, &fac_c, sp_c, st_c);
                        act_c.fetch_sub(1, Ordering::AcqRel);
                    }) {
                        Ok(h) => sessions.push(h),
                        Err(_) => {
                            active.fetch_sub(1, Ordering::AcqRel);
                        }
                    }
                    sessions.retain(|h| !h.is_finished());
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                Err(_) => break,
            }
        }
    }
    stopping.store(true, Ordering::Release);
    stop_pipe.kick();
    for h in sessions {
        let _ = h.join();
    }
    Ok(())
}

fn run_client_session(
    stream: UnixStream,
    policy: &VmnetBridgePolicy,
    factory: &BackendFactory,
    stop_pipe: Arc<PipePair>,
    stopping: Arc<AtomicBool>,
) {
    // On macOS, `accept()` on a non-blocking listener inherits `O_NONBLOCK`. Switch the
    // accepted handshake socket back to blocking mode so `SO_RCVTIMEO`/`SO_SNDTIMEO` apply.
    let _ = stream.set_nonblocking(false);
    let _ = set_sock_nosigpipe(stream.as_raw_fd());
    let _ = stream.set_read_timeout(Some(HANDSHAKE_TIMEOUT));
    let _ = stream.set_write_timeout(Some(HANDSHAKE_TIMEOUT));

    let uid = match peer_uid(stream.as_raw_fd()) {
        Ok(u) => u,
        Err(_) => {
            let _ = send_frame_with_opt_fd(stream.as_raw_fd(), &encode_reply(STATUS_DENIED, 0, 0), None);
            return;
        }
    };
    if !policy.allowed_uids.is_empty() && uid != 0 && !policy.allowed_uids.contains(&uid) {
        let _ = send_frame_with_opt_fd(stream.as_raw_fd(), &encode_reply(STATUS_DENIED, 0, 0), None);
        return;
    }

    let (req, _) = match recv_frame_with_opt_fd(stream.as_raw_fd()) {
        Ok(r) => r,
        Err(_) => return,
    };
    let ifname = match decode_req(&req) {
        Ok(name) => name,
        Err(st) => {
            let _ = send_frame_with_opt_fd(stream.as_raw_fd(), &encode_reply(st, 0, 0), None);
            return;
        }
    };
    if !policy.allowed_ifaces.is_empty() && !policy.allowed_ifaces.iter().any(|a| a == &ifname) {
        let _ = send_frame_with_opt_fd(stream.as_raw_fd(), &encode_reply(STATUS_DENIED, 0, 0), None);
        return;
    }

    let backend = match factory(&ifname) {
        Ok(b) => b,
        Err(_) => {
            let _ = send_frame_with_opt_fd(stream.as_raw_fd(), &encode_reply(STATUS_FAILED, 0, 0), None);
            return;
        }
    };
    let (srv_fd, cli_fd) = match dgram_socketpair() {
        Ok(pair) => pair,
        Err(_) => {
            let _ = send_frame_with_opt_fd(stream.as_raw_fd(), &encode_reply(STATUS_FAILED, 0, 0), None);
            return;
        }
    };

    let reply = encode_reply(STATUS_OK, backend.mtu(), backend.max_packet_size() as u32);
    if send_frame_with_opt_fd(stream.as_raw_fd(), &reply, Some(cli_fd.as_raw_fd())).is_err() {
        return;
    }
    // Keep `cli_fd` alive until the client finishes `recvmsg` and closes `stream` (bounded by
    // `HANDSHAKE_TIMEOUT`), preventing XNU `unp_gc` from racing with an in-flight `SCM_RIGHTS`
    // descriptor whose only reference is in the socket receive buffer and calling `sorflush` on it.
    let mut eof_buf = [0u8; 1];
    loop {
        // SAFETY: `stream` has `HANDSHAKE_TIMEOUT` set and `eof_buf` is valid for 1 byte.
        let rc = unsafe { libc::read(stream.as_raw_fd(), eof_buf.as_mut_ptr().cast(), eof_buf.len()) };
        if rc < 0 && io::Error::last_os_error().kind() == ErrorKind::Interrupted {
            continue;
        }
        break;
    }
    drop(cli_fd);
    drop(stream);

    pump_session(backend, srv_fd, stop_pipe, stopping);
}

fn send_dgram_with_retry(peer: RawFd, data: &[u8]) -> Result<(), bool> {
    for attempt in 0..8 {
        // SAFETY: `peer` is a live non-blocking SOCK_DGRAM fd and `data` is readable.
        let rc = unsafe { libc::send(peer, data.as_ptr().cast(), data.len(), 0) };
        if rc >= 0 {
            return Ok(());
        }
        let err = io::Error::last_os_error();
        match err.raw_os_error() {
            Some(libc::EPIPE | libc::ECONNRESET | libc::ENOTCONN) => return Err(true),
            Some(libc::EINTR) => continue,
            Some(libc::EAGAIN | libc::ENOBUFS) if attempt < 7 => {
                thread::sleep(Duration::from_millis(1));
                continue;
            }
            _ => return Err(false),
        }
    }
    Err(false)
}

fn pump_session(
    mut backend: Box<dyn BridgedBackend>,
    peer: OwnedFd,
    stop_pipe: Arc<PipePair>,
    stopping: Arc<AtomicBool>,
) {
    let Ok(poller) = Poller::new() else { return };
    if poller.add_read(stop_pipe.read_fd(), TAG_STOP).is_err()
        || poller.add_read(backend.wake_fd(), TAG_BACKEND).is_err()
        || poller.add_read(peer.as_raw_fd(), TAG_PEER).is_err()
    {
        return;
    }
    let buf_len = backend.max_packet_size().max(MIN_RX_BUF_LEN);
    let mut rx_buf = vec![0u8; buf_len];
    let mut tx_buf = vec![0u8; buf_len];
    let mut events = [Event::default(); 8];

    while !stopping.load(Ordering::Acquire) && !backend.gone() {
        let Ok(n) = poller.wait(&mut events, Some(Duration::from_millis(250))) else { break };
        if events[..n].iter().any(|e| e.tag == TAG_STOP) {
            break;
        }
        let peer_eof = events[..n].iter().any(|e| e.tag == TAG_PEER && e.eof);
        // Drain host -> guest frames.
        backend.drain_wake();
        while let Ok(Some(len)) = backend.read_packet(&mut rx_buf) {
            if send_dgram_with_retry(peer.as_raw_fd(), &rx_buf[..len]) == Err(true) {
                return;
            }
        }
        // Drain guest -> host frames.
        loop {
            // SAFETY: `peer` is a live non-blocking SOCK_DGRAM fd and `tx_buf` is writable.
            let rc = unsafe { libc::recv(peer.as_raw_fd(), tx_buf.as_mut_ptr().cast(), tx_buf.len(), 0) };
            if rc > 0 {
                let _ = backend.write_packet(&tx_buf[..rc as usize]);
                continue;
            }
            if rc == 0 {
                return;
            }
            let err = io::Error::last_os_error();
            match err.raw_os_error() {
                Some(libc::EAGAIN) | Some(libc::EINTR) => break,
                _ => return,
            }
        }
        if peer_eof {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shm::drain_pipe_fd;
    use std::collections::VecDeque;
    use std::sync::Mutex;

    struct FakeShared {
        rx_from_host: Mutex<VecDeque<Vec<u8>>>,
        tx_to_host: Mutex<Vec<Vec<u8>>>,
        wake: PipePair,
    }

    struct FakeBackend {
        shared: Arc<FakeShared>,
    }

    impl BridgedBackend for FakeBackend {
        fn wake_fd(&self) -> RawFd {
            self.shared.wake.read_fd()
        }
        fn drain_wake(&self) {
            let _ = drain_pipe_fd(self.shared.wake.read_fd());
        }
        fn read_packet(&mut self, buf: &mut [u8]) -> io::Result<Option<usize>> {
            let Some(pkt) = self.shared.rx_from_host.lock().unwrap().pop_front() else {
                return Ok(None);
            };
            let n = pkt.len().min(buf.len());
            buf[..n].copy_from_slice(&pkt[..n]);
            Ok(Some(n))
        }
        fn write_packet(&mut self, frame: &[u8]) -> io::Result<()> {
            self.shared.tx_to_host.lock().unwrap().push(frame.to_vec());
            Ok(())
        }
        fn max_packet_size(&self) -> usize {
            1514
        }
        fn mtu(&self) -> u32 {
            1500
        }
    }

    #[test]
    fn vmnet_bridge_server_hands_over_dgram_fd_and_relays_frames_bidirectionally() {
        let dir = std::env::temp_dir().join(format!("gh-vmnet-fd-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("vmnet.sock");

        let shared = Arc::new(FakeShared {
            rx_from_host: Mutex::new(VecDeque::new()),
            tx_to_host: Mutex::new(Vec::new()),
            wake: PipePair::new().unwrap(),
        });
        let shared_c = Arc::clone(&shared);
        let factory: BackendFactory = Arc::new(move |ifname| {
            assert_eq!(ifname, "en0");
            Ok(Box::new(FakeBackend { shared: Arc::clone(&shared_c) }))
        });
        let mut srv = VmnetBridgeServer::start_with_factory(
            &sock,
            VmnetBridgePolicy {
                allowed_ifaces: vec!["en0".into()],
                allowed_uids: vec![],
                socket_mode: Some(0o600),
            },
            factory,
        )
        .unwrap();

        let mut client = FdBridgedBackend::connect(&sock, "en0").unwrap();
        assert_eq!(client.mtu(), 1500);
        assert_eq!(client.max_packet_size(), MIN_RX_BUF_LEN);

        // Guest -> host L2 frame.
        let tx_frame = vec![0xaa; 64];
        client.write_packet(&tx_frame).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while shared.tx_to_host.lock().unwrap().is_empty() && std::time::Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(shared.tx_to_host.lock().unwrap().as_slice(), &[tx_frame]);

        // Host -> guest L2 frame.
        let rx_frame = vec![0xbb; 80];
        shared.rx_from_host.lock().unwrap().push_back(rx_frame.clone());
        shared.wake.kick();
        let mut buf = vec![0u8; 2048];
        let mut got = None;
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while std::time::Instant::now() < deadline {
            if let Some(n) = client.read_packet(&mut buf).unwrap() {
                got = Some(buf[..n].to_vec());
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(got, Some(rx_frame));

        drop(client);
        srv.shutdown();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn vmnet_bridge_rejects_disallowed_interface_and_uid() {
        let dir = std::env::temp_dir().join(format!("gh-vmnet-deny-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("vmnet.sock");

        let factory: BackendFactory = Arc::new(|_| unreachable!("denied requests must not open backend"));
        let mut srv = VmnetBridgeServer::start_with_factory(
            &sock,
            VmnetBridgePolicy {
                allowed_ifaces: vec!["en0".into()],
                allowed_uids: vec![999_999],
                socket_mode: Some(0o600),
            },
            factory,
        )
        .unwrap();

        assert_eq!(
            FdBridgedBackend::connect(&sock, "en0").err().unwrap().kind(),
            ErrorKind::PermissionDenied
        );
        assert_eq!(FdBridgedBackend::connect(&sock, "../bad").err().unwrap().kind(), ErrorKind::InvalidInput);
        srv.shutdown();
        let _ = fs::remove_dir_all(&dir);
    }
}
