// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! NVSP negotiation and flow control. There is one channel, one guest send
//! in progress and at most one unpublished receive. Each published receive
//! occupies its own slot until the guest completes that exact transaction.

use std::collections::VecDeque;
use std::ops::Range;

use super::oid::UNSUPPORTED;
use super::rndis::{MAX_TRANSFER, Rndis};
use super::{FramePort, Work, word, words};
use crate::devices::vmbus::{DataBuffer, Transfer, VmbusChannelHandle, VmbusPacket, VmbusPacketKind};
use crate::error::VmmError;

const V1: u32 = 2;
const V2: u32 = 0x30002;
const V4: u32 = 0x40000;
const V5: u32 = 0x50000;
const V6: u32 = 0x60000;
const V61: u32 = 0x60001;
const INIT: u32 = 1;
const INIT_DONE: u32 = 2;
const NDIS_VERSION: u32 = 100;
const GRANT_RX: u32 = 101;
const RX_DONE: u32 = 102;
const REVOKE_RX: u32 = 103;
const GRANT_TX: u32 = 104;
const TX_DONE: u32 = 105;
const REVOKE_TX: u32 = 106;
const RNDIS: u32 = 107;
const RNDIS_DONE: u32 = 108;
const NDIS_CONFIG: u32 = 125;
const SWITCH_PATH: u32 = 129;
const EXTENDED_QUERY: u32 = 131;
const EXTENDED_REPLY: u32 = 132;
const SUBCHANNEL: u32 = 133;
const SUCCESS: u32 = 1;
const FAILED: u32 = 2;
const BAD_PACKET: u32 = 5;
const DATA: u32 = 0;
const CONTROL: u32 = 1;
const NO_SECTION: u32 = u32::MAX;
const RX_SLOT: usize = 2048;
const TX_SLOT: usize = 6144;
const BATCH: usize = 64;
const COMPLETION_REQUESTED: u16 = 1;

struct Grant {
    buffer: DataBuffer,
    set: u16,
}

struct Receive {
    grant: Grant,
    free: Vec<u16>,
    outstanding: Vec<u64>,
}

impl Receive {
    fn complete(&mut self, id: u64) {
        let index = id as u16;
        if let Some(slot) = self.outstanding.get_mut(usize::from(index))
            && id != 0
            && *slot == id
        {
            *slot = 0;
            self.free.push(index);
        }
    }
}

pub(super) struct Session {
    channel: VmbusChannelHandle,
    version: u32,
    ndis: bool,
    rndis: Rndis,
    rx: Option<Receive>,
    tx: Option<Grant>,
    serial: u64,
    outgoing: Vec<u8>,
    frames: VecDeque<Range<usize>>,
    completion: Option<(u64, Vec<u8>)>,
    incoming: Vec<u8>,
    transfer: Vec<u8>,
    control: bool,
}

impl Session {
    pub fn new(channel: VmbusChannelHandle, mac: [u8; 6], mtu: u16) -> Self {
        Self {
            channel,
            version: 0,
            ndis: false,
            rndis: Rndis::new(mac, mtu),
            rx: None,
            tx: None,
            serial: 0,
            outgoing: Vec::new(),
            frames: VecDeque::new(),
            completion: None,
            incoming: Vec::new(),
            transfer: Vec::new(),
            control: false,
        }
    }

    pub fn run(&mut self, port: &mut impl FramePort) -> Result<Work, VmmError> {
        for _ in 0..BATCH {
            while let Some(range) = self.frames.front() {
                if port.connected() && !port.transmit(&self.outgoing[range.clone()]) {
                    return Ok(Work::Wait);
                }
                self.frames.pop_front();
            }
            if let Some((id, bytes)) = &self.completion {
                if !self.channel.send_completion(bytes, *id)? {
                    return Ok(Work::Wait);
                }
                self.completion = None;
            }

            // Always leave a slot for a control reply. A guest that holds
            // all slots can still post the completions needed to free them.
            let mut work = false;
            if self.transfer.is_empty() {
                if let Some(indication) = self.rndis.link(port.connected()) {
                    self.control = true;
                    self.transfer = indication;
                } else if self.rndis.receiving()
                    && self.rx.as_ref().is_some_and(|rx| rx.free.len() > 1)
                    && port.receive(&mut self.incoming)
                {
                    work = true;
                    self.control = false;
                    self.rndis.encapsulate(&self.incoming, &mut self.transfer);
                }
            }
            if !self.transfer.is_empty() && self.rx.as_ref().is_some_and(|rx| !rx.free.is_empty()) {
                if !self.publish()? {
                    return Ok(Work::Wait);
                }
                work = true;
            }
            if let Some(packet) = self.channel.try_recv_packet()? {
                self.dispatch(packet);
                work = true;
            }
            if !work {
                return Ok(Work::Wait);
            }
        }
        Ok(Work::Again)
    }

    fn publish(&mut self) -> Result<bool, VmmError> {
        let mut payload = [0; 40];
        payload[..4].copy_from_slice(&RNDIS.to_le_bytes());
        payload[4..8].copy_from_slice(&u32::from(self.control).to_le_bytes());
        payload[8..12].copy_from_slice(&NO_SECTION.to_le_bytes());
        let size = self.message_size();
        let rx = self.rx.as_mut().unwrap();
        let index = *rx.free.last().unwrap();
        // Keep the generation across revocations. A delayed or duplicate
        // completion must never return a reused page to the free list.
        let serial = (self.serial.wrapping_add(1) & (u64::MAX >> 16)).max(1);
        let id = (serial << 16) | u64::from(index);
        if !self.channel.send_transfer(Transfer {
            buffer: &rx.grant.buffer,
            set: rx.grant.set,
            offset: usize::from(index) * RX_SLOT,
            bytes: &self.transfer,
            transaction_id: id,
            payload: &payload[..size],
        })? {
            return Ok(false);
        }
        self.serial = serial;
        rx.free.pop();
        rx.outstanding[usize::from(index)] = id;
        self.transfer.clear();
        Ok(true)
    }

    /// The fixed NVSP union grew in 6.1. Some guests require all of it even
    /// for messages that carry a single status word.
    fn message_size(&self) -> usize {
        if self.version >= V61 { 40 } else { 28 }
    }

    fn dispatch(&mut self, packet: VmbusPacket) {
        let bytes = &packet.payload;
        let kind = word(bytes, 0);
        if packet.kind == VmbusPacketKind::Completion {
            if (bytes.is_empty() || (kind == Some(RNDIS_DONE) && bytes.len() >= 8))
                && let Some(rx) = &mut self.rx
            {
                rx.complete(packet.transaction_id);
            }
            return;
        }
        let mut reply = match kind {
            Some(INIT) if self.version == 0 && bytes.len() >= 12 => {
                let v = word(bytes, 4).unwrap();
                let supported = matches!(v, V1 | V2 | V4 | V5 | V6 | V61);
                if supported {
                    self.version = v;
                }
                // Only v1 reads the negotiated version field. Later drivers
                // offer one version at a time and inspect the status.
                let legacy = if v == V1 { V1 } else { u32::MAX };
                words(&[INIT_DONE, legacy, 34, u32::from(supported)])
            }
            Some(RNDIS) => {
                let status = if self.send(&packet).is_some() {
                    SUCCESS
                } else {
                    self.frames.clear();
                    BAD_PACKET
                };
                words(&[RNDIS_DONE, status])
            }
            Some(kind) if self.version != 0 => self.configure(kind, bytes),
            _ => Vec::new(),
        };
        if packet.flags & COMPLETION_REQUESTED != 0 {
            if !reply.is_empty() {
                reply.resize(self.message_size(), 0);
            }
            self.completion = Some((packet.transaction_id, reply));
        }
    }

    fn configure(&mut self, kind: u32, bytes: &[u8]) -> Vec<u8> {
        let set = word(bytes, 4).map(|id| id as u16);
        match kind {
            NDIS_CONFIG if bytes.len() >= 20 => {
                // Both directions use the configured Ethernet MTU. No VF,
                // VLAN, receive coalescing or other optional path is offered.
            }
            NDIS_VERSION if bytes.len() >= 12 => {
                self.ndis = matches!(word(bytes, 4), Some(5 | 6));
            }
            GRANT_RX => {
                if self.rx.is_none()
                    && let Some(grant) = self.grant(bytes)
                {
                    let count = (grant.buffer.size() / RX_SLOT).min(u16::MAX as usize);
                    if count >= 2 {
                        self.rx = Some(Receive {
                            grant,
                            free: (0..count as u16).rev().collect(),
                            outstanding: vec![0; count],
                        });
                        return words(&[
                            RX_DONE,
                            SUCCESS,
                            1,
                            0,
                            RX_SLOT as u32,
                            count as u32,
                            (count * RX_SLOT) as u32,
                        ]);
                    }
                }
                return words(&[RX_DONE, FAILED, 0]);
            }
            GRANT_TX => {
                if self.tx.is_none()
                    && let Some(grant) = self.grant(bytes)
                    && grant.buffer.size() >= TX_SLOT
                {
                    self.tx = Some(grant);
                    return words(&[TX_DONE, SUCCESS, TX_SLOT as u32]);
                }
                return words(&[TX_DONE, FAILED, 0]);
            }
            REVOKE_RX if self.rx.as_ref().is_some_and(|rx| Some(rx.grant.set) == set) => {
                self.rx = None;
                self.transfer.clear();
            }
            REVOKE_TX if self.tx.as_ref().is_some_and(|tx| Some(tx.set) == set) => self.tx = None,
            SWITCH_PATH => {}
            EXTENDED_QUERY => return words(&[EXTENDED_REPLY, UNSUPPORTED, 0]),
            SUBCHANNEL => return words(&[SUBCHANNEL, FAILED, 0]),
            _ => {}
        }
        Vec::new()
    }

    fn grant(&self, bytes: &[u8]) -> Option<Grant> {
        let buffer = self.channel.data_buffer(word(bytes, 4)?).ok()?;
        Some(Grant { buffer, set: word(bytes, 8)? as u16 })
    }

    fn send(&mut self, packet: &VmbusPacket) -> Option<()> {
        if !self.ndis || self.rx.is_none() {
            return None;
        }
        let msg = &packet.payload;
        let path = word(msg, 4)?;
        let index = word(msg, 8)?;
        let section = word(msg, 12)? as usize;
        if section > TX_SLOT || (index == NO_SECTION) != (section == 0) {
            return None;
        }
        // A send may put just its headers in the shared section and append
        // GPA-direct data. Bound the concatenation before allocating it.
        let total =
            packet.ranges.iter().try_fold(section, |sum, r| sum.checked_add(usize::try_from(r.len).ok()?))?;
        if total == 0 || total > MAX_TRANSFER {
            return None;
        }
        self.outgoing.resize(total, 0);
        if section != 0 {
            let tx = self.tx.as_ref()?;
            let offset = (index as usize).checked_mul(TX_SLOT)?;
            if offset.checked_add(TX_SLOT)? > tx.buffer.size() {
                return None;
            }
            self.channel.read_buffer(&tx.buffer, offset, &mut self.outgoing[..section]).ok()?;
        }
        if total != section {
            self.channel.read_direct(&packet.ranges, &mut self.outgoing[section..]).ok()?;
        }
        match path {
            DATA => self.rndis.frames(&self.outgoing, &mut self.frames),
            CONTROL if self.transfer.is_empty() => {
                if let Some(reply) = self.rndis.control(&self.outgoing)? {
                    self.control = true;
                    self.transfer = reply;
                }
                Some(())
            }
            _ => None,
        }
    }
}
