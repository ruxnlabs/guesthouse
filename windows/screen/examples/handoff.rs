//! Tries handing a Hyper-V socket from an elevated process to a cut-down one, as the service would
//! to the viewer helper (a medium-integrity process may not connect to a VM's socket itself:
//! measured, 10013). Two halves, which meet through files:
//!
//! - `handoff take FOLDER`, in the cut-down process: writes its process ID to FOLDER\pid.txt, waits
//!   for FOLDER\info.bin, makes the socket from it and reads what the guest sends.
//! - `handoff give VM-RUNTIME-GUID PORT FOLDER`, elevated: connects to the guest's port, waits for
//!   pid.txt, duplicates the socket for that process (`WSADuplicateSocketW`) into info.bin.

#[cfg(windows)]
fn main() -> std::process::ExitCode {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    let result = match arguments.first().map(String::as_str) {
        Some("give") if arguments.len() == 4 => hand::give(&arguments[1], &arguments[2], &arguments[3]),
        Some("take") if arguments.len() == 2 => hand::take(&arguments[1]),
        _ => Err("usage: handoff give VM-GUID PORT FOLDER | handoff take FOLDER".into()),
    };
    match result {
        Ok(said) => {
            println!("{said}");
            std::process::ExitCode::SUCCESS
        }
        Err(error) => {
            println!("failed: {error}");
            std::process::ExitCode::FAILURE
        }
    }
}

#[cfg(windows)]
mod hand {
    use std::path::Path;
    use std::time::{Duration, Instant};
    use windows::Win32::Networking::WinSock::{
        INVALID_SOCKET, SEND_RECV_FLAGS, SOCK_STREAM, SOCKADDR, SOCKET, SOCKET_ERROR, WSA_FLAG_OVERLAPPED,
        WSADATA, WSADuplicateSocketW, WSAGetLastError, WSAPROTOCOL_INFOW, WSASocketW, WSAStartup,
        closesocket, connect, recv, socket,
    };
    use windows::core::GUID;

    const AF_HYPERV: u16 = 34;
    const HV_PROTOCOL_RAW: i32 = 1;

    #[repr(C)]
    struct SockaddrHv {
        family: u16,
        reserved: u16,
        vm_id: GUID,
        service_id: GUID,
    }

    fn start() -> Result<(), String> {
        let mut data = WSADATA::default();
        // SAFETY: fills the struct given.
        let result = unsafe { WSAStartup(0x0202, &mut data) };
        if result == 0 { Ok(()) } else { Err(format!("WSAStartup {result}")) }
    }

    fn wait_for(path: &Path) -> Result<Vec<u8>, String> {
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(60) {
            if let Ok(bytes) = std::fs::read(path)
                && !bytes.is_empty()
            {
                return Ok(bytes);
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        Err(format!("{} never came", path.display()))
    }

    pub fn give(vm: &str, port: &str, folder: &str) -> Result<String, String> {
        start()?;
        let vm = GUID::try_from(vm.trim_matches(['{', '}'])).map_err(|error| error.to_string())?;
        let port: u32 = port.parse().map_err(|_| "a port number")?;
        // SAFETY: a new socket, connected and duplicated, closed at the end.
        unsafe {
            let raw = socket(i32::from(AF_HYPERV), SOCK_STREAM, HV_PROTOCOL_RAW)
                .map_err(|error| error.to_string())?;
            let address = SockaddrHv {
                family: AF_HYPERV,
                reserved: 0,
                vm_id: vm,
                service_id: GUID::from_values(
                    port,
                    0xFACB,
                    0x11E6,
                    [0xBD, 0x58, 0x64, 0x00, 0x6A, 0x79, 0x86, 0xD3],
                ),
            };
            if connect(raw, (&raw const address).cast::<SOCKADDR>(), size_of::<SockaddrHv>() as i32)
                == SOCKET_ERROR
            {
                return Err(format!("connect: {:?}", WSAGetLastError()));
            }
            let pid_text =
                String::from_utf8_lossy(&wait_for(&Path::new(folder).join("pid.txt"))?).trim().to_string();
            let pid: u32 = pid_text.parse().map_err(|_| format!("pid.txt says {pid_text}"))?;
            let mut info = WSAPROTOCOL_INFOW::default();
            if WSADuplicateSocketW(raw, pid, &mut info) != 0 {
                return Err(format!("WSADuplicateSocketW: {:?}", WSAGetLastError()));
            }
            let bytes =
                std::slice::from_raw_parts((&raw const info).cast::<u8>(), size_of::<WSAPROTOCOL_INFOW>());
            std::fs::write(Path::new(folder).join("info.bin"), bytes).map_err(|error| error.to_string())?;
            // Kept open a moment so the other side's copy is made before this one goes.
            std::thread::sleep(Duration::from_secs(3));
            let _ = closesocket(raw);
            Ok(format!("connected to port {port} and handed the socket to process {pid}"))
        }
    }

    pub fn take(folder: &str) -> Result<String, String> {
        start()?;
        let folder = Path::new(folder);
        let _ = std::fs::remove_file(folder.join("info.bin"));
        std::fs::write(folder.join("pid.txt"), std::process::id().to_string())
            .map_err(|error| error.to_string())?;
        let bytes = wait_for(&folder.join("info.bin"))?;
        if bytes.len() != size_of::<WSAPROTOCOL_INFOW>() {
            return Err("info.bin is the wrong size".into());
        }
        // SAFETY: the protocol information the other side wrote for this process; the socket is
        // read from and closed.
        unsafe {
            let info = std::ptr::read_unaligned(bytes.as_ptr().cast::<WSAPROTOCOL_INFOW>());
            let made: SOCKET = WSASocketW(
                info.iAddressFamily,
                info.iSocketType,
                info.iProtocol,
                Some(&info),
                0,
                WSA_FLAG_OVERLAPPED,
            )
            .map_err(|error| format!("WSASocketW: {error}"))?;
            if made == INVALID_SOCKET {
                return Err(format!("WSASocketW: {:?}", WSAGetLastError()));
            }
            let mut buffer = [0u8; 4096];
            let read = recv(made, &mut buffer, SEND_RECV_FLAGS(0));
            let _ = closesocket(made);
            if read == SOCKET_ERROR {
                return Err(format!("recv: {:?}", WSAGetLastError()));
            }
            Ok(format!(
                "made the socket in process {} and read {read} bytes, starting {:02x?}",
                std::process::id(),
                &buffer[..(read as usize).min(12)]
            ))
        }
    }
}

#[cfg(not(windows))]
fn main() {
    eprintln!("handoff runs on a Windows host");
}
