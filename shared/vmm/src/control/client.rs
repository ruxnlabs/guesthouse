// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! One client of the control server, however it is connected: what it sent, the answers, and what it holds down.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::held::{Held, InputTarget};
use super::worker::{OpRequest, OpSender, is_offloaded_op};
use super::{MAX_REQUEST_BYTES, parse_gamepad_state, parse_send_input_events};
use crate::os::{OwnedObject, RawObject};
use crate::traits::VmmGamepadState;

/// Idle timeout for non-persistent connected clients (or stalled partial lines).
pub(super) const CLIENT_IDLE_TIMEOUT: Duration = Duration::from_secs(5);
/// Maximum queued outgoing bytes per client before disconnecting a stalled reader.
const MAX_WRITE_BUF_BYTES: usize = 256 * 1024;

pub(super) struct ClientConn<S> {
    pub(super) id: u64,
    pub(super) stream: S,
    pub(super) read_buf: Vec<u8>,
    pub(super) pending_fd: Option<OwnedObject>,
    pub(super) write_buf: VecDeque<u8>,
    pub(super) last_activity: Instant,
    pub(super) in_flight: bool,
    pub(super) eof: bool,
    pub(super) close_after_write: bool,
    pub(super) quit_after_write: bool,
    pub(super) want_read_event: bool,
    pub(super) want_write_event: bool,
    /// True once this client has issued a valid `send_input` RPC (e.g. `rmhost` / `mcp-screen`),
    /// allowing it to stay persistently connected with 0 idle wakeups while cleanly idle.
    pub(super) persistent_input: bool,
    /// Keys and buttons currently held down by this client (auto-released on disconnect).
    pub(super) held: Held,
    /// Bitmask of virtual gamepad slots (`0..4`) connected by this client (unplugged on disconnect).
    pub(super) connected_gamepads: u8,
}

impl<S> ClientConn<S> {
    pub(super) fn new(id: u64, stream: S) -> Self {
        Self {
            id,
            stream,
            read_buf: Vec::new(),
            pending_fd: None,
            write_buf: VecDeque::new(),
            last_activity: Instant::now(),
            in_flight: false,
            eof: false,
            close_after_write: false,
            quit_after_write: false,
            want_read_event: true,
            want_write_event: false,
            persistent_input: false,
            held: Held::default(),
            connected_gamepads: 0,
        }
    }

    pub(super) fn disconnect_gamepads(&mut self, target: &InputTarget<'_>) {
        let mask = std::mem::take(&mut self.connected_gamepads);
        for pad in 0..4u8 {
            let owner = &target.pads[usize::from(pad)];
            if (mask & (1u8 << pad)) != 0 && owner.get() == Some(self.id) {
                owner.set(None);
                let _ =
                    target.vm.send_gamepad(VmmGamepadState { pad, connected: false, ..Default::default() });
            }
        }
    }

    pub(super) fn queue_json(&mut self, val: &Value) -> bool {
        let mut line = val.to_string();
        line.push('\n');
        self.queue_bytes(line.as_bytes())
    }

    pub(super) fn queue_bytes(&mut self, data: &[u8]) -> bool {
        if self.write_buf.len().saturating_add(data.len()) > MAX_WRITE_BUF_BYTES {
            return false;
        }
        self.write_buf.extend(data);
        true
    }

    pub(super) fn is_idle_exempt(&self) -> bool {
        self.in_flight || (self.persistent_input && self.read_buf.is_empty() && self.write_buf.is_empty())
    }
}

/// Append incoming bytes while strictly capping total buffered unread input per client
/// (and any single JSON-RPC line) at [`MAX_REQUEST_BYTES`].
pub(super) fn append_checked_input<S>(client: &mut ClientConn<S>, incoming: &[u8]) -> bool {
    if client.read_buf.len().saturating_add(incoming.len()) > MAX_REQUEST_BYTES {
        let _ = client.queue_json(&json!({"ok": false, "error": "request exceeds maximum line length"}));
        client.read_buf.clear();
        client.close_after_write = true;
        return false;
    }
    client.read_buf.extend_from_slice(incoming);
    true
}

/// Answer the whole lines there are, or hand them to the worker, which answers to the client `fd`.
pub(super) fn process_buffered_lines<S>(
    fd: RawObject,
    client: &mut ClientConn<S>,
    target: &InputTarget<'_>,
    op_tx: &OpSender,
) {
    while !client.in_flight && !client.close_after_write {
        let line_bytes = if let Some(nl) = client.read_buf.iter().position(|&b| b == b'\n') {
            client.read_buf.drain(..=nl).collect::<Vec<u8>>()
        } else if client.eof && !client.read_buf.is_empty() {
            std::mem::take(&mut client.read_buf)
        } else {
            break;
        };

        let line = match String::from_utf8(line_bytes) {
            Ok(s) => s,
            Err(err) => {
                client.pending_fd = None;
                let _ = client.queue_json(&json!({"ok": false, "error": format!("invalid utf-8: {err}")}));
                client.close_after_write = true;
                break;
            }
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        let attached_fd = client.pending_fd.take();
        let req = match serde_json::from_str::<Value>(trimmed) {
            Ok(v) => v,
            Err(err) => {
                drop(attached_fd);
                let _ = client.queue_json(&json!({"ok": false, "error": format!("invalid json: {err}")}));
                continue;
            }
        };

        if is_offloaded_op(&req) {
            let op_fd = if req["op"].as_str() == Some("disc_change") && req["use_fd"].as_bool() == Some(true)
            {
                attached_fd
            } else {
                drop(attached_fd);
                None
            };
            match op_tx.try_send(OpRequest { client_id: client.id, fd, req, attached_fd: op_fd }) {
                Ok(()) => {
                    client.in_flight = true;
                    break;
                }
                Err(err) => {
                    drop(err);
                    let _ = client.queue_json(&json!({"ok": false, "error": "control op queue busy"}));
                    continue;
                }
            }
        }

        if req["op"].as_str() == Some("gamepad") {
            drop(attached_fd);
            let reply = match parse_gamepad_state(&req) {
                Ok(state) => {
                    client.persistent_input = true;
                    let owner = &target.pads[usize::from(state.pad)];
                    let anothers = !state.connected && owner.get().is_some_and(|id| id != client.id);
                    match if anothers { Ok(()) } else { target.vm.send_gamepad(state) } {
                        Ok(()) => {
                            if !anothers {
                                owner.set(state.connected.then_some(client.id));
                            }
                            let bit = 1u8 << state.pad;
                            if state.connected {
                                client.connected_gamepads |= bit;
                            } else {
                                client.connected_gamepads &= !bit;
                            }
                            json!({"ok": true})
                        }
                        Err(err) => json!({"ok": false, "error": err}),
                    }
                }
                Err(err) => json!({"ok": false, "error": err}),
            };
            if !client.queue_json(&reply) {
                client.close_after_write = true;
                break;
            }
            continue;
        }

        if req["op"].as_str() == Some("send_input") {
            drop(attached_fd);
            let reply = match parse_send_input_events(&req) {
                Ok(events) => {
                    client.persistent_input = true;
                    if events.is_empty() {
                        json!({"ok": true})
                    } else {
                        // Not every client looks at the answer, and it won't say a second time that a key is up.
                        let released = client.held.clone().take_released(&events);
                        let releases = released.releases();
                        match target.send_or_owe(&events, released, 0, Duration::ZERO) {
                            Ok(()) => {
                                client.held.update(&events);
                                json!({"ok": true})
                            }
                            Err(err) => {
                                let _ = client.held.take_released(&releases);
                                json!({"ok": false, "error": err})
                            }
                        }
                    }
                }
                Err(err) => json!({"ok": false, "error": err}),
            };
            if !client.queue_json(&reply) {
                client.close_after_write = true;
                break;
            }
            continue;
        }

        let (reply, is_quit) = op_tx.answer(&req, attached_fd, target.vm);
        if !client.queue_json(&reply) {
            client.close_after_write = true;
            break;
        }
        if is_quit {
            client.quit_after_write = true;
            client.close_after_write = true;
            break;
        }
    }
}
