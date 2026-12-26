// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! The NDIS properties exposed by one Ethernet queue with software checksums.

use super::{ETHERNET_HEADER, word, words};

pub(super) const OK: u32 = 0;
pub(super) const UNSUPPORTED: u32 = 0xc000_00bb;
const INVALID: u32 = 0xc001_0015;
const SUPPORTED: u32 = 0x0001_0101;
const HARDWARE: u32 = 0x0001_0102;
const MEDIA: u32 = 0x0001_0103;
const ACTIVE_MEDIA: u32 = 0x0001_0104;
const MAX_LOOKAHEAD: u32 = 0x0001_0105;
const MTU: u32 = 0x0001_0106;
const SPEED: u32 = 0x0001_0107;
const TX_SPACE: u32 = 0x0001_0108;
const RX_SPACE: u32 = 0x0001_0109;
const TX_BLOCK: u32 = 0x0001_010a;
const RX_BLOCK: u32 = 0x0001_010b;
const VENDOR_ID: u32 = 0x0001_010c;
const DESCRIPTION: u32 = 0x0001_010d;
const FILTER: u32 = 0x0001_010e;
const LOOKAHEAD: u32 = 0x0001_010f;
const DRIVER: u32 = 0x0001_0110;
const FRAME_SIZE: u32 = 0x0001_0111;
const PROTOCOL_OPTIONS: u32 = 0x0001_0112;
const MAC_OPTIONS: u32 = 0x0001_0113;
const DISCONNECTED: u32 = 0x0001_0114;
const MAX_SEND: u32 = 0x0001_0115;
const VENDOR_VERSION: u32 = 0x0001_0116;
const RSS_CAPABILITIES: u32 = 0x0001_0203;
const MAX_SPEED: u32 = 0x0001_0206;
const LINK_STATE: u32 = 0x0001_0207;
const FRIENDLY_NAME: u32 = 0x0002_0216;
const PERMANENT: u32 = 0x0101_0101;
const CURRENT: u32 = 0x0101_0102;
const MULTICAST: u32 = 0x0101_0103;
const MAX_MULTICAST: u32 = 0x0101_0104;
const OFFLOAD_STATE: u32 = 0xfc01_020b;
const OFFLOAD_PARAMETERS: u32 = 0xfc01_020c;
const OFFLOAD_CAPABILITIES: u32 = 0xfc01_020d;

const PROPERTIES: &[u32] = &[
    SUPPORTED,
    HARDWARE,
    MEDIA,
    ACTIVE_MEDIA,
    MAX_LOOKAHEAD,
    MTU,
    SPEED,
    TX_SPACE,
    RX_SPACE,
    TX_BLOCK,
    RX_BLOCK,
    VENDOR_ID,
    DESCRIPTION,
    FILTER,
    LOOKAHEAD,
    DRIVER,
    FRAME_SIZE,
    PROTOCOL_OPTIONS,
    MAC_OPTIONS,
    DISCONNECTED,
    MAX_SEND,
    VENDOR_VERSION,
    RSS_CAPABILITIES,
    MAX_SPEED,
    LINK_STATE,
    FRIENDLY_NAME,
    PERMANENT,
    CURRENT,
    MULTICAST,
    MAX_MULTICAST,
    OFFLOAD_STATE,
    OFFLOAD_PARAMETERS,
    OFFLOAD_CAPABILITIES,
];

const DIRECTED: u32 = 1;
const LISTED: u32 = 2;
const ALL_MULTICAST: u32 = 4;
const BROADCAST: u32 = 8;
const PROMISCUOUS: u32 = 32;
const MAX_ADDRESSES: usize = 32;
const LINK_BPS: u64 = 10_000_000_000;
pub(super) const MAX_PACKETS: usize = 8;

pub(super) struct Adapter {
    mac: [u8; 6],
    mtu: u32,
    lookahead: u32,
    filter: u32,
    multicast: Vec<u8>,
    pub connected: bool,
}

impl Adapter {
    pub fn new(mac: [u8; 6], mtu: u16) -> Self {
        Self {
            mac,
            mtu: mtu.into(),
            lookahead: mtu.into(),
            filter: 0,
            multicast: Vec::new(),
            connected: true,
        }
    }

    pub fn reset(&mut self) {
        self.lookahead = self.mtu;
        self.filter = 0;
        self.multicast.clear();
    }

    pub fn frame_size(&self) -> usize {
        self.mtu as usize + ETHERNET_HEADER
    }

    pub fn receiving(&self) -> bool {
        self.filter != 0 && self.connected
    }

    pub fn accepts(&self, frame: &[u8]) -> bool {
        if !(ETHERNET_HEADER..=self.frame_size()).contains(&frame.len()) || !self.receiving() {
            return false;
        }
        let address = &frame[..6];
        if self.filter & PROMISCUOUS != 0 {
            true
        } else if address == [0xff; 6] {
            self.filter & BROADCAST != 0
        } else if address[0] & 1 == 1 {
            self.filter & ALL_MULTICAST != 0
                || (self.filter & LISTED != 0
                    && self.multicast.as_chunks::<6>().0.iter().any(|a| a == address))
        } else {
            self.filter & DIRECTED != 0 && address == self.mac
        }
    }

    pub fn query(&self, oid: u32) -> Option<Vec<u8>> {
        let size = self.frame_size() as u32;
        let value = match oid {
            SUPPORTED => return Some(words(PROPERTIES)),
            HARDWARE | MEDIA | ACTIVE_MEDIA | PROTOCOL_OPTIONS => 0,
            MTU | MAX_LOOKAHEAD => self.mtu,
            LOOKAHEAD => self.lookahead,
            TX_BLOCK | RX_BLOCK | FRAME_SIZE => size,
            RX_SPACE | TX_SPACE => size * 256,
            SPEED => (LINK_BPS / 100) as u32,
            DISCONNECTED => u32::from(!self.connected),
            VENDOR_ID => u32::from_be_bytes([0, self.mac[0], self.mac[1], self.mac[2]]),
            DESCRIPTION => return Some(b"Guesthouse\0".to_vec()),
            DRIVER => return Some(0x061eu16.to_le_bytes().to_vec()),
            VENDOR_VERSION => 1 << 16,
            FILTER => self.filter,
            MAC_OPTIONS => 0x0d, // Copy lookahead, synchronous transfer and no local loopback.
            MAX_SEND => MAX_PACKETS as u32,
            CURRENT | PERMANENT => return Some(self.mac.to_vec()),
            MULTICAST => return Some(self.multicast.clone()),
            MAX_MULTICAST => MAX_ADDRESSES as u32,
            FRIENDLY_NAME => {
                // Windows waits for the full NDIS WCHAR[256] field before
                // continuing adapter initialization, even for a short name.
                let mut name = Vec::with_capacity(512);
                name.extend("Guesthouse Ethernet".encode_utf16().flat_map(u16::to_le_bytes));
                name.resize(512, 0);
                return Some(name);
            }
            MAX_SPEED => return Some(LINK_BPS.to_le_bytes().repeat(2)),
            LINK_STATE => {
                let mut state = object(0x80, 1, 40);
                state[4] = if self.connected { 1 } else { 2 };
                state[8] = 2; // Full duplex.
                state[16..24].copy_from_slice(&LINK_BPS.to_le_bytes());
                state[24..32].copy_from_slice(&LINK_BPS.to_le_bytes());
                return Some(state);
            }
            // Drivers still require a valid object header when no offload is enabled.
            OFFLOAD_STATE | OFFLOAD_CAPABILITIES => return Some(object(0xa7, 3, 156)),
            RSS_CAPABILITIES => {
                let mut caps = object(0x88, 2, 18);
                caps[8] = 1; // One interrupt and one receive queue.
                caps[12] = 1;
                return Some(caps);
            }
            _ => return None,
        };
        Some(value.to_le_bytes().to_vec())
    }

    pub fn set(&mut self, oid: u32, data: &[u8]) -> u32 {
        match oid {
            FILTER | LOOKAHEAD if data.len() == 4 => {
                let value = word(data, 0).unwrap();
                if oid == FILTER {
                    if value & !(DIRECTED | BROADCAST | LISTED | ALL_MULTICAST | PROMISCUOUS) != 0 {
                        return UNSUPPORTED;
                    }
                    self.filter = value;
                } else if value <= self.mtu {
                    self.lookahead = value;
                } else {
                    return INVALID;
                }
            }
            MULTICAST if data.len() <= MAX_ADDRESSES * 6 && data.len().is_multiple_of(6) => {
                self.multicast.clear();
                self.multicast.extend_from_slice(data);
            }
            OFFLOAD_PARAMETERS if data.len() >= 20 && data[0] == 0x80 => {
                let size = usize::from(u16::from_le_bytes([data[2], data[3]]));
                if !(20..=data.len()).contains(&size) {
                    return INVALID;
                }
                // Zero keeps a setting, one turns it off. A request to turn
                // anything on must fail or the guest could omit checksums.
                if data[4..15].iter().chain(&data[20..size]).any(|&v| v > 1) {
                    return UNSUPPORTED;
                }
            }
            FILTER | LOOKAHEAD | MULTICAST | OFFLOAD_PARAMETERS => return INVALID,
            _ => return UNSUPPORTED,
        }
        OK
    }
}

fn object(kind: u8, revision: u8, size: u16) -> Vec<u8> {
    let mut buffer = vec![0; usize::from(size)];
    buffer[0] = kind;
    buffer[1] = revision;
    buffer[2..4].copy_from_slice(&size.to_le_bytes());
    buffer
}
