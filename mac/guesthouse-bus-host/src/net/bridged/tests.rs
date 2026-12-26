// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
use super::*;
use crate::NetConfig;
use crate::net::bridge::NetHelperFrameBridge;
use crate::net::helper::{BoundNetHelper, NetHelperConfig};
use crate::net::helper_test_support::{TempDir, wait_until};
use std::collections::VecDeque;
use std::sync::Mutex;
use std::thread;
use std::time::Duration;

struct MockShared {
    rx_from_lan: Mutex<VecDeque<Vec<u8>>>,
    tx_to_lan: Mutex<VecDeque<Vec<u8>>>,
    wake_wr: PipePair,
}

struct MockBridgedBackend {
    shared: Arc<MockShared>,
    max_pkt: usize,
    mtu: u32,
}

impl MockBridgedBackend {
    fn new_pair() -> (Arc<MockShared>, Box<dyn BridgedBackend>) {
        let wake_wr = PipePair::new().expect("mock wake pipe");
        let shared = Arc::new(MockShared {
            rx_from_lan: Mutex::new(VecDeque::new()),
            tx_to_lan: Mutex::new(VecDeque::new()),
            wake_wr,
        });
        let backend = Box::new(Self { shared: Arc::clone(&shared), max_pkt: 1514, mtu: 1500 });
        (shared, backend)
    }
}

impl BridgedBackend for MockBridgedBackend {
    fn wake_fd(&self) -> RawFd {
        self.shared.wake_wr.read_fd()
    }

    fn drain_wake(&self) {
        self.shared.wake_wr.drain();
    }

    fn read_packet(&mut self, buf: &mut [u8]) -> io::Result<Option<usize>> {
        let Some(pkt) = self.shared.rx_from_lan.lock().unwrap().pop_front() else {
            return Ok(None);
        };
        let n = pkt.len().min(buf.len());
        buf[..n].copy_from_slice(&pkt[..n]);
        Ok(Some(n))
    }

    fn write_packet(&mut self, frame: &[u8]) -> io::Result<()> {
        self.shared.tx_to_lan.lock().unwrap().push_back(frame.to_vec());
        Ok(())
    }

    fn max_packet_size(&self) -> usize {
        self.max_pkt
    }

    fn mtu(&self) -> u32 {
        self.mtu
    }
}

fn build_ipv4_frame(proto: u8, payload: &[u8]) -> Vec<u8> {
    let total_len = (20 + payload.len()) as u16;
    let mut frame = vec![0u8; ETH_HLEN + 20 + payload.len()];
    frame[12..14].copy_from_slice(&ETH_P_IP.to_be_bytes());
    frame[ETH_HLEN] = 0x45;
    frame[ETH_HLEN + 2..ETH_HLEN + 4].copy_from_slice(&total_len.to_be_bytes());
    frame[ETH_HLEN + 8] = 64;
    frame[ETH_HLEN + 9] = proto;
    frame[ETH_HLEN + 12..ETH_HLEN + 16].copy_from_slice(&[192, 168, 1, 10]);
    frame[ETH_HLEN + 16..ETH_HLEN + 20].copy_from_slice(&[192, 168, 1, 1]);
    frame[ETH_HLEN + 20..].copy_from_slice(payload);
    frame
}

fn build_ipv6_frame(next_hdr: u8, payload: &[u8]) -> Vec<u8> {
    let plen = payload.len() as u16;
    let mut frame = vec![0u8; ETH_HLEN + 40 + payload.len()];
    frame[12..14].copy_from_slice(&ETH_P_IPV6.to_be_bytes());
    frame[ETH_HLEN] = 0x60;
    frame[ETH_HLEN + 4..ETH_HLEN + 6].copy_from_slice(&plen.to_be_bytes());
    frame[ETH_HLEN + 6] = next_hdr;
    frame[ETH_HLEN + 7] = 64;
    frame[ETH_HLEN + 8..ETH_HLEN + 24].copy_from_slice(&Ipv6Addr::LOCALHOST.octets());
    frame[ETH_HLEN + 24..ETH_HLEN + 40].copy_from_slice(&Ipv6Addr::LOCALHOST.octets());
    frame[ETH_HLEN + 40..].copy_from_slice(payload);
    frame
}

#[test]
fn checksum_completion_produces_valid_v4_and_v6_tcp_udp_checksums() {
    let mut tcp_hdr = vec![0u8; 24];
    tcp_hdr[0..2].copy_from_slice(&12345u16.to_be_bytes());
    tcp_hdr[2..4].copy_from_slice(&80u16.to_be_bytes());
    tcp_hdr[12] = 0x50;
    tcp_hdr[20..24].copy_from_slice(b"test");

    let mut v4_tcp = build_ipv4_frame(IPPROTO_TCP, &tcp_hdr);
    complete_l3_l4_checksums(&mut v4_tcp);
    assert_eq!(internet_checksum(&v4_tcp[ETH_HLEN..ETH_HLEN + 20]), 0);
    let src4 = Ipv4Addr::new(192, 168, 1, 10);
    let dst4 = Ipv4Addr::new(192, 168, 1, 1);
    assert_eq!(tcp_v4_checksum(src4, dst4, &v4_tcp[ETH_HLEN + 20..]), 0);

    let mut udp_hdr = vec![0u8; 12];
    udp_hdr[0..2].copy_from_slice(&5000u16.to_be_bytes());
    udp_hdr[2..4].copy_from_slice(&53u16.to_be_bytes());
    udp_hdr[4..6].copy_from_slice(&12u16.to_be_bytes());
    udp_hdr[8..12].copy_from_slice(b"ping");

    let mut v4_udp = build_ipv4_frame(IPPROTO_UDP, &udp_hdr);
    complete_l3_l4_checksums(&mut v4_udp);
    assert_eq!(internet_checksum(&v4_udp[ETH_HLEN..ETH_HLEN + 20]), 0);
    let udp_csum = u16::from_be_bytes([v4_udp[ETH_HLEN + 26], v4_udp[ETH_HLEN + 27]]);
    assert_ne!(udp_csum, 0);
    let mut verify = 0u32;
    verify = checksum_add(verify, &src4.octets());
    verify = checksum_add(verify, &dst4.octets());
    verify = verify.wrapping_add(u32::from(IPPROTO_UDP));
    verify = verify.wrapping_add(udp_hdr.len() as u32);
    verify = checksum_add(verify, &v4_udp[ETH_HLEN + 20..]);
    assert_eq!(checksum_finish(verify), 0);

    let mut v6_tcp = build_ipv6_frame(IPPROTO_TCP, &tcp_hdr);
    complete_l3_l4_checksums(&mut v6_tcp);
    assert_eq!(
        ipv6_pseudo_checksum(Ipv6Addr::LOCALHOST, Ipv6Addr::LOCALHOST, IPPROTO_TCP, &v6_tcp[ETH_HLEN + 40..]),
        0
    );

    let mut v6_udp = build_ipv6_frame(IPPROTO_UDP, &udp_hdr);
    complete_l3_l4_checksums(&mut v6_udp);
    assert_eq!(
        ipv6_pseudo_checksum(Ipv6Addr::LOCALHOST, Ipv6Addr::LOCALHOST, IPPROTO_UDP, &v6_udp[ETH_HLEN + 40..]),
        0xffff
    );
}

fn insert_vlan_tags(frame: &[u8], tags: &[(u16, u16)]) -> Vec<u8> {
    let mut out = Vec::with_capacity(frame.len() + tags.len() * 4);
    out.extend_from_slice(&frame[..12]);
    for &(tpid, tci) in tags {
        out.extend_from_slice(&tpid.to_be_bytes());
        out.extend_from_slice(&tci.to_be_bytes());
    }
    out.extend_from_slice(&frame[12..]);
    out
}

#[test]
fn checksum_completion_handles_vlan_qinq_and_ipv6_extension_headers_and_icmpv6() {
    let mut tcp_hdr = vec![0u8; 24];
    tcp_hdr[0..2].copy_from_slice(&12345u16.to_be_bytes());
    tcp_hdr[2..4].copy_from_slice(&443u16.to_be_bytes());
    tcp_hdr[12] = 0x50;
    tcp_hdr[20..24].copy_from_slice(b"vlan");

    // 1. Single 802.1Q VLAN tag over IPv4 TCP.
    let mut v4_vlan = insert_vlan_tags(&build_ipv4_frame(IPPROTO_TCP, &tcp_hdr), &[(ETH_P_8021Q, 100)]);
    complete_l3_l4_checksums(&mut v4_vlan);
    let ip4_off = ETH_HLEN + 4;
    assert_eq!(internet_checksum(&v4_vlan[ip4_off..ip4_off + 20]), 0);
    let src4 = Ipv4Addr::new(192, 168, 1, 10);
    let dst4 = Ipv4Addr::new(192, 168, 1, 1);
    assert_eq!(tcp_v4_checksum(src4, dst4, &v4_vlan[ip4_off + 20..]), 0);

    // 2. Double QinQ (802.1ad + 802.1Q) over IPv6 with Hop-by-Hop -> Routing -> atomic Fragment
    //    -> Destination Options -> TCP.
    let mut v6_chain = Vec::new();
    // Hop-by-Hop (8 B, next=Routing)
    v6_chain.extend_from_slice(&[IPV6_NEXT_ROUTING, 0, 0, 0, 0, 0, 0, 0]);
    // Routing (16 B, hdr_ext_len=1, next=Fragment)
    let mut routing = [0u8; 16];
    routing[0] = IPV6_NEXT_FRAGMENT;
    routing[1] = 1;
    v6_chain.extend_from_slice(&routing);
    // Atomic Fragment (8 B, offset=0, M=0, next=DestOpts)
    v6_chain.extend_from_slice(&[IPV6_NEXT_DEST_OPTS, 0, 0, 0, 0, 0, 0, 1]);
    // Destination Options (8 B, next=TCP)
    v6_chain.extend_from_slice(&[IPPROTO_TCP, 0, 0, 0, 0, 0, 0, 0]);
    let ext_bytes = v6_chain.len();
    v6_chain.extend_from_slice(&tcp_hdr);

    let mut v6_qinq = insert_vlan_tags(
        &build_ipv6_frame(IPV6_NEXT_HOP_BY_HOP, &v6_chain),
        &[(ETH_P_8021AD, 200), (ETH_P_8021Q, 300)],
    );
    complete_l3_l4_checksums(&mut v6_qinq);
    let l4_off = ETH_HLEN + 8 + 40 + ext_bytes;
    assert_eq!(
        ipv6_pseudo_checksum(Ipv6Addr::LOCALHOST, Ipv6Addr::LOCALHOST, IPPROTO_TCP, &v6_qinq[l4_off..]),
        0
    );

    // 3. ICMPv6 echo request after 802.1Q VLAN + Destination Options extension header.
    let mut icmp6_chain = vec![IPPROTO_ICMPV6, 0, 0, 0, 0, 0, 0, 0];
    icmp6_chain.extend_from_slice(&[128, 0, 0xde, 0xad, 0x00, 0x01, 0x00, 0x02, b'o', b'k']);
    let mut v6_icmp =
        insert_vlan_tags(&build_ipv6_frame(IPV6_NEXT_DEST_OPTS, &icmp6_chain), &[(ETH_P_8021Q, 42)]);
    complete_l3_l4_checksums(&mut v6_icmp);
    let icmp_off = ETH_HLEN + 4 + 40 + 8;
    assert_eq!(
        ipv6_pseudo_checksum(Ipv6Addr::LOCALHOST, Ipv6Addr::LOCALHOST, IPPROTO_ICMPV6, &v6_icmp[icmp_off..]),
        0
    );

    // 4. Non-atomic IPv6 fragment (M=1) must not overwrite the transport checksum slot.
    let mut frag_payload = vec![IPPROTO_TCP, 0, 0x00, 0x01, 0, 0, 0, 7];
    let mut seeded_tcp = tcp_hdr.clone();
    seeded_tcp[16..18].copy_from_slice(&[0xbe, 0xef]);
    frag_payload.extend_from_slice(&seeded_tcp);
    let mut v6_frag = build_ipv6_frame(IPV6_NEXT_FRAGMENT, &frag_payload);
    complete_l3_l4_checksums(&mut v6_frag);
    assert_eq!(&v6_frag[ETH_HLEN + 40 + 8 + 16..ETH_HLEN + 40 + 8 + 18], &[0xbe, 0xef]);

    // 5. Truncated VLAN and extension headers return safely without panicking.
    let mut short_vlan = vec![0u8; ETH_HLEN + 2];
    short_vlan[12..14].copy_from_slice(&ETH_P_8021Q.to_be_bytes());
    complete_l3_l4_checksums(&mut short_vlan);
    let mut short_ext = build_ipv6_frame(IPV6_NEXT_HOP_BY_HOP, &[IPPROTO_TCP, 4, 0, 0, 0, 0, 0, 0]);
    complete_l3_l4_checksums(&mut short_ext);

    // 6. `complete_tcp_checksum` updates IPv4/IPv6 TCP checksums (including VLAN/ext headers)
    //    without disturbing UDP or IPv4 header checksums.
    let mut tcp4 = build_ipv4_frame(IPPROTO_TCP, &tcp_hdr);
    complete_tcp_checksum(&mut tcp4);
    assert_eq!(tcp_v4_checksum(src4, dst4, &tcp4[ETH_HLEN + 20..]), 0);
    assert_eq!(&tcp4[ETH_HLEN + 10..ETH_HLEN + 12], &[0, 0]);

    let mut tcp6 = insert_vlan_tags(&build_ipv6_frame(IPV6_NEXT_HOP_BY_HOP, &v6_chain), &[(ETH_P_8021Q, 77)]);
    complete_tcp_checksum(&mut tcp6);
    assert_eq!(
        ipv6_pseudo_checksum(
            Ipv6Addr::LOCALHOST,
            Ipv6Addr::LOCALHOST,
            IPPROTO_TCP,
            &tcp6[ETH_HLEN + 4 + 40 + ext_bytes..]
        ),
        0
    );

    let mut udp_untouched = build_ipv4_frame(IPPROTO_UDP, &[0, 53, 0, 53, 0, 8, 0xaa, 0xbb]);
    complete_tcp_checksum(&mut udp_untouched);
    assert_eq!(&udp_untouched[ETH_HLEN + 26..ETH_HLEN + 28], &[0xaa, 0xbb]);
}

#[test]
fn bridged_helper_relays_tx_rx_and_reset_end_to_end() {
    let dir = TempDir::new("bridged_e2e");
    let sock_path = dir.path().join("net-sup.sock");
    let (shared, backend) = MockBridgedBackend::new_pair();

    let bound = BoundNetHelper::bind_with_bridged(
        NetHelperConfig {
            socket_path: sock_path.clone(),
            net: NetConfig { num_queues: 1, ..NetConfig::default() },
            bridge_interface: Some("mock0".to_owned()),
        },
        backend,
    )
    .expect("bind bridged helper");
    assert!(bound.is_bridged());
    let stop = bound.stop_handle();
    let worker = thread::spawn(move || bound.run());

    let rx_wakes = Arc::new(AtomicBool::new(false));
    let rx_wakes_cb = Arc::clone(&rx_wakes);
    let bridge = NetHelperFrameBridge::connect(
        dir.path(),
        &sock_path,
        [0x52, 0x54, 0x00, 0xaa, 0xbb, 0xcc],
        1500,
        false,
        Arc::new(move || rx_wakes_cb.store(true, Ordering::Release)),
    )
    .expect("connect frame bridge to bridged helper");

    // TX guest -> LAN
    let tx_frame = vec![0xaa; 64];
    assert!(bridge.send_frame(&tx_frame));
    wait_until("tx frame reaches mock backend", Duration::from_secs(2), || {
        shared.tx_to_lan.lock().unwrap().front().is_some()
    });
    assert_eq!(shared.tx_to_lan.lock().unwrap().pop_front().unwrap(), tx_frame);

    // RX LAN -> guest
    let rx_frame = vec![0xbb; 64];
    shared.rx_from_lan.lock().unwrap().push_back(rx_frame.clone());
    shared.wake_wr.kick();
    wait_until("rx frame reaches guest bridge", Duration::from_secs(2), || bridge.has_rx_frames());
    let mut got = Vec::new();
    assert!(bridge.recv_frame(&mut got));
    assert_eq!(got, rx_frame);

    // Reset bumps epochs cleanly and helper stays operational.
    bridge.reset();
    let tx_after = vec![0xcc; 64];
    assert!(bridge.send_frame(&tx_after));
    wait_until("post-reset tx frame reaches mock backend", Duration::from_secs(2), || {
        shared.tx_to_lan.lock().unwrap().front().is_some()
    });
    assert_eq!(shared.tx_to_lan.lock().unwrap().pop_front().unwrap(), tx_after);

    drop(bridge);
    stop.stop();
    assert!(worker.join().expect("join helper").is_ok());
}

struct FloodBridgedBackend {
    wake: PipePair,
    rx_count: Arc<std::sync::atomic::AtomicUsize>,
}

impl BridgedBackend for FloodBridgedBackend {
    fn wake_fd(&self) -> RawFd {
        self.wake.read_fd()
    }

    fn drain_wake(&self) {
        self.wake.drain();
    }

    fn read_packet(&mut self, buf: &mut [u8]) -> io::Result<Option<usize>> {
        let n = 64.min(buf.len());
        buf[..n].fill(0x42);
        self.rx_count.fetch_add(1, Ordering::Release);
        Ok(Some(n))
    }

    fn write_packet(&mut self, _frame: &[u8]) -> io::Result<()> {
        Ok(())
    }

    fn max_packet_size(&self) -> usize {
        1514
    }

    fn mtu(&self) -> u32 {
        1500
    }
}

#[test]
fn bridged_engine_stops_promptly_under_continuous_rx_flood() {
    use std::sync::atomic::AtomicUsize;
    use std::time::Instant;

    let dir = TempDir::new("bridged_rx_flood_stop");
    let sock_path = dir.path().join("net-sup.sock");
    let rx_count = Arc::new(AtomicUsize::new(0));
    let wake = PipePair::new().expect("flood wake pipe");
    wake.kick();
    let backend = Box::new(FloodBridgedBackend { wake, rx_count: Arc::clone(&rx_count) });

    let bound = BoundNetHelper::bind_with_bridged(
        NetHelperConfig {
            socket_path: sock_path.clone(),
            net: NetConfig { num_queues: 1, ..NetConfig::default() },
            bridge_interface: Some("mock0".to_owned()),
        },
        backend,
    )
    .expect("bind bridged helper");
    let stop = bound.stop_handle();
    let worker = thread::spawn(move || bound.run());

    let bridge = NetHelperFrameBridge::connect(
        dir.path(),
        &sock_path,
        [0x52, 0x54, 0x00, 0x11, 0x22, 0x33],
        1500,
        false,
        Arc::new(|| {}),
    )
    .expect("connect frame bridge");

    wait_until("continuous RX flood active", Duration::from_secs(2), || {
        rx_count.load(Ordering::Acquire) >= RX_BATCH_LIMIT * 4
    });

    let start = Instant::now();
    stop.stop();
    assert!(worker.join().expect("join helper").is_ok());
    assert!(
        start.elapsed() < Duration::from_millis(100),
        "bridged helper took {:?} to stop under RX flood",
        start.elapsed()
    );
    drop(bridge);
}

#[test]
fn bridged_reset_restores_corrupted_net_header() {
    use guesthouse_bus_proto::{
        GH_NET_F_HOST_LOOPBACK_OFF, GH_NET_MAGIC, net_arena_size_for_queues, net_rx_ring_offset,
        net_tx_ring_offset,
    };

    let dir = TempDir::new("bridged_reset_hdr");
    let sock_path = dir.path().join("net-sup.sock");
    let (shared, backend) = MockBridgedBackend::new_pair();
    let guest_mac = [0x52, 0x54, 0x00, 0xaa, 0xbb, 0xcc];

    let bound = BoundNetHelper::bind_with_bridged(
        NetHelperConfig {
            socket_path: sock_path.clone(),
            net: NetConfig { num_queues: 1, ..NetConfig::default() },
            bridge_interface: Some("mock0".to_owned()),
        },
        backend,
    )
    .expect("bind bridged helper");
    let stop = bound.stop_handle();
    let worker = thread::spawn(move || bound.run());

    let bridge =
        NetHelperFrameBridge::connect(dir.path(), &sock_path, guest_mac, 1500, false, Arc::new(|| {}))
            .expect("connect frame bridge to bridged helper");

    let hdr = bridge.net_header();
    hdr.magic.store(0xdead_beef, Ordering::Release);
    hdr.mtu.store(0, Ordering::Release);
    hdr.num_queues.store(99, Ordering::Release);
    hdr.features.store(0, Ordering::Release);
    hdr.set_mac([0; 6]);
    hdr.tx_ring_off[0].store(0, Ordering::Release);
    hdr.rx_ring_off[0].store(0, Ordering::Release);
    hdr.tx_arena_size.store(0, Ordering::Release);

    bridge.reset();

    assert_eq!(hdr.magic.load(Ordering::Acquire), GH_NET_MAGIC);
    assert_eq!(hdr.mtu.load(Ordering::Acquire), 1500);
    assert_eq!(hdr.num_queues.load(Ordering::Acquire), 1);
    assert_eq!(hdr.mac_bytes(), guest_mac);
    assert_ne!(hdr.features.load(Ordering::Acquire) & GH_NET_F_HOST_LOOPBACK_OFF, 0);
    assert_eq!(hdr.tx_ring_off[0].load(Ordering::Acquire), net_tx_ring_offset(0).unwrap());
    assert_eq!(hdr.rx_ring_off[0].load(Ordering::Acquire), net_rx_ring_offset(0).unwrap());
    assert_eq!(hdr.tx_arena_size.load(Ordering::Acquire), net_arena_size_for_queues(1).unwrap());

    let tx_after = vec![0xdd; 64];
    assert!(bridge.send_frame(&tx_after));
    wait_until("post-reset tx frame reaches bridged backend", Duration::from_secs(2), || {
        shared.tx_to_lan.lock().unwrap().front().is_some()
    });
    assert_eq!(shared.tx_to_lan.lock().unwrap().pop_front().unwrap(), tx_after);

    drop(bridge);
    stop.stop();
    assert!(worker.join().expect("join helper").is_ok());
}

struct BatchMockState {
    rx_queue: VecDeque<Vec<u8>>,
    tx_frames: Vec<Vec<u8>>,
    tx_batch_sizes: Vec<usize>,
    rx_batch_calls: usize,
}

struct BatchMockBackend {
    wake: PipePair,
    state: Arc<Mutex<BatchMockState>>,
    max_pkt: usize,
    mtu: u32,
}

impl BridgedBackend for BatchMockBackend {
    fn wake_fd(&self) -> RawFd {
        self.wake.read_fd()
    }

    fn drain_wake(&self) {
        self.wake.drain();
    }

    fn read_packet(&mut self, _buf: &mut [u8]) -> io::Result<Option<usize>> {
        panic!("engine must use read_packets_batch");
    }

    fn write_packet(&mut self, _frame: &[u8]) -> io::Result<()> {
        panic!("engine must use write_packets_batch");
    }

    fn read_packets_batch(
        &mut self,
        buf: &mut [u8],
        slot_len: usize,
        lengths: &mut [usize],
    ) -> io::Result<usize> {
        let mut st = self.state.lock().unwrap();
        st.rx_batch_calls += 1;
        let mut n = 0usize;
        for len_out in lengths.iter_mut() {
            let Some(pkt) = st.rx_queue.pop_front() else {
                break;
            };
            let copy_len = pkt.len().min(slot_len);
            let start = n * slot_len;
            buf[start..start + copy_len].copy_from_slice(&pkt[..copy_len]);
            *len_out = pkt.len();
            n += 1;
        }
        Ok(n)
    }

    fn write_packets_batch(&mut self, frames: &[&[u8]]) -> io::Result<usize> {
        let mut st = self.state.lock().unwrap();
        st.tx_batch_sizes.push(frames.len());
        for frame in frames {
            st.tx_frames.push(frame.to_vec());
        }
        Ok(frames.len())
    }

    fn max_packet_size(&self) -> usize {
        self.max_pkt
    }

    fn mtu(&self) -> u32 {
        self.mtu
    }
}

#[test]
fn bridged_engine_batches_rx_tx_completes_gso_and_csum_in_place_and_filters_lengths() {
    use crate::HostCallbacks;
    use crate::net::ring::{align_arena_len, init_net_ring};
    use crate::shm::{ShmRegion, shm_read_bytes, shm_write_bytes};
    use guesthouse_bus_proto::{
        GH_BUS_BAR4_NET_SIZE, GH_BUS_MSIX_NET_RX_BASE, GH_BUS_MSIX_NET_TX_BASE, GH_BUS_PAGE_SIZE,
        GH_NET_ARENAS_BASE_OFF, GH_NET_RING_DESC_OFF, GH_NET_RING_REGION_SIZE, GhNetDesc,
        net_arena_size_for_queues, net_rx_queue, net_rx_ring_offset, net_tx_queue, net_tx_ring_offset,
    };
    use std::mem::size_of;

    let dir = TempDir::new("bridged_batch_gso");
    let shm = Arc::new(
        ShmRegion::create_anonymous_unlinked(dir.path(), "bridged-batch", GH_BUS_BAR4_NET_SIZE as usize)
            .unwrap(),
    );
    shm.zero_range(0, (GH_BUS_PAGE_SIZE + GH_NET_MAX_DOORBELL_QUEUES * GH_NET_RING_REGION_SIZE) as usize);
    let arena_size = net_arena_size_for_queues(1).unwrap();
    let tx_ring_off = net_tx_ring_offset(0).unwrap();
    let rx_ring_off = net_rx_ring_offset(0).unwrap();
    init_net_ring(&shm, tx_ring_off, net_tx_queue(0).unwrap(), GH_BUS_MSIX_NET_TX_BASE, true);
    init_net_ring(&shm, rx_ring_off, net_rx_queue(0).unwrap(), GH_BUS_MSIX_NET_RX_BASE, false);

    let rings = NetRingSet::new(Arc::clone(&shm), Arc::new(HostCallbacks::default()), 1, arena_size);
    let state = Arc::new(Mutex::new(BatchMockState {
        rx_queue: VecDeque::new(),
        tx_frames: Vec::new(),
        tx_batch_sizes: Vec::new(),
        rx_batch_calls: 0,
    }));
    let backend = Box::new(BatchMockBackend {
        wake: PipePair::new().unwrap(),
        state: Arc::clone(&state),
        max_pkt: 1514,
        mtu: 1500,
    });
    let doorbells = Arc::new(std::array::from_fn(|_| None));
    let mut engine = BridgedNetEngine::new(
        rings,
        doorbells,
        Arc::new(PipePair::new().unwrap()),
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicBool::new(false)),
        Arc::new(NetStats::default()),
        backend,
        (1500, NetConfig::default().mac, false),
    )
    .unwrap_or_else(|(_, e)| panic!("create BridgedNetEngine: {e}"));

    let tx_hdr = shm.ring_hdr_at(tx_ring_off as usize);
    let rx_hdr = shm.ring_hdr_at(rx_ring_off as usize);
    let tx_desc_base = (tx_ring_off + GH_NET_RING_DESC_OFF) as usize;
    let rx_desc_base = (rx_ring_off + GH_NET_RING_DESC_OFF) as usize;
    let tx_arena_off = GH_NET_ARENAS_BASE_OFF as usize;
    let rx_arena_off = (GH_NET_ARENAS_BASE_OFF + arena_size) as usize;

    let mut arena_cursor = 0u32;
    let mut tx_slot = 0usize;
    let mut push_tx = |frame: &[u8], flags: u16, gso_size: u16| {
        let aligned = align_arena_len(frame.len()).unwrap();
        let off = arena_cursor;
        arena_cursor += aligned;
        let arena_ptr = shm.ptr_at(tx_arena_off + off as usize, frame.len()).unwrap();
        let desc_ptr = shm.ptr_at(tx_desc_base + tx_slot * size_of::<GhNetDesc>(), 32).unwrap();
        let desc = GhNetDesc {
            data_off: off,
            data_len: frame.len() as u32,
            arena_next: arena_cursor,
            flags,
            gso_size,
            ..Default::default()
        };
        // SAFETY: offsets are verified inside mapped SHM.
        unsafe {
            shm_write_bytes(arena_ptr, frame);
            std::ptr::write(desc_ptr.cast::<GhNetDesc>(), desc);
        }
        tx_slot += 1;
    };

    // 0: plain non-csum frame
    let plain = vec![0x55u8; 64];
    push_tx(&plain, 0, 0);

    // 1: IPv4 TCP with NEEDS_CSUM (zero checksums completed in place)
    let mut tcp4 = vec![0u8; 24];
    tcp4[0..2].copy_from_slice(&4444u16.to_be_bytes());
    tcp4[2..4].copy_from_slice(&443u16.to_be_bytes());
    tcp4[12] = 0x50;
    tcp4[20..24].copy_from_slice(b"csum");
    let v4_csum_frame = build_ipv4_frame(IPPROTO_TCP, &tcp4);
    push_tx(&v4_csum_frame, GH_NET_DESC_F_NEEDS_CSUM, 0);

    // 2: IPv4 TCP GSO super-frame (1200 B payload @ MSS 536 -> 3 segments: 536 + 536 + 128)
    let mut gso_tcp = vec![0u8; 20 + 1200];
    gso_tcp[0..2].copy_from_slice(&5555u16.to_be_bytes());
    gso_tcp[2..4].copy_from_slice(&80u16.to_be_bytes());
    gso_tcp[4..8].copy_from_slice(&1000u32.to_be_bytes());
    gso_tcp[12] = 0x50;
    gso_tcp[13] = 0x19; // ACK | PSH | FIN
    for (i, b) in gso_tcp[20..].iter_mut().enumerate() {
        *b = (i & 0xff) as u8;
    }
    let gso_frame = build_ipv4_frame(IPPROTO_TCP, &gso_tcp);
    push_tx(&gso_frame, GH_NET_DESC_F_GSO_TCPV4 | GH_NET_DESC_F_NEEDS_CSUM, 536);

    // 3: IPv6 UDP with NEEDS_CSUM
    let mut udp6 = vec![0u8; 12];
    udp6[0..2].copy_from_slice(&6000u16.to_be_bytes());
    udp6[2..4].copy_from_slice(&53u16.to_be_bytes());
    udp6[4..6].copy_from_slice(&12u16.to_be_bytes());
    udp6[8..12].copy_from_slice(b"ipv6");
    let v6_csum_frame = build_ipv6_frame(IPPROTO_UDP, &udp6);
    push_tx(&v6_csum_frame, GH_NET_DESC_F_NEEDS_CSUM, 0);

    tx_hdr.head.store(tx_slot as u64, Ordering::Release);
    let (drained, hit_stop) = engine.drain_guest_tx_batch();
    assert_eq!((drained, hit_stop), (4, false));

    {
        let st = state.lock().unwrap();
        assert_eq!(st.tx_batch_sizes, vec![6], "all 6 TX frames must flush in a single batch call");
        assert_eq!(st.tx_frames.len(), 6);
        assert_eq!(st.tx_frames[0], plain);

        // Verify in-place IPv4 TCP checksum completion.
        let src4 = Ipv4Addr::new(192, 168, 1, 10);
        let dst4 = Ipv4Addr::new(192, 168, 1, 1);
        assert_eq!(internet_checksum(&st.tx_frames[1][ETH_HLEN..ETH_HLEN + 20]), 0);
        assert_eq!(tcp_v4_checksum(src4, dst4, &st.tx_frames[1][ETH_HLEN + 20..]), 0);

        // Verify 3 GSO segments and their checksums / lengths / FIN+PSH flags.
        let expected_lens = [ETH_HLEN + 40 + 536, ETH_HLEN + 40 + 536, ETH_HLEN + 40 + 128];
        for (idx, &exp_len) in expected_lens.iter().enumerate() {
            let seg = &st.tx_frames[2 + idx];
            assert_eq!(seg.len(), exp_len);
            assert_eq!(internet_checksum(&seg[ETH_HLEN..ETH_HLEN + 20]), 0);
            assert_eq!(tcp_v4_checksum(src4, dst4, &seg[ETH_HLEN + 20..]), 0);
            let tcp_flags = seg[ETH_HLEN + 20 + 13];
            if idx < 2 {
                assert_eq!(tcp_flags & 0x09, 0, "intermediate GSO segments must clear FIN|PSH");
            } else {
                assert_eq!(tcp_flags & 0x09, 0x09, "last GSO segment must retain FIN|PSH");
            }
        }

        // Verify IPv6 UDP checksum completion.
        assert_eq!(
            ipv6_pseudo_checksum(
                Ipv6Addr::LOCALHOST,
                Ipv6Addr::LOCALHOST,
                IPPROTO_UDP,
                &st.tx_frames[5][ETH_HLEN + 40..]
            ),
            0xffff
        );
    }

    // Batched RX with undersize (<14 B) and oversize (>max_frame_len = 1514 B, hitting guard byte) filtering.
    {
        let mut st = state.lock().unwrap();
        st.rx_queue.push_back(vec![0x11; (GH_NET_MIN_FRAME_LEN as usize) - 1]); // drop: undersize
        st.rx_queue.push_back(vec![0x22; 64]); // keep
        st.rx_queue.push_back(vec![0x33; 1514]); // keep: exact max_frame_len
        st.rx_queue.push_back(vec![0x44; 1515]); // drop: oversize guard byte
        st.rx_queue.push_back(vec![0x55; 100]); // keep
    }
    assert!(!engine.drain_host_rx_batch());
    assert_eq!(state.lock().unwrap().rx_batch_calls, 1, "all RX frames must be read in one batch call");
    assert_eq!(rx_hdr.head.load(Ordering::Acquire), 3);

    for (slot, (exp_byte, exp_len)) in [(0x22u8, 64usize), (0x33, 1514), (0x55, 100)].into_iter().enumerate()
    {
        let desc_ptr = shm.ptr_at(rx_desc_base + slot * size_of::<GhNetDesc>(), 32).unwrap();
        // SAFETY: verified within mapped SHM.
        let desc = unsafe { std::ptr::read(desc_ptr.cast::<GhNetDesc>()) };
        assert_eq!(desc.data_len as usize, exp_len);
        let mut got = vec![0u8; exp_len];
        let data_ptr = shm.ptr_at(rx_arena_off + desc.data_off as usize, exp_len).unwrap();
        // SAFETY: verified within mapped SHM.
        unsafe { shm_read_bytes(data_ptr, &mut got) };
        assert!(got.iter().all(|&b| b == exp_byte));
    }
}

#[test]
fn tx_batch_flush_handles_partial_writes_failing_frame_and_wouldblock() {
    struct PartialBackend {
        wake: PipePair,
        written: Vec<Vec<u8>>,
        max_per_call: usize,
        would_block_after: Option<usize>,
    }

    impl BridgedBackend for PartialBackend {
        fn wake_fd(&self) -> RawFd {
            self.wake.read_fd()
        }
        #[cfg(target_os = "linux")]
        fn write_wake_fd(&self) -> Option<RawFd> {
            Some(self.wake.read_fd())
        }
        fn drain_wake(&self) {}
        fn read_packet(&mut self, _buf: &mut [u8]) -> io::Result<Option<usize>> {
            Ok(None)
        }
        fn write_packet(&mut self, frame: &[u8]) -> io::Result<()> {
            if let Some(limit) = self.would_block_after
                && self.written.len() >= limit
            {
                return Err(io::Error::from(io::ErrorKind::WouldBlock));
            }
            if frame.first() == Some(&0xff) || frame.len() > self.max_packet_size() {
                return Err(io::Error::new(io::ErrorKind::InvalidInput, "oversize frame"));
            }
            self.written.push(frame.to_vec());
            Ok(())
        }
        fn write_packets_batch(&mut self, frames: &[&[u8]]) -> io::Result<usize> {
            if let Some(limit) = self.would_block_after
                && self.written.len() >= limit
            {
                return Err(io::Error::from(io::ErrorKind::WouldBlock));
            }
            // Match Apple `vmnet_write` all-or-nothing validation: validate every packet
            // in the chunk first and fail with 0 sent if ANY packet is invalid/oversized.
            let chunk = &frames[..frames.len().min(self.max_per_call)];
            if chunk.iter().any(|f| f.first() == Some(&0xff) || f.len() > self.max_packet_size()) {
                return Err(io::Error::new(io::ErrorKind::InvalidInput, "oversize frame in batch"));
            }
            for frame in chunk {
                self.written.push(frame.to_vec());
            }
            Ok(chunk.len())
        }
        fn max_packet_size(&self) -> usize {
            1514
        }
        fn mtu(&self) -> u32 {
            1500
        }
    }

    let mut batch = TxBatchBuf::with_capacity(64);
    batch.push_copy(&[1u8; 64]);
    batch.push_copy(&[2u8; 64]);
    batch.push_copy(&[0xffu8; 64]); // failing frame in the middle of an all-or-nothing batch
    batch.push_copy(&[3u8; 64]);
    batch.push_copy(&[4u8; 64]);

    let mut backend = PartialBackend {
        wake: PipePair::new().unwrap(),
        written: Vec::new(),
        max_per_call: 5,
        would_block_after: None,
    };
    batch.flush(&mut backend);
    assert!(batch.is_empty());
    assert_eq!(
        backend.written.iter().map(|f| f[0]).collect::<Vec<_>>(),
        vec![1, 2, 3, 4],
        "all-or-nothing batch failure must isolate the bad frame and deliver frames before AND after it"
    );

    // Also test partial multi-chunk success + oversized frame at index 1 of chunk 1.
    backend.written.clear();
    backend.max_per_call = 2;
    batch.push_copy(&[20u8; 64]);
    batch.push_copy(&[21u8; 2000]); // oversized
    batch.push_copy(&[22u8; 64]);
    batch.flush(&mut backend);
    assert_eq!(backend.written.iter().map(|f| f[0]).collect::<Vec<_>>(), vec![20, 22]);

    // On Linux (where `write_wake_fd` is pollable), WouldBlock preserves the unsent suffix in order.
    #[cfg(target_os = "linux")]
    {
        for b in 10u8..16 {
            batch.push_copy(&[b; 64]);
        }
        backend.written.clear();
        backend.would_block_after = Some(2);
        assert!(batch.flush(&mut backend));
        assert_eq!(batch.len(), 4);
        assert_eq!(backend.written.iter().map(|f| f[0]).collect::<Vec<_>>(), vec![10, 11]);

        // Unblocking delivers the preserved 4-frame tail in exact order.
        backend.would_block_after = None;
        assert!(!batch.flush(&mut backend));
        assert!(batch.is_empty());
        assert_eq!(backend.written.iter().map(|f| f[0]).collect::<Vec<_>>(), vec![10, 11, 12, 13, 14, 15]);

        // Also test WouldBlock during per-frame fallback after an all-or-nothing batch failure.
        backend.written.clear();
        backend.max_per_call = 5;
        backend.would_block_after = Some(2);
        batch.push_copy(&[30u8; 64]);
        batch.push_copy(&[0xffu8; 64]); // bad frame isolated and skipped
        batch.push_copy(&[31u8; 64]);
        batch.push_copy(&[32u8; 64]); // hits WouldBlock here
        batch.push_copy(&[33u8; 64]);
        assert!(batch.flush(&mut backend));
        assert_eq!(batch.len(), 2);
        assert_eq!(backend.written.iter().map(|f| f[0]).collect::<Vec<_>>(), vec![30, 31]);
        backend.would_block_after = None;
        assert!(!batch.flush(&mut backend));
        assert!(batch.is_empty());
        assert_eq!(backend.written.iter().map(|f| f[0]).collect::<Vec<_>>(), vec![30, 31, 32, 33]);
    }
}

#[cfg(target_os = "linux")]
#[test]
fn bridged_engine_preserves_batch_tail_on_wouldblock_and_resumes_on_write_readiness() {
    use std::io::{Read, Write};
    use std::os::fd::AsRawFd;
    use std::os::unix::net::UnixStream;
    use std::sync::atomic::AtomicUsize;

    struct BackpressureBackend {
        wake: PipePair,
        /// Non-blocking stream socket filled up to simulate TAP TX backpressure; draining its peer
        /// makes `write_wake_fd()` writable (`EPOLLOUT`/`EVFILT_WRITE`) immediately.
        tx_sock: UnixStream,
        blocked: Arc<AtomicBool>,
        blocked_once: AtomicBool,
        delivered: Arc<Mutex<Vec<u8>>>,
        write_attempts: Arc<AtomicUsize>,
    }

    impl BridgedBackend for BackpressureBackend {
        fn wake_fd(&self) -> RawFd {
            self.wake.read_fd()
        }
        fn write_wake_fd(&self) -> Option<RawFd> {
            Some(self.tx_sock.as_raw_fd())
        }
        fn drain_wake(&self) {
            self.wake.drain();
        }
        fn read_packet(&mut self, _buf: &mut [u8]) -> io::Result<Option<usize>> {
            Ok(None)
        }
        fn write_packet(&mut self, frame: &[u8]) -> io::Result<()> {
            self.write_attempts.fetch_add(1, Ordering::Relaxed);
            if self.blocked.load(Ordering::Acquire) {
                return Err(io::Error::from(io::ErrorKind::WouldBlock));
            }
            self.delivered.lock().unwrap().push(frame[0]);
            Ok(())
        }
        fn write_packets_batch(&mut self, frames: &[&[u8]]) -> io::Result<usize> {
            self.write_attempts.fetch_add(1, Ordering::Relaxed);
            if self.blocked.load(Ordering::Acquire) {
                return Err(io::Error::from(io::ErrorKind::WouldBlock));
            }
            let mut out = self.delivered.lock().unwrap();
            let mut n = 0;
            for frame in frames {
                // Accept 5 frames first, then trigger backpressure mid-batch once.
                if out.len() == 5 && !self.blocked_once.swap(true, Ordering::AcqRel) {
                    self.blocked.store(true, Ordering::Release);
                    return if n > 0 { Ok(n) } else { Err(io::Error::from(io::ErrorKind::WouldBlock)) };
                }
                out.push(frame[0]);
                n += 1;
            }
            Ok(n)
        }
        fn max_packet_size(&self) -> usize {
            1514
        }
        fn mtu(&self) -> u32 {
            1500
        }
    }

    let (mut tx_sock, mut peer_sock) = UnixStream::pair().unwrap();
    tx_sock.set_nonblocking(true).unwrap();
    peer_sock.set_nonblocking(true).unwrap();
    // Fill `tx_sock`'s kernel send buffer so `EPOLLOUT` is NOT asserted until `peer_sock` drains.
    let filler = [0x55u8; 4096];
    let mut filled = 0usize;
    while let Ok(n) = tx_sock.write(&filler) {
        filled += n;
        if n == 0 {
            break;
        }
    }
    assert!(filled > 0, "expected to fill UnixStream send buffer");

    let blocked = Arc::new(AtomicBool::new(false));
    let delivered = Arc::new(Mutex::new(Vec::new()));
    let write_attempts = Arc::new(AtomicUsize::new(0));
    let backend = Box::new(BackpressureBackend {
        wake: PipePair::new().unwrap(),
        tx_sock,
        blocked: Arc::clone(&blocked),
        blocked_once: AtomicBool::new(false),
        delivered: Arc::clone(&delivered),
        write_attempts: Arc::clone(&write_attempts),
    });

    let dir = TempDir::new("bridged_wouldblock");
    let sock_path = dir.path().join("net-sup.sock");
    let bound = BoundNetHelper::bind_with_bridged(
        NetHelperConfig {
            socket_path: sock_path.clone(),
            net: NetConfig { num_queues: 1, ..NetConfig::default() },
            bridge_interface: Some("mock0".to_owned()),
        },
        backend,
    )
    .expect("bind bridged helper");
    let stop = bound.stop_handle();
    let worker = thread::spawn(move || bound.run());

    let bridge = NetHelperFrameBridge::connect(
        dir.path(),
        &sock_path,
        [0x52, 0x54, 0x00, 0xaa, 0xbb, 0xcc],
        1500,
        false,
        Arc::new(|| {}),
    )
    .expect("connect frame bridge");

    // Push 80 frames (> TX_WRITE_BATCH_LIMIT = 64) in one burst so batching hits both
    // mid-batch WouldBlock AND the 64-frame cap with remaining frames still in SHM.
    {
        let mut batch = bridge.tx_batch();
        for i in 0u8..80 {
            assert_eq!(batch.push(&[i; 64]), crate::net::FramePush::Sent);
        }
    }

    wait_until("first 5 frames delivered before WouldBlock", Duration::from_secs(2), || {
        blocked.load(Ordering::Acquire) && delivered.lock().unwrap().len() == 5
    });

    // While backpressured and `tx_sock` is not writable, the engine must sleep instead of spinning.
    thread::sleep(Duration::from_millis(30));
    let attempts_before = write_attempts.load(Ordering::Relaxed);
    thread::sleep(Duration::from_millis(80));
    let attempts_after = write_attempts.load(Ordering::Relaxed);
    assert!(
        attempts_after.saturating_sub(attempts_before) <= 2,
        "engine busy-spun while blocked on TX: {attempts_before} -> {attempts_after}"
    );

    // Clear backpressure and drain `peer_sock` to assert `EPOLLOUT`/`EVFILT_WRITE`.
    blocked.store(false, Ordering::Release);
    let mut drain_buf = [0u8; 8192];
    while peer_sock.read(&mut drain_buf).is_ok_and(|n| n > 0) {}

    wait_until("all 80 frames delivered in order without drops", Duration::from_secs(2), || {
        delivered.lock().unwrap().len() == 80
    });
    let expected: Vec<u8> = (0u8..80).collect();
    assert_eq!(*delivered.lock().unwrap(), expected);

    drop(bridge);
    stop.stop();
    assert!(worker.join().expect("join helper").is_ok());
}
