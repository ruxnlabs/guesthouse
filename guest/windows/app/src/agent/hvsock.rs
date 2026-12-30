//! Secondary agent listener on a Hyper-V socket (`AF_HYPERV`).
//!
//! Binds the fixed agent service GUID (`0000223d-facb-11e6-bd58-64006a7986d3`, port 8765) on
//! `HV_GUID_ZERO` and accepts only connections from the host partition (`HV_GUID_PARENT`). Every
//! accepted connection enters [`Door`](super::door::Door) on the sealed-only path so the older
//! single-line protocol is never spoken over Hyper-V sockets. Failures to open, bind or listen
//! (such as on QEMU without VMBus, or when the service port is already held) retry quietly every
//! five seconds while the TCP listener keeps running.

/// Address family for Hyper-V sockets (`AF_HYPERV`).
pub(super) const AF_HYPERV: u16 = 34;
/// Raw byte-stream protocol for Hyper-V sockets (`HV_PROTOCOL_RAW`).
#[cfg(windows)]
const HV_PROTOCOL_RAW: i32 = 1;
/// Listen queue depth for incoming host connections.
#[cfg(windows)]
const BACKLOG: i32 = 16;
/// Fixed vsock service port exposed by `guesthouse-vmm` as `hv-agent.sock`.
pub(super) const SERVICE_PORT: u32 = 8765;

/// Binary layout matching Win32 `GUID` (16 bytes, little-endian first three fields).
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct HvGuid {
    pub(super) data1: u32,
    pub(super) data2: u16,
    pub(super) data3: u16,
    pub(super) data4: [u8; 8],
}

/// Wildcard partition ID (`00000000-0000-0000-0000-000000000000`) used when binding.
pub(super) const HV_GUID_ZERO: HvGuid = HvGuid { data1: 0, data2: 0, data3: 0, data4: [0; 8] };

/// Host partition ID (`a42e7cda-d03f-480c-9cc2-a4de20abb878`), the only peer accepted.
pub(super) const HV_GUID_PARENT: HvGuid = HvGuid {
    data1: 0xa42e_7cda,
    data2: 0xd03f,
    data3: 0x480c,
    data4: [0x9c, 0xc2, 0xa4, 0xde, 0x20, 0xab, 0xb8, 0x78],
};

/// Encodes a vsock port number as its Hyper-V socket service GUID (`<port>-facb-11e6-bd58-64006a7986d3`).
pub(super) const fn port_service(port: u32) -> HvGuid {
    HvGuid {
        data1: port,
        data2: 0xFACB,
        data3: 0x11E6,
        data4: [0xBD, 0x58, 0x64, 0x00, 0x6A, 0x79, 0x86, 0xD3],
    }
}

/// Service GUID for the guest agent (`0000223d-facb-11e6-bd58-64006a7986d3`).
pub(super) const SERVICE_GUID: HvGuid = port_service(SERVICE_PORT);

/// Wire layout matching Win32 `SOCKADDR_HV` (36 bytes).
#[repr(C)]
pub(super) struct SockaddrHv {
    pub(super) family: u16,
    pub(super) reserved: u16,
    pub(super) vm_id: HvGuid,
    pub(super) service_id: HvGuid,
}

const _: () = assert!(size_of::<SockaddrHv>() == 36);

/// Returns whether a peer address returned by `accept` is a complete `AF_HYPERV` address from the
/// host partition (`HV_GUID_PARENT`).
pub(super) fn is_parent_peer(addr: &SockaddrHv, len: i32) -> bool {
    len >= size_of::<SockaddrHv>() as i32 && addr.family == AF_HYPERV && addr.vm_id == HV_GUID_PARENT
}

#[cfg(windows)]
mod platform {
    use super::{
        AF_HYPERV, BACKLOG, HV_GUID_ZERO, HV_PROTOCOL_RAW, SERVICE_GUID, SockaddrHv, is_parent_peer,
    };
    use crate::agent::door::SealedEntry;
    use std::net::TcpStream;
    use std::os::windows::io::{FromRawSocket, RawSocket};
    use std::ptr;
    use std::sync::OnceLock;
    use std::thread;
    use std::time::Duration;
    use windows_sys::Win32::Networking::WinSock::{
        INVALID_SOCKET, SOCK_STREAM, SOCKADDR, SOCKET, SOCKET_ERROR, WSA_FLAG_NO_HANDLE_INHERIT,
        WSA_FLAG_OVERLAPPED, WSADATA, WSASocketW, WSAStartup, accept, bind, closesocket, listen,
    };

    const RETRY_PAUSE: Duration = Duration::from_secs(5);

    fn start_winsock() -> bool {
        static STARTED: OnceLock<i32> = OnceLock::new();
        *STARTED.get_or_init(|| {
            // SAFETY: `WSAStartup` writes into our valid `WSADATA` buffer and stays active for the
            // lifetime of the process.
            let mut data: WSADATA = unsafe { std::mem::zeroed() };
            unsafe { WSAStartup(0x0202, &mut data) }
        }) == 0
    }

    fn open_listener() -> Option<SOCKET> {
        if !start_winsock() {
            return None;
        }
        // SAFETY: creates a non-inheritable overlapped `AF_HYPERV` stream socket, binds it to our
        // 36-byte `SockaddrHv` (`HV_GUID_ZERO`, `SERVICE_GUID`), and puts it in listening state.
        // Any error closes the socket before returning `None`.
        unsafe {
            let raw = WSASocketW(
                i32::from(AF_HYPERV),
                SOCK_STREAM,
                HV_PROTOCOL_RAW,
                ptr::null(),
                0,
                WSA_FLAG_OVERLAPPED | WSA_FLAG_NO_HANDLE_INHERIT,
            );
            if raw == INVALID_SOCKET {
                return None;
            }
            let address =
                SockaddrHv { family: AF_HYPERV, reserved: 0, vm_id: HV_GUID_ZERO, service_id: SERVICE_GUID };
            if bind(raw, (&raw const address).cast::<SOCKADDR>(), size_of::<SockaddrHv>() as i32)
                == SOCKET_ERROR
                || listen(raw, BACKLOG) == SOCKET_ERROR
            {
                closesocket(raw);
                return None;
            }
            Some(raw)
        }
    }

    /// Starts the background `AF_HYPERV` accept loop, feeding verified host connections into
    /// `entry` on the sealed-only path.
    pub(in crate::agent) fn serve(entry: SealedEntry) {
        let _ = thread::Builder::new().spawn(move || {
            while !entry.is_closed() {
                let Some(listener) = open_listener() else {
                    thread::sleep(RETRY_PAUSE);
                    continue;
                };
                while !entry.is_closed() {
                    let mut peer =
                        SockaddrHv { family: 0, reserved: 0, vm_id: HV_GUID_ZERO, service_id: HV_GUID_ZERO };
                    let mut peer_len = size_of::<SockaddrHv>() as i32;
                    // SAFETY: `listener` is our open listening socket; `peer` holds `peer_len`
                    // writable bytes for the kernel to fill with the remote `SOCKADDR_HV`.
                    let accepted =
                        unsafe { accept(listener, (&raw mut peer).cast::<SOCKADDR>(), &mut peer_len) };
                    if accepted == INVALID_SOCKET {
                        break;
                    }
                    if !is_parent_peer(&peer, peer_len) || entry.is_closed() {
                        // SAFETY: `accepted` is a fresh socket handle owned exclusively here.
                        unsafe { closesocket(accepted) };
                        continue;
                    }
                    // SAFETY: `accepted` is a newly accepted, exclusively owned stream socket;
                    // `TcpStream` takes ownership and closes it on drop. `let_in` also clears
                    // handle inheritance with `keep_from_children`.
                    let stream = unsafe { TcpStream::from_raw_socket(accepted as RawSocket) };
                    entry.accept(stream);
                }
                // SAFETY: `listener` is owned by this loop iteration and closed before retrying.
                unsafe { closesocket(listener) };
                if !entry.is_closed() {
                    thread::sleep(RETRY_PAUSE);
                }
            }
        });
    }
}

#[cfg(windows)]
pub(super) use platform::serve;
