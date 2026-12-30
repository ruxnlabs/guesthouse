// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! RNDIS offsets are relative to the body, immediately after type and length.
//! Validate an entire batch before letting the first frame reach the port.

use std::collections::VecDeque;
use std::ops::Range;

use super::oid::{Adapter, MAX_PACKETS, OK, UNSUPPORTED};
use super::{ETHERNET_HEADER, word, words};

const PACKET: u32 = 1;
const INITIALIZE: u32 = 2;
const HALT: u32 = 3;
const QUERY: u32 = 4;
const SET: u32 = 5;
const RESET: u32 = 6;
const INDICATE: u32 = 7;
const KEEPALIVE: u32 = 8;
const COMPLETE: u32 = 1 << 31;
const MEDIA_CONNECT: u32 = 0x4001_000b;
const MEDIA_DISCONNECT: u32 = 0x4001_000c;
const HEADER: usize = 8;
const PACKET_HEADER: usize = 44;
// Newer Windows netvsc drivers reserve the last 36 bytes of an
// indicated range. Keep the Ethernet payload clear of that area.
const RX_TAIL: usize = 36;
const QUERY_HEADER: usize = 28;
pub(super) const MAX_TRANSFER: usize = 16 * 1024;

pub(super) struct Rndis {
    adapter: Adapter,
    initialized: bool,
}

impl Rndis {
    pub fn new(mac: [u8; 6], mtu: u16) -> Self {
        Self { adapter: Adapter::new(mac, mtu), initialized: false }
    }

    pub fn receiving(&self) -> bool {
        self.initialized && self.adapter.receiving()
    }

    pub fn link(&mut self, connected: bool) -> Option<Vec<u8>> {
        let changed = std::mem::replace(&mut self.adapter.connected, connected) != connected;
        if !self.initialized || !changed {
            return None;
        }
        let status = if connected { MEDIA_CONNECT } else { MEDIA_DISCONNECT };
        Some(words(&[INDICATE, 20, status, 0, 0]))
    }

    pub fn encapsulate(&self, frame: &[u8], dst: &mut Vec<u8>) -> bool {
        if !self.adapter.accepts(frame) {
            return false;
        }
        dst.clear();
        dst.resize(PACKET_HEADER, 0);
        let len = (PACKET_HEADER + frame.len() + RX_TAIL).next_multiple_of(8) as u32;
        dst[..4].copy_from_slice(&PACKET.to_le_bytes());
        dst[4..8].copy_from_slice(&len.to_le_bytes());
        dst[8..12].copy_from_slice(&((PACKET_HEADER - HEADER) as u32).to_le_bytes());
        dst[12..16].copy_from_slice(&(frame.len() as u32).to_le_bytes());
        dst.extend_from_slice(frame);
        dst.resize(len as usize, 0);
        true
    }

    /// The caller retains the byte snapshot while the backend is full.
    pub fn frames(&self, bytes: &[u8], out: &mut VecDeque<Range<usize>>) -> Option<()> {
        if !self.initialized || bytes.is_empty() || bytes.len() > MAX_TRANSFER {
            return None;
        }
        let mut start = 0;
        while start < bytes.len() {
            let msg = message(&bytes[start..])?;
            if word(msg, 0)? != PACKET || msg.len() < PACKET_HEADER || out.len() >= MAX_PACKETS {
                return None;
            }
            let frame = region(msg, 8, 12, PACKET_HEADER)?;
            if !(ETHERNET_HEADER..=self.adapter.frame_size()).contains(&frame.len()) {
                return None;
            }
            // Ethernet has no out-of-band data. Per-packet metadata (for
            // example a hash) need not be interpreted on a single queue.
            if word(msg, 20)? != 0 || word(msg, 24)? != 0 {
                return None;
            }
            if word(msg, 32)? != 0 {
                let info = region(msg, 28, 32, PACKET_HEADER)?;
                if info.end > frame.start {
                    return None;
                }
            }
            out.push_back(start + frame.start..start + frame.end);
            start += msg.len();
        }
        Some(())
    }

    /// A valid halt has a VMBus completion but no RNDIS reply.
    pub fn control(&mut self, bytes: &[u8]) -> Option<Option<Vec<u8>>> {
        let msg = message(bytes)?;
        let kind = word(msg, 0)?;
        let id = word(msg, HEADER)?;
        if !self.initialized && kind != INITIALIZE {
            return None;
        }
        let reply = match kind {
            INITIALIZE if msg.len() >= 24 => {
                if word(msg, 12)? != 1 || word(msg, 20)? < PACKET_HEADER as u32 {
                    return None;
                }
                self.adapter.reset();
                self.initialized = true;
                // RNDIS 1.0, connectionless Ethernet, eight-byte packet alignment.
                words(&[
                    INITIALIZE | COMPLETE,
                    52,
                    id,
                    OK,
                    1,
                    0,
                    1,
                    0,
                    MAX_PACKETS as u32,
                    MAX_TRANSFER as u32,
                    3,
                    0,
                    0,
                ])
            }
            HALT => {
                self.adapter.reset();
                self.initialized = false;
                return Some(None);
            }
            RESET => {
                self.adapter.reset();
                // AddressingReset asks the driver to restore its receive filters.
                words(&[RESET | COMPLETE, 16, OK, 1])
            }
            KEEPALIVE => words(&[KEEPALIVE | COMPLETE, 16, id, OK]),
            QUERY | SET if msg.len() >= QUERY_HEADER => {
                let oid = word(msg, 12)?;
                let input =
                    if word(msg, 16)? == 0 { &[][..] } else { &msg[region(msg, 20, 16, QUERY_HEADER)?] };
                if kind == SET {
                    words(&[SET | COMPLETE, 16, id, self.adapter.set(oid, input)])
                } else {
                    let result = self.adapter.query(oid);
                    let status = if result.is_some() { OK } else { UNSUPPORTED };
                    let data = result.unwrap_or_default();
                    let n = data.len() as u32;
                    let mut reply = words(&[QUERY | COMPLETE, 24 + n, id, status, n, 16]);
                    reply.extend(data);
                    reply
                }
            }
            _ => return None,
        };
        Some(Some(reply))
    }
}

fn message(bytes: &[u8]) -> Option<&[u8]> {
    let len = word(bytes, 4)? as usize;
    if !(HEADER..=MAX_TRANSFER).contains(&len) {
        return None;
    }
    bytes.get(..len)
}

fn region(msg: &[u8], offset: usize, length: usize, min: usize) -> Option<Range<usize>> {
    let start = HEADER.checked_add(word(msg, offset)? as usize)?;
    let end = start.checked_add(word(msg, length)? as usize)?;
    (start >= min && start.is_multiple_of(4) && end <= msg.len()).then_some(start..end)
}
