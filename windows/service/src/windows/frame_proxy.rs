//! Proxies `--frame-sock` between a jailed `guesthouse-vmm` and a viewer process so that
//! `Packet::GpuHandles` carrying `DxgkSharedResource` NT handles can be verified and duplicated
//! into the viewer with read-only access (`DXGI_SHARED_RESOURCE_READ`).
//!
//! All other packets (`FrameMemory` offsets, cursor images, input/mode) pass straight through.

use std::io;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsHandle, BorrowedHandle, FromRawHandle, OwnedHandle};
use std::path::Path;
use std::ptr::null_mut;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use guesthouse_frames_core::wire::{Handles, Packet, Reassembly};
use guesthouse_gpupv::handles::{copied_from, given_to, take_back, type_of};
use guesthouse_hcs::handles::{Rights, give};
use guesthouse_hcs::serial::{SerialPort, Server};
use windows_sys::Win32::Foundation::{INVALID_HANDLE_VALUE, LocalFree};
use windows_sys::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows_sys::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED, PIPE_ACCESS_DUPLEX,
};
use windows_sys::Win32::System::Pipes::{
    CreateNamedPipeW, PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_WAIT,
};
use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_DUP_HANDLE};

/// `DXGI_SHARED_RESOURCE_READ`: viewers may sample GPU textures without modifying them.
const ONLY_READ: u32 = 0x8000_0000;
const PIPE_SDDL: &str = "D:P(A;;GA;;;SY)(A;;GA;;;OW)";
const PIPE_BUFFER: u32 = 64 * 1024;
const OPEN_PATIENCE: Duration = Duration::from_secs(2);
const WRITE_PATIENCE: Duration = Duration::from_secs(5);
const GONE: [i32; 3] = [109, 232, 233];

static COUNTER: AtomicU64 = AtomicU64::new(1);

/// Starts the per-viewer frame proxy and returns the client pipe handle duplicated into `viewer_pid`.
pub(super) fn start(vmm_pid: u32, viewer_pid: u32, vmm_frames: SerialPort) -> io::Result<u64> {
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let name = format!(r"\\.\pipe\guesthouse-frame-{}-{seq}", std::process::id());
    let server_handle = create_pipe(&name)?;
    let client =
        SerialPort::open_by(&name, &[Server::Process(std::process::id())], Instant::now() + OPEN_PATIENCE)
            .map_err(|e| io::Error::other(format!("open frame proxy pipe: {e}")))?;
    // SAFETY: `CreateNamedPipeW` returned a fresh handle owned exclusively here.
    let server = SerialPort::from_opened(server_handle);
    let viewer_handle = give(client.as_handle(), viewer_pid, Rights::Same)?;
    drop(client);

    let vmm_rx = Arc::new(vmm_frames);
    let vmm_tx = Arc::clone(&vmm_rx);
    let srv_rx = Arc::new(server);
    let srv_tx = Arc::clone(&srv_rx);

    thread::Builder::new().name("frame-proxy-out".into()).spawn(move || forward_raw(srv_rx, vmm_tx))?;
    thread::Builder::new().name("frame-proxy-in".into()).spawn(move || {
        let _ = forward_packets(vmm_pid, viewer_pid, vmm_rx, srv_tx);
    })?;
    Ok(viewer_handle)
}

fn create_pipe(name: &str) -> io::Result<OwnedHandle> {
    let wide_name: Vec<u16> = Path::new(name).as_os_str().encode_wide().chain([0]).collect();
    let wide_sddl: Vec<u16> = PIPE_SDDL.encode_utf16().chain([0]).collect();
    let mut sd: PSECURITY_DESCRIPTOR = null_mut();
    // SAFETY: valid NUL-terminated SDDL string; freed via `LocalFree` before return.
    let ok = unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            wide_sddl.as_ptr(),
            SDDL_REVISION_1,
            &raw mut sd,
            null_mut(),
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    let sa = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: sd,
        bInheritHandle: 0,
    };
    // SAFETY: `sa` and `wide_name` live across the call; `sd` is freed immediately after.
    let handle = unsafe {
        let h = CreateNamedPipeW(
            wide_name.as_ptr(),
            PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED | FILE_FLAG_FIRST_PIPE_INSTANCE,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            1,
            PIPE_BUFFER,
            PIPE_BUFFER,
            0,
            &sa,
        );
        LocalFree(sd.cast());
        h
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: newly created overlapped pipe handle owned solely here; `SerialPort::open_by` connects it next.
    Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
}

fn forward_raw(from: Arc<SerialPort>, to: Arc<SerialPort>) {
    let mut buf = [0u8; 8192];
    loop {
        match from.read(&mut buf) {
            Ok(0) | Err(_) => return,
            Ok(n) => {
                if to.write_all_until(&buf[..n], Instant::now() + WRITE_PATIENCE).is_err() {
                    return;
                }
            }
        }
    }
}

fn open_dup(pid: u32) -> io::Result<OwnedHandle> {
    // SAFETY: plain OpenProcess with `PROCESS_DUP_HANDLE` only.
    let raw = unsafe { OpenProcess(PROCESS_DUP_HANDLE, 0, pid) };
    if raw.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: unique process handle owned here.
    Ok(unsafe { OwnedHandle::from_raw_handle(raw) })
}

fn dup_gpu_handles(
    vmm_proc: BorrowedHandle<'_>,
    viewer_proc: BorrowedHandle<'_>,
    handles: &[u64],
) -> io::Result<Vec<u64>> {
    let mut out = Vec::with_capacity(handles.len());
    for &raw in handles {
        let copied = match copied_from(vmm_proc, raw) {
            Ok(h) => h,
            Err(e) => {
                for h in &out {
                    take_back(viewer_proc, *h);
                }
                return Err(e);
            }
        };
        let kind = match type_of(copied.as_handle()) {
            Ok(k) => k,
            Err(e) => {
                for h in &out {
                    take_back(viewer_proc, *h);
                }
                return Err(e);
            }
        };
        if kind != "DxgkSharedResource" {
            for h in &out {
                take_back(viewer_proc, *h);
            }
            return Err(io::Error::other(format!("refused non-texture handle of type {kind}")));
        }
        match given_to(viewer_proc, copied.as_handle(), Some(ONLY_READ)) {
            Ok(h) => out.push(h),
            Err(e) => {
                for h in &out {
                    take_back(viewer_proc, *h);
                }
                return Err(e);
            }
        }
    }
    Ok(out)
}

fn forward_packets(
    vmm_pid: u32,
    viewer_pid: u32,
    from: Arc<SerialPort>,
    to: Arc<SerialPort>,
) -> io::Result<()> {
    let mut incoming = Reassembly::default();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let read = match from.read(&mut buf) {
            Ok(0) => return Ok(()),
            Ok(n) => n,
            Err(e) => return Err(e),
        };
        incoming.feed(&buf[..read]);
        while let Some(packet) = incoming.take().map_err(io::Error::other)? {
            let out_packet = match packet {
                Packet::GpuHandles(Handles { generation, handles }) => {
                    let vmm_proc = open_dup(vmm_pid)?;
                    let viewer_proc = open_dup(viewer_pid)?;
                    let duplicated =
                        dup_gpu_handles(vmm_proc.as_handle(), viewer_proc.as_handle(), &handles)?;
                    Packet::GpuHandles(Handles { generation, handles: duplicated })
                }
                other => other,
            };
            let bytes = out_packet.encode();
            match to.write_all_until(&bytes, Instant::now() + WRITE_PATIENCE) {
                Ok(()) => {}
                Err(e) if e.raw_os_error().is_some_and(|c| GONE.contains(&c)) => return Ok(()),
                Err(e) => return Err(e),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use guesthouse_frames_core::{Message, Ring};
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::Foundation::{GENERIC_ALL, HANDLE};
    use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_WARP;
    use windows::Win32::Graphics::Direct3D11::{
        D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
        D3D11_RESOURCE_MISC_SHARED, D3D11_RESOURCE_MISC_SHARED_NTHANDLE, D3D11_SDK_VERSION,
        D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11CreateDevice, ID3D11Device, ID3D11Device1,
        ID3D11Texture2D,
    };
    use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
    use windows::Win32::Graphics::Dxgi::IDXGIResource1;
    use windows::core::Interface;
    use windows_sys::Win32::System::Threading::CreateEventW;

    #[test]
    fn gpu_handle_proxy_rejects_non_texture_handles() {
        // SAFETY: creates a plain anonymous event owned here.
        let event = unsafe {
            let h = CreateEventW(std::ptr::null(), 0, 0, std::ptr::null());
            assert!(!h.is_null());
            OwnedHandle::from_raw_handle(h)
        };
        let me = open_dup(std::process::id()).unwrap();
        let raw = event.as_raw_handle() as u64;
        let err = dup_gpu_handles(me.as_handle(), me.as_handle(), &[raw]).unwrap_err();
        assert!(err.to_string().contains("Event"), "{err}");
    }

    #[test]
    fn gpu_handle_proxy_forwards_regular_packets_unchanged() {
        let pkt = Packet::Message(Message::Ring(Ring { generation: 1, slots: 3, size: 1024 }));
        let mut reassembly = Reassembly::default();
        reassembly.feed(&pkt.encode());
        assert_eq!(reassembly.take().unwrap(), Some(pkt));
    }

    #[test]
    fn gpu_handle_proxy_round_trips_ring_and_gpu_handles_over_pipe() {
        let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
        let pipe_name = format!(r"\\.\pipe\guesthouse-proxy-test-{}-{seq}", std::process::id());
        let srv_handle = create_pipe(&pipe_name).unwrap();
        let vmm_client = SerialPort::open_by(
            &pipe_name,
            &[Server::Process(std::process::id())],
            Instant::now() + OPEN_PATIENCE,
        )
        .unwrap();
        let vmm_server = SerialPort::from_opened(srv_handle);

        let me = std::process::id();
        let viewer_raw = start(me, me, vmm_client).unwrap();
        // SAFETY: unique handle returned by `start` for this process.
        let viewer = SerialPort::from_opened(unsafe { OwnedHandle::from_raw_handle(viewer_raw as _) });

        let (tex_handle, device, _tex) = make_warp_shared_texture();
        let raw_tex = tex_handle.as_raw_handle() as u64;
        let ring_pkt = Packet::Message(Message::Ring(Ring { generation: 9, slots: 1, size: 64 }));
        let handles_pkt = Packet::GpuHandles(Handles { generation: 9, handles: vec![raw_tex] });
        let mut payload = ring_pkt.encode();
        payload.extend(handles_pkt.encode());
        vmm_server.write_all_until(&payload, Instant::now() + WRITE_PATIENCE).unwrap();

        let mut reassembly = Reassembly::default();
        let mut buf = [0u8; 4096];
        let mut got = Vec::new();
        while got.len() < 2 {
            let n = viewer.read(&mut buf).unwrap();
            assert!(n > 0);
            reassembly.feed(&buf[..n]);
            while let Some(pkt) = reassembly.take().unwrap() {
                got.push(pkt);
            }
        }
        assert_eq!(got[0], ring_pkt);
        let Packet::GpuHandles(Handles { generation: 9, handles }) = &got[1] else {
            panic!("expected GpuHandles, got {:?}", got[1]);
        };
        assert_eq!(handles.len(), 1);
        // SAFETY: unique duplicated handle owned solely by this test.
        let dup = unsafe { OwnedHandle::from_raw_handle(handles[0] as _) };
        assert_eq!(type_of(dup.as_handle()).unwrap(), "DxgkSharedResource");
        // Verify D3D11 can open the duplicated read-only handle.
        let device1: ID3D11Device1 = device.cast().unwrap();
        // SAFETY: opens the verified shared texture handle.
        let opened: ID3D11Texture2D =
            unsafe { device1.OpenSharedResource1(HANDLE(dup.as_raw_handle())) }.unwrap();
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: reads description of valid texture.
        unsafe { opened.GetDesc(&mut desc) };
        assert_eq!((desc.Width, desc.Height), (4, 4));
    }

    fn make_warp_shared_texture() -> (OwnedHandle, ID3D11Device, ID3D11Texture2D) {
        // SAFETY: WARP D3D11 device + shared 4x4 BGRA texture owned solely by this test.
        unsafe {
            let mut device = None;
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_WARP,
                Default::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                None,
            )
            .unwrap();
            let device = device.unwrap();
            let desc = D3D11_TEXTURE2D_DESC {
                Width: 4,
                Height: 4,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
                CPUAccessFlags: 0,
                MiscFlags: (D3D11_RESOURCE_MISC_SHARED.0 | D3D11_RESOURCE_MISC_SHARED_NTHANDLE.0) as u32,
            };
            let mut tex = None;
            device.CreateTexture2D(&desc, None, Some(&mut tex)).unwrap();
            let tex = tex.unwrap();
            let res: IDXGIResource1 = tex.cast().unwrap();
            let h = res.CreateSharedHandle(None, GENERIC_ALL.0, None).unwrap();
            (OwnedHandle::from_raw_handle(h.0), device, tex)
        }
    }
}
