// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Non-blocking host-to-VMM gamepad transport over `<run_dir>/vmm.sock` (`{"op":"gamepad",...}`).
//!
//! Each pad (`0..4`) keeps its latest pending state in a lock-protected slot so high-rate
//! analog stick traffic never queues unboundedly while button/connect edges are always delivered.

use crate::link::connect_long;
use std::collections::VecDeque;
use std::fmt::Write as _;
use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const RECONNECT_BACKOFF: Duration = Duration::from_millis(250);
const SOCKET_TIMEOUT: Duration = Duration::from_millis(500);
const MAX_REPLY_BYTES: usize = 8 * 1024;
const MAX_QUEUED_EVENTS: usize = 64;

/// Quantized gamepad state matching XInput / `VmmGamepadState` wire precision.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GamepadState {
    pub pad: u8,
    pub connected: bool,
    pub buttons: u16,
    pub lt: u8,
    pub rt: u8,
    pub lx: i16,
    pub ly: i16,
    pub rx: i16,
    pub ry: i16,
}

impl GamepadState {
    /// Encodes this state as one JSON-RPC line for `<run_dir>/vmm.sock`.
    pub fn to_rpc_line(&self) -> String {
        let mut out = String::with_capacity(112);
        if self.connected {
            let _ = writeln!(
                out,
                "{{\"op\":\"gamepad\",\"pad\":{},\"connected\":true,\"buttons\":{},\"lt\":{},\"rt\":{},\"lx\":{},\"ly\":{},\"rx\":{},\"ry\":{}}}",
                self.pad, self.buttons, self.lt, self.rt, self.lx, self.ly, self.rx, self.ry
            );
        } else {
            let _ = writeln!(out, "{{\"op\":\"gamepad\",\"pad\":{},\"connected\":false}}", self.pad);
        }
        out
    }
}

#[derive(Default)]
struct QueueState {
    events: VecDeque<GamepadState>,
    stop: bool,
}

impl QueueState {
    fn push(&mut self, next: GamepadState) {
        if self.stop || next.pad >= 4 {
            return;
        }
        // Coalesce consecutive analog-only updates for the same pad so stick motion never lags
        // behind; preserve connect/disconnect and button-bit transitions.
        if next.connected
            && let Some(prev) = self.events.iter_mut().rev().find(|e| e.pad == next.pad)
            && prev.connected
            && prev.buttons == next.buttons
        {
            *prev = next;
            return;
        }
        if self.events.len() >= MAX_QUEUED_EVENTS {
            self.events.pop_front();
        }
        self.events.push_back(next);
    }
}

/// Persistent background sender delivering [`GamepadState`] updates to `<run_dir>/vmm.sock`.
pub struct GamepadLink {
    shared: Arc<(Mutex<QueueState>, Condvar)>,
    thread: Option<JoinHandle<()>>,
}

impl GamepadLink {
    /// Opens a gamepad link targeting the `<run_dir>/vmm.sock` sibling of `input_or_vmm_path`.
    pub fn open(input_or_vmm_path: &Path) -> Option<Self> {
        let sock = vmm_socket_for(input_or_vmm_path)?;
        Some(Self::open_socket(sock))
    }

    pub fn open_socket(socket_path: PathBuf) -> Self {
        let shared = Arc::new((Mutex::new(QueueState::default()), Condvar::new()));
        let bg = Arc::clone(&shared);
        let thread = thread::Builder::new()
            .name("guesthouse-gamepad".into())
            .spawn(move || run_sender(socket_path, bg))
            .ok();
        Self { shared, thread }
    }

    /// Enqueues one gamepad state update without blocking on socket I/O.
    pub fn send(&self, state: GamepadState) {
        let (lock, cv) = &*self.shared;
        let mut q = lock.lock().unwrap_or_else(|e| e.into_inner());
        q.push(state);
        cv.notify_one();
    }
}

impl Drop for GamepadLink {
    fn drop(&mut self) {
        {
            let (lock, cv) = &*self.shared;
            let mut q = lock.lock().unwrap_or_else(|e| e.into_inner());
            q.stop = true;
            q.events.clear();
            cv.notify_all();
        }
        if let Some(h) = self.thread.take() {
            let _ = h.join();
        }
    }
}

pub fn vmm_socket_for(path: &Path) -> Option<PathBuf> {
    match path.file_name().and_then(|n| n.to_str()) {
        Some(name) if name == crate::launch::INPUT_SOCKET_FILE => {
            Some(path.with_file_name(crate::vmm::NATIVE_CONTROL_SOCKET))
        }
        Some(name) if name == crate::vmm::NATIVE_CONTROL_SOCKET => Some(path.to_path_buf()),
        _ => None,
    }
}

struct Client {
    path: PathBuf,
    stream: Option<UnixStream>,
    reader: Option<BufReader<UnixStream>>,
    retry_after: Option<Instant>,
}

impl Client {
    fn new(path: PathBuf) -> Self {
        Self { path, stream: None, reader: None, retry_after: None }
    }

    fn disconnect(&mut self) {
        self.reader = None;
        self.stream = None;
        self.retry_after = Some(Instant::now() + RECONNECT_BACKOFF);
    }

    fn send(&mut self, state: &GamepadState) {
        if self.stream.is_none() {
            if let Some(until) = self.retry_after
                && Instant::now() < until
            {
                return;
            }
            let Ok(stream) = connect_long(&self.path) else {
                self.disconnect();
                return;
            };
            if stream.set_read_timeout(Some(SOCKET_TIMEOUT)).is_err()
                || stream.set_write_timeout(Some(SOCKET_TIMEOUT)).is_err()
            {
                self.disconnect();
                return;
            }
            let Ok(read_clone) = stream.try_clone() else {
                self.disconnect();
                return;
            };
            self.stream = Some(stream);
            self.reader = Some(BufReader::new(read_clone));
            self.retry_after = None;
        }
        let line = state.to_rpc_line();
        let (Some(stream), Some(reader)) = (self.stream.as_mut(), self.reader.as_mut()) else {
            return;
        };
        if stream.write_all(line.as_bytes()).is_err() || stream.flush().is_err() || !drain_reply(reader) {
            self.disconnect();
        }
    }
}

fn drain_reply(reader: &mut BufReader<UnixStream>) -> bool {
    let mut seen = 0usize;
    loop {
        let buf = match reader.fill_buf() {
            Ok(b) if !b.is_empty() => b,
            Ok(_) => return false,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return false,
        };
        if let Some(nl) = buf.iter().position(|&b| b == b'\n') {
            reader.consume(nl + 1);
            return true;
        }
        let len = buf.len();
        seen = seen.saturating_add(len);
        reader.consume(len);
        if seen > MAX_REPLY_BYTES {
            return false;
        }
    }
}

fn run_sender(socket_path: PathBuf, shared: Arc<(Mutex<QueueState>, Condvar)>) {
    let mut client = Client::new(socket_path);
    let (lock, cv) = &*shared;
    loop {
        let next = {
            let mut q = lock.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if q.stop {
                    return;
                }
                if let Some(ev) = q.events.pop_front() {
                    break ev;
                }
                q = cv.wait(q).unwrap_or_else(|e| e.into_inner());
            }
        };
        client.send(&next);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;
    use std::sync::mpsc;

    #[test]
    fn rpc_line_and_analog_coalescing_work_cleanly() {
        let st = GamepadState {
            pad: 1,
            connected: true,
            buttons: 0x1001,
            lt: 120,
            rt: 255,
            lx: -1000,
            ly: 2000,
            rx: 3000,
            ry: -4000,
        };
        let parsed: serde_json::Value = serde_json::from_str(st.to_rpc_line().trim()).unwrap();
        assert_eq!(parsed["op"], "gamepad");
        assert_eq!(parsed["pad"], 1);
        assert_eq!(parsed["connected"], true);
        assert_eq!(parsed["buttons"], 0x1001);
        assert_eq!(parsed["lt"], 120);
        assert_eq!(parsed["rt"], 255);
        assert_eq!(parsed["lx"], -1000);
        assert_eq!(parsed["ly"], 2000);

        let mut q = QueueState::default();
        q.push(GamepadState { pad: 0, connected: true, lx: 100, ..Default::default() });
        q.push(GamepadState { pad: 0, connected: true, lx: 200, ..Default::default() });
        assert_eq!(q.events.len(), 1);
        assert_eq!(q.events[0].lx, 200);
        // Button change stays distinct.
        q.push(GamepadState { pad: 0, connected: true, buttons: 0x1000, lx: 200, ..Default::default() });
        assert_eq!(q.events.len(), 2);
        // Disconnect stays distinct.
        q.push(GamepadState { pad: 0, connected: false, ..Default::default() });
        assert_eq!(q.events.len(), 3);
    }

    #[test]
    fn gamepad_link_delivers_over_vmm_socket() {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let sock = dir.path().join("vmm.sock");
        let listener = UnixListener::bind(&sock).unwrap();
        let (tx, rx) = mpsc::channel::<serde_json::Value>();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            while reader.read_line(&mut line).unwrap_or(0) > 0 {
                let v: serde_json::Value = serde_json::from_str(line.trim()).unwrap();
                let _ = tx.send(v);
                stream.write_all(b"{\"ok\":true}\n").unwrap();
                stream.flush().unwrap();
                line.clear();
            }
        });

        let link = GamepadLink::open(&dir.path().join("input.sock")).unwrap();
        link.send(GamepadState {
            pad: 0,
            connected: true,
            buttons: 0x1000,
            rt: 200,
            lx: 12345,
            ..Default::default()
        });
        let got = rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(got["op"], "gamepad");
        assert_eq!(got["buttons"], 0x1000);
        assert_eq!(got["rt"], 200);
        assert_eq!(got["lx"], 12345);

        link.send(GamepadState { pad: 0, connected: false, ..Default::default() });
        let disc = rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(disc["connected"], false);

        drop(link);
        server.join().unwrap();
    }
}
