// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Randomized stress test for Hyper-V synthetic Ethernet (`NetVsp`) over `VmbusBridge`.

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use guesthouse_vmm::devices::netvsp::{FramePort, NetVsp, Work};
use guesthouse_vmm::devices::vmbus::{SynicBackend, VMBUS_VERSION_WIN10, VmbusBridge, VmbusDevice};
use guesthouse_vmm::mem::GuestMemory;

use crate::{
    DEFAULT_ROUNDS, DEFAULT_SEED, FuzzSynic, MutatorControl, RING_DATA_BYTES, RX_GPA, Rng, TX_GPA, post_msg,
    setting, signal_relid, spawn_controlled_mutator, try_push_tx_packet,
};

const RX_SEC_GPA: u64 = 16 * 4096;
const TX_SEC_GPA: u64 = 20 * 4096;
const RX_SLOT_BYTES: usize = 2048;
const RX_SLOTS: usize = 8;
const TX_SLOT_BYTES: u64 = 6144;

const PKT_INBAND: u16 = 6;
const PKT_TRANSFER_PAGES: u16 = 7;
const PKT_COMPLETION: u16 = 11;

const NVSP_V61: u32 = 0x60001;
const NVSP_INIT: u32 = 1;
const NVSP_INIT_DONE: u32 = 2;
const NVSP_NDIS_VERSION: u32 = 100;
const NVSP_GRANT_RX: u32 = 101;
const NVSP_RX_DONE: u32 = 102;
const NVSP_REVOKE_RX: u32 = 103;
const NVSP_GRANT_TX: u32 = 104;
const NVSP_TX_DONE: u32 = 105;
const NVSP_REVOKE_TX: u32 = 106;
const NVSP_RNDIS: u32 = 107;
const NVSP_RNDIS_DONE: u32 = 108;
const NVSP_SUCCESS: u32 = 1;

const RNDIS_PACKET: u32 = 1;
const RNDIS_INITIALIZE: u32 = 2;
const RNDIS_QUERY: u32 = 4;
const RNDIS_SET: u32 = 5;
const RNDIS_RESET: u32 = 6;
const RNDIS_KEEPALIVE: u32 = 8;
const RNDIS_COMPLETE: u32 = 1 << 31;
const OID_GEN_SUPPORTED_LIST: u32 = 0x0001_0101;
const OID_GEN_MAXIMUM_FRAME_SIZE: u32 = 0x0001_0107;
const OID_GEN_CURRENT_PACKET_FILTER: u32 = 0x0001_010e;
const OID_802_3_CURRENT_ADDRESS: u32 = 0x0101_0102;
const PACKET_FILTER_DIRECTED_BROADCAST: u32 = 1 | 8;

#[derive(Default)]
struct MockFramePort {
    tx: VecDeque<Vec<u8>>,
    rx: VecDeque<Vec<u8>>,
    connected: bool,
    backpressure: bool,
    tx_count: u64,
    rx_delivered: u64,
}

impl FramePort for MockFramePort {
    fn transmit(&mut self, frame: &[u8]) -> bool {
        if self.backpressure {
            return false;
        }
        self.tx_count += 1;
        if self.tx.len() < 64 {
            self.tx.push_back(frame.to_vec());
        }
        true
    }

    fn receive(&mut self, frame: &mut Vec<u8>) -> bool {
        let Some(next) = self.rx.pop_front() else {
            return false;
        };
        self.rx_delivered += 1;
        frame.clear();
        frame.extend_from_slice(&next);
        true
    }

    fn connected(&self) -> bool {
        self.connected
    }
}

fn words_bytes(fields: &[u32]) -> Vec<u8> {
    fields.iter().flat_map(|w| w.to_le_bytes()).collect()
}

fn read_u32(bytes: &[u8], off: usize) -> u32 {
    u32::from_le_bytes(bytes[off..off + 4].try_into().unwrap())
}

fn push_tx_packet(mem: &GuestMemory, write_idx: &mut u32, kind: u16, flags: u16, tx_id: u64, payload: &[u8]) {
    assert!(
        try_push_tx_packet(mem, write_idx, kind, flags, tx_id, payload),
        "TX ring unexpectedly full during clean NetVsp handshake"
    );
}

struct RxPacket {
    kind: u16,
    tx_id: u64,
    extra: Vec<u8>,
    payload: Vec<u8>,
}

fn pop_rx_packet(mem: &GuestMemory) -> Option<RxPacket> {
    let _dma = mem.begin_dma();
    let (hdr_ptr, _) = mem.resolve_slices(RX_GPA, 8).unwrap();
    // SAFETY: 4-byte aligned ring write_index and read_index headers.
    let write_idx = unsafe { AtomicU32::from_ptr(hdr_ptr.cast()) }.load(Ordering::Acquire) as usize;
    let read_idx = unsafe { AtomicU32::from_ptr(hdr_ptr.add(4).cast()) }.load(Ordering::Acquire) as usize;
    if write_idx >= RING_DATA_BYTES
        || read_idx >= RING_DATA_BYTES
        || ((write_idx | read_idx) & 7) != 0
        || read_idx == write_idx
    {
        return None;
    }
    let used = (RING_DATA_BYTES + write_idx - read_idx) % RING_DATA_BYTES;
    if used < 24 {
        return None;
    }
    let read_ring = |offset: usize, len: usize| -> Vec<u8> {
        let mut out = vec![0u8; len];
        for (i, dst) in out.iter_mut().enumerate() {
            let pos = (offset + i) % RING_DATA_BYTES;
            let mut b = [0u8; 1];
            mem.read_bytes(RX_GPA + 4096 + pos as u64, &mut b).unwrap();
            *dst = b[0];
        }
        out
    };
    let desc = read_ring(read_idx, 16);
    let kind = u16::from_le_bytes([desc[0], desc[1]]);
    let off_bytes = usize::from(u16::from_le_bytes([desc[2], desc[3]])) * 8;
    let len_bytes = usize::from(u16::from_le_bytes([desc[4], desc[5]])) * 8;
    if off_bytes < 16 || len_bytes < off_bytes || len_bytes + 8 > used {
        return None;
    }
    let tx_id = u64::from_le_bytes(desc[8..16].try_into().unwrap());
    let extra = read_ring((read_idx + 16) % RING_DATA_BYTES, off_bytes - 16);
    let payload = read_ring((read_idx + off_bytes) % RING_DATA_BYTES, len_bytes - off_bytes);

    let next_read = ((read_idx + len_bytes + 8) % RING_DATA_BYTES) as u32;
    // SAFETY: 4-byte aligned ring read_index header.
    unsafe { AtomicU32::from_ptr(hdr_ptr.add(4).cast()) }.store(next_read, Ordering::Release);
    Some(RxPacket { kind, tx_id, extra, payload })
}

fn setup_netvsp_gpadls_and_open(bridge: &VmbusBridge, mem: &GuestMemory, synic: &FuzzSynic, relid: u32) {
    assert_eq!(post_msg(bridge, mem, 14, &[VMBUS_VERSION_WIN10, 0, 0, 0, 0x3000, 0, 0x4000, 0]), 0);
    assert_eq!(post_msg(bridge, mem, 3, &[]), 0);
    // GPADL 1: TX/RX ring pages 8..12.
    assert_eq!(
        post_msg(bridge, mem, 8, &[relid, 1, (1 << 16) | 40, 4 * 4096, 0, 8, 0, 9, 0, 10, 0, 11, 0]),
        0
    );
    // GPADL 2: RX receive section pages 16..20 (16 KiB = 8 x 2 KiB slots).
    assert_eq!(
        post_msg(bridge, mem, 8, &[relid, 2, (1 << 16) | 40, 4 * 4096, 0, 16, 0, 17, 0, 18, 0, 19, 0]),
        0
    );
    // GPADL 3: TX send section pages 20..24 (16 KiB = 2 x 6 KiB slots).
    assert_eq!(
        post_msg(bridge, mem, 8, &[relid, 3, (1 << 16) | 40, 4 * 4096, 0, 20, 0, 21, 0, 22, 0, 23, 0]),
        0
    );
    synic.take_messages();
    let mut open = [0u32; 35];
    open[..5].copy_from_slice(&[relid, 1, 1, 0, 2]);
    assert_eq!(post_msg(bridge, mem, 5, &open), 0);
    let open_reply = synic
        .take_messages()
        .into_iter()
        .find(|m| m.len() >= 20 && read_u32(m, 0) == 6)
        .expect("missing OPEN_RESULT for NetVsp");
    assert_eq!(read_u32(&open_reply, 16), 0, "NetVsp channel open failed");
}

fn negotiate_netvsp_clean(
    bridge: &VmbusBridge,
    mem: &GuestMemory,
    synic: &FuzzSynic,
    net: &NetVsp,
    port: &mut MockFramePort,
    relid: u32,
) -> u32 {
    net.set_paused(false);
    synic.slot_busy.store(false, Ordering::Release);
    bridge.reset();
    synic.take_messages();
    mem.write_bytes(TX_GPA, &[0u8; 4 * 4096]).unwrap();
    mem.write_bytes(RX_SEC_GPA, &[0u8; 8 * 4096]).unwrap();
    port.connected = true;
    port.backpressure = false;
    port.tx.clear();
    port.rx.clear();

    setup_netvsp_gpadls_and_open(bridge, mem, synic, relid);
    assert_eq!(net.service(port).unwrap(), Work::ResetPort, "NetVsp did not request port reset on open");

    let mut tx_idx = 0u32;
    let send_ctrl = |tx_idx: &mut u32, port: &mut MockFramePort, tx_id: u64, payload: &[u8]| {
        push_tx_packet(mem, tx_idx, PKT_INBAND, 1, tx_id, payload);
        assert_eq!(signal_relid(bridge, relid), 0);
        drain_service(net, port);
        let mut out = Vec::new();
        while let Some(pkt) = pop_rx_packet(mem) {
            out.push(pkt);
        }
        out
    };

    let _ = send_ctrl(&mut tx_idx, port, 1, &words_bytes(&[NVSP_INIT, NVSP_V61, NVSP_V61]));
    let _ = send_ctrl(&mut tx_idx, port, 2, &words_bytes(&[NVSP_NDIS_VERSION, 6, 30]));
    let _ = send_ctrl(&mut tx_idx, port, 3, &words_bytes(&[NVSP_GRANT_RX, 2, 1]));
    let _ = send_ctrl(&mut tx_idx, port, 4, &words_bytes(&[NVSP_GRANT_TX, 3, 2]));

    let init_msg = words_bytes(&[RNDIS_INITIALIZE, 24, 10, 1, 0, 16 * 1024]);
    mem.write_bytes(TX_SEC_GPA, &init_msg).unwrap();
    for pkt in send_ctrl(&mut tx_idx, port, 5, &words_bytes(&[NVSP_RNDIS, 1, 0, init_msg.len() as u32])) {
        if pkt.kind == PKT_TRANSFER_PAGES {
            push_tx_packet(
                mem,
                &mut tx_idx,
                PKT_COMPLETION,
                0,
                pkt.tx_id,
                &words_bytes(&[NVSP_RNDIS_DONE, NVSP_SUCCESS]),
            );
            let _ = signal_relid(bridge, relid);
            drain_service(net, port);
        }
    }

    let set_msg = words_bytes(&[
        RNDIS_SET,
        32,
        11,
        OID_GEN_CURRENT_PACKET_FILTER,
        4,
        20,
        0,
        PACKET_FILTER_DIRECTED_BROADCAST,
    ]);
    mem.write_bytes(TX_SEC_GPA, &set_msg).unwrap();
    for pkt in send_ctrl(&mut tx_idx, port, 6, &words_bytes(&[NVSP_RNDIS, 1, 0, set_msg.len() as u32])) {
        if pkt.kind == PKT_TRANSFER_PAGES {
            push_tx_packet(
                mem,
                &mut tx_idx,
                PKT_COMPLETION,
                0,
                pkt.tx_id,
                &words_bytes(&[NVSP_RNDIS_DONE, NVSP_SUCCESS]),
            );
            let _ = signal_relid(bridge, relid);
            drain_service(net, port);
        }
    }
    tx_idx
}

#[derive(Default)]
struct RxSlotTracker {
    enabled: bool,
    in_flight: [bool; RX_SLOTS],
    pending: VecDeque<(u64, usize)>,
    last_completed: Option<u64>,
    bogus_sent: u64,
}

impl RxSlotTracker {
    fn reset(&mut self, enabled: bool) {
        self.enabled = enabled;
        self.in_flight = [false; RX_SLOTS];
        self.pending.clear();
        self.last_completed = None;
    }

    fn disable(&mut self) {
        self.enabled = false;
        self.in_flight = [false; RX_SLOTS];
        self.pending.clear();
    }

    fn record_transfer(&mut self, pkt: &RxPacket) {
        assert!(pkt.extra.len() >= 16, "NetVsp TransferPages extra too short ({} bytes)", pkt.extra.len());
        let roff = read_u32(&pkt.extra, 12) as usize;
        assert_eq!(roff % RX_SLOT_BYTES, 0, "unaligned NetVsp RX slot offset {roff}");
        let slot = roff / RX_SLOT_BYTES;
        assert!(slot < RX_SLOTS, "out-of-range NetVsp RX slot {slot}");
        assert!(
            !self.in_flight[slot],
            "NetVsp reused RX slot {slot} (tx_id={:#x}) while still outstanding",
            pkt.tx_id
        );
        self.in_flight[slot] = true;
        self.pending.push_back((pkt.tx_id, slot));
    }

    fn pick_bogus_id(&self, rng: &mut Rng) -> u64 {
        let mut candidates = vec![0u64, (1u64 << 16) | 0xff];
        if let Some(&(tx_id, _)) = self.pending.front() {
            candidates.push(tx_id ^ (1u64 << 16));
        }
        if let Some(prev) = self.last_completed {
            candidates.push(prev);
        }
        candidates[rng.range(candidates.len())]
    }
}

#[allow(clippy::too_many_arguments)]
fn drain_and_complete_rx(
    bridge: &VmbusBridge,
    mem: &GuestMemory,
    net: &NetVsp,
    port: &mut MockFramePort,
    relid: u32,
    tx_idx: &mut u32,
    rng: &mut Rng,
    tracker: &mut RxSlotTracker,
    rndis_completions: &mut u64,
    rx_transfers: &mut u64,
) {
    let done = words_bytes(&[NVSP_RNDIS_DONE, NVSP_SUCCESS]);
    drain_service(net, port);
    while let Some(pkt) = pop_rx_packet(mem) {
        if pkt.kind == PKT_COMPLETION
            && pkt.payload.len() >= 8
            && read_u32(&pkt.payload, 0) == NVSP_RNDIS_DONE
        {
            *rndis_completions += 1;
        } else if pkt.kind == PKT_TRANSFER_PAGES {
            *rx_transfers += 1;
            if tracker.enabled {
                tracker.record_transfer(&pkt);
            } else {
                let _ = try_push_tx_packet(mem, tx_idx, PKT_COMPLETION, 0, pkt.tx_id, &done);
                let _ = signal_relid(bridge, relid);
                drain_service(net, port);
            }
        }
    }
    if !tracker.enabled {
        return;
    }

    // Periodically inject zero, stale-generation, out-of-range, or duplicate completions.
    if rng.range(4) == 0 {
        let bogus_id = tracker.pick_bogus_id(rng);
        if try_push_tx_packet(mem, tx_idx, PKT_COMPLETION, 0, bogus_id, &done) {
            tracker.bogus_sent += 1;
            let _ = signal_relid(bridge, relid);
            drain_service(net, port);
        }
    }

    // Keep up to 3 RX transfers concurrently in-flight so any spurious free causes an immediate
    // observable slot collision on subsequent publications.
    while tracker.pending.len() >= 3 || (!tracker.pending.is_empty() && rng.range(4) == 0) {
        let (tx_id, slot) = tracker.pending[0];
        if !try_push_tx_packet(mem, tx_idx, PKT_COMPLETION, 0, tx_id, &done) {
            break;
        }
        tracker.pending.pop_front();
        tracker.in_flight[slot] = false;
        tracker.last_completed = Some(tx_id);
        if rng.range(4) == 0 && try_push_tx_packet(mem, tx_idx, PKT_COMPLETION, 0, tx_id, &done) {
            tracker.bogus_sent += 1;
        }
        let _ = signal_relid(bridge, relid);
        drain_service(net, port);
    }
}

fn build_rndis_data_packet(rng: &mut Rng, guest_mac: [u8; 6]) -> Vec<u8> {
    let frame_len = 60 + rng.range(196);
    let mut pkt = vec![0u8; 44 + frame_len];
    let total = pkt.len() as u32;
    pkt[0..4].copy_from_slice(&RNDIS_PACKET.to_le_bytes());
    pkt[4..8].copy_from_slice(&total.to_le_bytes());
    pkt[8..12].copy_from_slice(&36u32.to_le_bytes());
    pkt[12..16].copy_from_slice(&(frame_len as u32).to_le_bytes());
    let eth = &mut pkt[44..];
    eth[0..6].copy_from_slice(&[0xff; 6]);
    eth[6..12].copy_from_slice(&guest_mac);
    eth[12..14].copy_from_slice(&0x0800u16.to_be_bytes());
    for b in &mut eth[14..] {
        *b = rng.next() as u8;
    }
    pkt
}

fn drain_service(net: &NetVsp, port: &mut MockFramePort) {
    for _ in 0..8 {
        match net.service(port) {
            Ok(Work::ResetPort) => {
                port.tx.clear();
                port.rx.clear();
            }
            Ok(Work::Again) => continue,
            Ok(Work::Wait) | Err(_) => break,
        }
    }
}

#[test]
fn netvsp_vmbus_survives_random_messages_gpadls_and_concurrent_ring_mutation() {
    let _panics = crate::panic_guard::PanicGuard::install();
    let rounds = setting("FUZZ_ROUNDS", DEFAULT_ROUNDS);
    let seed = setting("FUZZ_SEED", DEFAULT_SEED) ^ 0x4e45_5456;
    let mut rng = Rng::new(seed);

    let guest_mac = [0x52, 0x54, 0x00, 0x4e, 0x56, 0x01];
    let mem = Arc::new(GuestMemory::new_shm(0, 32 * 4096).unwrap());
    let synic = Arc::new(FuzzSynic::default());
    let bridge =
        VmbusBridge::new(Arc::clone(&mem), Arc::clone(&synic) as Arc<dyn SynicBackend>, 7, 0x1000_0000, 4096)
            .unwrap();
    let net = Arc::new(NetVsp::new(guest_mac, 1500, || {}).unwrap());
    let relid = bridge.register_device(Arc::clone(&net) as Arc<dyn VmbusDevice>).unwrap();

    let data_pages: Vec<u64> = (16..24u64).map(|p| p * 4096).collect();
    let ring_pages = vec![TX_GPA, TX_GPA + 4096, RX_GPA, RX_GPA + 4096];
    let mut_ctrl = MutatorControl::new();
    let mutator = spawn_controlled_mutator(
        Arc::clone(&mem),
        Arc::clone(&mut_ctrl),
        seed ^ 0xcafe,
        data_pages,
        ring_pages,
    );

    let mut port = MockFramePort { connected: true, ..MockFramePort::default() };
    let mut tx_idx = 0u32;
    let mut corrupt_rings = false;
    let mut tracker = RxSlotTracker::default();
    let mut rndis_completions = 0u64;
    let mut rx_transfers = 0u64;

    for round in 0..rounds {
        if round % 2048 == 0 {
            mut_ctrl.pause();
            tx_idx = negotiate_netvsp_clean(&bridge, &mem, &synic, &net, &mut port, relid);
            corrupt_rings = ((round / 2048) % 4) == 3;
            tracker.reset(!corrupt_rings);
            mut_ctrl.resume(corrupt_rings);
        }

        match rng.range(10) {
            0..=3 => {
                // Push a valid or fuzzed RNDIS DATA / CONTROL message through TX section slots.
                let slot = rng.range(2) as u32;
                let slot_gpa = TX_SEC_GPA + u64::from(slot) * TX_SLOT_BYTES;
                let (path, sec_idx, sec_len) = match rng.range(8) {
                    0..=3 => {
                        let pkt = build_rndis_data_packet(&mut rng, guest_mac);
                        let _ = mem.write_bytes(slot_gpa, &pkt);
                        (0u32, slot, pkt.len() as u32)
                    }
                    4 => {
                        let rand_oid = rng.next() as u32;
                        let oid = rng.pick(&[
                            OID_GEN_SUPPORTED_LIST,
                            OID_GEN_MAXIMUM_FRAME_SIZE,
                            OID_802_3_CURRENT_ADDRESS,
                            rand_oid,
                        ]);
                        let q = words_bytes(&[RNDIS_QUERY, 28, (round as u32) + 1, oid, 0, 0, 0]);
                        let _ = mem.write_bytes(slot_gpa, &q);
                        (1, slot, q.len() as u32)
                    }
                    5 => {
                        let msg = if rng.bool() {
                            words_bytes(&[RNDIS_KEEPALIVE, 12, (round as u32) + 1])
                        } else if rng.range(8) == 0 {
                            words_bytes(&[RNDIS_RESET, 12, 0])
                        } else {
                            words_bytes(&[
                                RNDIS_SET,
                                32,
                                (round as u32) + 1,
                                OID_GEN_CURRENT_PACKET_FILTER,
                                4,
                                20,
                                0,
                                PACKET_FILTER_DIRECTED_BROADCAST,
                            ])
                        };
                        let _ = mem.write_bytes(slot_gpa, &msg);
                        (1, slot, msg.len() as u32)
                    }
                    _ => {
                        let fuzzed = words_bytes(&[
                            rng.pick(&[RNDIS_PACKET, RNDIS_QUERY, RNDIS_SET, 0, 99]),
                            rng.pick(&[0, 8, 24, 44, 128, 6144, u32::MAX]),
                            rng.next() as u32,
                            rng.next() as u32,
                            rng.next() as u32,
                            rng.next() as u32,
                        ]);
                        let _ = mem.write_bytes(slot_gpa, &fuzzed);
                        let path = rng.pick(&[0u32, 1, 2]);
                        let idx = rng.pick(&[0u32, 1, u32::MAX]);
                        let len =
                            if idx == u32::MAX { 0 } else { rng.pick(&[0u32, 24, 44, 128, 6144, 6145]) };
                        (path, idx, len)
                    }
                };
                let payload = words_bytes(&[NVSP_RNDIS, path, sec_idx, sec_len]);
                let _ = try_push_tx_packet(&mem, &mut tx_idx, PKT_INBAND, 1, round + 100, &payload);
                let _ = signal_relid(&bridge, relid);
                drain_and_complete_rx(
                    &bridge,
                    &mem,
                    &net,
                    &mut port,
                    relid,
                    &mut tx_idx,
                    &mut rng,
                    &mut tracker,
                    &mut rndis_completions,
                    &mut rx_transfers,
                );
            }
            4..=5 => {
                // Inject host->guest Ethernet frames, link flaps, and backpressure.
                if port.rx.len() < 8 {
                    let mut frame = vec![0xaa; 64 + rng.range(64)];
                    frame[..6].copy_from_slice(&guest_mac);
                    frame[12..14].copy_from_slice(&0x0800u16.to_be_bytes());
                    port.rx.push_back(frame);
                }
                if rng.range(16) == 0 {
                    port.connected = rng.range(8) != 0;
                    port.backpressure = rng.range(8) == 0;
                }
                drain_and_complete_rx(
                    &bridge,
                    &mem,
                    &net,
                    &mut port,
                    relid,
                    &mut tx_idx,
                    &mut rng,
                    &mut tracker,
                    &mut rndis_completions,
                    &mut rx_transfers,
                );
            }
            6 => {
                // Push a structured or fuzzed NVSP control message.
                let rand_kind = rng.next() as u32;
                let nvsp_kind = if corrupt_rings || rng.range(64) == 0 {
                    rng.pick(&[
                        NVSP_INIT,
                        NVSP_NDIS_VERSION,
                        NVSP_GRANT_RX,
                        NVSP_REVOKE_RX,
                        NVSP_GRANT_TX,
                        NVSP_REVOKE_TX,
                        125,
                        129,
                        131,
                        133,
                        rand_kind,
                    ])
                } else {
                    rng.pick(&[NVSP_INIT, NVSP_NDIS_VERSION, 125, 129, 131, 133, rand_kind])
                };
                let payload = match nvsp_kind {
                    NVSP_INIT => words_bytes(&[NVSP_INIT, NVSP_V61, NVSP_V61]),
                    NVSP_NDIS_VERSION => words_bytes(&[NVSP_NDIS_VERSION, 6, 30]),
                    NVSP_GRANT_RX => words_bytes(&[NVSP_GRANT_RX, 2, 1]),
                    NVSP_GRANT_TX => words_bytes(&[NVSP_GRANT_TX, 3, 2]),
                    _ => words_bytes(&[nvsp_kind, rng.next() as u32, rng.next() as u32, rng.next() as u32]),
                };
                let kind = rng.pick(&[PKT_INBAND, PKT_COMPLETION]);
                if matches!(nvsp_kind, NVSP_GRANT_RX | NVSP_REVOKE_RX)
                    || (kind == PKT_COMPLETION && nvsp_kind == NVSP_RNDIS_DONE)
                {
                    tracker.disable();
                }
                let flags = u16::from(rng.bool());
                let _ = try_push_tx_packet(&mem, &mut tx_idx, kind, flags, round + 100, &payload);
                let _ = signal_relid(&bridge, relid);
                drain_and_complete_rx(
                    &bridge,
                    &mem,
                    &net,
                    &mut port,
                    relid,
                    &mut tx_idx,
                    &mut rng,
                    &mut tracker,
                    &mut rndis_completions,
                    &mut rx_transfers,
                );
            }
            7 => {
                // Toggle pause or (during corrupt epochs / rarely) teardown GPADLs / close / reset.
                if corrupt_rings || rng.range(128) == 0 {
                    match rng.range(5) {
                        0 => net.set_paused(rng.bool()),
                        1 => {
                            tracker.disable();
                            let gpadl = rng.pick(&[1u32, 2, 3, 99]);
                            let _ = post_msg(&bridge, &mem, 11, &[relid, gpadl]);
                        }
                        2 => {
                            tracker.disable();
                            let _ = post_msg(&bridge, &mem, 7, &[relid]);
                        }
                        3 => {
                            tracker.disable();
                            let mut open = [0u32; 35];
                            open[..5].copy_from_slice(&[relid, (round as u32).wrapping_add(1), 1, 0, 2]);
                            let _ = post_msg(&bridge, &mem, 5, &open);
                        }
                        _ => {
                            tracker.disable();
                            bridge.reset();
                        }
                    }
                } else {
                    net.set_paused(true);
                    let _ = net.service(&mut port);
                    net.set_paused(false);
                }
            }
            _ => {
                let _ = synic.take_messages();
                drain_and_complete_rx(
                    &bridge,
                    &mem,
                    &net,
                    &mut port,
                    relid,
                    &mut tx_idx,
                    &mut rng,
                    &mut tracker,
                    &mut rndis_completions,
                    &mut rx_transfers,
                );
            }
        }
    }

    mut_ctrl.stop();
    mutator.join().unwrap();

    println!(
        "vmbus_fuzz[netvsp](rounds={rounds}): rndis_completions={rndis_completions} tx_frames={} rx_frames={} rx_transfers={rx_transfers} bogus_completions={}",
        port.tx_count, port.rx_delivered, tracker.bogus_sent
    );
    let min_rndis = (rounds / 100).max(50);
    let min_frames = (rounds / 200).max(20);
    let min_bogus = (rounds / 1000).max(10);
    assert!(
        rndis_completions >= min_rndis,
        "NetVsp processed only {rndis_completions} RNDIS messages during fuzzing (min {min_rndis})"
    );
    assert!(
        port.tx_count >= min_frames,
        "NetVsp transmitted only {} guest->host frames during fuzzing (min {min_frames})",
        port.tx_count
    );
    assert!(
        port.rx_delivered >= min_frames,
        "NetVsp delivered only {} host->guest frames during fuzzing (min {min_frames})",
        port.rx_delivered
    );
    assert!(
        rx_transfers >= min_frames,
        "NetVsp produced only {rx_transfers} RX TransferPages packets during fuzzing (min {min_frames})"
    );
    assert!(
        tracker.bogus_sent >= min_bogus,
        "NetVsp fuzz test injected only {} bogus/duplicate RX completions (min {min_bogus})",
        tracker.bogus_sent
    );

    // Post-reset verification: clean NVSP + RNDIS bring-up and bidirectional Ethernet frames.
    net.set_paused(false);
    synic.slot_busy.store(false, Ordering::Release);
    bridge.reset();
    synic.take_messages();
    mem.write_bytes(TX_GPA, &[0u8; 4 * 4096]).unwrap();
    mem.write_bytes(RX_SEC_GPA, &[0u8; 8 * 4096]).unwrap();
    port = MockFramePort { connected: true, ..MockFramePort::default() };

    setup_netvsp_gpadls_and_open(&bridge, &mem, &synic, relid);
    assert_eq!(net.service(&mut port).unwrap(), Work::ResetPort, "NetVsp did not request port reset on open");

    let mut tx_idx = 0u32;
    let send_ctrl =
        |tx_idx: &mut u32, port: &mut MockFramePort, tx_id: u64, payload: &[u8]| -> Vec<RxPacket> {
            push_tx_packet(&mem, tx_idx, PKT_INBAND, 1, tx_id, payload);
            assert_eq!(signal_relid(&bridge, relid), 0);
            drain_service(&net, port);
            let mut out = Vec::new();
            while let Some(pkt) = pop_rx_packet(&mem) {
                out.push(pkt);
            }
            out
        };

    // 1. NVSP INIT (V61) + NDIS_VERSION (6) + GRANT_RX + GRANT_TX.
    let pkts = send_ctrl(&mut tx_idx, &mut port, 1, &words_bytes(&[NVSP_INIT, NVSP_V61, NVSP_V61]));
    assert_eq!(pkts.len(), 1);
    assert_eq!((pkts[0].kind, pkts[0].tx_id), (PKT_COMPLETION, 1));
    assert_eq!(
        (read_u32(&pkts[0].payload, 0), read_u32(&pkts[0].payload, 12)),
        (NVSP_INIT_DONE, NVSP_SUCCESS)
    );

    let pkts = send_ctrl(&mut tx_idx, &mut port, 2, &words_bytes(&[NVSP_NDIS_VERSION, 6, 30]));
    assert_eq!(pkts.len(), 1);
    assert_eq!((pkts[0].kind, pkts[0].tx_id), (PKT_COMPLETION, 2));

    let pkts = send_ctrl(&mut tx_idx, &mut port, 3, &words_bytes(&[NVSP_GRANT_RX, 2, 1]));
    assert_eq!(pkts.len(), 1);
    assert_eq!((read_u32(&pkts[0].payload, 0), read_u32(&pkts[0].payload, 4)), (NVSP_RX_DONE, NVSP_SUCCESS));

    let pkts = send_ctrl(&mut tx_idx, &mut port, 4, &words_bytes(&[NVSP_GRANT_TX, 3, 2]));
    assert_eq!(pkts.len(), 1);
    assert_eq!((read_u32(&pkts[0].payload, 0), read_u32(&pkts[0].payload, 4)), (NVSP_TX_DONE, NVSP_SUCCESS));

    // Helper to complete a received TransferPages packet so the RX slot returns to NetVsp.
    let complete_rx_transfer = |tx_idx: &mut u32, port: &mut MockFramePort, xfer_tx_id: u64| {
        push_tx_packet(
            &mem,
            tx_idx,
            PKT_COMPLETION,
            0,
            xfer_tx_id,
            &words_bytes(&[NVSP_RNDIS_DONE, NVSP_SUCCESS]),
        );
        assert_eq!(signal_relid(&bridge, relid), 0);
        drain_service(&net, port);
    };

    // 2. RNDIS INITIALIZE via TX section slot 0.
    let init_msg = words_bytes(&[RNDIS_INITIALIZE, 24, 10, 1, 0, 16 * 1024]);
    mem.write_bytes(TX_SEC_GPA, &init_msg).unwrap();
    let pkts = send_ctrl(&mut tx_idx, &mut port, 5, &words_bytes(&[NVSP_RNDIS, 1, 0, init_msg.len() as u32]));
    let comp = pkts.iter().find(|p| p.kind == PKT_COMPLETION).expect("missing RNDIS INIT completion");
    assert_eq!((read_u32(&comp.payload, 0), read_u32(&comp.payload, 4)), (NVSP_RNDIS_DONE, NVSP_SUCCESS));
    let xfer = pkts.iter().find(|p| p.kind == PKT_TRANSFER_PAGES).expect("missing RNDIS INIT reply transfer");
    let rlen = read_u32(&xfer.extra, 8) as usize;
    let roff = read_u32(&xfer.extra, 12) as usize;
    let mut reply_buf = vec![0u8; rlen];
    mem.read_bytes(RX_SEC_GPA + roff as u64, &mut reply_buf).unwrap();
    assert_eq!(read_u32(&reply_buf, 0), RNDIS_INITIALIZE | RNDIS_COMPLETE);
    assert_eq!(read_u32(&reply_buf, 12), 0, "RNDIS INITIALIZE returned non-zero status");
    complete_rx_transfer(&mut tx_idx, &mut port, xfer.tx_id);

    // 3. RNDIS SET OID_GEN_CURRENT_PACKET_FILTER = DIRECTED | BROADCAST.
    let set_msg = words_bytes(&[
        RNDIS_SET,
        32,
        11,
        OID_GEN_CURRENT_PACKET_FILTER,
        4,
        20,
        0,
        PACKET_FILTER_DIRECTED_BROADCAST,
    ]);
    mem.write_bytes(TX_SEC_GPA, &set_msg).unwrap();
    let pkts = send_ctrl(&mut tx_idx, &mut port, 6, &words_bytes(&[NVSP_RNDIS, 1, 0, set_msg.len() as u32]));
    let xfer = pkts.iter().find(|p| p.kind == PKT_TRANSFER_PAGES).expect("missing RNDIS SET reply transfer");
    let rlen = read_u32(&xfer.extra, 8) as usize;
    let roff = read_u32(&xfer.extra, 12) as usize;
    let mut set_reply = vec![0u8; rlen];
    mem.read_bytes(RX_SEC_GPA + roff as u64, &mut set_reply).unwrap();
    assert_eq!(read_u32(&set_reply, 0), RNDIS_SET | RNDIS_COMPLETE);
    assert_eq!(read_u32(&set_reply, 12), 0, "RNDIS SET filter returned non-zero status");
    complete_rx_transfer(&mut tx_idx, &mut port, xfer.tx_id);

    // 4. Guest -> Host Ethernet frame via RNDIS PACKET in TX section slot 0.
    let mut tx_eth = vec![0u8; 64];
    tx_eth[0..6].copy_from_slice(&[0xff; 6]);
    tx_eth[6..12].copy_from_slice(&guest_mac);
    tx_eth[12..14].copy_from_slice(&0x0806u16.to_be_bytes());
    tx_eth[14..26].copy_from_slice(b"NETVSP_TX_OK");
    let mut rndis_tx = vec![0u8; 44 + tx_eth.len()];
    let rndis_tx_len = rndis_tx.len() as u32;
    rndis_tx[0..4].copy_from_slice(&RNDIS_PACKET.to_le_bytes());
    rndis_tx[4..8].copy_from_slice(&rndis_tx_len.to_le_bytes());
    rndis_tx[8..12].copy_from_slice(&36u32.to_le_bytes()); // data offset relative to byte 8
    rndis_tx[12..16].copy_from_slice(&(tx_eth.len() as u32).to_le_bytes());
    rndis_tx[44..].copy_from_slice(&tx_eth);
    mem.write_bytes(TX_SEC_GPA, &rndis_tx).unwrap();
    let pkts = send_ctrl(&mut tx_idx, &mut port, 7, &words_bytes(&[NVSP_RNDIS, 0, 0, rndis_tx_len]));
    let comp = pkts.iter().find(|p| p.kind == PKT_COMPLETION).expect("missing RNDIS TX completion");
    assert_eq!((read_u32(&comp.payload, 0), read_u32(&comp.payload, 4)), (NVSP_RNDIS_DONE, NVSP_SUCCESS));
    assert_eq!(
        port.tx.pop_front().as_deref(),
        Some(tx_eth.as_slice()),
        "guest->host Ethernet frame mismatch"
    );

    // 5. Host -> Guest Ethernet frame via FramePort::receive -> TransferPages in RX section.
    let mut rx_eth = vec![0u8; 64];
    rx_eth[0..6].copy_from_slice(&guest_mac);
    rx_eth[6..12].copy_from_slice(&[0x52, 0x54, 0x00, 0x00, 0x00, 0x02]);
    rx_eth[12..14].copy_from_slice(&0x0800u16.to_be_bytes());
    rx_eth[14..26].copy_from_slice(b"NETVSP_RX_OK");
    port.rx.push_back(rx_eth.clone());
    drain_service(&net, &mut port);

    let rx_pkt = pop_rx_packet(&mem).expect("missing host->guest TransferPages packet after fuzz + reset");
    assert_eq!(rx_pkt.kind, PKT_TRANSFER_PAGES);
    let rlen = read_u32(&rx_pkt.extra, 8) as usize;
    let roff = read_u32(&rx_pkt.extra, 12) as usize;
    let mut rndis_rx = vec![0u8; rlen];
    mem.read_bytes(RX_SEC_GPA + roff as u64, &mut rndis_rx).unwrap();
    assert_eq!(read_u32(&rndis_rx, 0), RNDIS_PACKET);
    let data_off = 8 + read_u32(&rndis_rx, 8) as usize;
    let data_len = read_u32(&rndis_rx, 12) as usize;
    assert_eq!(&rndis_rx[data_off..data_off + data_len], &rx_eth[..], "host->guest Ethernet frame mismatch");

    bridge.shutdown();
}
