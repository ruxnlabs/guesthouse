// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Stateful mock `guesthouse-virgl-worker` peer for `VirtioGpuDevice` fuzzing.
//!
//! Speaks the `guesthouse-gpu-worker-proto` Unix-socket wire protocol (including
//! `SCM_RIGHTS` descriptor passing for guest RAM and BAR 2 blob memfds), tracks 2D/3D
//! resources, contexts, blobs, scanouts, cursors, and fences, and injects both
//! recoverable device faults (`VIRGL_OP_DEVICE_FAULT`) and fatal hostile worker failures
//! (wrong opcodes, bad flags, unexpected FDs, truncated/oversize replies, nested blob
//! floods, mid-command disconnects, and mid-command hangs).

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{self, ErrorKind, Write};
use std::mem::{self, size_of};
use std::net::Shutdown;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::fs::FileExt;
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};

use guesthouse_gpu_worker_proto::virgl::*;
use guesthouse_gpu_worker_proto::{MAX_GPU_WORKER_PAYLOAD, WorkerFrameHeader};
use guesthouse_vmm::os::create_guest_ram_fd;

pub(crate) const VIRTIO_GPU_FLAG_FENCE: u32 = 1 << 0;
pub(crate) const GPU_CTRL_HDR_LEN: usize = 24;
const MAX_FDS: usize = 4;
const MAX_NESTED_BLOB_OPS: usize = 64;
const MAX_MOCK_RESOURCES: usize = 64;
const MAX_MOCK_CONTEXTS: usize = 32;
// SAFETY: `CMSG_SPACE` is a pure size calculation for `MAX_FDS` raw descriptors.
const CONTROL_SIZE: usize = unsafe { libc::CMSG_SPACE((MAX_FDS * size_of::<RawFd>()) as u32) as usize };
type Control = [u64; CONTROL_SIZE.div_ceil(size_of::<u64>())];

pub(crate) const MOCK_GPU_FEATURES: u64 =
    VIRTIO_GPU_F_VIRGL | VIRTIO_GPU_F_EDID | VIRTIO_GPU_F_RESOURCE_BLOB | VIRTIO_GPU_F_CONTEXT_INIT;

/// Counters proving the mock worker processed real VirtIO-GPU traffic across every category.
#[derive(Default)]
pub(crate) struct MockGpuStats {
    pub ctrl_cmds: AtomicU64,
    pub cursor_cmds: AtomicU64,
    pub cmds_2d: AtomicU64,
    pub cmds_3d: AtomicU64,
    pub blob_maps: AtomicU64,
    pub blob_unmaps: AtomicU64,
    pub bad_blob_rejects: AtomicU64,
    pub bad_blob_accepted: AtomicU64,
    pub scanouts: AtomicU64,
    pub fences: AtomicU64,
    pub device_faults: AtomicU64,
    pub resets: AtomicU64,
    pub set_features: AtomicU64,
}

/// Fault-injection behavior selected for a mock GPU worker instance.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WorkerMode {
    /// Stateful 2D/3D/blob/cursor worker that also injects transient invalid blob requests
    /// (which the VMM must reject with negative status while keeping the session alive) and
    /// periodic recoverable `VIRGL_OP_DEVICE_FAULT` events.
    FuzzRecoverable,
    /// Replies to `VIRGL_OP_CMD` with the wrong opcode (`VIRGL_OP_RESET_DONE`).
    WrongOpcode,
    /// Sends a `VIRGL_OP_CMD_REPLY` with non-zero frame header flags.
    NonZeroFlags,
    /// Attaches an unexpected FD to `VIRGL_OP_CMD_REPLY`.
    UnexpectedFdOnReply,
    /// Sends a non-empty `VIRGL_OP_DEVICE_FAULT` (must be treated as fatal transport error).
    MalformedFaultFrame,
    /// Writes only 3 bytes of a frame header and closes the socket.
    TruncatedHeader,
    /// Writes a frame header claiming 64 payload bytes, writes 12 bytes, then closes the socket.
    TruncatedPayload,
    /// Replies with `resp_cap + 17` bytes, exceeding the guest's writable descriptor capacity.
    OversizeReply,
    /// Sends a raw header claiming `MAX_GPU_WORKER_PAYLOAD + 1` bytes.
    OversizeWireHeader,
    /// Sends `MAX_NESTED_BLOB_OPS + 1` nested `VIRGL_OP_BLOB_UNMAP` frames during one command.
    TooManyNestedBlobs,
    /// Maps a real blob into BAR 2 mid-command, then drops the socket without replying.
    VanishMidCommand,
    /// Maps a real blob into BAR 2 mid-command, then blocks until `release_hang` is signaled.
    HangMidCommand,
    /// Sends a non-empty `VIRGL_OP_SET_FEATURES_DONE` payload on activation.
    BadSetFeaturesAck,
    /// Sends a non-empty `VIRGL_OP_RESET_DONE` payload on reset.
    BadResetAck,
}

/// Synchronization handle used by the `HangMidCommand` test to know when the worker has
/// entered its hung state and to release it during cleanup.
#[derive(Default)]
pub(crate) struct HangGate {
    state: Mutex<(bool, bool)>, // (entered, released)
    cv: Condvar,
}

impl HangGate {
    pub(crate) fn wait_entered(&self) {
        let mut guard = self.state.lock().unwrap();
        while !guard.0 {
            guard = self.cv.wait(guard).unwrap();
        }
    }

    pub(crate) fn release(&self) {
        let mut guard = self.state.lock().unwrap();
        guard.1 = true;
        self.cv.notify_all();
    }

    fn enter_and_wait(&self) {
        let mut guard = self.state.lock().unwrap();
        guard.0 = true;
        self.cv.notify_all();
        while !guard.1 {
            guard = self.cv.wait(guard).unwrap();
        }
    }
}

pub(crate) struct MockGpuWorker {
    pub stats: Arc<MockGpuStats>,
    pub hang: Arc<HangGate>,
    pub inject_recoverable: Arc<AtomicBool>,
    shutdown_stream: UnixStream,
    handle: Option<JoinHandle<()>>,
}

impl MockGpuWorker {
    pub(crate) fn spawn(
        stream: UnixStream,
        mode: WorkerMode,
        trigger_after: u64,
        page_size: u64,
        hostmem_size: u64,
    ) -> Self {
        let stats = Arc::new(MockGpuStats::default());
        let hang = Arc::new(HangGate::default());
        let inject_recoverable = Arc::new(AtomicBool::new(mode == WorkerMode::FuzzRecoverable));
        let shutdown_stream = stream.try_clone().unwrap();
        let stats_t = Arc::clone(&stats);
        let hang_t = Arc::clone(&hang);
        let inject_t = Arc::clone(&inject_recoverable);
        let handle = thread::Builder::new()
            .name("gpu-fuzz-worker".into())
            .spawn(move || {
                let _ = run_worker(
                    stream,
                    mode,
                    trigger_after,
                    page_size,
                    hostmem_size,
                    &stats_t,
                    &hang_t,
                    &inject_t,
                );
            })
            .unwrap();
        Self { stats, hang, inject_recoverable, shutdown_stream, handle: Some(handle) }
    }

    pub(crate) fn join(mut self) {
        self.hang.release();
        let _ = self.shutdown_stream.shutdown(Shutdown::Both);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

impl Drop for MockGpuWorker {
    fn drop(&mut self) {
        self.hang.release();
        let _ = self.shutdown_stream.shutdown(Shutdown::Both);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

struct WorkerMsg {
    opcode: u16,
    payload: Vec<u8>,
    fds: Vec<OwnedFd>,
}

fn read_exact_fds(stream: &UnixStream, mut dst: &mut [u8], fds: &mut Vec<OwnedFd>) -> io::Result<bool> {
    let mut started = false;
    while !dst.is_empty() {
        let mut iov = libc::iovec { iov_base: dst.as_mut_ptr().cast(), iov_len: dst.len() };
        let mut control = Control::default();
        // SAFETY: zeroed `msghdr` initializes optional fields; `iov` and `control` stay valid.
        let mut msg: libc::msghdr = unsafe { mem::zeroed() };
        msg.msg_iov = &raw mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = control.as_mut_ptr().cast();
        msg.msg_controllen = CONTROL_SIZE;
        // SAFETY: `stream` is live and buffers cover the lengths passed in `msg`.
        let n = unsafe { libc::recvmsg(stream.as_raw_fd(), &raw mut msg, libc::MSG_CMSG_CLOEXEC) };
        if n < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        let base = msg.msg_control as usize;
        let end = base + msg.msg_controllen.min(CONTROL_SIZE);
        // SAFETY: walk kernel-constructed ancillary headers within `[base, end)` and adopt FDs.
        unsafe {
            let mut c = libc::CMSG_FIRSTHDR(&raw const msg);
            while !c.is_null() {
                let addr = c as usize;
                if addr < base || addr + size_of::<libc::cmsghdr>() > end {
                    break;
                }
                let len = (*c).cmsg_len.min(end - addr);
                let prefix = libc::CMSG_LEN(0) as usize;
                if (*c).cmsg_level == libc::SOL_SOCKET && (*c).cmsg_type == libc::SCM_RIGHTS && len >= prefix
                {
                    let bytes = len - prefix;
                    let data = libc::CMSG_DATA(c).cast::<RawFd>();
                    for i in 0..bytes / size_of::<RawFd>() {
                        let raw = data.add(i).read_unaligned();
                        if raw >= 0 {
                            fds.push(OwnedFd::from_raw_fd(raw));
                        }
                    }
                }
                c = libc::CMSG_NXTHDR(&raw const msg, c);
            }
        }
        if n == 0 {
            return if started { Err(ErrorKind::UnexpectedEof.into()) } else { Ok(false) };
        }
        started = true;
        dst = &mut dst[n as usize..];
    }
    Ok(true)
}

fn recv_frame(stream: &UnixStream) -> io::Result<Option<WorkerMsg>> {
    let mut hdr_buf = [0u8; WorkerFrameHeader::SIZE];
    let mut fds = Vec::new();
    if !read_exact_fds(stream, &mut hdr_buf, &mut fds)? {
        return Ok(None);
    }
    let hdr = WorkerFrameHeader::from_bytes(&hdr_buf)?;
    let mut payload = vec![0u8; hdr.payload_len as usize];
    if !payload.is_empty() && !read_exact_fds(stream, &mut payload, &mut fds)? {
        return Err(ErrorKind::UnexpectedEof.into());
    }
    Ok(Some(WorkerMsg { opcode: hdr.opcode, payload, fds }))
}

fn send_frame(
    mut stream: &UnixStream,
    opcode: u16,
    flags: u16,
    payload: &[u8],
    fds: &[BorrowedFd<'_>],
) -> io::Result<()> {
    let header = WorkerFrameHeader::new(opcode, flags, payload.len() as u32).to_bytes();
    let mut iov = [
        libc::iovec { iov_base: header.as_ptr().cast_mut().cast(), iov_len: header.len() },
        libc::iovec { iov_base: payload.as_ptr().cast_mut().cast(), iov_len: payload.len() },
    ];
    let mut control = Control::default();
    // SAFETY: zeroed `msghdr` with live `iov` and `control` buffers for the duration of `sendmsg`.
    let mut msg: libc::msghdr = unsafe { mem::zeroed() };
    msg.msg_iov = iov.as_mut_ptr();
    msg.msg_iovlen = iov.len();
    if !fds.is_empty() {
        let bytes = (fds.len() * size_of::<RawFd>()) as u32;
        msg.msg_control = control.as_mut_ptr().cast();
        // SAFETY: `control` is aligned and sized for up to `MAX_FDS` raw descriptors.
        unsafe {
            msg.msg_controllen = libc::CMSG_SPACE(bytes) as usize;
            let c = libc::CMSG_FIRSTHDR(&raw const msg);
            (*c).cmsg_level = libc::SOL_SOCKET;
            (*c).cmsg_type = libc::SCM_RIGHTS;
            (*c).cmsg_len = libc::CMSG_LEN(bytes) as usize;
            let data = libc::CMSG_DATA(c).cast::<RawFd>();
            for (i, fd) in fds.iter().enumerate() {
                data.add(i).write_unaligned(fd.as_raw_fd());
            }
        }
    }
    let n = loop {
        // SAFETY: `stream` and message buffers remain live through `sendmsg`.
        let n = unsafe { libc::sendmsg(stream.as_raw_fd(), &raw const msg, libc::MSG_NOSIGNAL) };
        if n > 0 {
            break n as usize;
        }
        if n == 0 {
            return Err(ErrorKind::WriteZero.into());
        }
        let err = io::Error::last_os_error();
        if err.kind() != ErrorKind::Interrupted {
            return Err(err);
        }
    };
    if n < header.len() {
        stream.write_all(&header[n..])?;
    }
    stream.write_all(&payload[n.saturating_sub(header.len())..])
}

fn bar_rpc(stream: &UnixStream, op: u16, payload: &[u8], fds: &[BorrowedFd<'_>]) -> io::Result<i32> {
    send_frame(stream, op, 0, payload, fds)?;
    let Some(msg) = recv_frame(stream)? else {
        return Err(ErrorKind::UnexpectedEof.into());
    };
    if msg.opcode != VIRGL_OP_BLOB_REPLY || msg.payload.len() != 4 {
        return Err(ErrorKind::InvalidData.into());
    }
    Ok(i32::from_le_bytes(msg.payload.try_into().unwrap()))
}

fn ctrl_reply(req_hdr: &[u8], resp_type: u32, extra_words: &[u32]) -> Vec<u8> {
    let mut out = vec![0u8; GPU_CTRL_HDR_LEN + extra_words.len() * 4];
    out[0..4].copy_from_slice(&resp_type.to_le_bytes());
    // Echo fence flag, fence_id, ctx_id, and ring_idx back to the guest driver.
    if req_hdr.len() >= GPU_CTRL_HDR_LEN {
        out[4..GPU_CTRL_HDR_LEN].copy_from_slice(&req_hdr[4..GPU_CTRL_HDR_LEN]);
    }
    for (i, &w) in extra_words.iter().enumerate() {
        let off = GPU_CTRL_HDR_LEN + i * 4;
        out[off..off + 4].copy_from_slice(&w.to_le_bytes());
    }
    out
}

fn read_u32(bytes: &[u8], off: usize) -> Option<u32> {
    Some(u32::from_le_bytes(bytes.get(off..off + 4)?.try_into().ok()?))
}

fn read_u64(bytes: &[u8], off: usize) -> Option<u64> {
    Some(u64::from_le_bytes(bytes.get(off..off + 8)?.try_into().ok()?))
}

struct MockResource {
    is_blob: bool,
    blob_size: u64,
    mapped_offset: Option<u64>,
    backing_attached: bool,
}

struct MockState {
    page_size: u64,
    hostmem_size: u64,
    resources: HashMap<u32, MockResource>,
    contexts: HashMap<u32, HashSet<u32>>,
    scanouts: [Option<u32>; VIRTIO_GPU_MAX_SCANOUTS as usize],
    cursor_res: u32,
    cmds_seen: u64,
    bad_blob_seq: u64,
    faulted: bool,
}

impl MockState {
    fn new(page_size: u64, hostmem_size: u64) -> Self {
        Self {
            page_size,
            hostmem_size,
            resources: HashMap::new(),
            contexts: HashMap::new(),
            scanouts: [None; VIRTIO_GPU_MAX_SCANOUTS as usize],
            cursor_res: 0,
            cmds_seen: 0,
            bad_blob_seq: 0,
            faulted: false,
        }
    }

    fn reset(&mut self) {
        self.resources.clear();
        self.contexts.clear();
        self.scanouts.fill(None);
        self.cursor_res = 0;
        self.faulted = false;
    }

    fn try_bad_blob_probe(&mut self, stream: &UnixStream, stats: &MockGpuStats) -> io::Result<()> {
        let kind = self.bad_blob_seq % 4;
        self.bad_blob_seq += 1;
        let rc = match kind {
            0 => {
                // PROT_EXEC must be rejected with negative errno while keeping the stream alive.
                let fd = create_guest_ram_fd(self.page_size as usize)?;
                let req = VirglBlobMapReq { offset: 0, len: self.page_size, prot: libc::PROT_EXEC as u32 };
                bar_rpc(stream, VIRGL_OP_BLOB_MAP, &req.encode(), &[fd.as_fd()])?
            }
            1 => {
                // Out-of-bounds offset in BAR 2.
                let fd = create_guest_ram_fd(self.page_size as usize)?;
                let req = VirglBlobMapReq {
                    offset: self.hostmem_size,
                    len: self.page_size,
                    prot: (libc::PROT_READ | libc::PROT_WRITE) as u32,
                };
                bar_rpc(stream, VIRGL_OP_BLOB_MAP, &req.encode(), &[fd.as_fd()])?
            }
            2 => {
                // Unaligned unmap offset.
                let req = VirglBlobUnmapReq { offset: 1, len: self.page_size };
                bar_rpc(stream, VIRGL_OP_BLOB_UNMAP, &req.encode(), &[])?
            }
            _ => {
                // Missing FD on BLOB_MAP.
                let req = VirglBlobMapReq {
                    offset: 0,
                    len: self.page_size,
                    prot: (libc::PROT_READ | libc::PROT_WRITE) as u32,
                };
                bar_rpc(stream, VIRGL_OP_BLOB_MAP, &req.encode(), &[])?
            }
        };
        if rc < 0 {
            stats.bad_blob_rejects.fetch_add(1, Ordering::Relaxed);
        } else {
            stats.bad_blob_accepted.fetch_add(1, Ordering::Relaxed);
        }
        Ok(())
    }

    fn map_blob_page(&mut self, stream: &UnixStream, offset: u64, len: u64, marker: u8) -> io::Result<i32> {
        let file = File::from(create_guest_ram_fd(len as usize)?);
        file.write_all_at(&[marker; 8], 0)?;
        let req = VirglBlobMapReq { offset, len, prot: (libc::PROT_READ | libc::PROT_WRITE) as u32 };
        bar_rpc(stream, VIRGL_OP_BLOB_MAP, &req.encode(), &[file.as_fd()])
    }

    fn dispatch_cmd(
        &mut self,
        stream: &UnixStream,
        queue: u16,
        cap: usize,
        req: &[u8],
        stats: &MockGpuStats,
        inject_recoverable: bool,
    ) -> io::Result<Option<Vec<u8>>> {
        if self.faulted {
            return Ok(None);
        }
        if queue == 0 {
            stats.ctrl_cmds.fetch_add(1, Ordering::Relaxed);
        } else {
            stats.cursor_cmds.fetch_add(1, Ordering::Relaxed);
        }
        let Some(cmd_type) = read_u32(req, 0) else {
            let reply = if cap >= GPU_CTRL_HDR_LEN {
                ctrl_reply(&[], VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER, &[])
            } else {
                Vec::new()
            };
            return Ok(Some(reply));
        };
        let flags = read_u32(req, 4).unwrap_or(0);
        let ctx_id = read_u32(req, 16).unwrap_or(0);
        if (flags & VIRTIO_GPU_FLAG_FENCE) != 0 {
            stats.fences.fetch_add(1, Ordering::Relaxed);
        }

        // Periodically inject a clean recoverable VIRGL_OP_DEVICE_FAULT on fenced commands
        // to test VMM config-change IRQ + DEVICE_NEEDS_RESET + PCI reset recovery.
        let fenced_count = stats.fences.load(Ordering::Relaxed);
        if inject_recoverable
            && queue == 0
            && (flags & VIRTIO_GPU_FLAG_FENCE) != 0
            && fenced_count > 0
            && fenced_count.is_multiple_of(80)
        {
            self.faulted = true;
            stats.device_faults.fetch_add(1, Ordering::Relaxed);
            return Ok(None);
        }

        // Occasionally issue an invalid blob request that the VMM must reject gracefully.
        if inject_recoverable && queue == 0 && self.cmds_seen > 0 && self.cmds_seen.is_multiple_of(31) {
            self.try_bad_blob_probe(stream, stats)?;
        }

        if queue == 1 {
            if matches!(cmd_type, VIRTIO_GPU_CMD_UPDATE_CURSOR | VIRTIO_GPU_CMD_MOVE_CURSOR) {
                if let Some(res_id) = read_u32(req, 40)
                    && cmd_type == VIRTIO_GPU_CMD_UPDATE_CURSOR
                {
                    self.cursor_res = res_id;
                }
                let reply = if cap >= GPU_CTRL_HDR_LEN {
                    ctrl_reply(req, VIRTIO_GPU_RESP_OK_NODATA, &[])
                } else {
                    Vec::new()
                };
                return Ok(Some(reply));
            }
            let reply = if cap >= GPU_CTRL_HDR_LEN {
                ctrl_reply(req, VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER, &[])
            } else {
                Vec::new()
            };
            return Ok(Some(reply));
        }

        if cap < GPU_CTRL_HDR_LEN {
            return Ok(Some(Vec::new()));
        }

        let reply = match cmd_type {
            VIRTIO_GPU_CMD_GET_DISPLAY_INFO => {
                stats.cmds_2d.fetch_add(1, Ordering::Relaxed);
                let mut r = ctrl_reply(req, VIRTIO_GPU_RESP_OK_DISPLAY_INFO, &[0, 0, 1280, 720, 1, 0]);
                r.resize(GPU_CTRL_HDR_LEN + VIRTIO_GPU_MAX_SCANOUTS as usize * 24, 0);
                r
            }
            VIRTIO_GPU_CMD_GET_EDID => {
                stats.cmds_2d.fetch_add(1, Ordering::Relaxed);
                let mut r = ctrl_reply(req, VIRTIO_GPU_RESP_OK_EDID, &[128, 0]);
                r.resize((GPU_CTRL_HDR_LEN + 8 + 128).min(cap), 0);
                r
            }
            VIRTIO_GPU_CMD_GET_CAPSET_INFO => {
                stats.cmds_3d.fetch_add(1, Ordering::Relaxed);
                ctrl_reply(req, VIRTIO_GPU_RESP_OK_CAPSET_INFO, &[VIRTIO_GPU_CAPSET_VIRGL2, 2, 16, 0])
            }
            VIRTIO_GPU_CMD_GET_CAPSET => {
                stats.cmds_3d.fetch_add(1, Ordering::Relaxed);
                ctrl_reply(req, VIRTIO_GPU_RESP_OK_CAPSET, &[1, 2, 3, 4])
            }
            VIRTIO_GPU_CMD_RESOURCE_CREATE_2D => {
                stats.cmds_2d.fetch_add(1, Ordering::Relaxed);
                let id = read_u32(req, 24).unwrap_or(0);
                if id == 0 || self.resources.contains_key(&id) || self.resources.len() >= MAX_MOCK_RESOURCES {
                    ctrl_reply(req, VIRTIO_GPU_RESP_ERR_INVALID_RESOURCE_ID, &[])
                } else {
                    self.resources.insert(
                        id,
                        MockResource {
                            is_blob: false,
                            blob_size: 0,
                            mapped_offset: None,
                            backing_attached: false,
                        },
                    );
                    ctrl_reply(req, VIRTIO_GPU_RESP_OK_NODATA, &[])
                }
            }
            VIRTIO_GPU_CMD_RESOURCE_UNREF => {
                stats.cmds_2d.fetch_add(1, Ordering::Relaxed);
                let id = read_u32(req, 24).unwrap_or(0);
                if let Some(res) = self.resources.remove(&id) {
                    if let Some(off) = res.mapped_offset {
                        let unmap = VirglBlobUnmapReq { offset: off, len: res.blob_size };
                        if bar_rpc(stream, VIRGL_OP_BLOB_UNMAP, &unmap.encode(), &[])? == 0 {
                            stats.blob_unmaps.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                    for set in self.contexts.values_mut() {
                        set.remove(&id);
                    }
                    for s in &mut self.scanouts {
                        if *s == Some(id) {
                            *s = None;
                        }
                    }
                    ctrl_reply(req, VIRTIO_GPU_RESP_OK_NODATA, &[])
                } else {
                    ctrl_reply(req, VIRTIO_GPU_RESP_ERR_INVALID_RESOURCE_ID, &[])
                }
            }
            VIRTIO_GPU_CMD_RESOURCE_ATTACH_BACKING => {
                stats.cmds_2d.fetch_add(1, Ordering::Relaxed);
                let id = read_u32(req, 24).unwrap_or(0);
                if let Some(res) = self.resources.get_mut(&id) {
                    res.backing_attached = true;
                    ctrl_reply(req, VIRTIO_GPU_RESP_OK_NODATA, &[])
                } else {
                    ctrl_reply(req, VIRTIO_GPU_RESP_ERR_INVALID_RESOURCE_ID, &[])
                }
            }
            VIRTIO_GPU_CMD_RESOURCE_DETACH_BACKING => {
                stats.cmds_2d.fetch_add(1, Ordering::Relaxed);
                let id = read_u32(req, 24).unwrap_or(0);
                if let Some(res) = self.resources.get_mut(&id) {
                    res.backing_attached = false;
                    ctrl_reply(req, VIRTIO_GPU_RESP_OK_NODATA, &[])
                } else {
                    ctrl_reply(req, VIRTIO_GPU_RESP_ERR_INVALID_RESOURCE_ID, &[])
                }
            }
            VIRTIO_GPU_CMD_TRANSFER_TO_HOST_2D | VIRTIO_GPU_CMD_RESOURCE_FLUSH => {
                stats.cmds_2d.fetch_add(1, Ordering::Relaxed);
                let id = if cmd_type == VIRTIO_GPU_CMD_RESOURCE_FLUSH {
                    read_u32(req, 40).unwrap_or(0)
                } else {
                    read_u32(req, 48).unwrap_or(0)
                };
                if self.resources.contains_key(&id) {
                    ctrl_reply(req, VIRTIO_GPU_RESP_OK_NODATA, &[])
                } else {
                    ctrl_reply(req, VIRTIO_GPU_RESP_ERR_INVALID_RESOURCE_ID, &[])
                }
            }
            VIRTIO_GPU_CMD_SET_SCANOUT | VIRTIO_GPU_CMD_SET_SCANOUT_BLOB => {
                stats.scanouts.fetch_add(1, Ordering::Relaxed);
                let scanout = read_u32(req, 40).unwrap_or(u32::MAX) as usize;
                let id = read_u32(req, 44).unwrap_or(0);
                if scanout >= self.scanouts.len() {
                    ctrl_reply(req, VIRTIO_GPU_RESP_ERR_INVALID_SCANOUT_ID, &[])
                } else if id != 0 && !self.resources.contains_key(&id) {
                    ctrl_reply(req, VIRTIO_GPU_RESP_ERR_INVALID_RESOURCE_ID, &[])
                } else {
                    self.scanouts[scanout] = (id != 0).then_some(id);
                    ctrl_reply(req, VIRTIO_GPU_RESP_OK_NODATA, &[])
                }
            }
            VIRTIO_GPU_CMD_CTX_CREATE => {
                stats.cmds_3d.fetch_add(1, Ordering::Relaxed);
                if ctx_id == 0
                    || self.contexts.contains_key(&ctx_id)
                    || self.contexts.len() >= MAX_MOCK_CONTEXTS
                {
                    ctrl_reply(req, VIRTIO_GPU_RESP_ERR_INVALID_CONTEXT_ID, &[])
                } else {
                    self.contexts.insert(ctx_id, HashSet::new());
                    ctrl_reply(req, VIRTIO_GPU_RESP_OK_NODATA, &[])
                }
            }
            VIRTIO_GPU_CMD_CTX_DESTROY => {
                stats.cmds_3d.fetch_add(1, Ordering::Relaxed);
                if self.contexts.remove(&ctx_id).is_some() {
                    ctrl_reply(req, VIRTIO_GPU_RESP_OK_NODATA, &[])
                } else {
                    ctrl_reply(req, VIRTIO_GPU_RESP_ERR_INVALID_CONTEXT_ID, &[])
                }
            }
            VIRTIO_GPU_CMD_CTX_ATTACH_RESOURCE | VIRTIO_GPU_CMD_CTX_DETACH_RESOURCE => {
                stats.cmds_3d.fetch_add(1, Ordering::Relaxed);
                let id = read_u32(req, 24).unwrap_or(0);
                if !self.resources.contains_key(&id) {
                    ctrl_reply(req, VIRTIO_GPU_RESP_ERR_INVALID_RESOURCE_ID, &[])
                } else if let Some(set) = self.contexts.get_mut(&ctx_id) {
                    if cmd_type == VIRTIO_GPU_CMD_CTX_ATTACH_RESOURCE {
                        set.insert(id);
                    } else {
                        set.remove(&id);
                    }
                    ctrl_reply(req, VIRTIO_GPU_RESP_OK_NODATA, &[])
                } else {
                    ctrl_reply(req, VIRTIO_GPU_RESP_ERR_INVALID_CONTEXT_ID, &[])
                }
            }
            VIRTIO_GPU_CMD_RESOURCE_CREATE_3D => {
                stats.cmds_3d.fetch_add(1, Ordering::Relaxed);
                let id = read_u32(req, 24).unwrap_or(0);
                if id == 0 || self.resources.contains_key(&id) || self.resources.len() >= MAX_MOCK_RESOURCES {
                    ctrl_reply(req, VIRTIO_GPU_RESP_ERR_INVALID_RESOURCE_ID, &[])
                } else {
                    self.resources.insert(
                        id,
                        MockResource {
                            is_blob: false,
                            blob_size: 0,
                            mapped_offset: None,
                            backing_attached: false,
                        },
                    );
                    ctrl_reply(req, VIRTIO_GPU_RESP_OK_NODATA, &[])
                }
            }
            VIRTIO_GPU_CMD_TRANSFER_TO_HOST_3D
            | VIRTIO_GPU_CMD_TRANSFER_FROM_HOST_3D
            | VIRTIO_GPU_CMD_SUBMIT_3D => {
                stats.cmds_3d.fetch_add(1, Ordering::Relaxed);
                if ctx_id != 0 && !self.contexts.contains_key(&ctx_id) {
                    ctrl_reply(req, VIRTIO_GPU_RESP_ERR_INVALID_CONTEXT_ID, &[])
                } else {
                    ctrl_reply(req, VIRTIO_GPU_RESP_OK_NODATA, &[])
                }
            }
            VIRTIO_GPU_CMD_RESOURCE_CREATE_BLOB => {
                stats.cmds_3d.fetch_add(1, Ordering::Relaxed);
                let id = read_u32(req, 24).unwrap_or(0);
                let size = read_u64(req, 48).unwrap_or(0);
                if id == 0
                    || size == 0
                    || !size.is_multiple_of(self.page_size)
                    || size > self.page_size * 4
                    || self.resources.contains_key(&id)
                    || self.resources.len() >= MAX_MOCK_RESOURCES
                {
                    ctrl_reply(req, VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER, &[])
                } else {
                    self.resources.insert(
                        id,
                        MockResource {
                            is_blob: true,
                            blob_size: size,
                            mapped_offset: None,
                            backing_attached: false,
                        },
                    );
                    ctrl_reply(req, VIRTIO_GPU_RESP_OK_NODATA, &[])
                }
            }
            VIRTIO_GPU_CMD_RESOURCE_MAP_BLOB => {
                let id = read_u32(req, 24).unwrap_or(0);
                let offset = read_u64(req, 32).unwrap_or(u64::MAX);
                let Some(blob_size) = self
                    .resources
                    .get(&id)
                    .filter(|r| r.is_blob && r.mapped_offset.is_none())
                    .map(|r| r.blob_size)
                else {
                    return Ok(Some(ctrl_reply(req, VIRTIO_GPU_RESP_ERR_INVALID_RESOURCE_ID, &[])));
                };
                if !offset.is_multiple_of(self.page_size)
                    || offset.checked_add(blob_size).is_none_or(|end| end > self.hostmem_size)
                {
                    return Ok(Some(ctrl_reply(req, VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER, &[])));
                }
                let marker = (id as u8).wrapping_mul(17).wrapping_add(0x41);
                let rc = self.map_blob_page(stream, offset, blob_size, marker)?;
                if rc == 0 {
                    if let Some(res) = self.resources.get_mut(&id) {
                        res.mapped_offset = Some(offset);
                    }
                    stats.blob_maps.fetch_add(1, Ordering::Relaxed);
                    ctrl_reply(req, VIRTIO_GPU_RESP_OK_MAP_INFO, &[VIRTIO_GPU_MAP_CACHE_WC, 0])
                } else {
                    ctrl_reply(req, VIRTIO_GPU_RESP_ERR_UNSPEC, &[])
                }
            }
            VIRTIO_GPU_CMD_RESOURCE_UNMAP_BLOB => {
                let id = read_u32(req, 24).unwrap_or(0);
                let Some((off, len)) =
                    self.resources.get(&id).and_then(|r| r.mapped_offset.map(|o| (o, r.blob_size)))
                else {
                    return Ok(Some(ctrl_reply(req, VIRTIO_GPU_RESP_ERR_INVALID_RESOURCE_ID, &[])));
                };
                let unmap = VirglBlobUnmapReq { offset: off, len };
                let rc = bar_rpc(stream, VIRGL_OP_BLOB_UNMAP, &unmap.encode(), &[])?;
                if rc == 0 {
                    if let Some(res) = self.resources.get_mut(&id) {
                        res.mapped_offset = None;
                    }
                    stats.blob_unmaps.fetch_add(1, Ordering::Relaxed);
                    ctrl_reply(req, VIRTIO_GPU_RESP_OK_NODATA, &[])
                } else {
                    ctrl_reply(req, VIRTIO_GPU_RESP_ERR_UNSPEC, &[])
                }
            }
            _ => ctrl_reply(req, VIRTIO_GPU_RESP_ERR_UNSPEC, &[]),
        };

        if reply.len() > cap {
            Ok(Some(ctrl_reply(req, VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER, &[])))
        } else {
            Ok(Some(reply))
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run_worker(
    mut stream: UnixStream,
    mode: WorkerMode,
    trigger_after: u64,
    page_size: u64,
    hostmem_size: u64,
    stats: &MockGpuStats,
    hang: &HangGate,
    inject_recoverable: &AtomicBool,
) -> io::Result<()> {
    let Some(hello) = recv_frame(&stream)? else {
        return Ok(());
    };
    if hello.opcode != VIRGL_OP_HELLO || hello.fds.len() != 1 {
        return Err(ErrorKind::InvalidData.into());
    }
    let decoded = VirglHello::decode(&hello.payload)?;
    let ready = VirglReady {
        features: MOCK_GPU_FEATURES,
        num_scanouts: 2,
        num_capsets: 2,
        width: decoded.width,
        height: decoded.height,
    };
    send_frame(&stream, VIRGL_OP_READY, 0, &ready.encode(), &[])?;

    let mut state = MockState::new(page_size, hostmem_size);

    while let Some(msg) = recv_frame(&stream)? {
        match msg.opcode {
            VIRGL_OP_SET_FEATURES => {
                if msg.payload.len() != 8 || !msg.fds.is_empty() {
                    return Err(ErrorKind::InvalidData.into());
                }
                stats.set_features.fetch_add(1, Ordering::Relaxed);
                if mode == WorkerMode::BadSetFeaturesAck && state.cmds_seen >= trigger_after {
                    send_frame(&stream, VIRGL_OP_SET_FEATURES_DONE, 0, &[0x55], &[])?;
                    return Ok(());
                }
                send_frame(&stream, VIRGL_OP_SET_FEATURES_DONE, 0, &[], &[])?;
            }
            VIRGL_OP_RESET => {
                if !msg.payload.is_empty() || !msg.fds.is_empty() {
                    return Err(ErrorKind::InvalidData.into());
                }
                stats.resets.fetch_add(1, Ordering::Relaxed);
                state.reset();
                if mode == WorkerMode::BadResetAck && state.cmds_seen >= trigger_after {
                    send_frame(&stream, VIRGL_OP_RESET_DONE, 0, &[0x77], &[])?;
                    return Ok(());
                }
                send_frame(&stream, VIRGL_OP_RESET_DONE, 0, &[], &[])?;
            }
            VIRGL_OP_SHUTDOWN => {
                if !msg.payload.is_empty() || !msg.fds.is_empty() {
                    return Err(ErrorKind::InvalidData.into());
                }
                return Ok(());
            }
            VIRGL_OP_CMD => {
                if msg.payload.len() < 6 {
                    return Err(ErrorKind::InvalidData.into());
                }
                let queue = u16::from_le_bytes([msg.payload[0], msg.payload[1]]);
                let cap = u32::from_le_bytes(msg.payload[2..6].try_into().unwrap()) as usize;
                let req = &msg.payload[6..];
                let should_fault = !matches!(
                    mode,
                    WorkerMode::FuzzRecoverable | WorkerMode::BadSetFeaturesAck | WorkerMode::BadResetAck
                ) && state.cmds_seen >= trigger_after;
                state.cmds_seen += 1;

                if should_fault {
                    match mode {
                        WorkerMode::WrongOpcode => {
                            send_frame(&stream, VIRGL_OP_RESET_DONE, 0, &[], &[])?;
                        }
                        WorkerMode::NonZeroFlags => {
                            send_frame(&stream, VIRGL_OP_CMD_REPLY, 0x0001, &[0u8; GPU_CTRL_HDR_LEN], &[])?;
                        }
                        WorkerMode::UnexpectedFdOnReply => {
                            let fd = create_guest_ram_fd(page_size as usize)?;
                            send_frame(
                                &stream,
                                VIRGL_OP_CMD_REPLY,
                                0,
                                &[0u8; GPU_CTRL_HDR_LEN],
                                &[fd.as_fd()],
                            )?;
                        }
                        WorkerMode::MalformedFaultFrame => {
                            send_frame(&stream, VIRGL_OP_DEVICE_FAULT, 0, &[0x01], &[])?;
                        }
                        WorkerMode::TruncatedHeader => {
                            let _ = stream.write_all(&[0x11, 0x01, 0x00]);
                        }
                        WorkerMode::TruncatedPayload => {
                            let hdr = WorkerFrameHeader::new(VIRGL_OP_CMD_REPLY, 0, 64).to_bytes();
                            let _ = stream.write_all(&hdr);
                            let _ = stream.write_all(&[0xaa; 12]);
                        }
                        WorkerMode::OversizeReply => {
                            let bogus = vec![0xee; cap.saturating_add(17).min(MAX_GPU_WORKER_PAYLOAD)];
                            send_frame(&stream, VIRGL_OP_CMD_REPLY, 0, &bogus, &[])?;
                        }
                        WorkerMode::OversizeWireHeader => {
                            let hdr = WorkerFrameHeader::new(
                                VIRGL_OP_CMD_REPLY,
                                0,
                                (MAX_GPU_WORKER_PAYLOAD as u32) + 1,
                            )
                            .to_bytes();
                            let _ = stream.write_all(&hdr);
                        }
                        WorkerMode::TooManyNestedBlobs => {
                            let unmap = VirglBlobUnmapReq { offset: 0, len: page_size }.encode();
                            for _ in 0..MAX_NESTED_BLOB_OPS {
                                let _ = bar_rpc(&stream, VIRGL_OP_BLOB_UNMAP, &unmap, &[])?;
                            }
                            send_frame(&stream, VIRGL_OP_BLOB_UNMAP, 0, &unmap, &[])?;
                        }
                        WorkerMode::VanishMidCommand => {
                            // Map a real page into BAR 2 first, then disappear mid-command.
                            let _ = state.map_blob_page(&stream, 0, page_size, 0x7b);
                        }
                        WorkerMode::HangMidCommand => {
                            let _ = state.map_blob_page(&stream, 0, page_size, 0x6c);
                            hang.enter_and_wait();
                        }
                        WorkerMode::FuzzRecoverable
                        | WorkerMode::BadSetFeaturesAck
                        | WorkerMode::BadResetAck => {}
                    }
                    let _ = stream.shutdown(Shutdown::Both);
                    return Ok(());
                }

                match state.dispatch_cmd(
                    &stream,
                    queue,
                    cap,
                    req,
                    stats,
                    inject_recoverable.load(Ordering::Acquire),
                )? {
                    Some(reply) => send_frame(&stream, VIRGL_OP_CMD_REPLY, 0, &reply, &[])?,
                    None => send_frame(&stream, VIRGL_OP_DEVICE_FAULT, 0, &[], &[])?,
                }
            }
            _ => return Err(ErrorKind::InvalidData.into()),
        }
    }
    Ok(())
}
