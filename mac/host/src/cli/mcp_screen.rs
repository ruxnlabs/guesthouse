// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Headless stdio screen & input server for `guesthouse-vm mcp-screen MACHINE`.
//!
//! Captures screenshots on explicit `screenshot` RPCs via sibling `guesthouse-frame-snap` over
//! `rmframes`, and dispatches keyboard/pointer actions via native `vmm.sock` `send_input`.

use crate::cli::Problem;
use crate::cli::ops;
use crate::guest_channel::{DEFAULT_EXEC_TIMEOUT, ExecRequest};
use crate::link::{HANDSHAKE_TIMEOUT, WRITE_TIMEOUT, connect_long};
use crate::screen_size::{self, Told, Wanted};
use crate::store::{self, MACHINE_FILE, Machine};
use crate::vmm;
use guesthouse_basics::capped_line::read_capped_line;
use guesthouse_clipboard_core::{Arrival, Out, Session, read_line as read_clipboard_line};
use guesthouse_mcp_core::encode::{EncodeOptions, FrameView, PixelFormat, encode_screenshot};
use guesthouse_mcp_core::keys::{CoordSpace, EvdevStep, InputAction, to_evdev};
use guesthouse_mcp_core::wire::{
    CapturedFrame, ClipboardAsk, ExecAsk, ExecReply, InputAsk, LocalScreenBackend, ResizeAsk, RpcError,
    ScreenshotAsk, serve_stdio,
};
use serde_json::{Value, json};
use std::fs;
use std::io::{self, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

const SNAP_HELPER: &str = "guesthouse-frame-snap";
const RMFS_MAGIC: u32 = 0x5346_4D52;
const MAX_VMM_REPLY_BYTES: usize = 64 * 1024;
const CLIPBOARD_GET_TIMEOUT: Duration = Duration::from_millis(1500);
/// Inter-event delay after pointer state changes on native `vmm.sock`, matching QMP timing so
/// rapid clicks/drags never collapse press and release within a single guest poll interval.
const NATIVE_POINTER_GAP_MS: u64 = 15;
/// Inter-event delay after keyboard state changes on native `vmm.sock`, matching QMP timing.
const NATIVE_KEY_EVENT_MS: u64 = 12;

pub(super) fn run(machines: &Path, machine: &Machine) -> Result<(), Problem> {
    if !machine.allow_mcp {
        return Err(Problem::Failed(format!(
            "MCP control is off for '{}'. Enable \"Allow MCP control\" in Guesthouse.",
            machine.name
        )));
    }
    let st = ops::status_state_label(machines, machine);
    if !st.state.eq_ignore_ascii_case("running") {
        return Err(Problem::Failed(format!("{} is {}, not running.", machine.name, st.state)));
    }
    let run_dir = store::run_folder(machines, &machine.id);
    // `vmm.sock` supports concurrent multi-client sessions directly.
    let control_socket = run_dir.join(vmm::NATIVE_CONTROL_SOCKET);
    let host_control = machine
        .launch
        .as_ref()
        .map(|l| l.host_control.clone())
        .unwrap_or_else(|| run_dir.join("control.sock"));
    let guest_agent = machine
        .guest_agent
        .as_deref()
        .map(PathBuf::from)
        .unwrap_or_else(|| crate::guest_channel::socket_path(machines, &machine.id));
    let frames_service =
        machine.frames.clone().or_else(|| machine.launch.as_ref().map(|l| l.frame_name.clone()));
    let (width, height) = initial_dimensions(machine);
    let mut backend = MacScreenBackend {
        machine_id: machine.id.clone(),
        machine_kind: machine.kind.clone(),
        machine_folder: PathBuf::from(&machine.folder),
        run_dir,
        control_socket,
        host_control,
        guest_agent,
        clipboard: machine.clipboard.clone(),
        frames_service,
        snap_helper: find_snap_helper(),
        width,
        height,
    };
    let stdin = io::stdin();
    let stdout = io::stdout();
    serve_stdio(&mut backend, stdin.lock(), stdout.lock())?;
    Ok(())
}

#[derive(Debug, Clone, PartialEq)]
enum NativeInputStep {
    Send(Vec<Value>),
    Sleep(u64),
}

struct MacScreenBackend {
    machine_id: String,
    machine_kind: String,
    machine_folder: PathBuf,
    run_dir: PathBuf,
    control_socket: PathBuf,
    host_control: PathBuf,
    guest_agent: PathBuf,
    clipboard: Option<String>,
    frames_service: Option<String>,
    snap_helper: Option<PathBuf>,
    width: u32,
    height: u32,
}

impl MacScreenBackend {
    fn snap_rmframes(&mut self, req: &ScreenshotAsk, start: Instant) -> Result<CapturedFrame, String> {
        let helper = self.snap_helper.as_ref().ok_or("guesthouse-frame-snap not found")?;
        let service = self.frames_service.as_deref().ok_or("no rmframes service")?;
        let out = self.run_dir.join(format!("mcp-snap-{}.raw", std::process::id()));
        let status = crate::environment::Child::Tool
            .command(helper)
            .arg(service)
            .arg(&out)
            .arg("1500")
            .status()
            .map_err(|e| format!("run {}: {e}", helper.display()))?;
        let raw = fs::read(&out);
        let _ = fs::remove_file(&out);
        if !status.success() {
            return Err(format!("{SNAP_HELPER} exited with {status}"));
        }
        let raw = raw.map_err(|e| format!("read snap file: {e}"))?;
        let (width, height, stride, fmt, pixels) = parse_rmfs(&raw)?;
        self.width = width;
        self.height = height;
        let opts = EncodeOptions { format: &req.format, quality: req.quality, max_width: req.max_width };
        let image = encode_screenshot(FrameView { pixels, width, height, stride, format: fmt }, opts)?;
        Ok(CapturedFrame {
            image,
            frame_number: None,
            capture_us: Some(u64::try_from(start.elapsed().as_micros()).unwrap_or(u64::MAX)),
        })
    }
}

impl LocalScreenBackend for MacScreenBackend {
    fn connect(&mut self, _req: &Value) -> Result<Value, RpcError> {
        Ok(json!({
            "width": self.width,
            "height": self.height,
            "backend": "rmframes+vmm",
        }))
    }

    fn screenshot(&mut self, req: ScreenshotAsk) -> Result<CapturedFrame, RpcError> {
        let start = Instant::now();
        self.snap_rmframes(&req, start)
            .map_err(|e| RpcError::transport(format!("native VMM screenshot failed: {e}")))
    }

    fn input(&mut self, req: InputAsk) -> Result<usize, RpcError> {
        let steps = evdev_to_native_steps(&req.actions, req.coord_space, self.width, self.height)
            .map_err(RpcError::invalid)?;
        send_native_steps(&self.control_socket, &steps)
    }

    fn resize(&mut self, req: ResizeAsk) -> Result<(u32, u32), RpcError> {
        let wanted = Wanted {
            width_px: req.width.max(1),
            height_px: req.height.max(1),
            scaling_percent: 100,
            refresh_hz: screen_size::clamp_refresh_hz(req.refresh.unwrap_or(0)),
        };
        let mode = screen_size::mode_for(wanted);
        let modes = store::modes_for_window(&self.machine_folder, &mode);
        match screen_size::send(&self.machine_id, &self.host_control, &modes) {
            Ok(Told::Applied(applied)) => {
                let _ = store::remember_screen_mode(&self.machine_folder, &self.machine_kind, &applied);
                if let Some((w, h, _)) = guesthouse_helper_mac::modes::parse(&applied) {
                    self.width = u32::from(w);
                    self.height = u32::from(h);
                } else {
                    self.width = wanted.width_px;
                    self.height = wanted.height_px;
                }
                Ok((self.width, self.height))
            }
            Ok(Told::Overtaken) => Ok((self.width, self.height)),
            Ok(Told::NotSent(why)) => {
                Err(RpcError::transport(format!("Kosmodrom control.sock resize failed: {why}")))
            }
            Err(why) => Err(RpcError::transport(format!("Kosmodrom control.sock resize failed: {why}"))),
        }
    }

    fn clipboard(&mut self, req: ClipboardAsk) -> Result<(), RpcError> {
        if req.action != "set" {
            return Err(RpcError::invalid("clipboard action must be 'get' or 'set'"));
        }
        let sock = self
            .clipboard
            .as_deref()
            .filter(|p| !p.is_empty())
            .ok_or_else(|| RpcError::unsupported("clipboard socket is not available"))?;
        let mut stream = connect_long(Path::new(sock))
            .map_err(|e| RpcError::transport(format!("connect clipboard socket: {e}")))?;
        let _ = stream.set_write_timeout(Some(WRITE_TIMEOUT));
        let line = format!("{}\n", json!({ "text": req.text }));
        stream
            .write_all(line.as_bytes())
            .map_err(|e| RpcError::transport(format!("write clipboard: {e}")))?;
        Ok(())
    }

    fn clipboard_get(&mut self) -> Result<String, RpcError> {
        let policy = crate::clipboard::policy(&self.machine_folder.join(MACHINE_FILE));
        if !policy.receives("text") {
            return Err(RpcError::unsupported("clipboard sharing from guest is off for this machine"));
        }
        let sock = self
            .clipboard
            .as_deref()
            .filter(|p| !p.is_empty())
            .ok_or_else(|| RpcError::unsupported("clipboard socket is not available"))?;
        read_guest_clipboard_text(Path::new(sock))
    }

    fn exec(&mut self, req: ExecAsk) -> Result<ExecReply, RpcError> {
        let allowed = store::read_settings(&self.machine_folder.join(MACHINE_FILE))
            .ok()
            .and_then(|t| serde_json::from_str::<Value>(&t).ok())
            .is_some_and(|v| {
                v["allow_mcp"].as_bool() == Some(true) && v["allow_mcp_exec"].as_bool() == Some(true)
            });
        if !allowed {
            return Err(RpcError::unsupported(
                "MCP guest exec is off for this machine. Enable it with `guesthouse-vm set <machine> allow-mcp-exec on`.",
            ));
        }
        if req.argv.is_empty() && req.command.as_deref().map(str::trim).unwrap_or("").is_empty() {
            return Err(RpcError::invalid("exec requires non-empty argv or command"));
        }
        let timeout = req.timeout_ms.map(Duration::from_millis).unwrap_or(DEFAULT_EXEC_TIMEOUT);
        let res = crate::guest_channel::exec(
            &self.guest_agent,
            &ExecRequest { argv: req.argv, command: req.command, cwd: req.cwd, timeout },
        )
        .map_err(RpcError::transport)?;
        Ok(ExecReply {
            exit_code: res.exit_code,
            stdout: res.stdout,
            stderr: res.stderr,
            timed_out: res.timed_out,
        })
    }

    fn status(&mut self) -> Result<Value, RpcError> {
        Ok(json!({
            "connected": true,
            "width": self.width,
            "height": self.height,
        }))
    }
}

fn read_guest_clipboard_text(sock: &Path) -> Result<String, RpcError> {
    let stream =
        connect_long(sock).map_err(|e| RpcError::transport(format!("connect clipboard socket: {e}")))?;
    let _ = stream.set_write_timeout(Some(WRITE_TIMEOUT));
    let mut writer =
        stream.try_clone().map_err(|e| RpcError::transport(format!("clone clipboard socket: {e}")))?;
    let mut reader = BufReader::new(stream);
    let mut session = Session::default();
    let deadline = Instant::now() + CLIPBOARD_GET_TIMEOUT;
    let mut saw_hello = false;

    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return if saw_hello {
                Ok(String::new())
            } else {
                Err(RpcError::timeout("guest clipboard helper did not respond in time"))
            };
        }
        let _ = reader.get_ref().set_read_timeout(Some(left));
        let line = match read_clipboard_line(&mut reader) {
            Ok(Some(line)) => line,
            Ok(None) => {
                return if saw_hello {
                    Ok(String::new())
                } else {
                    Err(RpcError::transport("guest clipboard helper closed the connection"))
                };
            }
            Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => {
                return if saw_hello {
                    Ok(String::new())
                } else {
                    Err(RpcError::timeout("guest clipboard helper did not respond in time"))
                };
            }
            Err(e) => return Err(RpcError::transport(format!("read clipboard socket: {e}"))),
        };
        let arrival = session.arrived_if(&line, true, |kind| kind == "text");
        if session.version() > 0 {
            saw_hello = true;
        }
        if let Some(text) = session.take_text() {
            return Ok(text);
        }
        match arrival {
            Arrival::Answer(outs) => {
                for out in outs {
                    write_clip_out(&mut writer, &out)?;
                }
                if let Some(offer) = session.take_offer().filter(|o| o.kind == "text")
                    && let Ok(want) = session.want(offer.id)
                {
                    write_clip_out(&mut writer, &want)?;
                }
            }
            Arrival::Body { bytes, .. } => {
                let len = usize::try_from(bytes)
                    .map_err(|_| RpcError::transport("clipboard body size overflow"))?;
                if len > guesthouse_clipboard_core::MOST_CLIPBOARD_TEXT {
                    return Err(RpcError::transport("clipboard body exceeds limit"));
                }
                let mut body = vec![0u8; len];
                reader
                    .read_exact(&mut body)
                    .map_err(|e| RpcError::transport(format!("read clipboard body: {e}")))?;
                return String::from_utf8(body)
                    .map_err(|_| RpcError::transport("guest clipboard text was not UTF-8"));
            }
            Arrival::Broken => {
                return Err(RpcError::transport("guest clipboard sent malformed data"));
            }
        }
    }
}

fn write_clip_out(writer: &mut UnixStream, out: &Out) -> Result<(), RpcError> {
    match out {
        Out::Line(line) => writer
            .write_all(line.as_bytes())
            .map_err(|e| RpcError::transport(format!("write clipboard: {e}"))),
        Out::Data { header, body } => writer
            .write_all(header.as_bytes())
            .and_then(|()| writer.write_all(body))
            .map_err(|e| RpcError::transport(format!("write clipboard body: {e}"))),
    }
}

/// Translates MCP [`InputAction`]s into native `vmm.sock` `send_input` steps via
/// `shared/mcp/src/keys.rs::to_evdev`, preserving inter-event timing delays.
fn evdev_to_native_steps(
    actions: &[InputAction],
    space: CoordSpace,
    width: u32,
    height: u32,
) -> Result<Vec<NativeInputStep>, String> {
    let evdev_steps = to_evdev(actions, space, width, height)?;
    let w = f64::from(width.max(1));
    let h = f64::from(height.max(1));
    let mut out = Vec::with_capacity(evdev_steps.len() * 2);

    for step in evdev_steps {
        match step {
            EvdevStep::Sleep(ms) => out.push(NativeInputStep::Sleep(ms)),
            EvdevStep::Input(ev) => {
                let line = ev.line();
                let mut parts = line.split_ascii_whitespace();
                match parts.next() {
                    Some("m") => {
                        let px: f64 = parts
                            .next()
                            .and_then(|s| s.parse().ok())
                            .ok_or("invalid evdev move X coordinate")?;
                        let py: f64 = parts
                            .next()
                            .and_then(|s| s.parse().ok())
                            .ok_or("invalid evdev move Y coordinate")?;
                        let ax = ((px / w).clamp(0.0, 1.0) * 32767.0).round() as i32;
                        let ay = ((py / h).clamp(0.0, 1.0) * 32767.0).round() as i32;
                        out.push(NativeInputStep::Send(vec![
                            json!({"kind": "abs", "code": 0, "value": ax}),
                            json!({"kind": "abs", "code": 1, "value": ay}),
                            json!({"kind": "sync"}),
                        ]));
                        out.push(NativeInputStep::Sleep(NATIVE_POINTER_GAP_MS));
                    }
                    Some("b") => {
                        let code: u32 =
                            parts.next().and_then(|s| s.parse().ok()).ok_or("invalid evdev button code")?;
                        let down = parts.next() == Some("1");
                        out.push(NativeInputStep::Send(vec![
                            json!({"kind": "btn", "code": code, "down": down}),
                            json!({"kind": "sync"}),
                        ]));
                        out.push(NativeInputStep::Sleep(NATIVE_POINTER_GAP_MS));
                    }
                    Some("k") => {
                        let code: u32 =
                            parts.next().and_then(|s| s.parse().ok()).ok_or("invalid evdev key code")?;
                        let down = parts.next() == Some("1");
                        out.push(NativeInputStep::Send(vec![
                            json!({"kind": "key", "code": code, "down": down}),
                            json!({"kind": "sync"}),
                        ]));
                        out.push(NativeInputStep::Sleep(NATIVE_KEY_EVENT_MS));
                    }
                    Some("a") => {
                        let axis: u32 =
                            parts.next().and_then(|s| s.parse().ok()).ok_or("invalid evdev wheel axis")?;
                        let steps: i32 =
                            parts.next().and_then(|s| s.parse().ok()).ok_or("invalid evdev wheel steps")?;
                        // `to_evdev` uses positive vertical = down; Guesthouse-Input vertical wheel uses +up / -down.
                        let value = if axis == 0 { steps.saturating_neg() } else { steps };
                        out.push(NativeInputStep::Send(vec![
                            json!({"kind": "wheel", "code": axis, "value": value}),
                            json!({"kind": "sync"}),
                        ]));
                        out.push(NativeInputStep::Sleep(NATIVE_POINTER_GAP_MS));
                    }
                    _ => return Err(format!("unexpected evdev input line '{line}'")),
                }
            }
        }
    }
    Ok(out)
}

fn send_native_steps(socket: &Path, steps: &[NativeInputStep]) -> Result<usize, RpcError> {
    let failed = |e: io::Error| RpcError::transport(format!("vmm.sock send_input failed: {e}"));
    let mut stream = connect_long(socket).map_err(failed)?;
    stream.set_read_timeout(Some(HANDSHAKE_TIMEOUT)).map_err(failed)?;
    stream.set_write_timeout(Some(WRITE_TIMEOUT)).map_err(failed)?;
    let mut reader = BufReader::new(stream.try_clone().map_err(failed)?);

    for step in steps {
        match step {
            NativeInputStep::Send(events) => {
                let line = format!("{}\n", json!({ "op": "send_input", "events": events }));
                stream.write_all(line.as_bytes()).map_err(failed)?;
                stream.flush().map_err(failed)?;
                let raw = read_capped_line(&mut reader, MAX_VMM_REPLY_BYTES)
                    .map_err(failed)?
                    .ok_or_else(|| RpcError::transport("guesthouse-vmm closed vmm.sock during send_input"))?;
                let reply: Value = serde_json::from_str(&raw)
                    .map_err(|e| RpcError::transport(format!("invalid vmm.sock send_input reply: {e}")))?;
                if reply["ok"].as_bool() != Some(true) {
                    let msg = reply["error"].as_str().unwrap_or("guesthouse-vmm refused send_input");
                    return Err(RpcError::transport(format!("vmm.sock send_input error: {msg}")));
                }
            }
            NativeInputStep::Sleep(ms) => thread::sleep(Duration::from_millis(*ms)),
        }
    }
    Ok(steps.len())
}

fn find_snap_helper() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let dir = exe.parent()?;
    [dir.join(SNAP_HELPER), dir.parent()?.join("Helpers").join(SNAP_HELPER)]
        .into_iter()
        .chain(
            (!crate::environment::isolated())
                .then(|| PathBuf::from("/Applications/Guesthouse.app/Contents/Helpers").join(SNAP_HELPER)),
        )
        .find(|candidate| candidate.is_file())
}

fn initial_dimensions(machine: &Machine) -> (u32, u32) {
    machine
        .modes
        .first()
        .and_then(|m| {
            let (wh, _) = m.split_once('@').unwrap_or((m, ""));
            let (w, h) = wh.split_once('x')?;
            Some((w.trim().parse().ok()?, h.trim().parse().ok()?))
        })
        .unwrap_or((1920, 1080))
}

fn parse_rmfs(raw: &[u8]) -> Result<(u32, u32, usize, PixelFormat, &[u8]), String> {
    if raw.len() < 20 {
        return Err("truncated rmframes snapshot".into());
    }
    let u32_at = |off: usize| u32::from_le_bytes(raw[off..off + 4].try_into().unwrap());
    if u32_at(0) != RMFS_MAGIC {
        return Err("invalid rmframes snapshot magic".into());
    }
    let width = u32_at(4);
    let height = u32_at(8);
    let stride = u32_at(12) as usize;
    let fmt = match u32_at(16) {
        0 => PixelFormat::Bgra8,
        1 => PixelFormat::Rgba16F,
        other => return Err(format!("unsupported rmframes snapshot format {other}")),
    };
    let need = stride.checked_mul(height as usize).ok_or("snapshot size overflow")?;
    if raw.len() - 20 < need {
        return Err("truncated rmframes pixel body".into());
    }
    Ok((width, height, stride, fmt, &raw[20..20 + need]))
}

#[cfg(test)]
mod tests {
    use super::*;
    use guesthouse_mcp_core::keys::MouseButton;
    use std::io::BufRead;
    use std::os::unix::net::UnixListener;

    #[test]
    fn parses_rmfs_header_and_body() {
        let mut buf = Vec::new();
        buf.extend_from_slice(&RMFS_MAGIC.to_le_bytes());
        buf.extend_from_slice(&2u32.to_le_bytes());
        buf.extend_from_slice(&1u32.to_le_bytes());
        buf.extend_from_slice(&8u32.to_le_bytes());
        buf.extend_from_slice(&0u32.to_le_bytes());
        buf.extend_from_slice(&[1, 2, 3, 255, 4, 5, 6, 255]);
        let (w, h, stride, fmt, px) = parse_rmfs(&buf).unwrap();
        assert_eq!((w, h, stride, fmt), (2, 1, 8, PixelFormat::Bgra8));
        assert_eq!(px.len(), 8);
    }

    #[test]
    fn translates_mcp_actions_to_native_vmm_send_input_steps_with_delays() {
        let steps = evdev_to_native_steps(
            &[
                InputAction::Click { x: Some(0.5), y: Some(0.25), button: MouseButton::Right },
                InputAction::Scroll { dx: 2.0, dy: 3.0 },
                InputAction::Hotkey { keys: vec!["ctrl".into(), "c".into()] },
                InputAction::WaitMs { ms: 25 },
            ],
            CoordSpace::Normalized,
            1000,
            800,
        )
        .unwrap();

        // Click -> abs move (16384, 8192) + 15ms, btn 273 down + 15ms, btn 273 up + 15ms.
        assert_eq!(
            steps[0],
            NativeInputStep::Send(vec![
                json!({"kind": "abs", "code": 0, "value": 16384}),
                json!({"kind": "abs", "code": 1, "value": 8192}),
                json!({"kind": "sync"}),
            ])
        );
        assert_eq!(steps[1], NativeInputStep::Sleep(NATIVE_POINTER_GAP_MS));
        assert_eq!(
            steps[2],
            NativeInputStep::Send(vec![
                json!({"kind": "btn", "code": 273, "down": true}),
                json!({"kind": "sync"}),
            ])
        );
        assert_eq!(steps[3], NativeInputStep::Sleep(NATIVE_POINTER_GAP_MS));
        assert_eq!(
            steps[4],
            NativeInputStep::Send(vec![
                json!({"kind": "btn", "code": 273, "down": false}),
                json!({"kind": "sync"}),
            ])
        );
        assert_eq!(steps[5], NativeInputStep::Sleep(NATIVE_POINTER_GAP_MS));

        // Scroll dx=+2 (horiz right -> +2), dy=+3 (vert down -> -3 in Guesthouse-Input).
        assert_eq!(
            steps[6],
            NativeInputStep::Send(vec![
                json!({"kind": "wheel", "code": 1, "value": 2}),
                json!({"kind": "sync"}),
            ])
        );
        assert_eq!(
            steps[8],
            NativeInputStep::Send(vec![
                json!({"kind": "wheel", "code": 0, "value": -3}),
                json!({"kind": "sync"}),
            ])
        );

        // Hotkey ctrl (29) + c (46): down 29, down 46, up 46, up 29, each followed by 12ms.
        assert_eq!(
            steps[10],
            NativeInputStep::Send(vec![
                json!({"kind": "key", "code": 29, "down": true}),
                json!({"kind": "sync"}),
            ])
        );
        assert_eq!(steps[11], NativeInputStep::Sleep(NATIVE_KEY_EVENT_MS));
        assert_eq!(
            steps[12],
            NativeInputStep::Send(vec![
                json!({"kind": "key", "code": 46, "down": true}),
                json!({"kind": "sync"}),
            ])
        );
        assert_eq!(
            steps[14],
            NativeInputStep::Send(vec![
                json!({"kind": "key", "code": 46, "down": false}),
                json!({"kind": "sync"}),
            ])
        );
        assert_eq!(
            steps[16],
            NativeInputStep::Send(vec![
                json!({"kind": "key", "code": 29, "down": false}),
                json!({"kind": "sync"}),
            ])
        );
        assert_eq!(steps[18], NativeInputStep::Sleep(25));
    }

    #[test]
    fn native_backend_sends_send_input_over_vmm_sock_and_does_not_fallback_to_qmp_screenshot() {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let sock = dir.path().join("vmm.sock");
        let listener = UnixListener::bind(&sock).unwrap();

        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut received = Vec::new();
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap() == 0 {
                    break;
                }
                let val: Value = serde_json::from_str(&line).unwrap();
                assert_eq!(val["op"], "send_input");
                received.push(val);
                stream.write_all(b"{\"ok\":true}\n").unwrap();
                stream.flush().unwrap();
            }
            received
        });

        let mut backend = MacScreenBackend {
            machine_id: "test-native".into(),
            machine_kind: "linux".into(),
            machine_folder: dir.path().to_path_buf(),
            run_dir: dir.path().to_path_buf(),
            control_socket: sock,
            host_control: dir.path().join("control.sock"),
            guest_agent: dir.path().join("agent.sock"),
            clipboard: None,
            frames_service: None,
            snap_helper: None,
            width: 1280,
            height: 800,
        };

        // Screenshot on GuesthouseVmm must return a clear error without trying QMP screendump.
        let shot_err = match backend.screenshot(ScreenshotAsk {
            format: "png".into(),
            quality: 85,
            max_width: None,
            out_path: None,
        }) {
            Err(err) => err,
            Ok(_) => panic!("expected screenshot error when guesthouse-frame-snap is absent"),
        };
        assert!(
            shot_err.message.contains("native VMM screenshot failed"),
            "unexpected screenshot error: {}",
            shot_err.message
        );

        let count = backend
            .input(InputAsk {
                actions: vec![InputAction::Key { key: "enter".into() }],
                coord_space: CoordSpace::Pixels,
            })
            .unwrap();
        assert_eq!(count, 4); // key down, sleep, key up, sleep

        let received = server.join().unwrap();
        assert_eq!(received.len(), 2);
        assert_eq!(received[0]["events"][0], json!({"kind": "key", "code": 28, "down": true}));
        assert_eq!(received[1]["events"][0], json!({"kind": "key", "code": 28, "down": false}));
    }

    #[test]
    fn resize_sends_modes_to_kosmodrom_control_sock_and_persists_mode() {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let control_sock = dir.path().join("control.sock");
        let listener = UnixListener::bind(&control_sock).unwrap();
        let srv = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut line = String::new();
            BufReader::new(stream.try_clone().unwrap()).read_line(&mut line).unwrap();
            writeln!(stream, "ok 1 modes").unwrap();
            line.trim().to_owned()
        });

        let mut backend = MacScreenBackend {
            machine_id: "mcp-resize-test".into(),
            machine_kind: "linux".into(),
            machine_folder: dir.path().to_path_buf(),
            run_dir: dir.path().to_path_buf(),
            control_socket: dir.path().join("vmm.sock"),
            host_control: control_sock,
            guest_agent: dir.path().join("agent.sock"),
            clipboard: None,
            frames_service: None,
            snap_helper: None,
            width: 1280,
            height: 800,
        };

        let (w, h) =
            backend.resize(ResizeAsk { width: 1920, height: 1080, scale: None, refresh: Some(120) }).unwrap();
        assert_eq!((w, h), (1920, 1080));
        let sent = srv.join().unwrap();
        assert!(sent.starts_with("modes 1920x1080@120"), "sent: {sent}");
        assert_eq!(fs::read_to_string(dir.path().join(store::SCREEN_MODE_FILE)).unwrap(), "1920x1080@120\n");
    }

    #[test]
    fn clipboard_get_reads_guest_text_and_respects_policy() {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let clip_sock = dir.path().join("clip.sock");
        let settings = dir.path().join(MACHINE_FILE);
        fs::write(
            &settings,
            r#"{"name":"M","kind":"linux","cores":2,"memory_mb":2048,"disk":"d","clipboard":false}"#,
        )
        .unwrap();

        let mut backend = MacScreenBackend {
            machine_id: "mcp-clip-test".into(),
            machine_kind: "linux".into(),
            machine_folder: dir.path().to_path_buf(),
            run_dir: dir.path().to_path_buf(),
            control_socket: dir.path().join("vmm.sock"),
            host_control: dir.path().join("control.sock"),
            guest_agent: dir.path().join("agent.sock"),
            clipboard: Some(clip_sock.display().to_string()),
            frames_service: None,
            snap_helper: None,
            width: 1280,
            height: 800,
        };
        assert_eq!(backend.clipboard_get().unwrap_err().code, "unsupported");

        fs::write(
            &settings,
            r#"{"name":"M","kind":"linux","cores":2,"memory_mb":2048,"disk":"d","clipboard":true}"#,
        )
        .unwrap();
        let listener = UnixListener::bind(&clip_sock).unwrap();
        let srv = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            writeln!(stream, r#"{{"hello":1}}"#).unwrap();
            writeln!(stream, r#"{{"text":"hello from guest"}}"#).unwrap();
        });
        assert_eq!(backend.clipboard_get().unwrap(), "hello from guest");
        srv.join().unwrap();
    }

    #[test]
    fn mcp_exec_is_opt_in_gated_and_runs_over_guest_agent_when_enabled() {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let agent_sock = dir.path().join("agent.sock");
        let settings = dir.path().join(MACHINE_FILE);
        fs::write(
            &settings,
            r#"{"name":"M","kind":"linux","cores":2,"memory_mb":2048,"disk":"d","allow_mcp":true}"#,
        )
        .unwrap();

        let mut backend = MacScreenBackend {
            machine_id: "mcp-exec-test".into(),
            machine_kind: "linux".into(),
            machine_folder: dir.path().to_path_buf(),
            run_dir: dir.path().to_path_buf(),
            control_socket: dir.path().join("vmm.sock"),
            host_control: dir.path().join("control.sock"),
            guest_agent: agent_sock.clone(),
            clipboard: None,
            frames_service: None,
            snap_helper: None,
            width: 1280,
            height: 800,
        };

        let refused = backend
            .exec(ExecAsk { argv: vec!["uname".into()], command: None, cwd: None, timeout_ms: None })
            .unwrap_err();
        assert_eq!(refused.code, "unsupported");

        fs::write(
            &settings,
            r#"{"name":"M","kind":"linux","cores":2,"memory_mb":2048,"disk":"d","allow_mcp":true,"allow_mcp_exec":true}"#,
        )
        .unwrap();
        let listener = UnixListener::bind(&agent_sock).unwrap();
        let srv = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut line = String::new();
            BufReader::new(stream.try_clone().unwrap()).read_line(&mut line).unwrap();
            let req: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(req["op"], "exec");
            writeln!(
                stream,
                r#"{{"ok":true,"exit_code":0,"stdout":"Linux\n","stderr":"","timed_out":false}}"#
            )
            .unwrap();
        });

        let reply = backend
            .exec(ExecAsk { argv: vec!["uname".into()], command: None, cwd: None, timeout_ms: Some(5000) })
            .unwrap();
        assert_eq!(reply.exit_code, 0);
        assert_eq!(reply.stdout, "Linux\n");
        assert!(!reply.timed_out);
        srv.join().unwrap();
    }
}
