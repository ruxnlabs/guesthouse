// SPDX-License-Identifier: GPL-2.0-or-later
//! Host-to-guest virtio-serial communication channel (`run_dir/agent.sock`).
//!
//! No TCP or UDP ports are opened for guest management: QEMU exposes the virtio-serial port as an
//! owner-only Unix domain socket inside the machine's run folder. Each request is one JSON object
//! line and returns one JSON object line.

pub mod scripts;

use crate::store;
use guesthouse_basics::capped_line::read_capped_line;
use serde_json::{Value, json};
use std::io::{BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

const LINE_CAP: usize = 512 * 1024;
const TOTAL_LOG_CAP: usize = 256 * 1024;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
pub const PORT_NAME: &str = "com.ruxn.guesthouse.agent";
pub const RPC_TIMEOUT: Duration = Duration::from_secs(10);

/// Path to machine `id`'s guest agent Unix socket in its run folder.
pub fn socket_path(machines: &Path, id: &str) -> PathBuf {
    store::run_folder(machines, id).join("agent.sock")
}

/// Sends one JSON-RPC request line to `socket` and waits up to `timeout` for a valid `"ok": true`
/// JSON response line.
pub fn call(socket: &Path, request: &Value, timeout: Duration) -> Result<Value, String> {
    if !socket.exists() {
        return Err("The guest channel is not ready (machine may be stopped or pre-Phase 4).".into());
    }
    let mut stream = UnixStream::connect(socket)
        .map_err(|e| format!("Could not reach the guest agent: {e}"))?;
    let _ = stream.set_read_timeout(Some(timeout.max(CONNECT_TIMEOUT)));
    let _ = stream.set_write_timeout(Some(RPC_TIMEOUT));

    let payload = format!("{}\n", serde_json::to_string(request).map_err(|e| e.to_string())?);
    stream
        .write_all(payload.as_bytes())
        .map_err(|e| format!("Could not send request to guest agent: {e}"))?;
    let _ = stream.flush();

    let mut reader = BufReader::new(stream);
    let line = read_capped_line(&mut reader, LINE_CAP)
        .map_err(|e| format!("Guest agent response failed: {e}"))?
        .ok_or_else(|| "Guest agent closed the connection without answering.".to_owned())?;
    let reply: Value = serde_json::from_str(line.trim())
        .map_err(|_| "Guest agent sent a malformed reply.".to_owned())?;
    if reply.get("ok").and_then(Value::as_bool) != Some(true) {
        let reason = reply
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("The guest agent refused the request.");
        return Err(reason.to_owned());
    }
    Ok(reply)
}

/// Checks whether the guest agent is running inside the guest (`windows` or `linux`).
pub fn ping(socket: &Path) -> Result<String, String> {
    let reply = call(socket, &json!({ "op": "hello" }), RPC_TIMEOUT)?;
    Ok(reply
        .get("guest")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("guest")
        .to_owned())
}

/// Fetches recent guest-side logs for bug reports, keeping filenames safe and total bytes bounded.
pub fn collect_logs(socket: &Path) -> Result<Vec<(String, String)>, String> {
    let reply = call(socket, &json!({ "op": "logs" }), RPC_TIMEOUT)?;
    let entries = reply
        .get("logs")
        .and_then(Value::as_array)
        .ok_or_else(|| "Guest agent returned no logs list.".to_owned())?;
    let mut out = Vec::new();
    let mut remaining = TOTAL_LOG_CAP;
    for entry in entries {
        let Some(raw_name) = entry.get("name").and_then(Value::as_str) else {
            continue;
        };
        let Some(text) = entry.get("text").and_then(Value::as_str) else {
            continue;
        };
        let safe_name = sanitize_log_name(raw_name);
        if safe_name.is_empty() || remaining == 0 {
            continue;
        }
        let clipped = if text.len() > remaining {
            let mut idx = text.len() - remaining;
            while !text.is_char_boundary(idx) && idx < text.len() {
                idx += 1;
            }
            text[idx..].to_owned()
        } else {
            text.to_owned()
        };
        remaining = remaining.saturating_sub(clipped.len());
        out.push((safe_name, clipped));
    }
    Ok(out)
}

fn sanitize_log_name(raw: &str) -> String {
    let file = Path::new(raw).file_name().and_then(|n| n.to_str()).unwrap_or("");
    file.chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
        .take(64)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::BufRead;
    use std::os::unix::net::UnixListener;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::thread;

    struct Scratch(PathBuf);

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn scratch() -> Scratch {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let name = format!("gh-gchan-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed));
        let path = std::env::temp_dir().join(name);
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        Scratch(path)
    }

    #[test]
    fn ping_collect_logs_and_errors_over_unix_socket() {
        let dir = scratch();
        let sock = dir.0.join("agent.sock");
        assert!(ping(&sock).is_err());

        let listener = UnixListener::bind(&sock).unwrap();
        thread::spawn(move || {
            for stream in listener.incoming().flatten().take(3) {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                let req: Value = serde_json::from_str(&line).unwrap();
                let reply = match req["op"].as_str() {
                    Some("hello") => json!({ "ok": true, "guest": "windows" }),
                    Some("logs") => json!({
                        "ok": true,
                        "logs": [
                            { "name": "../../etc/passwd", "text": "guest line 1\n" },
                            { "name": "guesthouse-driver.log", "text": "driver ok\n" }
                        ]
                    }),
                    _ => json!({ "ok": false, "error": "unsupported op" }),
                };
                let mut writer = stream;
                writeln!(writer, "{reply}").unwrap();
            }
        });

        assert_eq!(ping(&sock).unwrap(), "windows");
        let logs = collect_logs(&sock).unwrap();
        assert_eq!(logs[0].0, "passwd");
        assert_eq!(logs[1].0, "guesthouse-driver.log");
        assert!(call(&sock, &json!({ "op": "bad" }), RPC_TIMEOUT).unwrap_err().contains("unsupported"));
    }
}
