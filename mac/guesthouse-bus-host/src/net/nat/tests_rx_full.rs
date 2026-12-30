// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Deterministic `NetEngine` tests for RX-full timeout suppression, Dekker RX sleep arming,
//! multi-queue backpressure and timers.

use super::*;
use crate::net::dhcp_dns::{ETH_P_IPV6, GW_IPV6_ULA, IPPROTO_TCP};
use crate::net::gso::MAX_BATCH_SEGMENTS;
use crate::net::tests::{TempDir, prepare_test_engine};
use crate::shm::ShmRegion;
use guesthouse_bus_proto::{
    GH_NET_ARENAS_BASE_OFF, GH_NET_RING_CTRL_OFF, GH_NET_RING_DESC_OFF, GH_NET_RING_ENTRIES, GhNetDesc,
    net_rx_ring_offset,
};
use smoltcp::socket::tcp::{self, State as TcpState};

use std::net::{Ipv6Addr, TcpListener, UdpSocket};

const GUEST_V6: Ipv6Addr = Ipv6Addr::new(0xfd00, 0x10, 0, 2, 0, 0, 0, 0x15);
const TRANSPORT: usize = ETH_HLEN + 40;
const TCP_FLAGS: usize = TRANSPORT + 13;

struct Harness {
    engine: NetEngine,
    shm: Arc<ShmRegion>,
    arena_size: u32,
    read: [u64; 4],
    _dir: TempDir,
}

impl Harness {
    fn new(num_queues: u16) -> Self {
        let dir = TempDir::new("nat_rx_full");
        let (shm, _stats, mut engine, arena_size) = prepare_test_engine(&dir, num_queues);
        engine.egress = EgressPolicy::new(true);
        Self { engine, shm, arena_size, read: [0; 4], _dir: dir }
    }

    fn syn_frame(&self, to: Ipv6Addr, port: u16, from_port: u16) -> Vec<u8> {
        let mut frame = vec![0u8; TRANSPORT + 20];
        frame[..6].copy_from_slice(&GW_MAC.0);
        frame[6..12].copy_from_slice(&self.engine.guest_mac.0);
        frame[12..14].copy_from_slice(&ETH_P_IPV6.to_be_bytes());
        frame[ETH_HLEN] = 0x60;
        frame[ETH_HLEN + 5] = 20;
        frame[ETH_HLEN + 6] = IPPROTO_TCP;
        frame[ETH_HLEN + 7] = 64;
        frame[ETH_HLEN + 8..ETH_HLEN + 24].copy_from_slice(&GUEST_V6.octets());
        frame[ETH_HLEN + 24..TRANSPORT].copy_from_slice(&to.octets());
        frame[TRANSPORT..TRANSPORT + 2].copy_from_slice(&from_port.to_be_bytes());
        frame[TRANSPORT + 2..TRANSPORT + 4].copy_from_slice(&port.to_be_bytes());
        frame[TRANSPORT + 12] = 0x50;
        frame[TCP_FLAGS] = 0x02;
        frame
    }

    fn poll_and_drain(&mut self, q: usize) -> Vec<Vec<u8>> {
        let now = self.engine.smol_now();
        let _ = self.engine.iface.poll(now, &mut self.engine.dev, &mut self.engine.sockets);
        let ring_off = net_rx_ring_offset(q as u32).unwrap();
        let nq = self.engine.dev.tx_sink.rings.num_queues() as u32;
        let arena_off = GH_NET_ARENAS_BASE_OFF + (nq + q as u32) * self.arena_size;
        let hdr = self.shm.ring_hdr_at(ring_off as usize);
        let ctrl = self.shm.net_ring_ctrl_at((ring_off + GH_NET_RING_CTRL_OFF) as usize);
        let head = hdr.head.load(Ordering::Acquire);
        let mut out = Vec::new();
        while self.read[q] < head {
            let slot = (self.read[q] % u64::from(GH_NET_RING_ENTRIES)) as usize;
            let at = (ring_off + GH_NET_RING_DESC_OFF) as usize + slot * size_of::<GhNetDesc>();
            let ptr = self.shm.ptr_at(at, size_of::<GhNetDesc>()).unwrap();
            // SAFETY: `at` is aligned and bounded within the test SHM region.
            let desc = unsafe { std::ptr::read_volatile(ptr.cast::<GhNetDesc>()) };
            let len = desc.data_len as usize;
            let data_ptr = self.shm.ptr_at((arena_off + desc.data_off) as usize, len).unwrap();
            // SAFETY: `data_ptr` is bounded within the test SHM arena.
            out.push(unsafe { std::slice::from_raw_parts(data_ptr, len) }.to_vec());
            ctrl.arena_tail.store(desc.arena_next, Ordering::Release);
            self.read[q] += 1;
            hdr.tail.store(self.read[q], Ordering::Release);
        }
        out
    }

    fn establish(&mut self, to: Ipv6Addr, port: u16, from_port: u16) -> (usize, Vec<u8>) {
        let id = self.engine.next_id;
        let mut frame = self.syn_frame(to, port, from_port);
        self.engine.process_guest_frame(&frame);
        self.engine.handle_tcp_host_event(id, true);
        let mut frames = Vec::new();
        for q in 0..self.engine.dev.tx_sink.rings.num_queues() {
            frames.extend(self.poll_and_drain(q));
        }
        assert_eq!(frames.len(), 1);
        let seq = u32::from_be_bytes(frames[0][TRANSPORT + 4..TRANSPORT + 8].try_into().unwrap());
        frame[TRANSPORT + 4..TRANSPORT + 8].copy_from_slice(&1u32.to_be_bytes());
        frame[TRANSPORT + 8..TRANSPORT + 12].copy_from_slice(&seq.wrapping_add(1).to_be_bytes());
        frame[TCP_FLAGS] = 0x10;
        frame[TRANSPORT + 14..TRANSPORT + 16].copy_from_slice(&32768u16.to_be_bytes());
        self.engine.process_guest_frame(&frame);
        for q in 0..self.engine.dev.tx_sink.rings.num_queues() {
            let _ = self.poll_and_drain(q);
        }
        self.engine.pump_ready_tcp_conns();
        let handle = self.engine.tcp_conns[&id].smol_handle;
        assert_eq!(self.engine.sockets.get::<tcp::Socket>(handle).state(), TcpState::Established);
        (id, frame)
    }

    fn fill_rx_ring_exact(&mut self, q: usize) {
        let frame = [0u8; 64];
        while self.engine.dev.tx_sink.rings.push_rx(q, &frame).is_ok() {}
        // Clear any stalled state so we specifically test the `prod_sleeping == 0` full-ring case.
        self.engine.dev.tx_sink.rings.on_rx_replenish(q);
    }

    fn consume_one_rx(&mut self, q: usize) {
        let ring_off = net_rx_ring_offset(q as u32).unwrap();
        let hdr = self.shm.ring_hdr_at(ring_off as usize);
        let ctrl = self.shm.net_ring_ctrl_at((ring_off + GH_NET_RING_CTRL_OFF) as usize);
        let slot = (self.read[q] % u64::from(GH_NET_RING_ENTRIES)) as usize;
        let at = (ring_off + GH_NET_RING_DESC_OFF) as usize + slot * size_of::<GhNetDesc>();
        let ptr = self.shm.ptr_at(at, size_of::<GhNetDesc>()).unwrap();
        // SAFETY: `at` is aligned and bounded within the test SHM region.
        let desc = unsafe { std::ptr::read_volatile(ptr.cast::<GhNetDesc>()) };
        ctrl.arena_tail.store(desc.arena_next, Ordering::Release);
        self.read[q] += 1;
        hdr.tail.store(self.read[q], Ordering::Release);
    }

    fn rx_prod_sleeping(&self, q: usize) -> u32 {
        let ring_off = net_rx_ring_offset(q as u32).unwrap();
        self.shm.ring_hdr_at(ring_off as usize).prod_sleeping.load(Ordering::Acquire)
    }
}

#[test]
fn full_rx_ring_suppresses_only_smoltcp_zero_delay_and_preserves_other_timers() {
    let listener = TcpListener::bind((Ipv6Addr::LOCALHOST, 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let mut h = Harness::new(1);
    let (id, _) = h.establish(GW_IPV6_ULA, port, 41_000);
    let handle = h.engine.tcp_conns[&id].smol_handle;

    // Queue unsent data so smoltcp reports PollAt::Now (SmolDuration::ZERO).
    h.engine.sockets.get_mut::<tcp::Socket>(handle).send_slice(&[0xaa; 4096]).unwrap();
    assert_eq!(h.engine.compute_wait_timeout(), Some(Duration::ZERO), "non-full ring keeps zero delay");

    // Fill the RX ring completely: the guest will ring when it has room.
    h.fill_rx_ring_exact(0);
    assert_ne!(h.engine.compute_wait_timeout(), Some(Duration::ZERO));

    // A non-zero smoltcp retransmit timer (after everything was sent into the ring) must NOT be
    // stretched to REAP_INTERVAL when shorter.
    let mut h_rto = Harness::new(1);
    let (id_rto, _) = h_rto.establish(GW_IPV6_ULA, port, 41_001);
    let handle_rto = h_rto.engine.tcp_conns[&id_rto].smol_handle;
    h_rto.engine.sockets.get_mut::<tcp::Socket>(handle_rto).send_slice(&[0xbb; 64]).unwrap();
    let now = h_rto.engine.smol_now();
    let _ = h_rto.engine.iface.poll(now, &mut h_rto.engine.dev, &mut h_rto.engine.sockets);
    // Advance clock until the retransmit timer has ~40 ms remaining, then fill the RX ring.
    let smol_rem = h_rto.engine.iface.poll_delay(h_rto.engine.smol_now(), &h_rto.engine.sockets).unwrap();
    let smol_rem_std = Duration::from_micros(smol_rem.total_micros());
    assert!(smol_rem_std > Duration::from_millis(40), "unexpectedly short initial RTO: {smol_rem_std:?}");
    h_rto.engine.start_time -= smol_rem_std - Duration::from_millis(40);
    h_rto.fill_rx_ring_exact(0);
    let rto_wait = h_rto.engine.compute_wait_timeout().unwrap();
    assert!(rto_wait <= Duration::from_millis(60), "retransmit timer was delayed to {rto_wait:?}");

    // Half-open TCP timeout (< 250 ms remaining) must still fire on time even with a full RX ring.
    let syn = h.syn_frame(GW_IPV6_ULA, port, 41_002);
    let half_id = h.engine.next_id;
    h.engine.process_guest_frame(&syn);
    h.engine.handle_tcp_host_event(half_id, true);
    h.engine.tcp_conns.get_mut(&half_id).unwrap().last_activity =
        Instant::now() - (super::tcp::TCP_HALF_OPEN_TIMEOUT - Duration::from_millis(35));
    let half_wait = h.engine.compute_wait_timeout().unwrap();
    assert!(half_wait <= Duration::from_millis(50), "half-open timer was delayed to {half_wait:?}");
    h.engine.abort_and_remove_tcp_conn(half_id);

    // Pending DNS UDP timeout (< 250 ms remaining) must still fire on time.
    let dns_sink = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    h.engine.apply_test_overrides(vec![], Some(vec![dns_sink.local_addr().unwrap()]));
    let query = b"\x12\x34\x01\x00\x00\x01\x00\x00\x00\x00\x00\x00\x07example\x03org\x00\x00\x01\x00\x01";
    h.engine.handle_dns_udp_query(GUEST_V6.into(), 42_100, query);
    let dns_entry = h.engine.dns_pending.values_mut().next().unwrap();
    dns_entry.created = Instant::now() - (DNS_IDLE_TIMEOUT - Duration::from_millis(30));
    let dns_wait = h.engine.compute_wait_timeout().unwrap();
    assert!(dns_wait <= Duration::from_millis(45), "DNS timer was delayed to {dns_wait:?}");
    h.engine.dns_pending.clear();

    // Pending UDP NAT idle timeout (< 250 ms remaining) must still fire on time.
    h.engine.forward_guest_udp(
        GUEST_V6.into(),
        42_200,
        GW_IPV6_ULA.into(),
        SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), dns_sink.local_addr().unwrap().port()),
        b"hi",
    );
    let udp_entry = h.engine.udp_by_id.values_mut().next().unwrap();
    udp_entry.last_used = Instant::now() - (UDP_IDLE_TIMEOUT - Duration::from_millis(25));
    let udp_wait = h.engine.compute_wait_timeout().unwrap();
    assert!(udp_wait <= Duration::from_millis(40), "UDP idle timer was delayed to {udp_wait:?}");
}

#[test]
fn has_space_or_asks_for_it_arms_doorbell_and_catches_raced_drain() {
    let mut h = Harness::new(1);
    let mtu_frame = h.engine.mtu as usize + ETH_HLEN;

    // Fill the ring cleanly with deferred empty (as happens when `direct_left > 0` stops transmit
    // right after the last successful `push_rx`). `prod_sleeping` starts at 0.
    h.fill_rx_ring_exact(0);
    assert_eq!(h.rx_prod_sleeping(0), 0);

    // Must arm `prod_sleeping = 1` and report still full (`false`).
    assert!(!h.engine.dev.tx_sink.has_space_or_asks_for_it(mtu_frame));
    assert_eq!(h.rx_prod_sleeping(0), 1);

    // A guest may make room before its doorbell is handled. The next check already sees the slot.
    h.consume_one_rx(0);
    assert!(h.engine.dev.tx_sink.has_space_or_asks_for_it(mtu_frame));
    h.engine.dev.tx_sink.rings.on_rx_replenish(0);
    assert_eq!(h.rx_prod_sleeping(0), 0);
}

#[test]
fn has_space_or_asks_for_it_multiqueue_waits_for_the_blocked_deferred_queue() {
    let mut h = Harness::new(2);
    let mtu_frame = h.engine.mtu as usize + ETH_HLEN;

    // Fill only queue 0; leave queue 1 completely empty.
    h.fill_rx_ring_exact(0);
    assert!(h.engine.dev.tx_sink.rings.can_push_rx(1, mtu_frame));

    // A non-IP frame hashes to queue 0 and lands in `deferred`.
    let q0_frame = [0u8; 64];
    assert_eq!(h.engine.dev.tx_sink.rings.select_rx_queue(&q0_frame), 0);
    h.engine.dev.tx_sink.send_frame(&q0_frame);
    assert_eq!(h.engine.dev.tx_sink.deferred.len(), 1);

    // Even though queue 1 is empty, `deferred.front()` needs queue 0: must NOT claim space is free
    // (which would spin), and must arm `prod_sleeping` on queue 0 only.
    assert!(!h.engine.dev.tx_sink.has_space_or_asks_for_it(mtu_frame));
    assert_eq!(h.rx_prod_sleeping(0), 1);
    assert_eq!(h.rx_prod_sleeping(1), 0);
    assert_ne!(h.engine.compute_wait_timeout(), Some(Duration::ZERO));

    // The doorbell lets the first deferred frame go to its own queue.
    h.consume_one_rx(0);
    h.engine.dev.tx_sink.rings.on_rx_replenish(0);
    h.engine.dev.tx_sink.drain_deferred();
    assert!(h.engine.dev.tx_sink.deferred.is_empty());
    assert!(h.engine.dev.tx_sink.has_space_or_asks_for_it(mtu_frame));
    assert_eq!(h.rx_prod_sleeping(0), 0);
}

#[test]
fn full_rx_ring_preserves_tx_batch_replies_without_dropping_deferred_frames() {
    let listener = TcpListener::bind((Ipv6Addr::LOCALHOST, 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let mut h = Harness::new(1);
    let (_id, mut ack_template) = h.establish(GW_IPV6_ULA, port, 41_010);
    let _peer = listener.accept().unwrap();

    // Fill the guest RX ring and park 32 frames (DEFERRED_BATCH) in `deferred`, simulating a
    // full-duplex burst right as `poll_egress` backs off.
    h.fill_rx_ring_exact(0);
    let pad = [0u8; 64];
    for _ in 0..32 {
        h.engine.dev.tx_sink.send_frame(&pad);
    }
    assert_eq!(h.engine.dev.tx_sink.deferred.len(), 32);

    // Feed 40 past-window guest TCP segments into `dev.ingress`. Each segment triggers an
    // immediate ACK reply through `SmolShmDevice::receive()`'s `TxToken` even while `transmit()`
    // is backed off at `DEFERRED_BATCH`.
    for _ in 0..40 {
        let mut pkt = ack_template.clone();
        pkt.push(0x42);
        let tcp_len = (pkt.len() - TRANSPORT) as u16;
        pkt[ETH_HLEN + 4..ETH_HLEN + 6].copy_from_slice(&tcp_len.to_be_bytes());
        pkt[TRANSPORT + 4..TRANSPORT + 8].copy_from_slice(&0u32.to_be_bytes());
        h.engine.dev.push_ingress(&pkt);
    }
    let now = h.engine.smol_now();
    let _ = h.engine.iface.poll(now, &mut h.engine.dev, &mut h.engine.sockets);

    // Every single ACK reply must be preserved in `deferred` (32 + 40 = 72) rather than dropped
    // at an undersized 64-entry cap; and any frame whose reply wouldn't fit must stay in `ingress`.
    assert_eq!(
        h.engine.dev.tx_sink.deferred.len() + h.engine.dev.ingress.len(),
        72,
        "deferred replies were silently dropped while guest RX ring was full"
    );
    assert_eq!(h.engine.dev.tx_sink.deferred.len(), 72);

    // Push `deferred` up to its cap and feed one more guest segment: `receive()` must hold it in
    // `ingress` instead of generating and dropping its reply, then process it once RX space opens.
    h.engine.dev.tx_sink.deferred.resize(127, pad.to_vec());
    ack_template.push(0x43);
    let tcp_len = (ack_template.len() - TRANSPORT) as u16;
    ack_template[ETH_HLEN + 4..ETH_HLEN + 6].copy_from_slice(&tcp_len.to_be_bytes());
    ack_template[TRANSPORT + 4..TRANSPORT + 8].copy_from_slice(&500u32.to_be_bytes());
    h.engine.dev.push_ingress(&ack_template);
    let _ = h.engine.iface.poll(h.engine.smol_now(), &mut h.engine.dev, &mut h.engine.sockets);
    assert_eq!(
        h.engine.dev.ingress.len(),
        1,
        "ingress frame must wait instead of overflowing deferred reply queue"
    );
    assert!(!h.engine.dev.takes_more_of_guest());
    assert!(!h.engine.dev.tx_sink.can_drain_deferred_or_asks());
    assert_eq!(h.rx_prod_sleeping(0), 1);

    // Draining RX slots lets `deferred` empty and the held ingress segment complete cleanly.
    for _ in 0..16 {
        h.consume_one_rx(0);
    }
    assert!(h.engine.dev.tx_sink.can_drain_deferred_or_asks());
    h.engine.dev.tx_sink.rings.on_rx_replenish(0);
    h.engine.dev.tx_sink.drain_deferred();
    let _ = h.engine.iface.poll(h.engine.smol_now(), &mut h.engine.dev, &mut h.engine.sockets);
    assert!(h.engine.dev.ingress.is_empty(), "held ingress frame must drain once RX space opens");
}

#[test]
fn stale_ack_on_concurrent_data_segment_is_delivered_without_drop() {
    let listener = TcpListener::bind((Ipv6Addr::LOCALHOST, 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let mut h = Harness::new(1);
    let (id, ack_template) = h.establish(GW_IPV6_ULA, port, 41_020);
    let _peer = listener.accept().unwrap();
    let handle = h.engine.tcp_conns[&id].smol_handle;

    // Host sends 2048 bytes to the guest so smoltcp's `local_seq_no` can advance by 2048.
    let initial_ack = u32::from_be_bytes(ack_template[TRANSPORT + 8..TRANSPORT + 12].try_into().unwrap());
    h.engine.sockets.get_mut::<tcp::Socket>(handle).send_slice(&[0x55; 2048]).unwrap();
    let sent = h.poll_and_drain(0);
    assert!(!sent.is_empty(), "smoltcp must emit host->guest TCP data");

    // 1. Guest vCPU A (RX DPC) ACKs all 2048 bytes with a smaller window (win = 1000).
    let mut newer_ack = ack_template.clone();
    let adv_ack = initial_ack.wrapping_add(2048);
    newer_ack[TRANSPORT + 8..TRANSPORT + 12].copy_from_slice(&adv_ack.to_be_bytes());
    newer_ack[TRANSPORT + 14..TRANSPORT + 16].copy_from_slice(&1000u16.to_be_bytes());
    h.engine.process_guest_frame(&newer_ack);
    let _ = h.poll_and_drain(0);

    // 2. A forged future ACK far past what smoltcp sent must NOT poison `max_ack`.
    let mut forged = ack_template.clone();
    forged[TRANSPORT + 8..TRANSPORT + 12].copy_from_slice(&adv_ack.wrapping_add(500_000).to_be_bytes());
    h.engine.process_guest_frame(&forged);
    let _ = h.poll_and_drain(0);

    // 3. Guest vCPU B (TX thread) sends in-order data stamped with the stale `initial_ack` and an
    //    older larger window (win = 30000). smoltcp 0.14 drops `ack < ack_min` unless clamped.
    let payload = b"concurrent-vcpu-tx-payload";
    let mut stale_data = ack_template.clone();
    stale_data.extend_from_slice(payload);
    let tcp_len = (stale_data.len() - TRANSPORT) as u16;
    stale_data[ETH_HLEN + 4..ETH_HLEN + 6].copy_from_slice(&tcp_len.to_be_bytes());
    stale_data[TRANSPORT + 4..TRANSPORT + 8].copy_from_slice(&1u32.to_be_bytes());
    stale_data[TRANSPORT + 8..TRANSPORT + 12].copy_from_slice(&initial_ack.to_be_bytes());
    stale_data[TRANSPORT + 14..TRANSPORT + 16].copy_from_slice(&30_000u16.to_be_bytes());
    h.engine.process_guest_frame(&stale_data);
    let _ = h.poll_and_drain(0);

    // Payload must be accepted intact in `rx_buffer`, not silently dropped by smoltcp.
    let sock = h.engine.sockets.get_mut::<tcp::Socket>(handle);
    let mut got = vec![0u8; payload.len()];
    let n = sock.recv_slice(&mut got).unwrap_or(0);
    assert_eq!(&got[..n], payload, "data segment with stale ACK must not be dropped");

    // 3b. Simulate a full 1 MiB host->guest TX refill right after `newer_ack` so
    //     `sent_end - initial_ack > send_capacity` while `sent_end - adv_ack <= send_capacity`.
    //     A concurrent stale-ACK data segment from vCPU B must STILL be clamped and accepted.
    let tuple = h.engine.tcp_conns[&id].tuple;
    let send_cap = h.engine.sockets.get::<tcp::Socket>(handle).send_capacity() as u32;
    h.engine.dev.tx_sink.sent_end.insert(tuple, adv_ack.wrapping_add(send_cap));
    let payload2 = b"full-tx-buf-stale-ack";
    let mut stale_data2 = ack_template.clone();
    stale_data2.extend_from_slice(payload2);
    let tcp_len2 = (stale_data2.len() - TRANSPORT) as u16;
    stale_data2[ETH_HLEN + 4..ETH_HLEN + 6].copy_from_slice(&tcp_len2.to_be_bytes());
    stale_data2[TRANSPORT + 4..TRANSPORT + 8].copy_from_slice(&(1 + payload.len() as u32).to_be_bytes());
    stale_data2[TRANSPORT + 8..TRANSPORT + 12].copy_from_slice(&initial_ack.to_be_bytes());
    h.engine.process_guest_frame(&stale_data2);
    let _ = h.poll_and_drain(0);
    let mut got2 = vec![0u8; payload2.len()];
    let n2 = h.engine.sockets.get_mut::<tcp::Socket>(handle).recv_slice(&mut got2).unwrap_or(0);
    assert_eq!(&got2[..n2], payload2, "stale ACK past full-tx-buffer refill must still be clamped");

    // 4. Guest vCPU B sends FIN with stale `initial_ack`: FIN must also transition to CloseWait.
    let mut stale_fin = ack_template;
    stale_fin[TRANSPORT + 4..TRANSPORT + 8]
        .copy_from_slice(&(1 + (payload.len() + payload2.len()) as u32).to_be_bytes());
    stale_fin[TRANSPORT + 8..TRANSPORT + 12].copy_from_slice(&initial_ack.to_be_bytes());
    stale_fin[TCP_FLAGS] = 0x11; // FIN | ACK
    h.engine.process_guest_frame(&stale_fin);
    let _ = h.poll_and_drain(0);
    assert_eq!(h.engine.sockets.get::<tcp::Socket>(handle).state(), TcpState::CloseWait);

    // 5. Removing the connection cleans up `sent_end`, and RST replies to stray guest packets
    //    for unknown 4-tuples must NEVER insert leaked entries into `sent_end`.
    h.engine.abort_and_remove_tcp_conn(id);
    assert!(h.engine.dev.tx_sink.sent_end.is_empty());
    let mut stray_rsts = 0usize;
    for bogus_port in 42_000u16..42_010u16 {
        let mut stray = h.syn_frame(GW_IPV6_ULA, port, bogus_port);
        stray[TCP_FLAGS] = 0x10; // ACK for nonexistent connection -> triggers smoltcp RST
        h.engine.process_guest_frame(&stray);
        stray_rsts += h.poll_and_drain(0).len();
    }
    assert!(stray_rsts > 0, "smoltcp should emit RSTs for unknown TCP tuples");
    assert!(
        h.engine.dev.tx_sink.sent_end.is_empty(),
        "RST replies to unknown tuples must never leak entries into sent_end"
    );
}

#[test]
fn a_segment_with_a_stale_ack_doesnt_open_a_narrower_window() {
    let listener = TcpListener::bind((Ipv6Addr::LOCALHOST, 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let mut h = Harness::new(1);
    let (id, template) = h.establish(GW_IPV6_ULA, port, 41_030);
    let _peer = listener.accept().unwrap();
    let handle = h.engine.tcp_conns[&id].smol_handle;
    h.engine.sockets.get_mut::<tcp::Socket>(handle).send_slice(&[0x55; 2048]).unwrap();
    assert!(!h.poll_and_drain(0).is_empty());

    let first = u32::from_be_bytes(template[TRANSPORT + 8..TRANSPORT + 12].try_into().unwrap());
    let segment = |ack: u32, window: u16, payload: &[u8]| {
        let mut frame = template.clone();
        frame.extend_from_slice(payload);
        let len = (frame.len() - TRANSPORT) as u16;
        frame[ETH_HLEN + 4..ETH_HLEN + 6].copy_from_slice(&len.to_be_bytes());
        frame[TRANSPORT + 8..TRANSPORT + 12].copy_from_slice(&first.wrapping_add(ack).to_be_bytes());
        frame[TRANSPORT + 14..TRANSPORT + 16].copy_from_slice(&window.to_be_bytes());
        frame
    };
    // The guest ran out of room, so all 2048 bytes are sent again and smoltcp may send nothing beyond them.
    let mut last_seen = |frame: Vec<u8>| {
        let is_original = h.engine.needs_original(id, &frame, &frame[TRANSPORT..]);
        let seen = if is_original { frame } else { h.engine.dev.ingress.back().unwrap().0.clone() };
        let ack = u32::from_be_bytes(seen[TRANSPORT + 8..TRANSPORT + 12].try_into().unwrap());
        let window = u16::from_be_bytes(seen[TRANSPORT + 14..TRANSPORT + 16].try_into().unwrap());
        (ack.wrapping_sub(first), window)
    };
    last_seen(segment(0, 0, &[]));
    assert_eq!(last_seen(segment(0, 8000, &[])), (0, 2048));
    assert_eq!(last_seen(segment(1000, 8000, &[])), (1000, 1048));
    assert_eq!(last_seen(segment(0, 8000, b"data")), (1000, 1048), "with the ACK that is newer");
}

/// Old data of the guest, to which each segment gets an ACK. It never takes more than a few of these.
#[test]
fn a_guest_that_takes_few_replies_doesnt_fill_the_memory_of_the_host() {
    let listener = TcpListener::bind((Ipv6Addr::LOCALHOST, 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let mut h = Harness::new(1);
    let (_id, mut old) = h.establish(GW_IPV6_ULA, port, 41_040);
    old.push(9);
    let len = (old.len() - TRANSPORT) as u16;
    old[ETH_HLEN + 4..ETH_HLEN + 6].copy_from_slice(&len.to_be_bytes());
    old[TRANSPORT + 4..TRANSPORT + 8].copy_from_slice(&1u32.wrapping_sub(50_000).to_be_bytes());
    h.fill_rx_ring_exact(0);
    let (mut most, mut taken) = (0, 0);
    for _ in 0..200 {
        h.engine.dev.tx_sink.drain_deferred();
        if h.engine.dev.takes_more_of_guest() {
            taken += 1;
            // As many as one batch of large frames is cut into.
            for _ in 0..MAX_BATCH_SEGMENTS {
                h.engine.process_guest_frame(&old);
            }
        }
        let _ = h.engine.iface.poll(h.engine.smol_now(), &mut h.engine.dev, &mut h.engine.sockets);
        most = most.max(h.engine.dev.ingress.len());
        let ring = net_rx_ring_offset(0).unwrap() as usize;
        let head = h.shm.ring_hdr_at(ring).head.load(Ordering::Acquire);
        for _ in 0..64.min(head - h.read[0]) {
            h.consume_one_rx(0);
        }
    }
    assert!(most <= smol::BUF_POOL_CAP + MAX_BATCH_SEGMENTS, "{most} frames wait");
    assert!(taken > 20, "it still gets on, after {taken} batches");
}

#[test]
fn a_flood_of_datagrams_to_the_guest_leaves_its_own_frames_a_way_out() {
    let mut h = Harness::new(1);
    h.fill_rx_ring_exact(0);
    for _ in 0..1000 {
        h.engine.dev.tx_sink.send_frame(&[0u8; 64]);
    }
    assert!(!h.engine.dev.tx_sink.deferred.is_empty());
    assert!(h.engine.dev.takes_more_of_guest());
}
