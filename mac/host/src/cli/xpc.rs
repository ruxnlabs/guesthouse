// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Client connection from `guesthouse-vm` to the running `guesthouse-agent`, over Unix socket
//! (`agent.sock`) or launchd XPC (`com.ruxn.guesthouse.agent`).

use crate::cli::Problem;
use crate::cli::ops::agent_socket;
use crate::protocol::Response;
use crate::server::Connection;
use crate::store;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::ffi::{CStr, CString, c_char, c_void};
use std::io::{self, Write};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

const WAIT_POLL: Duration = Duration::from_millis(200);
const XPC_VERIFY_TIMEOUT: Duration = Duration::from_millis(1500);
const RUNS_ON: &str = "The machine still runs.";

type LineCb = extern "C" fn(*mut c_void, *const c_char);
type CloseCb = extern "C" fn(*mut c_void);

unsafe extern "C" {
    fn gh_host_xpc_open(on_line: Option<LineCb>, on_close: Option<CloseCb>, ctx: *mut c_void) -> *mut c_void;
    fn gh_host_xpc_send(raw: *mut c_void, line: *const c_char);
    fn gh_host_xpc_close(raw: *mut c_void);
}

static NEXT_TOKEN: AtomicU64 = AtomicU64::new(1);
static ROUTES: LazyLock<Mutex<HashMap<u64, Sender<io::Result<String>>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

extern "C" fn on_xpc_line(ctx: *mut c_void, line: *const c_char) {
    if line.is_null() {
        return;
    }
    let token = ctx as usize as u64;
    let tx = ROUTES.lock().ok().and_then(|m| m.get(&token).cloned());
    let Some(tx) = tx else { return };
    // SAFETY: ObjC shim passes a valid nul-terminated UTF-8 string for the duration of the call.
    let text = unsafe { CStr::from_ptr(line) }.to_string_lossy().into_owned();
    let _ = tx.send(Ok(text));
}

extern "C" fn on_xpc_close(ctx: *mut c_void) {
    let token = ctx as usize as u64;
    if let Some(tx) = ROUTES.lock().ok().and_then(|mut m| m.remove(&token)) {
        let _ = tx.send(Err(xpc_closed()));
    }
}

fn xpc_closed() -> io::Error {
    io::Error::new(io::ErrorKind::UnexpectedEof, "the agent XPC connection closed")
}

/// Live XPC session to `guesthouse-agent --xpc` (`com.ruxn.guesthouse.agent`).
pub(super) struct XpcConnection {
    token: u64,
    raw: *mut c_void,
    lines: Receiver<io::Result<String>>,
}

impl XpcConnection {
    /// Opens an XPC connection and verifies the agent answers a read-only `list` request within
    /// `timeout` so callers can fall back cleanly when no launchd agent is available or signing
    /// rejects an unsigned build.
    fn open_verified(timeout: Duration) -> io::Result<Self> {
        let token = NEXT_TOKEN.fetch_add(1, Ordering::Relaxed);
        let (tx, lines) = mpsc::channel();
        ROUTES.lock().map_err(|_| xpc_closed())?.insert(token, tx);
        // SAFETY: callbacks stay valid for the lifetime of the program and `token` indexes `ROUTES`.
        let raw =
            unsafe { gh_host_xpc_open(Some(on_xpc_line), Some(on_xpc_close), token as usize as *mut c_void) };
        if raw.is_null() {
            if let Ok(mut map) = ROUTES.lock() {
                map.remove(&token);
            }
            return Err(xpc_closed());
        }
        let conn = Self { token, raw, lines };
        let probe = json!({ "v": 1, "id": 0, "op": "list" }).to_string();
        conn.send(&probe)?;
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            let left = deadline.saturating_duration_since(Instant::now()).min(WAIT_POLL);
            let Some(line) = conn.receive(left)? else { continue };
            if let Ok(resp) = serde_json::from_str::<Response>(&line)
                && resp.id == 0
            {
                return if resp.ok {
                    Ok(conn)
                } else {
                    Err(io::Error::other(resp.error.unwrap_or_else(|| "agent refused probe".into())))
                };
            }
        }
        Err(io::Error::new(io::ErrorKind::TimedOut, "timed out waiting for agent over XPC"))
    }

    fn send(&self, line: &str) -> io::Result<()> {
        let c =
            CString::new(line).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "nul in request"))?;
        // SAFETY: `self.raw` is live until `Drop`; `c` lives across the call.
        unsafe { gh_host_xpc_send(self.raw, c.as_ptr()) };
        Ok(())
    }

    fn receive(&self, timeout: Duration) -> io::Result<Option<String>> {
        match self.lines.recv_timeout(timeout) {
            Ok(line) => line.map(Some),
            Err(RecvTimeoutError::Timeout) => Ok(None),
            Err(RecvTimeoutError::Disconnected) => Err(xpc_closed()),
        }
    }
}

impl Drop for XpcConnection {
    fn drop(&mut self) {
        if let Ok(mut map) = ROUTES.lock() {
            map.remove(&self.token);
        }
        if !self.raw.is_null() {
            // SAFETY: `self.raw` came from `gh_host_xpc_open` and is closed once.
            unsafe { gh_host_xpc_close(self.raw) };
            self.raw = std::ptr::null_mut();
        }
    }
}

/// Connection to a running `guesthouse-agent`, either over `agent.sock` or launchd XPC.
pub(super) enum AgentLink {
    Socket(Connection),
    Xpc(XpcConnection),
}

fn should_try_xpc() -> bool {
    !crate::environment::isolated()
        && crate::environment::text("GUESTHOUSE_AGENT").as_deref() != Some("socket")
}

impl AgentLink {
    /// Connects to the running agent for `machines` when it is the default store, preferring an
    /// active Unix socket (`agent.sock`) and falling back to launchd XPC (`com.ruxn.guesthouse.agent`).
    pub(super) fn open(machines: &Path) -> Option<Self> {
        if store::default_folder().as_deref() != Some(machines) {
            return None;
        }
        if let Some(sock) = agent_socket(machines)
            && let Ok(conn) = Connection::open(&sock)
        {
            return Some(Self::Socket(conn));
        }
        if should_try_xpc()
            && let Ok(xpc) = XpcConnection::open_verified(XPC_VERIFY_TIMEOUT)
        {
            return Some(Self::Xpc(xpc));
        }
        None
    }

    pub(super) fn send(&self, line: &str) -> io::Result<()> {
        match self {
            Self::Socket(conn) => conn.send(line),
            Self::Xpc(conn) => conn.send(line),
        }
    }

    pub(super) fn receive(&self, timeout: Duration) -> io::Result<Option<String>> {
        match self {
            Self::Socket(conn) => conn.receive(timeout),
            Self::Xpc(conn) => conn.receive(timeout),
        }
    }

    pub(super) fn send_request(&self, req: &Value, id: u64) -> Result<(), Problem> {
        self.send(&req.to_string()).map_err(|e| Problem::Failed(format!("Failed sending to agent: {e}")))?;
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            let line = self
                .receive(WAIT_POLL)
                .map_err(|e| Problem::Failed(format!("Agent connection closed: {e}")))?;
            let Some(line) = line else { continue };
            if let Ok(resp) = serde_json::from_str::<Response>(&line)
                && resp.id == id
            {
                return if resp.ok {
                    Ok(())
                } else {
                    Err(Problem::Failed(resp.error.unwrap_or_else(|| "Agent refused request.".to_owned())))
                };
            }
        }
        Err(Problem::Failed("Timed out waiting for agent response.".into()))
    }

    pub(super) fn wait_for_state(
        &self,
        machine_id: &str,
        targets: &[&str],
        limit: Duration,
        out: &mut dyn Write,
    ) -> Result<String, Problem> {
        let mut held_up = false;
        let deadline = Instant::now() + limit;
        while Instant::now() < deadline {
            let Some(line) = self
                .receive(WAIT_POLL)
                .map_err(|e| Problem::Failed(format!("Lost connection to agent: {e}")))?
            else {
                continue;
            };
            if let Ok(val) = serde_json::from_str::<Value>(&line)
                && val["event"] == "state"
                && val["machine"] == machine_id
            {
                let state = val["state"].as_str().unwrap_or("");
                if state == "failed" {
                    let reason = val["reason"].as_str().unwrap_or("unknown reason");
                    return Err(Problem::Failed(format!("Machine failed: {reason}")));
                }
                if targets.contains(&state) {
                    return Ok(state.to_owned());
                }
                // Asked to stop. It may not go, which is told at once, and then it runs on: no use in waiting.
                if let Some(reason) = val["reason"].as_str() {
                    if !std::mem::replace(&mut held_up, true) {
                        writeln!(out, "{reason}")?;
                    }
                    if state == "running" {
                        return Err(Problem::Failed(RUNS_ON.into()));
                    }
                }
            }
        }
        Err(Problem::Failed("Timed out waiting for machine state transition.".into()))
    }
}
