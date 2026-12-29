// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Simulate the network guest on real rings, including the two additional
//! page sets and GPA-direct sends. No host network or hypervisor is needed.

use super::*;
use crate::devices::netvsp::{FramePort, NetVsp, Work};

const MAC: [u8; 6] = [2, 1, 2, 3, 4, 5];
const RECV: u64 = 30 << 12;
const SEND: u64 = 40 << 12;
const DIRECT: u64 = 50 << 12;

#[derive(Default)]
struct Port {
    full: bool,
    down: bool,
    incoming: VecDeque<Vec<u8>>,
    sent: Vec<Vec<u8>>,
}

impl FramePort for Port {
    fn transmit(&mut self, frame: &[u8]) -> bool {
        if self.full {
            return false;
        }
        self.sent.push(frame.to_vec());
        true
    }

    fn receive(&mut self, frame: &mut Vec<u8>) -> bool {
        let Some(next) = self.incoming.pop_front() else { return false };
        *frame = next;
        true
    }

    fn connected(&self) -> bool {
        !self.down
    }
}

struct Peer {
    guest: Guest,
    card: Arc<NetVsp>,
    port: Port,
}

fn fields(words: &[u32]) -> Vec<u8> {
    words.iter().copied().flat_map(u32::to_le_bytes).collect()
}

fn ethernet(byte: u8) -> Vec<u8> {
    let mut frame = vec![byte; 60];
    frame[..6].copy_from_slice(&MAC);
    frame
}

fn data(byte: u8) -> Vec<u8> {
    let mut msg = fields(&[1, 104, 36, 60, 0, 0, 0, 0, 0, 0, 0]);
    msg.extend(ethernet(byte));
    msg
}

fn check_received(msg: &[u8], byte: u8) {
    assert_eq!(le32(msg, 0), 1);
    assert_eq!(le32(msg, 4) as usize, msg.len());
    let start = 8 + le32(msg, 8) as usize;
    let end = start + le32(msg, 12) as usize;
    assert_eq!(msg[start..end], ethernet(byte));
    assert!(msg.len() >= end + 36);
    assert!(msg[end..].iter().all(|&b| b == 0));
}

impl Peer {
    fn new() -> Self {
        let guest = Guest::new();
        let card = Arc::new(NetVsp::new(MAC, 1500, || {}).unwrap());
        guest.bridge.bus.lock().unwrap().offers[0].device = card.clone();
        guest.post(&contact(0x50003, 0));
        guest.reply(15);
        guest.post(&message(3, &[]));
        let offer = guest.reply(1);
        assert_eq!(le32(&offer, 8), 0xf8615163);
        assert_eq!(&offer[34..40], &MAC);
        guest.reply(4);
        guest.establish();
        guest.post(&open(3, 0));
        assert_eq!(le32(&guest.reply(6), 16), 0);
        for (handle, pages) in [(2u32, &[30u64][..]), (3, &[40, 41])] {
            let mut list = header(pages, pages.len());
            list[12..16].copy_from_slice(&handle.to_le_bytes());
            guest.post(&list);
            assert_eq!(le32(&guest.reply(10), 16), 0);
        }
        let mut port = Port::default();
        assert_eq!(card.service(&mut port).unwrap(), Work::ResetPort);
        Self { guest, card, port }
    }

    fn pump(&mut self) {
        assert_eq!(self.card.service(&mut self.port).unwrap(), Work::Wait);
    }

    fn request(&mut self, msg: &[u32], direct: &[u8]) {
        let mut pkt = if direct.is_empty() {
            packet(6, &[], &fields(msg), 91, 0)
        } else {
            self.guest.mem.write_bytes(DIRECT + 1, direct).unwrap();
            let extra = fields(&[0, 1, direct.len() as u32, 1, 50, 0]);
            packet(9, &extra, &fields(msg), 91, 0)
        };
        pkt[6] = 1;
        self.guest.tx(0, &pkt);
        self.pump();
    }

    fn pop(&self) -> Option<Vec<u8>> {
        let start = self.guest.mem.read_u32_le(RX + 4).unwrap() as usize;
        if self.guest.mem.read_u32_le(RX).unwrap() as usize == start {
            return None;
        }
        let len = usize::from(le16(&self.guest.rx(start, 16), 4)) * 8;
        self.guest.mem.write_u32_le(RX + 4, ((start + len + 8) % DATA_SIZE) as u32).unwrap();
        Some(self.guest.rx(start, len))
    }

    fn completion(&self, words: &[u32]) {
        let reply = self.pop().unwrap();
        assert_eq!(le16(&reply, 0), 11);
        assert_eq!(le64(&reply, 8), 91);
        assert!(reply[16..].starts_with(&fields(words)));
    }

    fn transfer(&self, path: u32) -> (u64, Vec<u8>) {
        let reply = self.pop().unwrap();
        assert_eq!((le16(&reply, 0), le16(&reply, 2), le16(&reply, 6)), (7, 4, 1));
        assert_eq!((le16(&reply, 16), le32(&reply, 20)), (0xcafe, 1));
        assert_eq!(&reply[32..48], fields(&[107, path, u32::MAX, 0]));
        let mut bytes = vec![0; le32(&reply, 24) as usize];
        self.guest.mem.read_bytes(RECV + u64::from(le32(&reply, 28)), &mut bytes).unwrap();
        (le64(&reply, 8), bytes)
    }

    fn ack(&mut self, id: u64) {
        self.guest.tx(0, &packet(11, &[], &fields(&[108, 1]), id, 0));
        self.pump();
    }

    fn configure(&mut self, version: u32) {
        self.request(&[1, version, version], &[]);
        self.completion(&[2, if version == 2 { 2 } else { u32::MAX }, 34, 1]);
        if version != 2 {
            self.request(&[125, 1514, 0, 0, 0], &[]);
            self.completion(&[]);
        }
        self.request(&[100, 6, 30], &[]);
        self.completion(&[]);
        self.request(&[101, 2, 0xcafe], &[]);
        self.completion(&[102, 1, 1, 0, 2048, 2, 4096]);
        self.request(&[104, 3, 0], &[]);
        self.completion(&[105, 1, 6144]);
    }

    fn control(&mut self, msg: &[u32]) -> Vec<u8> {
        self.request(&[107, 1, u32::MAX, 0], &fields(msg));
        self.completion(&[108, 1]);
        let (id, reply) = self.transfer(1);
        assert_eq!(le32(&reply, 4) as usize, reply.len());
        self.ack(id);
        reply
    }

    fn ready(&mut self) {
        self.configure(0x60001);
        let init = self.control(&[2, 24, 42, 1, 0, 16384]);
        assert!(init.starts_with(&fields(&[0x80000002, 52, 42, 0, 1, 0, 1])));
        let set = self.control(&[5, 32, 9, 0x1010e, 4, 20, 0, 13]);
        assert_eq!(set, fields(&[0x80000005, 16, 9, 0]));
    }
}

#[test]
fn negotiation_can_fall_back_and_only_whole_grants_on_this_channel_work() {
    for version in [2, 0x30002, 0x40000, 0x50000, 0x60000, 0x60001] {
        let mut p = Peer::new();
        p.request(&[1, 0x70000, 0x70000], &[]);
        p.completion(&[2, u32::MAX, 34, 0]);
        p.configure(version);
        p.request(&[101, 2, 42], &[]);
        p.completion(&[102, 2]);
        p.request(&[106, 0], &[]);
        p.completion(&[]);
        p.request(&[104, HANDLE, 42], &[]);
        p.completion(&[105, 2]);
        p.request(&[103, 0xcafe], &[]);
        p.completion(&[]);
        p.request(&[107, 1, u32::MAX, 0], &fields(&[2, 24, 42, 1, 0, 16384]));
        p.completion(&[108, 5]);
    }
}

#[test]
fn the_windows_name_query_returns_all_256_utf16_code_units() {
    let mut p = Peer::new();
    p.ready();
    let mut query = vec![4, 540, 27, 0x20216, 512, 20, 0];
    query.resize(135, 0);
    let response = p.control(&query);
    assert_eq!(response[..24], fields(&[0x80000004, 536, 27, 0, 512, 16]));
    let name: Vec<_> = "Guesthouse Ethernet".encode_utf16().flat_map(u16::to_le_bytes).collect();
    assert!(response[24..].starts_with(&name));
    assert!(response[24 + name.len()..].iter().all(|&b| b == 0));
}

#[test]
fn the_guest_can_query_the_adapter_reset_its_filters_and_halt() {
    let mut p = Peer::new();
    p.ready();
    for (oid, expected) in [(0x10106, 1500), (0x10114, 0), (0x1010e, 13)] {
        let reply = p.control(&[4, 28, 17, oid, 0, 20, 0]);
        assert_eq!(reply, fields(&[0x80000004, 28, 17, 0, 4, 16, expected]));
    }
    let mac = p.control(&[4, 28, 1, 0x1010101, 0, 0, 0]);
    assert_eq!(mac[24..], MAC);
    let caps = p.control(&[4, 28, 2, 0xfc01020d, 0, 0, 0]);
    assert_eq!(&caps[24..28], &[0xa7, 3, 156, 0]);
    assert!(caps[28..].iter().all(|&b| b == 0));
    let unknown = p.control(&[4, 28, 3, u32::MAX, 0, 0, 0]);
    assert_eq!(le32(&unknown, 12), 0xc00000bb);
    assert_eq!(p.control(&[6, 12, 0]), fields(&[0x80000006, 16, 0, 1]));
    let filter = p.control(&[4, 28, 17, 0x1010e, 0, 20, 0]);
    assert_eq!(le32(&filter, 24), 0);
    p.request(&[107, 1, u32::MAX, 0], &fields(&[3, 12, 21]));
    p.completion(&[108, 1]);
    assert!(p.pop().is_none());
    p.request(&[107, 0, u32::MAX, 0], &data(1));
    p.completion(&[108, 5]);
    assert!(p.port.sent.is_empty());
}

#[test]
fn mixed_section_and_direct_batches_wait_for_the_port_and_complete_once() {
    let mut p = Peer::new();
    p.ready();
    let batch = [data(1), data(2)].concat();
    p.guest.mem.write_bytes(SEND, &batch[..148]).unwrap();
    p.port.full = true;
    p.request(&[107, 0, 0, 148], &batch[148..]);
    assert!(p.pop().is_none());
    p.card.set_paused(true);
    p.port.full = false;
    p.pump();
    assert!(p.port.sent.is_empty());
    p.card.set_paused(false);
    p.pump();
    assert_eq!(p.port.sent, [ethernet(1), ethernet(2)]);
    p.completion(&[108, 1]);
    assert!(p.pop().is_none());
}

#[test]
fn a_duplicate_completion_cannot_free_a_reused_receive_slot() {
    let mut p = Peer::new();
    p.ready();
    p.port.incoming.extend([ethernet(1), ethernet(2), ethernet(3)]);
    p.pump();
    let (a, frame) = p.transfer(0);
    check_received(&frame, 1);
    assert!(p.pop().is_none());
    p.ack(a);
    let (b, frame) = p.transfer(0);
    assert_ne!(a, b);
    check_received(&frame, 2);
    p.ack(a);
    assert!(p.pop().is_none());
    p.ack(b);
    check_received(&p.transfer(0).1, 3);
}

#[test]
fn bad_offsets_lengths_and_truncated_batches_never_pass_a_frame() {
    let mut p = Peer::new();
    p.ready();
    for (index, size) in [(0, 6145), (1, 100), (u32::MAX - 1, 100), (u32::MAX, 8)] {
        p.request(&[107, 0, index, size], &[]);
        p.completion(&[108, 5]);
    }
    for at in [4, 8, 12, 20, 32] {
        let mut bad = data(1);
        bad[at..at + 4].fill(0xff);
        p.request(&[107, 0, u32::MAX, 0], &[data(2), bad].concat());
        p.completion(&[108, 5]);
    }
    for len in 1..32 {
        let malformed = fields(&[5, 32, 2, 0x1010e, 4, 20, 0, 1]);
        p.request(&[107, 1, u32::MAX, 0], &malformed[..len]);
        p.completion(&[108, 5]);
    }
    p.request(&[107, 1, u32::MAX, 0], &fields(&[5, 28, 4, 0x1010e, 4, u32::MAX, 0]));
    p.completion(&[108, 5]);
    assert!(p.port.sent.is_empty());
    assert!(p.pop().is_none());
}

#[test]
fn a_full_ring_retries_without_replaying_and_disconnect_discards_held_work() {
    for reset in [true, false] {
        let mut p = Peer::new();
        p.ready();
        let read = p.guest.mem.read_u32_le(RX + 4).unwrap();
        let full = read.wrapping_add(8192 - 8) % 8192;
        p.guest.mem.write_u32_le(RX, full).unwrap();
        p.request(&[107, 0, u32::MAX, 0], &data(1));
        assert_ne!(p.guest.mem.read_u32_le(RX + 12), Some(0));
        p.guest.mem.write_u32_le(RX + 4, full).unwrap();
        p.pump();
        p.completion(&[108, 1]);
        assert_eq!(p.port.sent, [ethernet(1)]);
        p.port.full = true;
        p.request(&[107, 0, u32::MAX, 0], &data(2));
        if reset {
            p.guest.bridge.reset();
        } else {
            p.guest.bridge.shutdown();
        }
        p.port.full = false;
        p.pump();
        assert!(p.pop().is_none());
        assert_eq!(p.port.sent, [ethernet(1)]);
    }
}

#[test]
fn the_link_follows_the_port_and_the_guest_cannot_enable_checksum_offload() {
    let mut p = Peer::new();
    p.ready();
    p.port.down = true;
    p.pump();
    let (id, indication) = p.transfer(1);
    assert_eq!(indication, fields(&[7, 20, 0x4001000c, 0, 0]));
    p.ack(id);
    let status = p.control(&[4, 28, 17, 0x10114, 0, 0, 0]);
    assert_eq!(le32(&status, 24), 1);
    for (setting, expected) in [(1, 0), (4, 0xc00000bb)] {
        let reply = p.control(&[5, 48, 7, 0xfc01020c, 20, 20, 0, 0x00140180, setting, 0, 0, 0]);
        assert_eq!(le32(&reply, 12), expected);
    }
}
