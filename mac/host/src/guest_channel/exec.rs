// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Guest command execution (`op: "exec"`) and listening-port discovery (`op: "listening_ports"`)
//! over the per-machine Kosm-Bus / virtio-serial guest agent socket (`<run_dir>/agent.sock`).

use super::{RPC_TIMEOUT, call};
use serde_json::{Value, json};
use std::path::Path;
use std::time::Duration;

/// Default timeout for guest `exec` calls.
pub const DEFAULT_EXEC_TIMEOUT: Duration = Duration::from_secs(30);
/// Hard upper bound for a single guest `exec` call.
pub const MAX_EXEC_TIMEOUT: Duration = Duration::from_secs(300);

/// Request sent to the guest agent's `"exec"` endpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecRequest {
    pub argv: Vec<String>,
    pub command: Option<String>,
    pub cwd: Option<String>,
    pub timeout: Duration,
}

/// Result returned by the guest agent's `"exec"` endpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecResult {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
    pub timed_out: bool,
}

/// Runs a command inside the running guest over `socket` (`<run_dir>/agent.sock`).
pub fn exec(socket: &Path, req: &ExecRequest) -> Result<ExecResult, String> {
    if req.argv.is_empty() && req.command.as_deref().map(str::trim).unwrap_or("").is_empty() {
        return Err("Missing command to execute in guest.".into());
    }
    let timeout = req.timeout.clamp(Duration::from_millis(100), MAX_EXEC_TIMEOUT);
    let timeout_ms = u64::try_from(timeout.as_millis()).unwrap_or(30_000);
    let mut payload = json!({
        "op": "exec",
        "timeout_ms": timeout_ms,
    });
    if !req.argv.is_empty() {
        payload["argv"] = json!(req.argv);
    }
    if let Some(cmd) = req.command.as_deref().filter(|s| !s.is_empty()) {
        payload["command"] = json!(cmd);
    }
    if let Some(cwd) = req.cwd.as_deref().filter(|s| !s.is_empty()) {
        payload["cwd"] = json!(cwd);
    }
    // Allow extra headroom on the host socket read beyond the guest-side command timeout.
    let rpc_timeout = timeout.saturating_add(Duration::from_secs(5));
    let reply = call(socket, &payload, rpc_timeout)?;
    Ok(ExecResult {
        exit_code: reply["exit_code"].as_i64().unwrap_or(0) as i32,
        stdout: reply["stdout"].as_str().unwrap_or("").to_owned(),
        stderr: reply["stderr"].as_str().unwrap_or("").to_owned(),
        timed_out: reply["timed_out"].as_bool().unwrap_or(false),
    })
}

/// Queries TCP ports currently listening inside the running guest (`op: "listening_ports"`).
pub fn listening_ports(socket: &Path) -> Result<Vec<u16>, String> {
    let reply = call(socket, &json!({ "op": "listening_ports" }), RPC_TIMEOUT)?;
    let ports = reply
        .get("ports")
        .and_then(Value::as_array)
        .ok_or_else(|| "Guest agent did not return a listening port list.".to_owned())?;
    let mut out = Vec::with_capacity(ports.len());
    for item in ports {
        if let Some(p) = item.as_u64().and_then(|v| u16::try_from(v).ok())
            && p > 0
        {
            out.push(p);
        }
    }
    out.sort_unstable();
    out.dedup();
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixListener;
    use std::thread;

    #[test]
    fn exec_and_listening_ports_round_trip_over_agent_sock() {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let sock = dir.path().join("agent.sock");
        let listener = UnixListener::bind(&sock).unwrap();

        let server = thread::spawn(move || {
            for stream in listener.incoming().take(2) {
                let mut stream = stream.unwrap();
                let mut line = String::new();
                BufReader::new(stream.try_clone().unwrap()).read_line(&mut line).unwrap();
                let req: Value = serde_json::from_str(&line).unwrap();
                let reply = match req["op"].as_str() {
                    Some("exec") => {
                        assert_eq!(req["argv"], json!(["echo", "hello"]));
                        assert_eq!(req["cwd"], json!("/tmp"));
                        json!({"ok": true, "exit_code": 0, "stdout": "hello\n", "stderr": "", "timed_out": false})
                    }
                    Some("listening_ports") => json!({"ok": true, "ports": [8080, 22, 8080, 3000]}),
                    other => panic!("unexpected op {other:?}"),
                };
                writeln!(stream, "{reply}").unwrap();
            }
        });

        let res = exec(
            &sock,
            &ExecRequest {
                argv: vec!["echo".into(), "hello".into()],
                command: None,
                cwd: Some("/tmp".into()),
                timeout: Duration::from_secs(5),
            },
        )
        .unwrap();
        assert_eq!(res.exit_code, 0);
        assert_eq!(res.stdout, "hello\n");
        assert!(!res.timed_out);

        let ports = listening_ports(&sock).unwrap();
        assert_eq!(ports, vec![22, 3000, 8080]);
        server.join().unwrap();
    }
}
