//! Headless local screen and input server for `guesthouse-viewer.exe --mcp-pipe <PIPE>`.
//! Serves `guesthouse_mcp_core::wire::serve_stdio` over a per-session named pipe restricted to
//! SYSTEM and the current user, using on-demand D3D11 staging readback (never touching the live
//! viewer's copy-free frame path).

use std::fs::File;
use std::io::BufReader;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::time::{Duration, Instant};

use guesthouse_frames_core::guest_view::{Change, GuestView};
use guesthouse_frames_core::wire::{Mode, Packet};
use guesthouse_frames_core::{Format, Frame};
use guesthouse_mcp_core::encode::{EncodeOptions, EncodedImage, FrameView, PixelFormat, encode_screenshot};
use guesthouse_mcp_core::keys::{EvdevStep, to_evdev};
use guesthouse_mcp_core::wire::{
    CapturedFrame, InputAsk, LocalScreenBackend, ResizeAsk, RpcError, ScreenshotAsk, serve_stdio,
};
use serde_json::{Value, json};
use windows::Win32::Foundation::{
    CloseHandle, ERROR_PIPE_CONNECTED, HANDLE, HLOCAL, INVALID_HANDLE_VALUE, LocalFree,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CPU_ACCESS_READ, D3D11_MAP_READ, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_TYPELESS, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_B8G8R8A8_UNORM_SRGB,
    DXGI_FORMAT_B8G8R8X8_TYPELESS, DXGI_FORMAT_B8G8R8X8_UNORM, DXGI_FORMAT_B8G8R8X8_UNORM_SRGB,
    DXGI_FORMAT_R8G8B8A8_TYPELESS, DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_FORMAT_R8G8B8A8_UNORM_SRGB,
    DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_FORMAT_R16G16B16A16_TYPELESS,
};
use windows::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
use windows::Win32::Storage::FileSystem::{
    FILE_FLAG_FIRST_PIPE_INSTANCE, FlushFileBuffers, PIPE_ACCESS_DUPLEX,
};
use windows::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE,
    PIPE_WAIT,
};
use windows::Win32::System::Threading::{CreateEventW, INFINITE, SetEvent, WaitForMultipleObjects};
use windows::core::PCWSTR;

use crate::d3d::Device;
use crate::guest_slots::HeadlessSlots;
use crate::handed::{self, Later};
use crate::link::Link;
use crate::viewer::{Connection, Report};

const PIPE_BUFFER: u32 = 256 * 1024;
const PIPE_SDDL: &str = "D:P(A;;GA;;;SY)(A;;GA;;;OW)";
const DEFAULT_WIDTH: u32 = 1280;
const DEFAULT_HEIGHT: u32 = 800;
const DEFAULT_REFRESH_MHZ: u32 = 60_000;
const FIRST_FRAME_TIMEOUT: Duration = Duration::from_secs(5);

struct Wake(HANDLE);
// SAFETY: Win32 event handles can be signaled and closed from any thread.
unsafe impl Send for Wake {}
unsafe impl Sync for Wake {}
impl Drop for Wake {
    fn drop(&mut self) {
        // SAFETY: owned event handle.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

enum PumpCmd {
    Screenshot { ask: ScreenshotAsk, reply: SyncSender<Result<CapturedFrame, RpcError>> },
    Input { ask: InputAsk, reply: SyncSender<Result<usize, RpcError>> },
    Resize { ask: ResizeAsk, reply: SyncSender<Result<(u32, u32), RpcError>> },
    Status { reply: SyncSender<Result<Value, RpcError>> },
    Stop,
}

/// Copies a GPU `ID3D11Texture2D` to a staging buffer on `device`, maps it, and encodes PNG/JPEG.
pub fn readback_texture(
    device: &Device,
    texture: &ID3D11Texture2D,
    req_format: &str,
    quality: u8,
    max_width: Option<u32>,
) -> Result<EncodedImage, String> {
    // SAFETY: COM calls on valid D3D11 device/context/texture; mapped memory is unmapped before return.
    unsafe {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        texture.GetDesc(&mut desc);
        let fmt = pixel_format(desc.Format)?;
        let staging_desc = D3D11_TEXTURE2D_DESC {
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
            ..desc
        };
        let mut staging: Option<ID3D11Texture2D> = None;
        device
            .device
            .CreateTexture2D(&staging_desc, None, Some(&mut staging))
            .map_err(|e| format!("create staging texture: {e}"))?;
        let staging = staging.ok_or("CreateTexture2D returned None")?;
        device.context.CopyResource(&staging, texture);
        let mut mapped = Default::default();
        device
            .context
            .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
            .map_err(|e| format!("map staging texture: {e}"))?;
        let stride = mapped.RowPitch as usize;
        let len = stride * desc.Height as usize;
        let bytes = std::slice::from_raw_parts(mapped.pData.cast::<u8>(), len);
        let res = encode_screenshot(
            FrameView { pixels: bytes, width: desc.Width, height: desc.Height, stride, format: fmt },
            EncodeOptions { format: req_format, quality, max_width },
        );
        device.context.Unmap(&staging, 0);
        res
    }
}

fn pixel_format(fmt: DXGI_FORMAT) -> Result<PixelFormat, String> {
    match fmt {
        DXGI_FORMAT_B8G8R8A8_UNORM | DXGI_FORMAT_B8G8R8A8_UNORM_SRGB | DXGI_FORMAT_B8G8R8A8_TYPELESS => {
            Ok(PixelFormat::Bgra8)
        }
        DXGI_FORMAT_B8G8R8X8_UNORM | DXGI_FORMAT_B8G8R8X8_UNORM_SRGB | DXGI_FORMAT_B8G8R8X8_TYPELESS => {
            Ok(PixelFormat::Bgrx8)
        }
        DXGI_FORMAT_R8G8B8A8_UNORM | DXGI_FORMAT_R8G8B8A8_UNORM_SRGB | DXGI_FORMAT_R8G8B8A8_TYPELESS => {
            Ok(PixelFormat::Rgba8)
        }
        DXGI_FORMAT_R16G16B16A16_FLOAT | DXGI_FORMAT_R16G16B16A16_TYPELESS => Ok(PixelFormat::Rgba16F),
        other => Err(format!("unsupported DXGI format {} for screenshot", other.0)),
    }
}

/// Runs the headless named-pipe server for `pipe_name` until the client disconnects.
pub fn run(vm: u128, connection: Connection, pipe_name: &str, report: Report) -> Result<(), String> {
    let pipe = create_restricted_pipe(pipe_name)?;
    let device = Device::on_largest_card().map_err(|e| format!("d3d11: {e}"))?;
    report(&format!("mcp-pipe on {} ({pipe_name})", device.adapter));

    let event = unsafe { CreateEventW(None, false, false, None) }.map_err(|e| e.to_string())?;
    let wake = std::sync::Arc::new(Wake(event));
    let (cmd_tx, cmd_rx) = mpsc::sync_channel::<PumpCmd>(16);

    let pump_wake = std::sync::Arc::clone(&wake);
    let pump = std::thread::Builder::new()
        .name("mcp frame pump".into())
        .spawn(move || run_pump(vm, device, connection, cmd_rx, pump_wake))
        .map_err(|e| e.to_string())?;

    // Wait for one MCP client on the pipe.
    // SAFETY: `pipe` is a valid named pipe handle created above.
    let connected = unsafe { ConnectNamedPipe(HANDLE(pipe.as_raw_handle()), None) }.is_ok()
        || std::io::Error::last_os_error().raw_os_error() == Some(ERROR_PIPE_CONNECTED.0 as i32);
    if !connected {
        let _ = cmd_tx.send(PumpCmd::Stop);
        let _ = unsafe { SetEvent(wake.0) };
        let _ = pump.join();
        return Err(format!("ConnectNamedPipe {pipe_name} failed: {}", std::io::Error::last_os_error()));
    }

    let file = File::from(pipe);
    let mut backend = PipeBackend { tx: cmd_tx.clone(), wake: std::sync::Arc::clone(&wake) };
    let res = serve_stdio(&mut backend, BufReader::new(&file), &file);
    // SAFETY: flush outbound responses before closing the pipe handle.
    let _ = unsafe { FlushFileBuffers(HANDLE(file.as_raw_handle())) };
    let _ = cmd_tx.send(PumpCmd::Stop);
    let _ = unsafe { SetEvent(wake.0) };
    let _ = pump.join();
    res.map_err(|e| format!("mcp-pipe io: {e}"))
}

/// Grabs one frame from `connection` without opening a window and atomically writes the preview JPEG.
pub fn snapshot_once(
    vm: u128,
    connection: Connection,
    name: &str,
    folder: &std::path::Path,
    report: Report,
) -> Result<(), String> {
    if crate::preview::live_viewer_window_open(name) {
        report("preview snapshot skipped: live viewer window is already open");
        return Ok(());
    }
    let device = Device::on_largest_card().map_err(|e| format!("d3d11: {e}"))?;
    report(&format!("snapshot on {}", device.adapter));
    let asked =
        Mode { width: DEFAULT_WIDTH, height: DEFAULT_HEIGHT, refresh_millihertz: DEFAULT_REFRESH_MHZ };
    let mut state = PumpState {
        vm,
        device,
        link: connection.screen,
        helper: connection.helper,
        later: connection.later,
        view: new_guest_view(asked),
        asked,
        pictures: Vec::new(),
        guest_slots: None,
        current: None,
        frame_number: 0,
        pending_shot: None,
    };
    let _ = flush_outgoing(&mut state);

    let ask = ScreenshotAsk {
        format: "jpeg".into(),
        quality: 85,
        max_width: Some(1280),
        out_path: None,
    };
    let deadline = Instant::now() + Duration::from_secs(4);
    while Instant::now() < deadline {
        drain_later(&mut state);
        drain_packets(&mut state);
        if let Some(frame) = state.view.next_frame() {
            if let Some(prev) = state.current.replace(frame) {
                release_frame(&mut state, prev);
            }
            state.frame_number = state.frame_number.wrapping_add(1);
        }
        let _ = flush_outgoing(&mut state);

        if state.current.is_some()
            && let Ok(captured) = capture_current(&mut state, &ask)
        {
            crate::preview::write_atomic(folder, name, &captured.image.bytes)
                .map_err(|e| format!("writing preview: {e}"))?;
            report(&format!("saved {} byte preview", captured.image.bytes.len()));
            if let Some(cur) = state.current.take() {
                release_frame(&mut state, cur);
            }
            let _ = flush_outgoing(&mut state);
            return Ok(());
        }

        let wait_ms = deadline.saturating_duration_since(Instant::now()).as_millis().min(50) as u32;
        let mut events = Vec::new();
        events.extend(state.link.as_ref().map(Link::arrived));
        events.extend(state.later.as_ref().map(Later::arrived));
        if events.is_empty() {
            std::thread::sleep(Duration::from_millis(u64::from(wait_ms)));
        } else {
            // SAFETY: valid event handles owned by `link` and `later`.
            unsafe { WaitForMultipleObjects(&events, false, wait_ms) };
        }
    }
    Err("timed out waiting for a preview frame".into())
}

struct PipeBackend {
    tx: SyncSender<PumpCmd>,
    wake: std::sync::Arc<Wake>,
}

impl PipeBackend {
    fn ask<T>(&self, build: impl FnOnce(SyncSender<Result<T, RpcError>>) -> PumpCmd) -> Result<T, RpcError> {
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        self.tx.send(build(reply_tx)).map_err(|_| RpcError::transport("frame pump stopped"))?;
        // SAFETY: event handle stays open while `self.wake` lives.
        let _ = unsafe { SetEvent(self.wake.0) };
        reply_rx.recv().map_err(|_| RpcError::transport("frame pump dropped request"))?
    }
}

impl LocalScreenBackend for PipeBackend {
    fn screenshot(&mut self, ask: ScreenshotAsk) -> Result<CapturedFrame, RpcError> {
        self.ask(|reply| PumpCmd::Screenshot { ask, reply })
    }

    fn input(&mut self, ask: InputAsk) -> Result<usize, RpcError> {
        self.ask(|reply| PumpCmd::Input { ask, reply })
    }

    fn resize(&mut self, ask: ResizeAsk) -> Result<(u32, u32), RpcError> {
        self.ask(|reply| PumpCmd::Resize { ask, reply })
    }

    fn status(&mut self) -> Result<Value, RpcError> {
        self.ask(|reply| PumpCmd::Status { reply })
    }
}

struct PendingShot {
    ask: ScreenshotAsk,
    reply: SyncSender<Result<CapturedFrame, RpcError>>,
    deadline: Instant,
}

struct PumpState {
    vm: u128,
    device: Device,
    link: Option<Link>,
    helper: Option<Link>,
    later: Option<Later>,
    view: GuestView,
    asked: Mode,
    pictures: Vec<Option<ID3D11Texture2D>>,
    guest_slots: Option<HeadlessSlots>,
    current: Option<Frame>,
    frame_number: u32,
    pending_shot: Option<PendingShot>,
}

fn new_guest_view(asked: Mode) -> GuestView {
    let xrgb = Format { fourcc: u32::from_le_bytes(*b"XR24"), modifier: 0 };
    let argb = Format { fourcc: u32::from_le_bytes(*b"AR24"), modifier: 0 };
    GuestView::new(vec![xrgb, argb], asked.refresh_millihertz.max(1), Some(asked))
}

fn run_pump(
    vm: u128,
    device: Device,
    connection: Connection,
    cmd_rx: Receiver<PumpCmd>,
    wake: std::sync::Arc<Wake>,
) {
    let asked =
        Mode { width: DEFAULT_WIDTH, height: DEFAULT_HEIGHT, refresh_millihertz: DEFAULT_REFRESH_MHZ };
    let mut state = PumpState {
        vm,
        device,
        link: connection.screen,
        helper: connection.helper,
        later: connection.later,
        view: new_guest_view(asked),
        asked,
        pictures: Vec::new(),
        guest_slots: None,
        current: None,
        frame_number: 0,
        pending_shot: None,
    };
    let _ = flush_outgoing(&mut state);

    loop {
        drain_later(&mut state);
        drain_packets(&mut state);
        if let Some(frame) = state.view.next_frame() {
            if let Some(prev) = state.current.replace(frame) {
                release_frame(&mut state, prev);
            }
            state.frame_number = state.frame_number.wrapping_add(1);
        }
        try_fulfill_pending_shot(&mut state);

        while let Ok(cmd) = cmd_rx.try_recv() {
            match cmd {
                PumpCmd::Stop => return,
                PumpCmd::Screenshot { ask, reply } => {
                    if state.current.is_some() {
                        let _ = reply.send(capture_current(&mut state, &ask));
                    } else {
                        state.pending_shot =
                            Some(PendingShot { ask, reply, deadline: Instant::now() + FIRST_FRAME_TIMEOUT });
                    }
                }
                PumpCmd::Input { ask, reply } => {
                    let _ = reply.send(send_input(&mut state, ask));
                }
                PumpCmd::Resize { ask, reply } => {
                    let _ = reply.send(send_resize(&mut state, ask));
                }
                PumpCmd::Status { reply } => {
                    let (w, h) = current_dimensions(&state);
                    let _ = reply.send(Ok(json!({
                        "connected": state.link.is_some(),
                        "has_helper": state.helper.is_some(),
                        "width": w,
                        "height": h,
                        "frame_number": state.frame_number,
                    })));
                }
            }
        }
        let _ = flush_outgoing(&mut state);

        let timeout = match &state.pending_shot {
            Some(shot) => shot.deadline.saturating_duration_since(Instant::now()).as_millis().min(50) as u32,
            None => INFINITE,
        };
        let mut events = vec![wake.0];
        events.extend(state.link.as_ref().map(Link::arrived));
        events.extend(state.later.as_ref().map(Later::arrived));
        // SAFETY: valid auto-reset event handles owned by `wake`, `link`, and `later`.
        unsafe { WaitForMultipleObjects(&events, false, timeout) };
    }
}

fn drain_later(state: &mut PumpState) {
    for record in state.later.as_ref().map(Later::take).unwrap_or_default() {
        let Ok(record) = record else { continue };
        if let Some(shared) = record.screen.filter(|_| state.link.is_none())
            && let Ok(screen) = handed::link(&shared)
        {
            state.link = Some(screen);
            state.view = new_guest_view(state.asked);
        }
        if let Some(shared) = record.helper.filter(|_| state.helper.is_none())
            && let Ok(session) = handed::link(&shared)
        {
            state.helper = Some(session);
            state.view.resize(state.asked);
        }
    }
}

fn drain_packets(state: &mut PumpState) {
    let packets = state.link.as_ref().map(Link::take).unwrap_or_default();
    for pkt in packets {
        let Ok(packet) = pkt else {
            state.link = None;
            break;
        };
        match state.view.take(packet) {
            Ok(Change::Buffers { handles, .. }) => {
                if let Some(prev) = state.current.take() {
                    release_frame(state, prev);
                }
                state.pictures = handles.iter().map(|h| state.device.open(*h).ok()).collect();
                if state.pictures.iter().all(Option::is_none)
                    && state.guest_slots.is_none()
                    && let Some(&first) = handles.first()
                    && let Some(other) = Device::on_card_opening(first, &state.device.adapter)
                {
                    state.device = other;
                    state.pictures = handles.iter().map(|h| state.device.open(*h).ok()).collect();
                }
            }
            Ok(Change::MakeSlots(wanted)) => {
                if let Some(prev) = state.current.take() {
                    release_frame(state, prev);
                }
                match HeadlessSlots::make(&state.device, state.vm, wanted) {
                    Ok((slots, handles)) => {
                        state.view.slots_made(wanted, handles);
                        state.guest_slots = Some(slots);
                    }
                    Err(_) if state.guest_slots.is_none() => {
                        for other in Device::other_cards(&state.device.adapter) {
                            if let Ok((slots, handles)) = HeadlessSlots::make(&other, state.vm, wanted) {
                                state.device = other;
                                state.view.slots_made(wanted, handles);
                                state.guest_slots = Some(slots);
                                break;
                            }
                        }
                    }
                    Err(_) => {}
                }
            }
            Ok(Change::NoPicture) => {
                if let Some(prev) = state.current.take() {
                    release_frame(state, prev);
                }
            }
            _ => {}
        }
    }
}

fn release_frame(state: &mut PumpState, frame: Frame) {
    if let Some(slots) = &mut state.guest_slots
        && slots.wanted.generation == frame.generation
    {
        slots.give_back(frame.slot);
    }
    state.view.shown(frame);
}

fn try_fulfill_pending_shot(state: &mut PumpState) {
    let ready = state.current.is_some();
    let expired = state.pending_shot.as_ref().is_some_and(|shot| Instant::now() >= shot.deadline);
    if !ready && !expired {
        return;
    }
    if let Some(PendingShot { ask, reply, .. }) = state.pending_shot.take() {
        let res = if ready {
            capture_current(state, &ask)
        } else {
            Err(RpcError::timeout("timed out waiting for guest frame"))
        };
        let _ = reply.send(res);
    }
}

fn capture_current(state: &mut PumpState, ask: &ScreenshotAsk) -> Result<CapturedFrame, RpcError> {
    let frame = state.current.ok_or_else(|| RpcError::timeout("no frame available yet"))?;
    let mine = state.guest_slots.as_ref().is_some_and(|s| s.wanted.generation == frame.generation);
    let started = Instant::now();
    let image = if mine {
        let slots = state.guest_slots.as_mut().ok_or_else(|| RpcError::transport("missing slots"))?;
        let tex = slots.take(frame.slot).ok_or_else(|| RpcError::timeout("guest still holds frame slot"))?;
        let res = readback_texture(&state.device, tex, &ask.format, ask.quality, ask.max_width);
        slots.give_back(frame.slot);
        res.map_err(RpcError::transport)?
    } else {
        let tex = state
            .pictures
            .get(frame.slot as usize)
            .and_then(Option::as_ref)
            .ok_or_else(|| RpcError::transport("missing guest buffer texture"))?;
        readback_texture(&state.device, tex, &ask.format, ask.quality, ask.max_width)
            .map_err(RpcError::transport)?
    };
    Ok(CapturedFrame {
        image,
        frame_number: Some(state.frame_number),
        capture_us: Some(started.elapsed().as_micros() as u64),
    })
}

fn current_dimensions(state: &PumpState) -> (u32, u32) {
    if let Some(slots) = &state.guest_slots {
        return (slots.wanted.width, slots.wanted.height);
    }
    if let Some(Some(tex)) = state.pictures.iter().find(|p| p.is_some()) {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: valid texture pointer.
        unsafe { tex.GetDesc(&mut desc) };
        return (desc.Width, desc.Height);
    }
    (state.asked.width, state.asked.height)
}

fn send_input(state: &mut PumpState, ask: InputAsk) -> Result<usize, RpcError> {
    let (w, h) = current_dimensions(state);
    let steps = to_evdev(&ask.actions, ask.coord_space, w, h).map_err(RpcError::invalid)?;
    let count = ask.actions.len();
    for step in steps {
        match step {
            EvdevStep::Input(input) => state.view.input(input),
            EvdevStep::Sleep(ms) => {
                let _ = flush_outgoing(state);
                std::thread::sleep(Duration::from_millis(ms));
            }
        }
    }
    let _ = flush_outgoing(state);
    Ok(count)
}

fn send_resize(state: &mut PumpState, ask: ResizeAsk) -> Result<(u32, u32), RpcError> {
    let refresh = ask.refresh.map(|hz| hz * 1000).unwrap_or(state.asked.refresh_millihertz);
    let mode = Mode { width: ask.width, height: ask.height, refresh_millihertz: refresh };
    state.asked = mode;
    state.view.resize(mode);
    let _ = flush_outgoing(state);
    Ok((ask.width, ask.height))
}

fn flush_outgoing(state: &mut PumpState) -> Result<(), String> {
    let Some(link) = &mut state.link else {
        state.view.outgoing();
        return Ok(());
    };
    let (for_helper, for_guest): (Vec<Packet>, Vec<Packet>) = state
        .view
        .outgoing()
        .into_iter()
        .partition(|pkt| state.helper.is_some() && matches!(pkt, Packet::Input(_) | Packet::Mode(_)));
    link.send(for_guest).map_err(|e| format!("writing to guest: {e}"))?;
    if let Some(helper) = &mut state.helper
        && let Err(e) = helper.send(for_helper)
    {
        state.helper = None;
        return Err(format!("session helper closed: {e}"));
    }
    Ok(())
}

fn create_restricted_pipe(name: &str) -> Result<OwnedHandle, String> {
    let wide_sddl: Vec<u16> = std::ffi::OsStr::new(PIPE_SDDL).encode_wide().chain([0]).collect();
    let mut sd = PSECURITY_DESCRIPTOR::default();
    // SAFETY: valid null-terminated SDDL string; freed via LocalFree below.
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            PCWSTR(wide_sddl.as_ptr()),
            SDDL_REVISION_1,
            &mut sd,
            None,
        )
    }
    .map_err(|e| format!("pipe security descriptor: {e}"))?;

    let attrs = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: sd.0,
        bInheritHandle: false.into(),
    };
    let wide_name: Vec<u16> = std::ffi::OsStr::new(name).encode_wide().chain([0]).collect();
    // SAFETY: null-terminated pipe name and valid SECURITY_ATTRIBUTES; `sd` freed after call.
    let handle = unsafe {
        CreateNamedPipeW(
            PCWSTR(wide_name.as_ptr()),
            PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            1,
            PIPE_BUFFER,
            PIPE_BUFFER,
            0,
            Some(&attrs),
        )
    };
    // SAFETY: `sd` was allocated by ConvertStringSecurityDescriptorToSecurityDescriptorW.
    let _ = unsafe { LocalFree(Some(HLOCAL(sd.0))) };
    if handle == INVALID_HANDLE_VALUE {
        return Err(format!("CreateNamedPipeW {name}: {}", std::io::Error::last_os_error()));
    }
    // SAFETY: valid handle returned by CreateNamedPipeW.
    Ok(unsafe { OwnedHandle::from_raw_handle(handle.0) })
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Graphics::Direct3D11::{D3D11_BIND_SHADER_RESOURCE, D3D11_SUBRESOURCE_DATA};
    use windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC;

    #[test]
    fn d3d11_staging_readback_encodes_gpu_texture_to_png() {
        let Ok(device) = Device::on_largest_card() else {
            return;
        };
        // 4x4 BGRA8 solid blue pixel [B=255, G=0, R=0, A=255].
        let row = [255u8, 0, 0, 255].repeat(4);
        let pixels = row.repeat(4);
        let desc = D3D11_TEXTURE2D_DESC {
            Width: 4,
            Height: 4,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: windows::Win32::Graphics::Direct3D11::D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let init =
            D3D11_SUBRESOURCE_DATA { pSysMem: pixels.as_ptr().cast(), SysMemPitch: 16, SysMemSlicePitch: 0 };
        let mut tex: Option<ID3D11Texture2D> = None;
        // SAFETY: `pixels` outlives CreateTexture2D.
        unsafe {
            device.device.CreateTexture2D(&desc, Some(&init), Some(&mut tex)).unwrap();
        }
        let tex = tex.unwrap();
        let encoded = readback_texture(&device, &tex, "png", 80, None).unwrap();
        assert_eq!((encoded.width, encoded.height), (4, 4));
        assert_eq!(encoded.format, "png");
        assert!(encoded.bytes.starts_with(b"\x89PNG\r\n\x1a\n"));
    }
}
