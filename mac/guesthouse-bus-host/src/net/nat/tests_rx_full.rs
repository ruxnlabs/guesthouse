// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Deterministic `NetEngine` tests for RX-full timeout suppression, Dekker RX sleep arming,
//! multi-queue backpressure and timers.

use super::*;
use crate::net::dhcp_dns::{ETH_P_IPV6, GW_IPV6_ULA, IPPROTO_TCP};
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
