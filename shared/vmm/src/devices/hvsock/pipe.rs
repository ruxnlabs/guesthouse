// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Keep at most one packet in flight each way on an open channel. A slow reader stops the
//! corresponding producer without stopping traffic in the other direction.

use std::io::ErrorKind;

use super::{Stream, VmbusChannelHandle, VmmError, Work};
use crate::devices::vmbus::{VmbusPacket, VmbusPacketKind};

const DATA: u32 = 1;
const HEADER: usize = 8;
const MAX_DATA: usize = 16 * 1024;
// Leave room for the packet descriptor and index footer even on a one-page ring.
const CHUNK: usize = 2048;
const BATCH: usize = 32;
// Bound both the copy and the time spent under the bus lock, even if a
// guest keeps writing while its CLOSE_CHANNEL is being processed.
const TAIL_BYTES: usize = 256 * 1024;
const TAIL_RING_BYTES: usize = 512 * 1024;
// VMBus packet descriptor (16 bytes) plus trailing index footer (8 bytes).
const VMBUS_OVERHEAD: usize = 24;

/// A final reply can outlive its relid. This holds no guest memory.
pub(super) struct Tail {
    bytes: Vec<u8>,
    start: usize,
    fin: bool,
}

impl Tail {
    pub fn flush(&mut self, stream: &mut impl Stream) -> Result<Work, VmmError> {
        let mut progress = false;
        if self.start < self.bytes.len() {
            match stream.write(&self.bytes[self.start..]) {
                Ok(0) => return Err(VmmError::NoDevice),
                Ok(n) => {
                    self.start += n;
                    progress = true;
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => {}
                Err(e) => return Err(e.into()),
            }
        }
        if self.start == self.bytes.len() {
            if !self.fin {
                return Ok(Work::Truncated);
            }
            stream.shutdown_write()?;
            return Ok(Work::Closed);
        }
        Ok(Work::Wait { read: false, write: true, draining: false, half_closed: true, progress })
    }
}

pub(super) struct Pipe {
    channel: VmbusChannelHandle,
    to_guest: Vec<u8>,
    pending: usize,
    host_fin: bool,
    to_host: Vec<u8>,
    start: usize,
    guest_fin: bool,
}

fn decode(packet: VmbusPacket) -> Result<Vec<u8>, VmmError> {
    let invalid = || VmmError::bad_argument("invalid Hyper-V socket byte pipe packet");
    let mut bytes = packet.payload;
    if packet.kind != VmbusPacketKind::Inband
        || packet.flags != 0
        || !packet.ranges.is_empty()
        || bytes.len() < HEADER
        || bytes[..4] != DATA.to_le_bytes()
    {
        return Err(invalid());
    }
    let count = u32::from_le_bytes(bytes[4..HEADER].try_into().unwrap()) as usize;
    if count > MAX_DATA || bytes.len() != HEADER + count.next_multiple_of(8) {
        return Err(invalid());
    }
    bytes.truncate(HEADER + count);
    Ok(bytes)
}

impl Pipe {
    /// Windows may post its close before the worker gets the ring event.
    /// Finish short writes first and preserve only validated, unpadded data.
    pub fn take_tail(&self) -> Option<Tail> {
        if self.guest_fin {
            return None;
        }
        let mut bytes = self.to_host[self.start..].to_vec();
        let mut budget = self.channel.guest_pending_bytes().min(TAIL_RING_BYTES);
        let mut fin = false;
        while budget > 0 {
            let Some(packet) = self.channel.try_recv_packet().ok()? else { break };
            let wire = VMBUS_OVERHEAD + packet.payload.len();
            let data = decode(packet).ok()?;
            if data.len() == HEADER {
                fin = true;
                break;
            }
            if wire > budget || bytes.len() + data.len() - HEADER > TAIL_BYTES {
                return None;
            }
            budget -= wire;
            bytes.extend_from_slice(&data[HEADER..]);
        }
        Some(Tail { bytes, start: 0, fin })
    }

    pub fn new(channel: VmbusChannelHandle) -> Self {
        // Scale host->guest packets to the negotiated ring while leaving room for multiple
        // packets in flight and never exceeding the 16 KiB byte-pipe limit (or 2 KiB on a 1-page ring).
        let chunk = (channel.send_ring_capacity() / 4).clamp(CHUNK, MAX_DATA) & !7;
        let mut to_guest = vec![0; HEADER + chunk];
        to_guest[..4].copy_from_slice(&DATA.to_le_bytes());
        Self {
            channel,
            to_guest,
            pending: 0,
            host_fin: false,
            to_host: Vec::new(),
            start: 0,
            guest_fin: false,
        }
    }

    /// A zero-length data packet is a FIN. Only deliver it after all
    /// preceding bytes have reached the socket, including any short write.
    fn read_guest(&mut self, stream: &mut impl Stream) -> Result<bool, VmmError> {
        if self.guest_fin {
            return Ok(false);
        }
        if self.start == self.to_host.len() {
            let Some(packet) = self.channel.try_recv_packet()? else { return Ok(false) };
            self.to_host = decode(packet)?;
            self.start = HEADER;
            if self.to_host.len() == HEADER {
                self.guest_fin = true;
                stream.shutdown_write()?;
                return Ok(true);
            }
        }
        match stream.write(&self.to_host[self.start..]) {
            Ok(0) => Err(VmmError::NoDevice),
            Ok(n) => {
                self.start += n;
                Ok(true)
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock => Ok(false),
            Err(e) => Err(e.into()),
        }
    }

    fn read_host(&mut self, stream: &mut impl Stream) -> Result<bool, VmmError> {
        if self.host_fin {
            return Ok(false);
        }
        if self.pending == 0 {
            let count = match stream.read(&mut self.to_guest[HEADER..]) {
                Ok(n) => n,
                Err(e) if e.kind() == ErrorKind::WouldBlock => return Ok(false),
                Err(e) => return Err(e.into()),
            };
            self.to_guest[4..HEADER].copy_from_slice(&(count as u32).to_le_bytes());
            self.pending = HEADER + count;
        }
        if !self.channel.send_inband(&self.to_guest[..self.pending], 0, false)? {
            return Ok(false);
        }
        self.host_fin = self.pending == HEADER;
        self.pending = 0;
        Ok(true)
    }

    pub fn run(&mut self, stream: &mut impl Stream) -> Result<Work, VmmError> {
        let mut progress = false;
        for _ in 0..BATCH {
            let received = self.read_guest(stream)?;
            let sent = self.read_host(stream)?;
            if !received && !sent {
                // The guest can stop reading before a ring fills. Even a
                // single unconsumed packet must start the stall timer.
                let draining = self.pending != 0 || !self.channel.guest_drained();
                if self.host_fin && self.guest_fin && !draining {
                    return Ok(Work::Closed);
                }
                return Ok(Work::Wait {
                    read: !self.host_fin && self.pending == 0,
                    write: self.start != self.to_host.len(),
                    draining,
                    progress,
                    half_closed: self.guest_fin || self.host_fin,
                });
            }
            progress = true;
        }
        Ok(Work::Again)
    }
}
