//! Headless stdio screen & input server for `guesthouse-vm mcp-screen MACHINE`.
//!
//! Reads a single frame on explicit `screenshot` RPC from `frames.sock` (`wants_memory = true`) or
//! falls back to QMP `screendump` PPM when `frames.sock` is unavailable (e.g., plain/AMD/Intel
//! setups before framebuffer handoff). Dispatches MCP input actions to `forwarded-input.sock`
//! (evdev lines) or QMP `input-send-event`.

use crate::context::Context;
use crate::failure::{Failure, Result};
use crate::forwarded_input::ForwardedInput;
use crate::machine::{Kind, Machine};
use crate::monitor::Command as Qmp;
use crate::slots;
use crate::tasks::{State, status};
use crate::vm_args::FORWARDED_INPUT_SOCKET;
use guesthouse_daemon::slot::Slot;
use guesthouse_frame_socket::{Format, Frame, FrameSocket, Hello, Message, Packet, Release, SOCKET_NAME};
use guesthouse_frames_core::input::Input;
use guesthouse_mcp_core::encode::{EncodeOptions, FrameView, PixelFormat, encode_screenshot};
use guesthouse_mcp_core::keys::{EvdevStep, QmpStep, to_evdev, to_qmp};
use guesthouse_mcp_core::wire::{
    CapturedFrame, InputAsk, LocalScreenBackend, ResizeAsk, RpcError, ScreenshotAsk, serve_stdio,
};
use serde_json::{Value, json};
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom};
use std::path::PathBuf;
use std::thread;
use std::time::{Duration, Instant};

const LINEAR: u64 = 0;
const XR24: u32 = u32::from_le_bytes(*b"XR24");
const AR24: u32 = u32::from_le_bytes(*b"AR24");
const MCP_PPM_FILE: &str = "mcp-screendump.ppm";
const FIRST_FRAME_WAIT: Duration = Duration::from_millis(1500);
const IDLE_FRAME_WAIT: Duration = Duration::from_millis(50);

struct RawFrame {
    pixels: Vec<u8>,
    width: u32,
    height: u32,
    stride: usize,
    format: PixelFormat,
    sequence: u32,
}

enum GrabError {
    Closed,
    Transient,
}

pub(super) fn run(context: &Context, machine: &Machine) -> Result<()> {
    if !machine.allow_mcp {
        return Err(Failure(format!(
            "MCP control is off for '{}'. Enable \"Allow MCP control\" in Guesthouse.",
            machine.name
        )));
    }
    let found = status(context, machine);
    let Some(slot) = found.slot else {
        return Err(Failure(format!("{} is not running.", machine.name)));
    };
    if found.state != State::Running {
        return Err(Failure(format!(
            "{} is {}, not running.",
            machine.name,
            found.state.name().to_lowercase()
        )));
    }
    let slot = slots::number(slot);
    let mut backend = LinuxScreenBackend::new(context, machine, slot);
    let stdin = io::stdin();
    let stdout = io::stdout();
    serve_stdio(&mut backend, stdin.lock(), stdout.lock())?;
    Ok(())
}

struct FrameClient {
    socket: FrameSocket,
    slots: Vec<File>,
    slot_size: u64,
    generation: u32,
    latest: Option<Frame>,
    last_frame: Option<RawFrame>,
}

impl FrameClient {
    fn connect(run_folder: &std::path::Path) -> Option<Self> {
        let socket = FrameSocket::connect(&run_folder.join(SOCKET_NAME)).ok()?;
        let hello = Hello {
            formats: vec![
                Format { fourcc: XR24, modifier: LINEAR },
                Format { fourcc: AR24, modifier: LINEAR },
            ],
            refresh_millihertz: 60_000,
            peak_nits: 0,
            wants_memory: true,
        };
        socket.send(&Message::Hello(hello), &[]).ok()?;
        socket.set_nonblocking(true).ok()?;
        Some(Self { socket, slots: Vec::new(), slot_size: 0, generation: 0, latest: None, last_frame: None })
    }

    fn release(&self, frame: Frame) {
        let _ = self
            .socket
            .send(&Message::Release(Release { generation: frame.generation, slot: frame.slot }), &[]);
    }

    fn drain(&mut self) -> bool {
        loop {
            match self.socket.receive() {
                Ok(None) => return true,
                Ok(Some(Packet { message: Message::Ring(ring), fds })) => {
                    if let Some(old) = self.latest.take() {
                        self.release(old);
                    }
                    self.last_frame = None;
                    self.slots = fds.into_iter().map(File::from).collect();
                    self.slot_size = ring.size;
                    self.generation = ring.generation;
                }
                Ok(Some(Packet { message: Message::Frame(frame), .. })) => {
                    if frame.generation == self.generation
                        && let Some(prev) = self.latest.replace(frame)
                    {
                        self.release(prev);
                    }
                }
                Ok(Some(_)) => {}
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => return true,
                Err(_) => return false,
            }
        }
    }

    fn read_slot(&mut self, frame: Frame) -> std::result::Result<RawFrame, String> {
        let desc = frame.descriptor;
        if !desc.fits(self.slot_size) {
            return Err("frame descriptor exceeds slot bounds".into());
        }
        let format = match desc.format.fourcc {
            XR24 => PixelFormat::Bgrx8,
            AR24 => PixelFormat::Bgra8,
            other => return Err(format!("unsupported fourcc {other:#x}")),
        };
        let file = self
            .slots
            .get_mut(frame.slot as usize)
            .ok_or_else(|| "frame slot index out of range".to_owned())?;
        let total = usize::try_from(desc.stride)
            .ok()
            .and_then(|s| s.checked_mul(desc.height as usize))
            .ok_or_else(|| "frame buffer overflow".to_owned())?;
        let mut pixels = vec![0u8; total];
        file.seek(SeekFrom::Start(desc.offset)).map_err(|e| format!("seek memfd: {e}"))?;
        file.read_exact(&mut pixels).map_err(|e| format!("read memfd: {e}"))?;
        Ok(RawFrame {
            pixels,
            width: desc.width,
            height: desc.height,
            stride: desc.stride as usize,
            format,
            sequence: u32::try_from(frame.sequence).unwrap_or(u32::MAX),
        })
    }

    fn grab(&mut self) -> std::result::Result<&RawFrame, GrabError> {
        if !self.drain() {
            return Err(GrabError::Closed);
        }
        let wait = if self.last_frame.is_none() { FIRST_FRAME_WAIT } else { IDLE_FRAME_WAIT };
        let deadline = Instant::now() + wait;
        while self.latest.is_none() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
            if !self.drain() {
                return Err(GrabError::Closed);
            }
        }
        if let Some(frame) = self.latest.take() {
            let result = self.read_slot(frame);
            self.release(frame);
            let raw = result.map_err(|_| GrabError::Transient)?;
            self.last_frame = Some(raw);
            return Ok(self.last_frame.as_ref().expect("just stored"));
        }
        self.last_frame.as_ref().ok_or(GrabError::Transient)
    }
}

struct LinuxScreenBackend<'a> {
    context: &'a Context,
    machine: &'a Machine,
    slot: Slot,
    frames: Option<FrameClient>,
    forwarded: Option<ForwardedInput>,
    width: u32,
    height: u32,
}

impl<'a> LinuxScreenBackend<'a> {
    fn new(context: &'a Context, machine: &'a Machine, slot: Slot) -> Self {
        let (width, height) = parse_dimensions(&machine.screen).unwrap_or((1920, 1080));
        let run = context.run_folder(Some(slot));
        let frames = FrameClient::connect(&run);
        let forwarded = ForwardedInput::connect(&run.join(FORWARDED_INPUT_SOCKET)).ok();
        Self { context, machine, slot, frames, forwarded, width, height }
    }

    fn dump_ppm_path(&self) -> PathBuf {
        self.context.run_folder(Some(self.slot)).join(MCP_PPM_FILE)
    }

    fn qmp_screenshot(
        &mut self,
        req: &ScreenshotAsk,
        start: Instant,
    ) -> std::result::Result<CapturedFrame, RpcError> {
        let ppm_path = self.dump_ppm_path();
        let command = Qmp::new("screendump", json!({"filename": ppm_path}));
        let answer = self
            .context
            .ask_monitor(Some(self.slot), &command)
            .ok_or_else(|| RpcError::transport("QMP screendump did not answer"))?;
        if let Some(err) = answer.get("error") {
            return Err(RpcError::transport(format!(
                "QMP screendump failed: {}",
                guesthouse_basics::json_text::compact(err)
            )));
        }
        let raw =
            fs::read(&ppm_path).map_err(|e| RpcError::transport(format!("read QMP screendump: {e}")))?;
        let _ = fs::remove_file(&ppm_path);
        let (rgba, width, height) = parse_ppm_p6(&raw).map_err(RpcError::transport)?;
        self.width = width;
        self.height = height;
        let opts = EncodeOptions { format: &req.format, quality: req.quality, max_width: req.max_width };
        let image = encode_screenshot(
            FrameView {
                pixels: &rgba,
                width,
                height,
                stride: width as usize * 4,
                format: PixelFormat::Rgba8,
            },
            opts,
        )
        .map_err(RpcError::transport)?;
        Ok(CapturedFrame {
            image,
            frame_number: None,
            capture_us: Some(u64::try_from(start.elapsed().as_micros()).unwrap_or(u64::MAX)),
        })
    }
}

impl LocalScreenBackend for LinuxScreenBackend<'_> {
    fn connect(&mut self, _req: &Value) -> std::result::Result<Value, RpcError> {
        Ok(json!({
            "width": self.width,
            "height": self.height,
            "backend": if self.frames.is_some() { "frames.sock" } else { "qmp" },
        }))
    }

    fn screenshot(&mut self, req: ScreenshotAsk) -> std::result::Result<CapturedFrame, RpcError> {
        let start = Instant::now();
        if self.frames.is_none() {
            self.frames = FrameClient::connect(&self.context.run_folder(Some(self.slot)));
        }
        if let Some(client) = &mut self.frames {
            match client.grab() {
                Ok(raw) => {
                    self.width = raw.width;
                    self.height = raw.height;
                    let opts =
                        EncodeOptions { format: &req.format, quality: req.quality, max_width: req.max_width };
                    let image = encode_screenshot(
                        FrameView {
                            pixels: &raw.pixels,
                            width: raw.width,
                            height: raw.height,
                            stride: raw.stride,
                            format: raw.format,
                        },
                        opts,
                    )
                    .map_err(RpcError::transport)?;
                    return Ok(CapturedFrame {
                        image,
                        frame_number: Some(raw.sequence),
                        capture_us: Some(u64::try_from(start.elapsed().as_micros()).unwrap_or(u64::MAX)),
                    });
                }
                Err(GrabError::Closed) => {
                    self.frames = None;
                }
                Err(GrabError::Transient) if self.machine.kind != Kind::Windows => {
                    // Drop dead frame client cleanly so QMP fallback handles plain/desktop fallback.
                    self.frames = None;
                }
                Err(GrabError::Transient) => {}
            }
        }
        self.qmp_screenshot(&req, start)
    }

    fn input(&mut self, req: InputAsk) -> std::result::Result<usize, RpcError> {
        if self.forwarded.as_ref().is_some_and(|f| !f.alive()) {
            self.forwarded = None;
        }
        if self.forwarded.is_none() {
            let sock = self.context.run_folder(Some(self.slot)).join(FORWARDED_INPUT_SOCKET);
            if sock.exists() {
                self.forwarded = ForwardedInput::connect(&sock).ok();
            }
        }
        if let Some(fwd) = &mut self.forwarded {
            let steps = to_evdev(&req.actions, req.coord_space, self.width, self.height)
                .map_err(RpcError::invalid)?;
            for step in &steps {
                match step {
                    EvdevStep::Input(ev) => match *ev {
                        Input::MoveTo { x, y } => fwd.move_to(x, y),
                        Input::Button { code, down } => fwd.button(button_name(code), down),
                        Input::Key { code, down } => fwd.key(code, down),
                        Input::Scroll { steps: s, .. } => fwd.scroll(s),
                    },
                    EvdevStep::Sleep(ms) => thread::sleep(Duration::from_millis(*ms)),
                }
            }
            return Ok(steps.len());
        }
        let steps =
            to_qmp(&req.actions, req.coord_space, self.width, self.height).map_err(RpcError::invalid)?;
        for step in &steps {
            match step {
                QmpStep::Events(events) => {
                    let cmd = Qmp::new("input-send-event", json!({"events": events}));
                    let ans = self
                        .context
                        .ask_monitor(Some(self.slot), &cmd)
                        .ok_or_else(|| RpcError::transport("QMP input-send-event did not answer"))?;
                    if let Some(err) = ans.get("error") {
                        return Err(RpcError::transport(format!(
                            "QMP input-send-event failed: {}",
                            guesthouse_basics::json_text::compact(err)
                        )));
                    }
                }
                QmpStep::Sleep(ms) => thread::sleep(Duration::from_millis(*ms)),
            }
        }
        Ok(steps.len())
    }

    fn resize(&mut self, req: ResizeAsk) -> std::result::Result<(u32, u32), RpcError> {
        self.width = req.width.max(1);
        self.height = req.height.max(1);
        Ok((self.width, self.height))
    }

    fn status(&mut self) -> std::result::Result<Value, RpcError> {
        Ok(json!({
            "connected": true,
            "width": self.width,
            "height": self.height,
            "forwarded_input": self.forwarded.as_ref().is_some_and(ForwardedInput::alive),
        }))
    }
}

fn button_name(code: u32) -> &'static str {
    match code {
        273 => "right",
        274 => "middle",
        275 => "side",
        276 => "extra",
        _ => "left",
    }
}

fn parse_dimensions(text: &str) -> Option<(u32, u32)> {
    let (w, h) = text.split_once('x')?;
    Some((w.trim().parse().ok()?, h.trim().parse().ok()?))
}

fn parse_ppm_p6(bytes: &[u8]) -> std::result::Result<(Vec<u8>, u32, u32), String> {
    if !bytes.starts_with(b"P6") {
        return Err("screendump is not P6 PPM".into());
    }
    let mut tokens: [u32; 3] = [0; 3];
    let mut found = 0;
    let mut i = 2;
    while found < 3 && i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i < bytes.len() && bytes[i] == b'#' {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        let start = i;
        while i < bytes.len() && !bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let word = std::str::from_utf8(&bytes[start..i]).map_err(|_| "bad PPM header".to_owned())?;
        tokens[found] = word.parse::<u32>().map_err(|_| "bad PPM number".to_owned())?;
        found += 1;
    }
    if found != 3 || i >= bytes.len() || tokens[0] == 0 || tokens[1] == 0 || tokens[2] != 255 {
        return Err("unsupported PPM header".into());
    }
    let body = &bytes[i + 1..];
    let pixels = usize::try_from(tokens[0])
        .ok()
        .and_then(|w| w.checked_mul(tokens[1] as usize))
        .ok_or_else(|| "PPM image too large".to_owned())?;
    let need = pixels.checked_mul(3).ok_or_else(|| "PPM byte size overflow".to_owned())?;
    if body.len() < need {
        return Err("truncated PPM body".into());
    }
    let mut rgba = Vec::with_capacity(pixels * 4);
    for chunk in body[..need].as_chunks::<3>().0 {
        rgba.extend_from_slice(&[chunk[0], chunk[1], chunk[2], 255]);
    }
    Ok((rgba, tokens[0], tokens[1]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ppm_parser_decodes_p6_with_comments() {
        let mut ppm = b"P6\n# qemu\n2 1\n255\n".to_vec();
        ppm.extend_from_slice(&[10, 20, 30, 40, 50, 60]);
        let (rgba, w, h) = parse_ppm_p6(&ppm).unwrap();
        assert_eq!((w, h), (2, 1));
        assert_eq!(rgba, [10, 20, 30, 255, 40, 50, 60, 255]);
    }

    #[test]
    fn frame_client_caches_last_frame_when_idle_and_resets_on_new_ring() {
        use crate::testing::Scratch;
        use guesthouse_frame_socket::{Colour, Descriptor, FrameListener, Ring, sized_buffer};
        use std::io::Write;
        use std::os::fd::AsFd;

        let scratch = Scratch::new();
        let listener = FrameListener::bind(&scratch.path(SOCKET_NAME)).unwrap();
        let mut client = FrameClient::connect(scratch.root()).unwrap();
        let server = listener.accept().unwrap();

        let Packet { message: Message::Hello(hello), .. } = server.receive().unwrap().unwrap() else {
            panic!("expected hello");
        };
        assert!(hello.wants_memory);

        let mut slot0 = File::from(sized_buffer("slot0", 16).unwrap());
        slot0.write_all(&[1, 2, 3, 255, 4, 5, 6, 255, 7, 8, 9, 255, 10, 11, 12, 255]).unwrap();
        let desc = Descriptor {
            width: 2,
            height: 2,
            stride: 8,
            offset: 0,
            format: Format { fourcc: XR24, modifier: LINEAR },
            colour: Colour::SRGB,
        };
        server.send(&Message::Ring(Ring { generation: 1, slots: 1, size: 16 }), &[slot0.as_fd()]).unwrap();
        server
            .send(&Message::Frame(Frame { generation: 1, slot: 0, sequence: 11, descriptor: desc }), &[])
            .unwrap();

        let first = client.grab().ok().unwrap();
        assert_eq!((first.width, first.height, first.sequence), (2, 2, 11));
        assert_eq!(&first.pixels[..4], &[1, 2, 3, 255]);

        // Second grab with no new frame returns the cached frame instead of failing.
        let cached = client.grab().ok().unwrap();
        assert_eq!(cached.sequence, 11);

        // A new Ring invalidates the stale cached frame until a new Frame arrives.
        let mut slot1 = File::from(sized_buffer("slot1", 16).unwrap());
        slot1.write_all(&[99; 16]).unwrap();
        server.send(&Message::Ring(Ring { generation: 2, slots: 1, size: 16 }), &[slot1.as_fd()]).unwrap();
        server
            .send(&Message::Frame(Frame { generation: 2, slot: 0, sequence: 12, descriptor: desc }), &[])
            .unwrap();
        let updated = client.grab().ok().unwrap();
        assert_eq!(updated.sequence, 12);
        assert_eq!(&updated.pixels[..4], &[99, 99, 99, 99]);
    }
}
