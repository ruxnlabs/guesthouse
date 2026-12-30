//! A Hyper-V socket the host connects to: `AF_HYPERV` listening in this guest on the service ID a
//! vsock port makes, from the host's partition. The display driver listens the same way on its own
//! port (`HvHostLink.cpp`).

use std::io::{self, Read, Write};
use std::sync::OnceLock;

use windows_sys::Win32::Networking::WinSock::{
    INVALID_SOCKET, SD_BOTH, SOCK_STREAM, SOCKADDR, SOCKET, SOCKET_ERROR, WSADATA, WSAGetLastError,
    WSAStartup, accept, bind, closesocket, listen, recv, send, shutdown, socket,
};
use windows_sys::core::GUID;

const AF_HYPERV: u16 = 34;
const HV_PROTOCOL_RAW: i32 = 1;

#[repr(C)]
struct SockaddrHv {
    family: u16,
    reserved: u16,
    vm_id: GUID,
    service_id: GUID,
}

/// A vsock port as a Hyper-V service ID: the port, then a fixed tail.
fn port_service(port: u32) -> GUID {
    GUID {
        data1: port,
        data2: 0xFACB,
        data3: 0x11E6,
        data4: [0xBD, 0x58, 0x64, 0x00, 0x6A, 0x79, 0x86, 0xD3],
    }
}

fn last_error() -> io::Error {
    // SAFETY: reads this thread's last Winsock error.
    io::Error::from_raw_os_error(unsafe { WSAGetLastError() })
}

fn start_winsock() -> io::Result<()> {
    static STARTED: OnceLock<i32> = OnceLock::new();
    let result = *STARTED.get_or_init(|| {
        // SAFETY: fills the struct given; Winsock stays up for the process.
        let mut data: WSADATA = unsafe { std::mem::zeroed() };
        unsafe { WSAStartup(0x0202, &mut data) }
    });
    if result == 0 { Ok(()) } else { Err(io::Error::from_raw_os_error(result)) }
}

pub struct Listener(SOCKET);

impl Listener {
    pub fn bind(port: u32) -> io::Result<Self> {
        start_winsock()?;
        // SAFETY: a new socket, bound and listening, closed on failure and when dropped.
        unsafe {
            let raw = socket(i32::from(AF_HYPERV), SOCK_STREAM, HV_PROTOCOL_RAW);
            if raw == INVALID_SOCKET {
                return Err(last_error());
            }
            // Any partition (the host), this port's service.
            let address = SockaddrHv {
                family: AF_HYPERV,
                reserved: 0,
                vm_id: GUID { data1: 0, data2: 0, data3: 0, data4: [0; 8] },
                service_id: port_service(port),
            };
            if bind(raw, (&raw const address).cast::<SOCKADDR>(), size_of::<SockaddrHv>() as i32)
                == SOCKET_ERROR
                || listen(raw, 1) == SOCKET_ERROR
            {
                let error = last_error();
                closesocket(raw);
                return Err(error);
            }
            Ok(Self(raw))
        }
    }

    pub fn accept(&self) -> io::Result<Stream> {
        // SAFETY: accepts on our listening socket.
        let raw = unsafe { accept(self.0, std::ptr::null_mut(), std::ptr::null_mut()) };
        if raw == INVALID_SOCKET { Err(last_error()) } else { Ok(Stream(raw)) }
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        // SAFETY: the socket is ours.
        unsafe { closesocket(self.0) };
    }
}

pub struct Stream(SOCKET);

/// Ends a stream from another thread: its read returns, so the thread serving it finishes.
#[derive(Clone, Copy)]
pub struct Closer(SOCKET);

impl Closer {
    pub fn close(self) {
        // SAFETY: shuts the stream's socket down; the socket itself is closed by its owner.
        unsafe { shutdown(self.0, SD_BOTH) };
    }
}

/// Writing handle for a [`Stream`], valid while its owning [`Stream`] stays alive.
#[derive(Clone, Copy)]
pub struct Sender(SOCKET);

impl Write for Sender {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        let length = buffer.len().min(64 * 1024) as i32;
        // SAFETY: `buffer` holds at least `length` bytes.
        let sent = unsafe { send(self.0, buffer.as_ptr(), length, 0) };
        if sent == SOCKET_ERROR { Err(last_error()) } else { Ok(sent as usize) }
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Stream {
    pub fn closer(&self) -> Closer {
        Closer(self.0)
    }

    pub fn sender(&self) -> Sender {
        Sender(self.0)
    }
}

impl Read for Stream {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let length = buffer.len().min(64 * 1024) as i32;
        // SAFETY: `buffer` holds at least `length` bytes.
        let read = unsafe { recv(self.0, buffer.as_mut_ptr(), length, 0) };
        if read == SOCKET_ERROR { Err(last_error()) } else { Ok(read as usize) }
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        // SAFETY: the socket is ours.
        unsafe { closesocket(self.0) };
    }
}
