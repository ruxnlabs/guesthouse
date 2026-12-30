// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
use super::*;

impl Nat {
    fn establish(&mut self, to: Ipv6Addr, port: u16, from_port: u16) -> (usize, Vec<u8>) {
        let id = self.engine.next_id;
        let syn = self.syn(to, port, from_port);
        (id, self.finish_handshake(id, syn))
    }

    fn finish_handshake(&mut self, id: usize, mut ack: Vec<u8>) -> Vec<u8> {
        self.engine.handle_tcp_host_event(id, true);
        let frames = self.answers();
        assert_eq!(tcp_flags(&frames), [SYN_ACK]);
        let seq = u32::from_be_bytes(frames[0][TRANSPORT + 4..TRANSPORT + 8].try_into().unwrap());
        ack[TRANSPORT + 4..TRANSPORT + 8].copy_from_slice(&1u32.to_be_bytes());
        ack[TRANSPORT + 8..TRANSPORT + 12].copy_from_slice(&seq.wrapping_add(1).to_be_bytes());
        ack[TCP_FLAGS] = 0x10;
        ack[TRANSPORT + 14..TRANSPORT + 16].copy_from_slice(&32768u16.to_be_bytes());
        self.engine.process_guest_frame(&ack);
        self.answers();
        self.engine.pump_ready_tcp_conns();
        let conn = &self.engine.tcp_conns[&id];
        let socket = self.engine.sockets.get::<smoltcp::socket::tcp::Socket>(conn.smol_handle);
        assert_eq!(socket.state(), smoltcp::socket::tcp::State::Established);
        ack
    }

    fn advance(&mut self, time: Duration) {
        self.engine.start_time -= time;
        for conn in self.engine.tcp_conns.values_mut() {
            conn.last_activity -= time;
        }
        self.engine.seed_ipv6_neighbor(GUEST_V6);
    }
}

#[test]
fn a_thousand_guest_connections_leave_room_for_the_hosts_forwards() {
    let listener = TcpListener::bind((Ipv6Addr::LOCALHOST, 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let mut nat = Nat::new(true);
    nat.engine.budget = NatBudget::for_rlimit(4096);
    let (fd, host_port) = open_tcp_listener(0).unwrap();
    nat.engine.hostfwd_tcp.push(HostFwdTcpListener { id: 0, fd, host_port: 0, guest_port: 22 });

    for n in 0..=nat.engine.budget.max_tcp {
        let id = nat.engine.next_id;
        nat.syn(GW_IPV6_ULA, port, 40_000 + n as u16);
        let Some(conn) = nat.engine.tcp_conns.get_mut(&id) else { break };
        // Keep the entire guest side, even on a test runner with few file descriptors.
        let fd = conn.host_fd.take().unwrap();
        nat.engine.kq.delete_read(fd.as_raw_fd());
        nat.engine.kq.delete_write(fd.as_raw_fd());
        drop(listener.accept().unwrap());
    }
    let full = nat.engine.tcp_conns.len();
    assert!(full >= 1000, "only {full} guest connections");
    assert_eq!(nat.engine.budget.max_tcp - full, 16);
    let mut forwards = Vec::new();
    for _ in 0..16 {
        forwards.push(std::net::TcpStream::connect((Ipv4Addr::LOCALHOST, host_port)).unwrap());
        nat.engine.accept_hostfwd_tcp(0);
    }
    assert_eq!(nat.engine.tcp_conns.len(), nat.engine.budget.max_tcp);
    assert!(nat.engine.tcp_buf_bytes <= 184 * 1024 * 1024);
}

impl Nat {
    fn download(&mut self, id: usize, peer: &mut impl std::io::Write, bytes: usize) {
        let handle = self.engine.tcp_conns[&id].smol_handle;
        let queued = |nat: &Nat| nat.engine.sockets.get::<smoltcp::socket::tcp::Socket>(handle).send_queue();
        let end = Instant::now() + Duration::from_secs(2);
        // The writer and reader share this test thread. Don't block on a small send buffer.
        for part in vec![1; bytes].chunks(4096) {
            let wanted = queued(self) + part.len();
            peer.write_all(part).unwrap();
            while queued(self) < wanted {
                assert!(Instant::now() < end, "the host data should reach smoltcp");
                self.engine.handle_tcp_host_event(id, false);
                self.engine.pump_ready_tcp_conns();
                std::thread::yield_now();
            }
        }
    }

    fn buffers(&self, id: usize) -> [u32; 2] {
        let fd = self.engine.tcp_conns[&id].host_fd.as_ref().unwrap().as_raw_fd();
        [libc::SO_RCVBUF, libc::SO_SNDBUF].map(|option| {
            let mut size = [0];
            assert!(host_buffers::read_option(fd, option, &mut size));
            size[0]
        })
    }
}

#[test]
fn a_local_share_stream_needs_no_tcp_buffers_even_without_a_pending_uid_check() {
    let path = std::env::temp_dir().join(format!("nat-local-{}.sock", std::process::id()));
    let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
    let mut nat = Nat::new(true);
    let id = nat.engine.next_id;
    let syn = nat.syn_frame(GW_IPV6_ULA, 80, 40_000);
    let tuple = TcpFourTuple {
        guest_ip: GUEST_V6.into(),
        guest_port: 40_000,
        remote_ip: GW_IPV6_ULA.into(),
        remote_port: 80,
    };
    nat.engine.seed_ipv6_neighbor(GUEST_V6);
    nat.engine.handle_guest_tcp_frame(&syn, &syn[TRANSPORT..], tuple, sockets::TcpTarget::Unix(path.clone()));
    std::fs::remove_file(path).unwrap();
    let (mut peer, _) = listener.accept().unwrap();
    nat.finish_handshake(id, syn);
    // A socket handed over by the share server has already passed authentication.
    nat.engine.tcp_conns.get_mut(&id).unwrap().expected_unix_uid = None;
    let original = nat.buffers(id);
    nat.download(id, &mut peer, 16 * 1024);
    assert_eq!(nat.buffers(id), original);
}

#[test]
fn a_late_download_can_use_the_hosts_full_tcp_window() {
    let listener = TcpListener::bind((Ipv6Addr::LOCALHOST, 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let mut nat = Nat::new(true);
    nat.engine.budget = NatBudget::for_rlimit(4096);
    let mut downloads = Vec::new();
    for n in 0..=64 {
        let (id, _) = nat.establish(GW_IPV6_ULA, port, 40_000 + n);
        let (peer, _) = listener.accept().unwrap();
        if n == 0 || n == 64 {
            downloads.push((id, peer));
        }
    }

    let mut first = None;
    for (id, mut peer) in downloads {
        nat.download(id, &mut peer, 32 * 1024);
        let sizes = nat.buffers(id);
        assert_eq!(sizes, *first.get_or_insert(sizes), "a late download needs the same host buffers");
    }
}

#[test]
fn heartbeats_cannot_keep_the_large_tcp_buffers_from_a_download() {
    let listener = TcpListener::bind((Ipv6Addr::LOCALHOST, 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let mut nat = Nat::new(true);
    let mut quiet = Vec::new();
    for n in 0..16 {
        let (id, _) = nat.establish(GW_IPV6_ULA, port, 40_000 + n);
        let (peer, _) = listener.accept().unwrap();
        peer.set_nodelay(true).unwrap();
        quiet.push((id, peer));
    }
    let (active, _) = nat.establish(GW_IPV6_ULA, port, 40_016);
    let (mut peer, _) = listener.accept().unwrap();
    let small = nat.buffers(active);
    for (i, (id, socket)) in quiet.iter_mut().enumerate() {
        // Even a previous bulk transfer must make way when a download is waiting.
        nat.download(*id, socket, if i < 8 { 16 * 1024 } else { 64 * 1024 });
    }
    let large = nat.buffers(quiet[0].0);
    assert!(large[0] > small[0]);
    #[cfg(target_os = "linux")]
    let can_reclaim = !host_buffers::only_receive_count(
        nat.engine.tcp_conns[&active].host_fd.as_ref().unwrap().as_raw_fd(),
    );
    #[cfg(target_os = "macos")]
    let can_reclaim = true;
    for tick in 1..=150 {
        nat.advance(Duration::from_secs(if tick == 1 { 1 } else { 4 }));
        for (id, socket) in &mut quiet {
            nat.download(*id, socket, 64);
        }
        nat.engine.reap_closed_tcp();
        if tick == 1 {
            nat.download(active, &mut peer, 16 * 1024);
            assert_eq!(nat.engine.host_buffer_pool.counts(), (16, 1));
        } else if tick == 2 {
            nat.download(active, &mut peer, 48 * 1024);
            if can_reclaim {
                assert_eq!(nat.engine.host_buffer_pool.counts(), (1, 0));
                assert_eq!(nat.buffers(active), large);
            } else {
                assert_eq!(nat.engine.host_buffer_pool.counts(), (16, 1));
            }
        }
    }
    #[cfg(target_os = "linux")]
    {
        let expected = if can_reclaim { small } else { large };
        assert!(quiet.iter().all(|(id, _)| nat.buffers(*id) == expected));
    }
    #[cfg(target_os = "macos")]
    if can_reclaim {
        // XNU rounds post-traffic SO_RCVBUF differently from the initial socket size, so check
        // that every quiet stream shrank below `large` (pool counts above already verified reclamation).
        assert!(quiet.iter().all(|(id, _)| nat.buffers(*id)[0] < large[0]));
    }
}

#[test]
fn ten_second_gaps_between_video_chunks_do_not_resize_the_socket() {
    let listener = TcpListener::bind((Ipv6Addr::LOCALHOST, 0)).unwrap();
    let mut nat = Nat::new(true);
    let (id, _) = nat.establish(GW_IPV6_ULA, listener.local_addr().unwrap().port(), 40_000);
    let (mut peer, _) = listener.accept().unwrap();
    let small = nat.buffers(id);
    for _ in 0..3 {
        nat.download(id, &mut peer, 64 * 1024);
        let large = nat.buffers(id);
        assert!(large[0] > small[0]);
        for _ in 0..10 {
            nat.advance(Duration::from_secs(1));
            nat.engine.reap_closed_tcp();
            assert_eq!(nat.buffers(id), large);
        }
    }
}

#[test]
fn the_next_forty_eight_downloads_get_bounded_intermediate_windows() {
    let listener = TcpListener::bind((Ipv6Addr::LOCALHOST, 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let mut nat = Nat::new(true);
    nat.engine.budget = NatBudget::for_rlimit(4096);
    let mut streams = Vec::new();
    for n in 0..65 {
        let (id, _) = nat.establish(GW_IPV6_ULA, port, 40_000 + n);
        streams.push((id, listener.accept().unwrap().0));
    }
    let small = nat.buffers(streams[0].0);
    for (id, peer) in &mut streams {
        nat.download(*id, peer, 32 * 1024);
    }
    let large = nat.buffers(streams[0].0);
    let medium = nat.buffers(streams[16].0);
    // The host may clamp both of the larger requests to the same system limit.
    assert_eq!(nat.engine.host_buffer_pool.counts(), (16, 48));
    assert!(small[0] < medium[0] && medium[0] <= large[0]);
    #[cfg(target_os = "linux")]
    {
        assert!(streams[..16].iter().all(|(id, _)| nat.buffers(*id) == large));
        assert!(streams[16..64].iter().all(|(id, _)| nat.buffers(*id) == medium));
    }
    #[cfg(target_os = "macos")]
    {
        assert!(streams[..16].iter().all(|(id, _)| nat.buffers(*id)[0] == large[0]));
        assert!(streams[16..64].iter().all(|(id, _)| {
            let got = nat.buffers(*id);
            got[0] > small[0] && got[0] <= large[0]
        }));
    }
    #[cfg(target_os = "linux")]
    assert_eq!(nat.buffers(streams[64].0), small);
    #[cfg(target_os = "macos")]
    {
        let got = nat.buffers(streams[64].0);
        assert!(
            got[0] < medium[0] && got[1] < medium[1],
            "expected unresized small buffer on macOS, got {got:?} (small={small:?}, medium={medium:?})"
        );
    }
    nat.engine.abort_and_remove_tcp_conn(streams[0].0);
    let (id, peer) = &mut streams[16];
    nat.download(*id, peer, 32 * 1024);
    #[cfg(target_os = "linux")]
    assert_eq!(nat.buffers(*id), large);
    #[cfg(target_os = "macos")]
    assert!(nat.buffers(*id)[0] >= medium[0]);
    assert_eq!(nat.engine.host_buffer_pool.counts(), (16, 47));
    let (id, peer) = &mut streams[64];
    nat.download(*id, peer, 16 * 1024);
    #[cfg(target_os = "linux")]
    assert_eq!(nat.buffers(*id), medium);
    #[cfg(target_os = "macos")]
    {
        let got = nat.buffers(*id);
        assert!(
            got[0] > small[0] && got[0] <= large[0],
            "expected intermediate buffer on macOS, got {got:?} (small={small:?}, large={large:?})"
        );
    }
    assert_eq!(nat.engine.host_buffer_pool.counts(), (16, 48));
}

// A standard query for example.org, type A.
const QUERY: &[u8] =
    b"\x12\x34\x01\x00\x00\x01\x00\x00\x00\x00\x00\x00\x07example\x03org\x00\x00\x01\x00\x01";

#[test]
fn a_tcp_resolver_that_accepts_but_never_answers_is_skipped() {
    check_tcp_resolver_retry(false);
}

#[cfg(target_os = "linux")]
#[test]
fn a_refused_tcp_resolver_does_not_reset_the_guest_connection() {
    check_tcp_resolver_retry(true);
}

fn check_tcp_resolver_retry(refuse_first: bool) {
    use crate::net::dhcp_dns::DNS_IPV6_ULA;
    use std::io::Read;

    let first = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let next = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let mut nat = Nat::new(false);
    let mut servers = vec![first.local_addr().unwrap(), next.local_addr().unwrap()];
    if refuse_first {
        // Linux reports the refusal of a connection to port zero through SO_ERROR.
        servers.insert(0, SocketAddr::new(Ipv4Addr::LOCALHOST.into(), 0));
    }
    nat.engine.apply_test_overrides(vec![], Some(servers));
    let (id, mut packet) = nat.establish(DNS_IPV6_ULA, DNS_PORT, 40_000);
    let mut wire = (QUERY.len() as u16).to_be_bytes().to_vec();
    wire.extend_from_slice(QUERY);
    packet.extend_from_slice(&wire);
    packet[ETH_HLEN + 5] = (20 + wire.len()) as u8;
    nat.engine.process_guest_frame(&packet);
    nat.answers();
    nat.engine.pump_ready_tcp_conns();
    if refuse_first {
        let mut events = [crate::os_poll::Event::default(); 2];
        assert_eq!(nat.engine.kq.wait(&mut events, Some(Duration::from_secs(2))).unwrap(), 1);
        assert!(events[0].writable);
        nat.engine.handle_tcp_host_event(id, true);
        assert!(nat.engine.tcp_conns.contains_key(&id));
    }
    for server in [first, next] {
        let ready = Poller::new().unwrap();
        ready.add_read(server.as_raw_fd(), 1).unwrap();
        let mut events = [crate::os_poll::Event::default(); 2];
        assert_eq!(ready.wait(&mut events, Some(Duration::from_secs(2))).unwrap(), 1);
        server.set_nonblocking(true).unwrap();
        let (mut client, _) = server.accept().expect("connected to the resolver");
        // BSD/macOS accepted sockets inherit O_NONBLOCK from the listener.
        client.set_nonblocking(false).unwrap();
        nat.engine.handle_tcp_host_event(id, true);
        nat.engine.pump_ready_tcp_conns();
        client.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let mut bytes = vec![0; wire.len()];
        client.read_exact(&mut bytes).unwrap();
        assert_eq!(bytes, wire);
        nat.advance(Duration::from_secs(3));
        nat.engine.reap_closed_tcp();
    }
}

#[test]
fn replacing_a_syn_and_resetting_the_guest_release_the_budget() {
    let listener = TcpListener::bind((Ipv6Addr::LOCALHOST, 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let mut nat = Nat::new(true);
    let first = nat.engine.next_id;
    nat.tcp_pkt(GW_IPV6_ULA, port, 41_000, 100, 0x02);
    let windows = 2 * 1024 * 1024;
    if nat.engine.tcp_conns[&first].pending_syn.is_some() {
        assert_eq!(nat.engine.tcp_buf_bytes, windows);
        let handle = nat.engine.tcp_conns[&first].smol_handle;
        assert_eq!(nat.engine.sockets.get::<smoltcp::socket::tcp::Socket>(handle).send_capacity(), 0);
        nat.tcp_pkt(GW_IPV6_ULA, port, 41_000, 101, 0x02);
        assert!(!nat.engine.tcp_conns.contains_key(&first));
        assert_eq!(nat.engine.tcp_tuples.len(), 1);
        assert_eq!(nat.engine.tcp_conns.len(), 1);
    }
    nat.complete_pending();
    let handle = nat.engine.tcp_conns.values().next().unwrap().smol_handle;
    assert_eq!(nat.engine.sockets.get::<smoltcp::socket::tcp::Socket>(handle).send_capacity(), windows / 2);
    assert_eq!(nat.engine.tcp_buf_bytes, windows);
    nat.syn(GW_IPV6_ULA, port, 41_001);
    nat.engine.perform_reset();
    assert_eq!(nat.engine.tcp_buf_bytes, 0);
    assert_eq!(nat.engine.total_nat_sockets(), 0);
    assert_eq!(nat.engine.host_buffer_pool.counts(), (0, 0));
    assert!(nat.engine.tcp_tuples.is_empty());
    assert!(nat.engine.ready_tcp_ids.is_empty());
    assert_eq!(nat.engine.sockets.iter().count(), 0);
}

#[test]
fn an_idle_connection_is_probed_and_acknowledgements_keep_it_open() {
    let listener = TcpListener::bind((Ipv6Addr::LOCALHOST, 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let mut nat = Nat::new(true);
    let (id, ack) = nat.establish(GW_IPV6_ULA, port, 40_000);

    // With older Unix VMMs the NAT clock runs during a pause. A pause past two minutes
    // must not reset established guest TCP connections.
    for _ in 0..18 {
        nat.advance(Duration::from_secs(10));
        for flags in tcp_flags(&nat.answers()) {
            assert_eq!(flags, 0x10, "pause probe must not reset the connection");
        }
        nat.engine.reap_closed_tcp();
        assert!(nat.engine.tcp_conns.contains_key(&id), "connection cut during 180 s pause");
    }
    nat.engine.process_guest_frame(&ack);
    nat.answers();
    nat.engine.reap_closed_tcp();
    assert!(nat.engine.tcp_conns.contains_key(&id));

    // A forwarded stream is not subject to TCP_FORGOTTEN_TIMEOUT, so keep-alive replies just
    // before the 124 min smoltcp deadline start a fresh interval without any application data.
    nat.engine.tcp_conns.get_mut(&id).unwrap().is_hostfwd = true;
    nat.engine.active_tcp_forwards += 1;
    for _ in 0..2 {
        nat.advance(Duration::from_secs(123 * 60));
        assert_eq!(tcp_flags(&nat.answers()), [0x10], "keep-alive without reset");
        nat.engine.process_guest_frame(&ack);
        nat.answers();
        nat.engine.reap_closed_tcp();
        assert!(nat.engine.tcp_conns.contains_key(&id));
    }
    nat.advance(Duration::from_secs(125 * 60));
    nat.answers();
    nat.engine.reap_closed_tcp();
    assert!(nat.engine.tcp_conns.is_empty(), "a guest that stops answering is eventually forgotten");
}

#[test]
fn pressure_reclaims_a_stalled_queue_five_minutes_after_the_last_progress() {
    let listener = TcpListener::bind((Ipv6Addr::LOCALHOST, 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let mut nat = Nat::new(true);
    nat.engine.budget.max_tcp = 1;
    let (id, mut ack) = nat.establish(GW_IPV6_ULA, port, 40_000);
    let handle = nat.engine.tcp_conns[&id].smol_handle;
    nat.engine.sockets.get_mut::<smoltcp::socket::tcp::Socket>(handle).send_slice(b"stuck").unwrap();
    nat.engine.mark_tcp_ready(id);
    nat.engine.pump_ready_tcp_conns();
    nat.answers();

    // A partial acknowledgement is progress even when the host sends nothing more.
    nat.engine.tcp_conns.get_mut(&id).unwrap().last_activity -= Duration::from_secs(299);
    let end = &mut ack[TRANSPORT + 8..TRANSPORT + 12];
    let next = u32::from_be_bytes((*end).try_into().unwrap()).wrapping_add(1);
    end.copy_from_slice(&next.to_be_bytes());
    nat.engine.process_guest_frame(&ack);
    nat.answers();
    nat.engine.pump_ready_tcp_conns();
    assert_eq!(nat.engine.sockets.get::<smoltcp::socket::tcp::Socket>(handle).send_queue(), 4);
    nat.advance(Duration::from_secs(2));
    nat.syn(GW_IPV6_ULA, port, 40_001);
    assert!(nat.engine.tcp_conns.contains_key(&id), "an acknowledgement just arrived");
    nat.engine.tcp_conns.get_mut(&id).unwrap().last_activity -= Duration::from_secs(300);
    nat.engine.reap_closed_tcp();
    assert!(nat.engine.tcp_conns.contains_key(&id), "no pressure yet");
    nat.syn(GW_IPV6_ULA, port, 40_002);
    assert!(!nat.engine.tcp_conns.contains_key(&id), "no progress despite queued data");
    assert_eq!(nat.engine.tcp_conns.len(), 1);
}
