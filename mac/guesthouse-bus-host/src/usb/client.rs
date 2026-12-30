// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Synchronous pre-connected client for `guesthouse-bus-helper usb-helper`.
//! Safe to call inside `guesthouse-vmm`'s sandbox after connecting.

use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use super::proto::{UsbRequest, UsbResponse, read_frame, write_frame};
use super::{UsbControlReply, UsbDeviceSpeed, UsbEvent, UsbTransferReply};
use crate::os_fd::set_sock_nosigpipe;
use crate::shm::{set_cloexec, verify_peer_uid};

/// The helper only takes this long over what the kernel does in one go, such as a device's reset, the end of
/// a driver that had it, or on a Mac a transfer, which IOKit gives up after five seconds. Losing the helper over
/// a slow device would lose the others with it.
const RPC_TIMEOUT: Duration = Duration::from_secs(20);

// SO_RCVTIMEO and SO_SNDTIMEO apply to a single syscall. Share one deadline across
// the request and response, including partial reads/writes and interrupted syscalls.
struct RpcStream<'a> {
    socket: &'a UnixStream,
    deadline: Instant,
}

impl RpcStream<'_> {
    fn remaining(&self) -> io::Result<Duration> {
        let left = self.deadline.saturating_duration_since(Instant::now());
        if left.is_zero() { Err(io::ErrorKind::TimedOut.into()) } else { Ok(left) }
    }
}

impl Read for RpcStream<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.socket.set_read_timeout(Some(self.remaining()?))?;
        self.socket.read(buf)
    }
}

impl Write for RpcStream<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.socket.set_write_timeout(Some(self.remaining()?))?;
        self.socket.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.socket.flush()
    }
}

/// Where a [`UsbHelperClient::wait`] is, for those who want it to end.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Waiting {
    No,
    /// Someone wanted it to end before it had begun.
    Not,
    Yes,
}

/// Thread-safe client communicating over one pre-connected `usb-sup.sock` stream.
pub struct UsbHelperClient {
    // Held for a whole request and its answer.
    stream: Mutex<Option<Arc<UnixStream>>>,
    // The same socket, for the two who must not wait for an answer: a kick, and the end.
    socket: Mutex<Option<Arc<UnixStream>>>,
    waiting: Mutex<Waiting>,
    /// Requests that are about to take the stream from a wait.
    callers: AtomicUsize,
    pub(super) rpc_timeout: Duration,
}

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

impl UsbHelperClient {
    /// Connect to `socket_path` before entering the VMM sandbox.
    pub fn connect(socket_path: &Path) -> io::Result<Self> {
        super::helper::check_socket_path(socket_path, false)?;
        let stream = UnixStream::connect(socket_path)?;
        set_cloexec(stream.as_raw_fd())?;
        set_sock_nosigpipe(stream.as_raw_fd())?;
        // SAFETY: geteuid has no preconditions.
        verify_peer_uid(stream.as_raw_fd(), unsafe { libc::geteuid() })?;
        let stream = Arc::new(stream);
        Ok(Self {
            stream: Mutex::new(Some(Arc::clone(&stream))),
            socket: Mutex::new(Some(stream)),
            waiting: Mutex::new(Waiting::No),
            callers: AtomicUsize::new(0),
            rpc_timeout: RPC_TIMEOUT,
        })
    }

    fn call(&self, req: &UsbRequest) -> Result<UsbResponse, String> {
        self.call_with(req, |stream, payload| write_frame(stream, payload))
    }

    fn call_with(
        &self,
        req: &UsbRequest,
        write: impl FnOnce(&mut RpcStream<'_>, &[u8]) -> io::Result<()>,
    ) -> Result<UsbResponse, String> {
        let payload = req.encode().map_err(|e| format!("encode usb request: {e}"))?;
        self.callers.fetch_add(1, Ordering::SeqCst);
        self.kick();
        let mut connection = locked(&self.stream);
        self.callers.fetch_sub(1, Ordering::SeqCst);
        self.exchange(&mut connection, |stream| write(stream, &payload), Duration::ZERO, || {})
    }

    fn exchange(
        &self,
        connection: &mut Option<Arc<UnixStream>>,
        write: impl FnOnce(&mut RpcStream<'_>) -> io::Result<()>,
        extra: Duration,
        sent: impl FnOnce(),
    ) -> Result<UsbResponse, String> {
        // A timeout or framing error loses synchronization. Close the socket on every
        // such error so a late reply can never be mistaken for another request's reply.
        let socket = connection.take().ok_or("usb-helper disconnected")?;
        let mut stream = RpcStream { socket: &socket, deadline: Instant::now() + self.rpc_timeout + extra };
        let answer = write(&mut stream)
            .map_err(|e| format!("usb-helper write failed: {e}"))
            .and_then(|()| {
                sent();
                read_frame(&mut stream).map_err(|e| format!("usb-helper read failed: {e}"))
            })
            .and_then(|raw| raw.ok_or_else(|| "usb-helper closed connection".to_owned()))
            .and_then(|raw| UsbResponse::decode(&raw).map_err(|e| format!("decode usb response: {e}")));
        if answer.is_ok() && locked(&self.socket).is_some() {
            *connection = Some(socket);
        } else {
            locked(&self.socket).take();
        }
        answer
    }

    /// Waits for what a helper that leaves transfers open has to tell. [`Self::kick`] and every other
    /// request end it. One thread waits at a time.
    pub fn wait(&self, wait: Duration) -> Result<UsbEvent, String> {
        if self.callers.load(Ordering::SeqCst) != 0 {
            // The lock isn't fair, and this thread would have it again before they do.
            std::thread::sleep(Duration::from_millis(1));
            return Ok(UsbEvent::Idle);
        }
        let millis = u32::try_from(wait.as_millis()).unwrap_or(u32::MAX);
        let payload = UsbRequest::Wait { millis }.encode().map_err(|e| format!("encode usb request: {e}"))?;
        let mut connection = locked(&self.stream);
        // Held until the request is sent, or a kick could overtake it.
        let mut waiting = locked(&self.waiting);
        if std::mem::replace(&mut *waiting, Waiting::No) == Waiting::Not {
            return Ok(UsbEvent::Idle);
        }
        *waiting = Waiting::Yes;
        let answer = self.exchange(&mut connection, |s| write_frame(s, &payload), wait, || drop(waiting));
        *locked(&self.waiting) = Waiting::No;
        match answer? {
            UsbResponse::Event(event) => Ok(event),
            other => Err(format!("unexpected usb-helper reply to wait: {other:?}")),
        }
    }

    /// Ends the wait there is, or the next one before it begins.
    pub fn kick(&self) {
        let mut waiting = locked(&self.waiting);
        if std::mem::replace(&mut *waiting, Waiting::Not) != Waiting::Yes {
            return;
        }
        // Under the lock, so that it can't get into the middle of the request after the wait. The helper
        // has read everything before it, so there is room for these few bytes.
        let socket = locked(&self.socket).clone();
        if let (Some(socket), Ok(kick)) = (socket, UsbRequest::Kick.encode()) {
            let mut stream = RpcStream { socket: &socket, deadline: Instant::now() + self.rpc_timeout };
            if write_frame(&mut stream, &kick).is_err() {
                // A partial or failed kick write can desynchronize the framed stream; tear down
                // the connection so neither the in-flight wait nor later RPCs reuse it.
                let _ = socket.shutdown(std::net::Shutdown::Both);
                let mut slot = locked(&self.socket);
                if slot.as_ref().is_some_and(|cur| Arc::ptr_eq(cur, &socket)) {
                    slot.take();
                }
            }
        }
    }

    /// Ends every request at once, and the session with its open devices.
    pub fn hang_up(&self) {
        if let Some(socket) = locked(&self.socket).take() {
            let _ = socket.shutdown(std::net::Shutdown::Both);
        }
    }

    #[cfg(test)]
    pub(super) fn fill_send_buffer_for_test(&self) {
        let Some(socket) = locked(&self.socket).clone() else {
            return;
        };
        let chunk = [0u8; 4096];
        loop {
            // SAFETY: non-blocking per-call send to saturate the Unix stream buffer in tests.
            let n = unsafe {
                libc::send(
                    socket.as_raw_fd(),
                    chunk.as_ptr().cast(),
                    chunk.len(),
                    crate::shm::SEND_FLAGS | libc::MSG_DONTWAIT,
                )
            };
            if n <= 0 {
                break;
            }
        }
    }

    pub fn open(
        &self,
        device_id: &str,
        vendor_id: u16,
        product_id: u16,
    ) -> Result<(u32, UsbDeviceSpeed), String> {
        let req = UsbRequest::Open { device_id: device_id.to_owned(), vendor_id, product_id };
        Self::opened(self.call(&req)?)
    }

    #[cfg(target_os = "linux")]
    pub fn open_fd(
        &self,
        device_id: &str,
        vendor_id: u16,
        product_id: u16,
        device: std::os::fd::OwnedFd,
    ) -> Result<(u32, UsbDeviceSpeed), String> {
        let req = UsbRequest::Open { device_id: device_id.to_owned(), vendor_id, product_id };
        Self::opened(self.call_with(&req, |stream, payload| {
            let mut frame = Vec::new();
            write_frame(&mut frame, payload)?;
            stream.socket.set_write_timeout(Some(stream.remaining()?))?;
            let sent = crate::descriptor::send(stream.socket, &frame, device)?;
            stream.write_all(&frame[sent..])
        })?)
    }

    fn opened(reply: UsbResponse) -> Result<(u32, UsbDeviceSpeed), String> {
        match reply {
            UsbResponse::Opened { handle, speed } => Ok((handle, speed)),
            UsbResponse::Err(e) => Err(e),
            other => Err(format!("unexpected usb-helper reply to open: {other:?}")),
        }
    }

    pub fn close(&self, handle: u32) {
        let _ = self.call(&UsbRequest::Close { handle });
    }

    pub fn reset(&self, handle: u32) -> Result<(), String> {
        match self.call(&UsbRequest::Reset { handle })? {
            UsbResponse::Ok => Ok(()),
            UsbResponse::Err(e) => Err(e),
            other => Err(format!("unexpected usb-helper reply to reset: {other:?}")),
        }
    }

    /// Takes back a transfer that is `Pending`. See [`super::UsbHostBackend::cancel`].
    pub fn cancel(&self, handle: u32, ep_addr: u8, keep: bool) {
        let _ = self.call(&UsbRequest::Cancel { handle, ep_addr, keep });
    }

    pub fn control(&self, handle: u32, setup: [u8; 8], data_out: &[u8]) -> Result<UsbControlReply, String> {
        match self.call(&UsbRequest::Control { handle, setup, data_out: data_out.to_vec() })? {
            UsbResponse::Data(d) => Ok(UsbControlReply::DataIn(d)),
            UsbResponse::Ok => Ok(UsbControlReply::Ack),
            UsbResponse::Stall => Ok(UsbControlReply::Stall),
            UsbResponse::Pending => Ok(UsbControlReply::Pending),
            UsbResponse::Gone => Ok(UsbControlReply::Gone),
            UsbResponse::Err(e) => Err(e),
            other => Err(format!("unexpected usb-helper reply to control: {other:?}")),
        }
    }

    pub fn transfer(
        &self,
        handle: u32,
        ep_addr: u8,
        data_out: &[u8],
        max_in_len: usize,
    ) -> Result<UsbTransferReply, String> {
        match self.call(&UsbRequest::Transfer {
            handle,
            ep_addr,
            data_out: data_out.to_vec(),
            max_in_len: max_in_len.min(u32::MAX as usize) as u32,
        })? {
            UsbResponse::Data(d) => Ok(UsbTransferReply::Data(d)),
            UsbResponse::Nak => Ok(UsbTransferReply::Nak),
            UsbResponse::Stall => Ok(UsbTransferReply::Stall),
            UsbResponse::Pending => Ok(UsbTransferReply::Pending),
            UsbResponse::Gone => Ok(UsbTransferReply::Gone),
            UsbResponse::Err(e) => Err(e),
            other => Err(format!("unexpected usb-helper reply to transfer: {other:?}")),
        }
    }
}
