//! Newline-delimited JSON-RPC wire loop matching `ruxn-mcp`'s `DisplayTransport` contract.

use crate::encode::EncodedImage;
use crate::keys::{CoordSpace, InputAction};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::io::{self, BufRead, Write};
use std::path::PathBuf;

/// Maximum incoming RPC line length (256 KiB).
pub const RPC_LINE_LIMIT: usize = 256 * 1024;

#[derive(Debug, Clone, Deserialize)]
pub struct ScreenshotAsk {
    #[serde(default = "default_format")]
    pub format: String,
    #[serde(default = "default_quality")]
    pub quality: u8,
    #[serde(default)]
    pub max_width: Option<u32>,
    #[serde(default)]
    pub out_path: Option<PathBuf>,
}

fn default_format() -> String {
    "jpeg".to_owned()
}

fn default_quality() -> u8 {
    80
}

#[derive(Debug, Clone, Deserialize)]
pub struct InputAsk {
    #[serde(default)]
    pub coord_space: CoordSpace,
    pub actions: Vec<InputAction>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ResizeAsk {
    pub width: u32,
    pub height: u32,
    #[serde(default)]
    pub scale: Option<f32>,
    #[serde(default)]
    pub refresh: Option<u32>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ClipboardAsk {
    #[serde(default)]
    pub action: String,
    #[serde(default)]
    pub text: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ExecAsk {
    #[serde(default)]
    pub argv: Vec<String>,
    #[serde(default)]
    pub command: Option<String>,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub timeout_ms: Option<u64>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ExecReply {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
    pub timed_out: bool,
}

/// Structured error returned to `ruxn-mcp` with `code` matching its `DisplayTransport` mapping.
#[derive(Debug, Clone)]
pub struct RpcError {
    pub code: &'static str,
    pub message: String,
}

impl RpcError {
    pub fn invalid(msg: impl Into<String>) -> Self {
        Self { code: "invalid_argument", message: msg.into() }
    }

    pub fn timeout(msg: impl Into<String>) -> Self {
        Self { code: "timeout", message: msg.into() }
    }

    pub fn unsupported(msg: impl Into<String>) -> Self {
        Self { code: "unsupported", message: msg.into() }
    }

    pub fn transport(msg: impl Into<String>) -> Self {
        Self { code: "error", message: msg.into() }
    }

    /// The machine's user doesn't allow it, or no longer does.
    pub fn denied(msg: impl Into<String>) -> Self {
        Self { code: "permission_denied", message: msg.into() }
    }

    /// The run of the machine that this helper was started for is over, and nothing was done. A new helper can do
    /// it, if whoever asked still wants it of the machine as it is now.
    pub fn ended(msg: impl Into<String>) -> Self {
        Self { code: "vm_not_running", message: msg.into() }
    }
}

/// Captured screenshot returned by a host local screen backend.
pub struct CapturedFrame {
    pub image: EncodedImage,
    pub frame_number: Option<u32>,
    pub capture_us: Option<u64>,
}

/// Implemented by each host's headless MCP screen handler (Windows pipe, Linux VM CLI, Mac VM CLI).
pub trait LocalScreenBackend {
    fn connect(&mut self, _req: &Value) -> Result<Value, RpcError> {
        Ok(json!({}))
    }
    fn screenshot(&mut self, req: ScreenshotAsk) -> Result<CapturedFrame, RpcError>;
    fn input(&mut self, req: InputAsk) -> Result<usize, RpcError>;
    fn resize(&mut self, req: ResizeAsk) -> Result<(u32, u32), RpcError>;
    fn clipboard(&mut self, _req: ClipboardAsk) -> Result<(), RpcError> {
        Err(RpcError::unsupported("clipboard is not available on this local screen backend"))
    }
    fn clipboard_get(&mut self) -> Result<String, RpcError> {
        Err(RpcError::unsupported("clipboard get is not available on this local screen backend"))
    }
    fn exec(&mut self, _req: ExecAsk) -> Result<ExecReply, RpcError> {
        Err(RpcError::unsupported("guest exec is not available on this local screen backend"))
    }
    fn status(&mut self) -> Result<Value, RpcError>;
}

/// Serves newline-delimited JSON-RPC requests until EOF or `"disconnect"`.
pub fn serve_stdio<B: LocalScreenBackend, R: BufRead, W: Write>(
    backend: &mut B,
    mut reader: R,
    mut writer: W,
) -> io::Result<()> {
    while let Some(req) =
        guesthouse_basics::json_lines::read_line_within::<Value>(&mut reader, RPC_LINE_LIMIT)?
    {
        let id = req.get("id").and_then(Value::as_u64).unwrap_or(0);
        let op = req.get("op").and_then(Value::as_str).unwrap_or("").to_owned();
        if op == "disconnect" {
            let resp = json!({"id": id, "ok": true});
            guesthouse_basics::json_lines::write_line(&mut writer, &resp)?;
            break;
        }
        let resp = dispatch(backend, id, &op, req);
        guesthouse_basics::json_lines::write_line(&mut writer, &resp)?;
    }
    Ok(())
}

fn dispatch<B: LocalScreenBackend>(backend: &mut B, id: u64, op: &str, req: Value) -> Value {
    let outcome = match op {
        "connect" => backend.connect(&req),
        "screenshot" => match serde_json::from_value::<ScreenshotAsk>(req) {
            Ok(ask) => handle_screenshot(backend, ask),
            Err(e) => Err(RpcError::invalid(format!("invalid screenshot request: {e}"))),
        },
        "input" => match serde_json::from_value::<InputAsk>(req) {
            Ok(ask) => backend.input(ask).map(|dispatched| json!({"dispatched": dispatched})),
            Err(e) => Err(RpcError::invalid(format!("invalid input request: {e}"))),
        },
        "resize" => match serde_json::from_value::<ResizeAsk>(req) {
            Ok(ask) => backend.resize(ask).map(|(width, height)| json!({"width": width, "height": height})),
            Err(e) => Err(RpcError::invalid(format!("invalid resize request: {e}"))),
        },
        "clipboard" => match serde_json::from_value::<ClipboardAsk>(req) {
            Ok(ask) if ask.action == "get" => backend.clipboard_get().map(|text| json!({"text": text})),
            Ok(ask) => backend.clipboard(ask).map(|()| json!({})),
            Err(e) => Err(RpcError::invalid(format!("invalid clipboard request: {e}"))),
        },
        "exec" => match serde_json::from_value::<ExecAsk>(req) {
            Ok(ask) => backend.exec(ask).map(|reply| {
                json!({
                    "exit_code": reply.exit_code,
                    "stdout": reply.stdout,
                    "stderr": reply.stderr,
                    "timed_out": reply.timed_out,
                })
            }),
            Err(e) => Err(RpcError::invalid(format!("invalid exec request: {e}"))),
        },
        "status" => backend.status(),
        other => Err(RpcError::invalid(format!("unknown op '{other}'"))),
    };
    match outcome {
        Ok(mut val) => {
            if let Some(obj) = val.as_object_mut() {
                obj.insert("id".into(), json!(id));
                obj.insert("ok".into(), json!(true));
                val
            } else {
                json!({"id": id, "ok": true, "result": val})
            }
        }
        Err(err) => json!({"id": id, "ok": false, "code": err.code, "message": err.message}),
    }
}

fn handle_screenshot<B: LocalScreenBackend>(backend: &mut B, ask: ScreenshotAsk) -> Result<Value, RpcError> {
    let out_path = ask.out_path.clone();
    let frame = backend.screenshot(ask)?;
    let mut val = json!({
        "format": frame.image.format,
        "width": frame.image.width,
        "height": frame.image.height,
        "frame_number": frame.frame_number,
        "capture_us": frame.capture_us,
    });
    if let Some(path) = out_path {
        std::fs::write(&path, &frame.image.bytes)
            .map_err(|e| RpcError::transport(format!("write screenshot {}: {e}", path.display())))?;
    } else if let Some(obj) = val.as_object_mut() {
        obj.insert("data".into(), Value::String(frame.image.base64));
    }
    Ok(val)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::encode::{EncodeOptions, FrameView, PixelFormat, encode_screenshot};
    use std::io::Cursor;

    struct FakeBackend;

    impl LocalScreenBackend for FakeBackend {
        fn screenshot(&mut self, req: ScreenshotAsk) -> Result<CapturedFrame, RpcError> {
            let px = vec![0u8, 255, 0, 255];
            let image = encode_screenshot(
                FrameView { pixels: &px, width: 1, height: 1, stride: 4, format: PixelFormat::Bgra8 },
                EncodeOptions { format: &req.format, quality: req.quality, max_width: req.max_width },
            )
            .map_err(RpcError::transport)?;
            Ok(CapturedFrame { image, frame_number: Some(7), capture_us: Some(123) })
        }

        fn input(&mut self, req: InputAsk) -> Result<usize, RpcError> {
            Ok(req.actions.len())
        }

        fn resize(&mut self, req: ResizeAsk) -> Result<(u32, u32), RpcError> {
            Ok((req.width, req.height))
        }

        fn status(&mut self) -> Result<Value, RpcError> {
            Ok(json!({"connected": true, "width": 1, "height": 1}))
        }

        fn clipboard_get(&mut self) -> Result<String, RpcError> {
            Ok("copied-text".into())
        }

        fn exec(&mut self, req: ExecAsk) -> Result<ExecReply, RpcError> {
            Ok(ExecReply {
                exit_code: 0,
                stdout: req.argv.join(" "),
                stderr: String::new(),
                timed_out: false,
            })
        }
    }

    #[test]
    fn stdio_loop_handles_connect_screenshot_input_resize_clipboard_get_exec_and_disconnect() {
        let reqs = concat!(
            r#"{"id":1,"op":"connect","width":1280,"height":800}"#,
            "\n",
            r#"{"id":2,"op":"screenshot","format":"png"}"#,
            "\n",
            r#"{"id":3,"op":"input","coord_space":"pixels","actions":[{"type":"key","key":"enter"}]}"#,
            "\n",
            r#"{"id":4,"op":"resize","width":1920,"height":1080}"#,
            "\n",
            r#"{"id":5,"op":"clipboard","action":"get"}"#,
            "\n",
            r#"{"id":6,"op":"exec","argv":["echo","hi"]}"#,
            "\n",
            r#"{"id":7,"op":"disconnect"}"#,
            "\n",
        );
        let mut out = Vec::new();
        serve_stdio(&mut FakeBackend, Cursor::new(reqs.as_bytes()), &mut out).unwrap();
        let text = String::from_utf8(out).unwrap();
        let lines: Vec<Value> = text.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        assert_eq!(lines.len(), 7);
        assert_eq!(lines[0]["ok"], true);
        assert_eq!(lines[1]["format"], "png");
        assert!(lines[1]["data"].as_str().is_some_and(|d| !d.is_empty()));
        assert_eq!(lines[2]["dispatched"], 1);
        assert_eq!(lines[3]["width"], 1920);
        assert_eq!(lines[4]["text"], "copied-text");
        assert_eq!(lines[5]["exit_code"], 0);
        assert_eq!(lines[5]["stdout"], "echo hi");
        assert_eq!(lines[6]["ok"], true);
    }
}
