//! Headless stdio screen & input server for `guesthouse-vm mcp-screen MACHINE`.
//!
//! Reads a single frame on explicit `screenshot` RPC from where a window on this machine would take
//! it: a Linux guest's desktop on the forwarded card once that shows it (`mcp_forwarded`), otherwise
//! `frames.sock` (`wants_memory = true`), or QMP `screendump` PPM when `frames.sock` is unavailable
//! (e.g., plain/AMD/Intel setups before framebuffer handoff). Dispatches MCP input actions to
//! `forwarded-input.sock` (evdev lines) or QMP `input-send-event`.

use super::mcp_down::{Down, send_input};
use super::mcp_forwarded::{self, NoFrame};
use super::mcp_frames::{FrameClient, GrabError, RawFrame};
use super::mcp_guest;
use super::mcp_pointer::Pointer;
use super::mcp_run::HeldRun;
use crate::context::Context;
use crate::failure::{Failure, Result};
use crate::forwarded_input::ForwardedInput;
use crate::linux::guest_says::{self, GuestSays};
use crate::machine::{Kind, Machine};
use crate::monitor::Command as Qmp;
use crate::tasks::{State, status};
use crate::vm_args::FORWARDED_INPUT_SOCKET;
use guesthouse_mcp_core::encode::{EncodeOptions, FrameView, PixelFormat, encode_screenshot};
use guesthouse_mcp_core::keys::{CoordSpace, EvdevStep, InputAction, QmpStep, to_evdev, to_qmp};
use guesthouse_mcp_core::wire::{
    CapturedFrame, ClipboardAsk, InputAsk, LocalScreenBackend, ResizeAsk, RpcError, ScreenshotAsk,
    serve_stdio,
};
use serde_json::{Value, json};
use std::fs;
use std::io;
use std::path::PathBuf;
use std::thread;
use std::time::{Duration, Instant};

const MCP_PPM_FILE: &str = "mcp-screendump.ppm";
/// How long a frame is waited for before the screen is taken to be still.
const STILL_SCREEN_WAIT: Duration = Duration::from_millis(250);
const NUDGE_HOLD: Duration = Duration::from_millis(60);
/// How many times a screenshot connects to the frame socket before it gives up on it.
const FRAME_TRIES: usize = 3;

pub(super) fn run(context: &Context, machine: &Machine) -> Result<()> {
    let mut backend = helper(context, machine)?;
    let stdin = io::stdin();
    let stdout = io::stdout();
    serve_stdio(&mut backend, stdin.lock(), stdout.lock())?;
    Ok(())
}

/// For the machine as it runs now, and for no later run of it.
pub(super) fn helper(context: &Context, machine: &Machine) -> Result<LinuxScreenBackend> {
    let run = HeldRun::of(context, machine)?;
    let found = status(context, machine);
    crate::pause::refuse(found.state)?;
    if found.state != State::Running {
        return Err(Failure(format!(
            "{} is {}, not running.",
            machine.name,
            found.state.name().to_lowercase()
        )));
    }
    Ok(LinuxScreenBackend::new(run))
}

pub(super) struct LinuxScreenBackend {
    run: HeldRun,
    frames: Option<FrameClient>,
    forwarded: Option<ForwardedInput>,
    down: Down,
    pointer: Pointer,
    width: u32,
    height: u32,
}

impl LinuxScreenBackend {
    pub(super) fn new(run: HeldRun) -> Self {
        let machine = run.machine();
        let (width, height) = parse_dimensions(&machine.screen).unwrap_or((1920, 1080));
        let pointer = Pointer::of(&run.folder());
        // Of a guest on the forwarded card that is the firmware's screen, only asked when it is needed.
        let frames = if machine.has_forwarded_frames() { None } else { frames_of(&run) };
        let mut made = Self { run, frames, forwarded: None, down: Down::default(), pointer, width, height };
        made.find_forwarded();
        made
    }

    fn captured(
        &mut self,
        raw: &RawFrame,
        req: &ScreenshotAsk,
        start: Instant,
    ) -> std::result::Result<CapturedFrame, RpcError> {
        (self.width, self.height) = (raw.width, raw.height);
        encode(raw, req, start)
    }

    fn send_qmp(
        &mut self,
        actions: &[InputAction],
        space: CoordSpace,
    ) -> std::result::Result<usize, RpcError> {
        let steps = to_qmp(actions, space, self.width, self.height).map_err(RpcError::invalid)?;
        let mut sent = 0;
        for step in &steps {
            match step {
                QmpStep::Events(events) => {
                    self.may_send(sent)?;
                    self.down.note_events(events);
                    let cmd = Qmp::new("input-send-event", json!({"events": events}));
                    let Some(ans) = self.run.ask(&cmd) else {
                        return Err(self.gave_up(RpcError::transport("QMP input-send-event did not answer")));
                    };
                    if let Some(err) = ans.get("error") {
                        return Err(self.gave_up(RpcError::transport(format!(
                            "QMP input-send-event failed: {}",
                            guesthouse_basics::json_text::compact(err)
                        ))));
                    }
                    sent += 1;
                }
                QmpStep::Sleep(ms) => thread::sleep(Duration::from_millis(*ms)),
            }
        }
        Ok(steps.len())
    }

    fn send_forwarded(
        &mut self,
        actions: &[InputAction],
        space: CoordSpace,
    ) -> std::result::Result<usize, RpcError> {
        let steps = to_evdev(actions, space, self.width, self.height).map_err(RpcError::invalid)?;
        let mut sent = 0;
        for step in &steps {
            match step {
                EvdevStep::Input(input) => {
                    self.may_send(sent)?;
                    self.down.note_input(*input);
                    if let Some(port) = &mut self.forwarded {
                        send_input(port, *input);
                    }
                    if !self.forwarded.as_ref().is_some_and(ForwardedInput::alive) {
                        return Err(
                            self.gave_up(RpcError::transport("the guest's session took no more input"))
                        );
                    }
                    sent += 1;
                }
                EvdevStep::Sleep(ms) => thread::sleep(Duration::from_millis(*ms)),
            }
        }
        Ok(steps.len())
    }

    /// Looks again before each step of an input, as they can take minutes together.
    fn may_send(&mut self, sent: usize) -> std::result::Result<(), RpcError> {
        self.run.look().map_err(|why| {
            self.let_go();
            self.run.refusal(why, sent)
        })
    }

    fn gave_up(&mut self, why: RpcError) -> RpcError {
        self.let_go();
        self.run.or_ended(why)
    }

    /// Releases what an input that ends early has left down. The next run has nothing down, and is not told.
    fn let_go(&mut self) {
        let down = std::mem::take(&mut self.down);
        if !self.run.goes_on() {
            return;
        }
        if !down.events.is_empty() {
            let up: Vec<_> = down.events.into_iter().rev().collect();
            let _ = self.run.ask(&Qmp::new("input-send-event", json!({"events": up})));
        }
        if let Some(port) = &mut self.forwarded {
            down.inputs.into_iter().rev().for_each(|up| send_input(port, up));
        }
    }

    /// Waits for the newest frame of the frame socket. A screen that sends none for a moment is taken to be
    /// still, and the guest is made to draw: a viewer that has just come is sent nothing unless
    /// the one before it left the newest picture behind.
    fn framed(&mut self) -> Option<std::result::Result<(), GrabError>> {
        let waited = self.frames.as_mut()?.grab_within(STILL_SCREEN_WAIT).map(drop);
        if matches!(waited, Err(GrabError::Transient)) && self.frames.as_ref()?.has_ring() {
            // Each place is held for a frame's time: aside and back at once is no move at all to
            // whoever draws the pointer (seen: no frame came of it most times).
            for step in self.pointer.nudge(self.width, self.height) {
                let _ = self.send_qmp(&[step], CoordSpace::Pixels);
                thread::sleep(NUDGE_HOLD);
            }
        }
        Some(self.frames.as_mut()?.grab().map(drop))
    }

    /// The session's input port of a guest on the forwarded card, connected again if it closed. The VM itself
    /// listens there.
    fn find_forwarded(&mut self) {
        if self.forwarded.as_ref().is_some_and(|f| !f.alive()) {
            self.forwarded = None;
        }
        if self.forwarded.is_none() {
            let sock = self.run.folder().join(FORWARDED_INPUT_SOCKET);
            if sock.exists() {
                let port = ForwardedInput::connect(&sock).ok();
                self.forwarded = port.filter(|port| self.run.is_vm(port.listener()));
            }
        }
    }

    fn dump_ppm_path(&self) -> PathBuf {
        self.run.folder().join(MCP_PPM_FILE)
    }

    fn qmp_screenshot(
        &mut self,
        req: &ScreenshotAsk,
        start: Instant,
    ) -> std::result::Result<CapturedFrame, RpcError> {
        let ppm_path = self.dump_ppm_path();
        let command = Qmp::new("screendump", json!({"filename": ppm_path}));
        let answer =
            self.run.ask(&command).ok_or_else(|| RpcError::transport("QMP screendump did not answer"))?;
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

    /// The screen as it is now. Whoever asks for it checks whose it was before giving it out.
    fn picture(&mut self, req: &ScreenshotAsk) -> std::result::Result<CapturedFrame, RpcError> {
        let start = Instant::now();
        let (run, kind) = (self.run.folder(), self.run.machine().kind);
        if self.run.machine().has_forwarded_frames()
            && !guest_says::read(&run).as_ref().is_some_and(GuestSays::plain_desktop)
        {
            match mcp_forwarded::desktop(&run) {
                Ok(raw) => {
                    // The firmware's screen goes on being sent to whoever listens.
                    self.frames = None;
                    return self.captured(&raw, req, start);
                }
                // The desktop is there and this time gave no frame. The console is not it.
                Err(NoFrame::Changing) => {
                    return Err(RpcError::timeout(
                        "the guest's screen changed faster than a frame could be held. Try again",
                    ));
                }
                Err(NoFrame::Unreadable(why)) => return Err(RpcError::unsupported(why)),
                // Until there is one, the console is the screen.
                Err(NoFrame::NoDesktop) => {}
            }
        }
        if kind == Kind::Linux {
            return self.qmp_screenshot(req, start);
        }
        // Another client of the frame socket, such as a person's viewer, takes this one's place when
        // it connects, so a closed client is connected again, here and once more if it closes while
        // the frame is waited for. Each then has the newest picture from the other.
        let mut ring_seen = false;
        for _ in 0..FRAME_TRIES {
            if self.frames.as_ref().is_none_or(FrameClient::closed) {
                self.frames = frames_of(&self.run);
            }
            let framed = self.framed();
            ring_seen |= self.frames.as_ref().is_some_and(FrameClient::has_ring);
            match framed {
                Some(Ok(())) => {
                    // The frame just waited for is in hand, so this takes no time.
                    if let Some(Ok(raw)) = self.frames.as_mut().map(FrameClient::grab) {
                        let (width, height) = (raw.width, raw.height);
                        let captured = encode(raw, req, start);
                        (self.width, self.height) = (width, height);
                        return captured;
                    }
                }
                Some(Err(GrabError::Closed)) => self.frames = None,
                // The display driver's ring is there and no frame came of it. QEMU's console is
                // not this guest's screen, so it is not given as if it were.
                Some(Err(GrabError::Transient))
                    if self.frames.as_ref().is_some_and(FrameClient::has_ring) =>
                {
                    return Err(RpcError::timeout(
                        "the guest's screen sent no frame; another viewer may have taken the frames. Try again",
                    ));
                }
                Some(Err(GrabError::Transient)) if kind != Kind::Windows => {
                    self.frames = None;
                    break;
                }
                _ => break,
            }
        }
        if ring_seen {
            // Every try was closed by another viewer before a frame came. The guest's screen is the
            // ring all the same, and QEMU's console, black under a display driver, is not given for it.
            return Err(RpcError::timeout(
                "another viewer took the guest's frames each time before one came. Try again",
            ));
        }
        self.qmp_screenshot(req, start)
    }
}

impl LocalScreenBackend for LinuxScreenBackend {
    fn connect(&mut self, _req: &Value) -> std::result::Result<Value, RpcError> {
        self.run.check()?;
        Ok(json!({
            "run": self.run.word(),
            "width": self.width,
            "height": self.height,
            "backend": if self.frames.is_some() { "frames.sock" } else { "qmp" },
        }))
    }

    fn screenshot(&mut self, req: ScreenshotAsk) -> std::result::Result<CapturedFrame, RpcError> {
        self.run.check()?;
        let shot = self.picture(&req);
        // It is of this run if that still goes on, as nothing else can have been in its slot meanwhile.
        self.run.check()?;
        shot
    }

    fn input(&mut self, req: InputAsk) -> std::result::Result<usize, RpcError> {
        self.may_send(0)?;
        self.find_forwarded();
        if self.forwarded.is_some() {
            return self.send_forwarded(&req.actions, req.coord_space);
        }
        let sent = self.send_qmp(&req.actions, req.coord_space)?;
        self.pointer.note(&req.actions, req.coord_space, self.width, self.height);
        Ok(sent)
    }

    fn resize(&mut self, req: ResizeAsk) -> std::result::Result<(u32, u32), RpcError> {
        self.run.check()?;
        let size = (req.width.max(1), req.height.max(1));
        (self.width, self.height) =
            mcp_guest::size_screen(&self.run, size, req.refresh).map_err(|why| self.run.or_ended(why))?;
        Ok((self.width, self.height))
    }

    fn clipboard(&mut self, req: ClipboardAsk) -> std::result::Result<(), RpcError> {
        if req.action != "set" {
            return Err(RpcError::unsupported("the clipboard can be set, not read"));
        }
        self.run.check()?;
        self.find_forwarded();
        mcp_guest::set_clipboard(&self.run, self.forwarded.as_mut(), &req.text)
            .map_err(|why| self.run.or_ended(why))
    }

    fn status(&mut self) -> std::result::Result<Value, RpcError> {
        self.run.check()?;
        Ok(json!({
            "connected": true,
            "width": self.width,
            "height": self.height,
            "forwarded_input": self.forwarded.as_ref().is_some_and(ForwardedInput::alive),
        }))
    }
}

/// The frame socket in the slot's folder. Another program than the VM can serve it, which is the slot's too, so
/// the connection is the run's if that still goes on once it is made.
fn frames_of(run: &HeldRun) -> Option<FrameClient> {
    FrameClient::connect(&run.folder()).filter(|_| run.goes_on())
}

fn encode(
    raw: &RawFrame,
    req: &ScreenshotAsk,
    start: Instant,
) -> std::result::Result<CapturedFrame, RpcError> {
    let opts = EncodeOptions { format: &req.format, quality: req.quality, max_width: req.max_width };
    let view = FrameView {
        pixels: &raw.pixels,
        width: raw.width,
        height: raw.height,
        stride: raw.stride,
        format: raw.format,
    };
    let image = encode_screenshot(view, opts).map_err(RpcError::transport)?;
    Ok(CapturedFrame {
        image,
        frame_number: Some(raw.sequence),
        capture_us: Some(u64::try_from(start.elapsed().as_micros()).unwrap_or(u64::MAX)),
    })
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
    use super::super::mcp_forwarded::tests::{Forwarded, SURFACE};
    use super::*;
    use crate::linux::guest_says::SERIAL_LOG;
    use crate::native_screendump::tests::{screen, small_picture};
    use crate::processes::stand_in::fake_process;
    use crate::testing::{Scratch, scratch_context};

    /// A guest on the forwarded card, which runs, and its run folder. What listens there is this process.
    fn on_the_card(context: &Context) -> (Machine, PathBuf) {
        let mut machine = Machine { allow_mcp: true, ..Machine::new("vm", "vm", "/d", "/v") };
        (machine.kind, machine.linux_gpu) = (Kind::Plain, true);
        machine.save(context).unwrap();
        let run = context.run_folder(None);
        fs::create_dir_all(&run).unwrap();
        let monitor = format!("unix:{}/qmp.sock,server=on", run.display());
        let words = [&context.paths.qemu.display().to_string(), "-qmp", &monitor, "file=/d,format=qcow2"];
        fake_process(context, std::process::id(), &words, &[], "");
        (machine, run)
    }

    #[test]
    fn a_guest_on_the_card_shows_its_desktop_once_there_is_one_and_its_console_before_and_after() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let (machine, run) = on_the_card(&context);
        let guest = Forwarded::new(&run);
        let mut backend = helper(&context, &machine).unwrap();
        let mut shot = || {
            let ask = json!({"format": "png"});
            backend
                .screenshot(serde_json::from_value(ask).unwrap())
                .map(|shot| (shot.image.width, shot.image.height, shot.frame_number))
        };
        let console = || {
            let _ = fs::remove_file(run.join("frames.sock"));
            let (bytes, descriptor) = small_picture();
            screen(&run, bytes, 32, Some(descriptor))
        };
        let (booting, desktop) = ((2, 2, Some(1)), (2, 1, Some(9)));

        let served = console();
        assert_eq!(shot().unwrap(), booting);
        guest.shows(9, SURFACE.into());
        let shown = guest.serve_one();
        assert_eq!(shot().unwrap(), desktop);
        shown.join().unwrap();
        served.join().unwrap(); // the console is let go of while the desktop shows

        guest.shows(10, 0xFF); // the guest starts again
        let served = console();
        assert_eq!(shot().unwrap(), booting);

        // A guest that says its desktop is on the plain screen has no frames on the card to wait for.
        guest.shows(11, SURFACE.into());
        fs::write(run.join(SERIAL_LOG), "nvfwd-gpu on 620.70.06\nnvfwd-desktop plain no login screen\n")
            .unwrap();
        assert_eq!(shot().unwrap(), booting);
        drop(backend);
        served.join().unwrap();
    }

    #[test]
    fn a_desktop_that_cannot_be_seen_is_an_error_and_never_the_console() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let (machine, run) = on_the_card(&context);
        let guest = Forwarded::new(&run);
        guest.shows(3, 0);
        let served = guest.serve_one();
        let mut backend = helper(&context, &machine).unwrap();
        let refused = backend.screenshot(serde_json::from_value(json!({})).unwrap()).err().unwrap();
        served.join().unwrap();
        assert_eq!(refused.code, "unsupported");
        assert!(refused.message.contains("/dev/dri/renderD"), "{}", refused.message);
    }

    #[test]
    fn ppm_parser_decodes_p6_with_comments() {
        let mut ppm = b"P6\n# qemu\n2 1\n255\n".to_vec();
        ppm.extend_from_slice(&[10, 20, 30, 40, 50, 60]);
        let (rgba, w, h) = parse_ppm_p6(&ppm).unwrap();
        assert_eq!((w, h), (2, 1));
        assert_eq!(rgba, [10, 20, 30, 255, 40, 50, 60, 255]);
    }
}
