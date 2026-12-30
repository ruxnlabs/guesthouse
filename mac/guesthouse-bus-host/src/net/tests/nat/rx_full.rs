// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Regression tests for full guest RX rings (paused or slow guests) at MTU 1500 and 32768.

use super::GuestSmolDevice;
use crate::net::NetService;
use crate::net::dhcp_dns::{GUEST_IPV4, GW_IPV4, GW_MAC, build_arp_reply};
use crate::net::tests::{GuestShm, TempDir};
use crate::{HostCallbacks, NetConfig};
use guesthouse_bus_proto::GH_NET_RING_ENTRIES;
use smoltcp::iface::{Config as IfaceConfig, Interface, SocketSet};
use smoltcp::socket::tcp::{self, State as TcpState};
use smoltcp::time::Instant as SmolInstant;
use smoltcp::wire::{EthernetAddress, HardwareAddress, IpAddress, IpCidr, IpEndpoint};
use std::collections::VecDeque;
use std::io::Write;
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::thread;
use std::time::{Duration, Instant};

struct SimulatedGuest {
    shm: GuestShm,
    dev: GuestSmolDevice,
    iface: Interface,
    sockets: SocketSet<'static>,
    t0: Instant,
}

impl SimulatedGuest {
    fn new(svc: &NetService, cfg: &NetConfig) -> Self {
        let shm = GuestShm::map(svc.shm_fd());
        let guest_mac = EthernetAddress(cfg.mac);
        let mut dev =
            GuestSmolDevice { mtu: cfg.mtu as usize, rx_queue: VecDeque::new(), tx_queue: VecDeque::new() };
        let t0 = Instant::now();
        let mut iface = Interface::new(
            IfaceConfig::new(HardwareAddress::Ethernet(guest_mac)),
            &mut dev,
            SmolInstant::from_micros(0),
        );
        iface.update_ip_addrs(|a| {
            a.push(IpCidr::new(IpAddress::Ipv4(GUEST_IPV4), 24)).unwrap();
        });
        dev.rx_queue.push_back(build_arp_reply(GW_MAC, GW_IPV4, guest_mac, GUEST_IPV4).to_vec());
        Self { shm, dev, iface, sockets: SocketSet::new(Vec::new()), t0 }
    }

    fn connect(&mut self, port: u16, local_port: u16, rx_buf: usize) -> smoltcp::iface::SocketHandle {
        let mut sock = tcp::Socket::new(
            tcp::SocketBuffer::new(vec![0u8; rx_buf]),
            tcp::SocketBuffer::new(vec![0u8; 65_536]),
        );
        sock.set_nagle_enabled(false);
        sock.set_ack_delay(None);
        sock.connect(self.iface.context(), IpEndpoint::new(IpAddress::Ipv4(GW_IPV4), port), local_port)
            .unwrap();
        self.sockets.add(sock)
    }

    fn drive(&mut self, svc: &NetService, max_rx: usize) -> usize {
        let mut rx_taken = 0;
        while rx_taken < max_rx {
            let Some((_, pkt, _)) = self.shm.try_recv_rx(svc) else { break };
            self.dev.rx_queue.push_back(pkt);
            rx_taken += 1;
        }
        let now = SmolInstant::from_micros(self.t0.elapsed().as_micros() as i64);
        let _ = self.iface.poll(now, &mut self.dev, &mut self.sockets);
        let _ = self.iface.poll_egress(now, &mut self.dev, &mut self.sockets);
        while let Some(pkt) = self.dev.tx_queue.pop_front() {
            if !self.shm.send_tx(svc, 0, &pkt, 0, 0) {
                self.dev.tx_queue.push_front(pkt);
                break;
            }
        }
        rx_taken
    }

    fn rx_used(&self, q: usize) -> u64 {
        let off = self.shm.hdr().rx_ring_off[q].load(Ordering::Relaxed);
        let ring = self.shm.ring_hdr(off);
        ring.head.load(Ordering::Acquire).wrapping_sub(ring.tail.load(Ordering::Relaxed))
    }

    fn rx_head(&self, q: usize) -> u64 {
        let off = self.shm.hdr().rx_ring_off[q].load(Ordering::Relaxed);
        self.shm.ring_hdr(off).head.load(Ordering::Acquire)
    }

    fn rx_prod_sleeping(&self, q: usize) -> u32 {
        let off = self.shm.hdr().rx_ring_off[q].load(Ordering::Relaxed);
        self.shm.ring_hdr(off).prod_sleeping.load(Ordering::Acquire)
    }
}

fn spawn_sender(listener: TcpListener, conns: usize, payload: Arc<Vec<u8>>) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        let mut streams: Vec<TcpStream> = Vec::with_capacity(conns);
        for _ in 0..conns {
            let (s, _) = listener.accept().unwrap();
            s.set_nodelay(true).unwrap();
            streams.push(s);
        }
        thread::scope(|scope| {
            for mut s in streams {
                let data = Arc::clone(&payload);
                scope.spawn(move || {
                    let _ = s.write_all(&data);
                });
            }
        });
    })
}

/// Without the fix, `compute_wait_timeout` returns 0 whenever smoltcp has more data to send
/// into a full guest RX ring, spinning `NetEngine::run()` millions of times per second.
fn assert_full_rx_ring_sleeps(mtu: u32, num_queues: u16, streams: usize, bytes_per_stream: usize) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let payload = Arc::new(vec![0x5au8; bytes_per_stream]);
    let sender = spawn_sender(listener, streams, Arc::clone(&payload));

    let dir = TempDir::new(&format!("rx_full_mtu{mtu}_q{num_queues}"));
    let cfg = NetConfig { host_loopback: true, mtu, num_queues, ..NetConfig::default() };
    let svc = NetService::start(dir.path(), &cfg, Arc::new(HostCallbacks::default())).unwrap();
    let mut guest = SimulatedGuest::new(&svc, &cfg);

    let handles: Vec<_> =
        (0..streams).map(|i| guest.connect(port, 47_000 + i as u16, 2 * 1024 * 1024)).collect();

    // Complete all TCP handshakes so the guest advertises a large receive window, then pause.
    let deadline = Instant::now() + Duration::from_secs(5);
    while !handles.iter().all(|&h| guest.sockets.get::<tcp::Socket>(h).state() == TcpState::Established) {
        assert!(Instant::now() < deadline, "TCP handshake did not finish");
        guest.drive(&svc, 64);
        thread::sleep(Duration::from_millis(1));
    }

    // Wait while paused until at least one RX queue is full (either descriptors or arena).
    let fill_deadline = Instant::now() + Duration::from_secs(5);
    let mut stalled_q = None;
    while Instant::now() < fill_deadline {
        for q in 0..usize::from(num_queues) {
            let full_descs = guest.rx_used(q) >= u64::from(GH_NET_RING_ENTRIES);
            let sleeping = guest.rx_prod_sleeping(q) != 0 && guest.rx_used(q) > 0;
            if full_descs || sleeping {
                stalled_q = Some(q);
                break;
            }
        }
        if stalled_q.is_some() {
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }
    let q = stalled_q.expect("RX ring never filled while guest was paused");

    // Let any in-flight host socket reads finish filling smoltcp's TX buffer before measuring.
    thread::sleep(Duration::from_millis(60));
    assert_ne!(
        guest.rx_prod_sleeping(q),
        0,
        "stalled RX queue {q} must arm prod_sleeping before sleeping (mtu={mtu}, queues={num_queues})"
    );

    let polls_before = svc.smol_poll_count();
    thread::sleep(Duration::from_millis(300));
    let polls_delta = svc.smol_poll_count() - polls_before;

    // At 250 ms fallback cadence, 300 ms produces 1-2 wakeups; spinning produces >100,000.
    assert!(
        polls_delta <= 16,
        "full RX ring spun NetEngine::run(): {polls_delta} smol_polls in 300 ms (mtu={mtu}, queues={num_queues})"
    );

    drop(svc);
    let _ = sender.join();
}

#[test]
fn paused_guest_with_full_rx_ring_does_not_spin_at_mtu_1500() {
    assert_full_rx_ring_sleeps(1500, 1, 1, 4 * 1024 * 1024);
    assert_full_rx_ring_sleeps(1500, 2, 1, 4 * 1024 * 1024);
}

#[test]
fn paused_guest_with_full_rx_arena_does_not_spin_at_mtu_32768() {
    // At MTU 32768 with 1 queue the RX arena is 7.5 MiB (plus 32 deferred frames ~= 1 MiB).
    // Twelve 1 MiB streams exceed 8.5 MiB, filling the arena well before 512 descriptors.
    assert_full_rx_ring_sleeps(32_768, 1, 12, 2 * 1024 * 1024);
    // With 2 queues (Guesthouse-Net default, 3.75 MiB per queue), 12 streams overflow at least one arena.
    assert_full_rx_ring_sleeps(32_768, 2, 12, 2 * 1024 * 1024);
}

#[test]
fn draining_a_full_rx_ring_resumes_delivery_immediately() {
    const TOTAL_BYTES: usize = 3 * 1024 * 1024;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let payload: Vec<u8> = (0..TOTAL_BYTES).map(|i| (i.wrapping_mul(37) ^ (i >> 9)) as u8).collect();
    let expected = Arc::new(payload);
    let sender = spawn_sender(listener, 1, Arc::clone(&expected));

    let dir = TempDir::new("rx_resume_fast");
    let cfg = NetConfig { host_loopback: true, mtu: 1500, num_queues: 1, ..NetConfig::default() };
    let svc = NetService::start(dir.path(), &cfg, Arc::new(HostCallbacks::default())).unwrap();
    let mut guest = SimulatedGuest::new(&svc, &cfg);
    let h = guest.connect(port, 47_500, 2 * 1024 * 1024);

    let deadline = Instant::now() + Duration::from_secs(5);
    while guest.sockets.get::<tcp::Socket>(h).state() != TcpState::Established {
        assert!(Instant::now() < deadline, "handshake timed out");
        guest.drive(&svc, 64);
        thread::sleep(Duration::from_millis(1));
    }

    // Pause until the 512-entry RX ring is completely full and the engine has parked.
    let fill_deadline = Instant::now() + Duration::from_secs(5);
    while guest.rx_used(0) < u64::from(GH_NET_RING_ENTRIES) {
        assert!(Instant::now() < fill_deadline, "RX ring did not fill");
        thread::sleep(Duration::from_millis(5));
    }
    thread::sleep(Duration::from_millis(60));
    assert_eq!(guest.rx_prod_sleeping(0), 1, "engine must arm RX prod_sleeping when stalled");

    // Wait just past a 250 ms tick so the fallback timer is freshly reset, then drain the ring
    // and verify the engine pushes more frames via the RX doorbell well before 250 ms.
    let polls_now = svc.smol_poll_count();
    let tick_deadline = Instant::now() + Duration::from_millis(400);
    while svc.smol_poll_count() == polls_now && Instant::now() < tick_deadline {
        thread::sleep(Duration::from_millis(2));
    }
    let head_before = guest.rx_head(0);
    let wake_start = Instant::now();
    // Drain the full ring without sending any TCP ACK yet: only the RX replenish doorbell wakes
    // the helper!
    let mut buffered = Vec::new();
    while let Some((_, pkt, _)) = guest.shm.try_recv_rx(&svc) {
        buffered.push(pkt);
    }
    assert!(buffered.len() >= usize::from(GH_NET_RING_ENTRIES));

    let resume_deadline = wake_start + Duration::from_millis(100);
    while guest.rx_head(0) == head_before {
        assert!(
            Instant::now() < resume_deadline,
            "engine did not push more frames within 100 ms of RX drain (waited for 250 ms fallback?)"
        );
        thread::sleep(Duration::from_millis(1));
    }
    let wake_latency = wake_start.elapsed();
    assert!(wake_latency < Duration::from_millis(100), "resume took {wake_latency:?}");

    // Feed the buffered frames and finish the entire 3 MiB download cleanly.
    for pkt in buffered {
        guest.dev.rx_queue.push_back(pkt);
    }
    let mut received = Vec::with_capacity(TOTAL_BYTES);
    let mut scratch = vec![0u8; 256 * 1024];
    let done_deadline = Instant::now() + Duration::from_secs(10);
    while received.len() < TOTAL_BYTES {
        assert!(Instant::now() < done_deadline, "download stalled at {}/{TOTAL_BYTES}", received.len());
        guest.drive(&svc, 128);
        let sock = guest.sockets.get_mut::<tcp::Socket>(h);
        while sock.can_recv() {
            let n = sock.recv_slice(&mut scratch).unwrap_or(0);
            if n == 0 {
                break;
            }
            received.extend_from_slice(&scratch[..n]);
        }
        let now = SmolInstant::from_micros(guest.t0.elapsed().as_micros() as i64);
        let _ = guest.iface.poll_egress(now, &mut guest.dev, &mut guest.sockets);
        while let Some(pkt) = guest.dev.tx_queue.pop_front() {
            if !guest.shm.send_tx(&svc, 0, &pkt, 0, 0) {
                guest.dev.tx_queue.push_front(pkt);
                break;
            }
        }
        if received.len() < TOTAL_BYTES {
            thread::yield_now();
        }
    }
    assert_eq!(received.as_slice(), expected.as_slice(), "resumed download data mismatch");
    sender.join().unwrap();
}
