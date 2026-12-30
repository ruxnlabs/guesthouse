// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
use super::*;
use crate::net::nat::NetStats;
use crate::net::ring::{NetRingSet, init_net_ring};
use crate::shm::{Doorbell, PipePair, ShmRegion};
use crate::{HostCallbacks, NetConfig};
use guesthouse_bus_proto::{
    GH_BUS_BAR4_NET_SIZE, GH_BUS_MSIX_NET_RX_BASE, GH_BUS_MSIX_NET_TX_BASE, GH_BUS_PAGE_SIZE,
    GH_NET_MAX_DOORBELL_QUEUES, GH_NET_RING_REGION_SIZE, net_arena_size_for_queues, net_rx_queue,
    net_rx_ring_offset, net_tx_queue, net_tx_ring_offset,
};
use smoltcp::wire::EthernetAddress;
use std::net::Ipv4Addr;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

#[test]
fn guestfwd_async_connect_completion_drops_connection_on_uid_mismatch() {
    let dir = PathBuf::from(format!("/tmp/knet_tcp_uid_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let cfg = NetConfig { num_queues: 1, ..NetConfig::default() };
    let arena_size = net_arena_size_for_queues(1).unwrap();
    let shm = Arc::new(
        ShmRegion::create_anonymous_unlinked(&dir, "tcp-uid", GH_BUS_BAR4_NET_SIZE as usize).unwrap(),
    );
    shm.zero_range(0, (GH_BUS_PAGE_SIZE + GH_NET_MAX_DOORBELL_QUEUES * GH_NET_RING_REGION_SIZE) as usize);
    init_net_ring(
        &shm,
        net_tx_ring_offset(0).unwrap(),
        net_tx_queue(0).unwrap(),
        GH_BUS_MSIX_NET_TX_BASE,
        true,
    );
    init_net_ring(
        &shm,
        net_rx_ring_offset(0).unwrap(),
        net_rx_queue(0).unwrap(),
        GH_BUS_MSIX_NET_RX_BASE,
        false,
    );
    let mut db_arr: [Option<Doorbell>; GH_NET_MAX_DOORBELL_QUEUES as usize] =
        [const { None }; GH_NET_MAX_DOORBELL_QUEUES as usize];
    db_arr[0] = Some(Doorbell::new().unwrap());
    db_arr[4] = Some(Doorbell::new().unwrap());
    let rings = NetRingSet::new(Arc::clone(&shm), Arc::new(HostCallbacks::default()), 1, arena_size);
    let mut engine = NetEngine::prepare(
        &cfg,
        cfg.mtu,
        EthernetAddress(cfg.mac),
        rings,
        Arc::new(db_arr),
        Arc::new(PipePair::new().unwrap()),
        Arc::new(AtomicBool::new(false)),
        Arc::new(NetStats::default()),
    )
    .unwrap()
    .engine;

    // Simulate a guestfwd Unix socket finishing an EINPROGRESS connect whose peer UID
    // does not match expected_unix_uid: handle_tcp_host_event must close & drop it.
    let (client, mut peer) = UnixStream::pair().unwrap();
    peer.set_nonblocking(true).unwrap();
    let host_fd: OwnedFd = client.into();
    let raw_fd = host_fd.as_raw_fd();
    let id = engine.alloc_id();
    engine.kq.add_write(raw_fd, make_tag(TAG_TCP_CONN, id)).unwrap();

    let tuple = TcpFourTuple {
        guest_ip: IpAddr::V4(GUEST_IPV4),
        guest_port: 54_321,
        remote_ip: IpAddr::V4(Ipv4Addr::new(10, 0, 2, 4)),
        remote_port: 80,
    };
    let smol_handle = engine.sockets.add(new_smoltcp_tcp_socket(16_384));
    // SAFETY: `geteuid` has no preconditions.
    let wrong_uid = unsafe { libc::geteuid() }.wrapping_add(1);
    engine.tcp_buf_bytes += 32_768;
    engine.tcp_tuples.insert(tuple, id);
    engine.tcp_conns.insert(
        id,
        TcpConn {
            unacked_to_guest: 0,
            #[cfg(unix)]
            host_buffers: None,
            smol_handle,
            host_fd: Some(host_fd),
            tuple,
            buf_bytes: 32_768,
            connecting: true,
            pending_syn: None,
            is_hostfwd: false,
            expected_unix_uid: Some(wrong_uid),
            read_armed: false,
            write_armed: true,
            host_eof: false,
            guest_eof: false,
            in_ready_queue: false,
            guest_window: GuestWindow::default(),
            dns_filter: None,
            last_activity: ConnectionInstant::now(),
        },
    );

    engine.handle_tcp_host_event(id, true);

    assert!(engine.tcp_conns.is_empty(), "mismatched guestfwd connection must be removed");
    assert!(engine.tcp_tuples.is_empty());
    assert_eq!(engine.tcp_buf_bytes, 0);
    // Peer must observe EOF because the engine closed host_fd. A child that another test starts has a copy
    // of that until its program runs, so it may take a moment.
    peer.set_nonblocking(false).unwrap();
    peer.set_read_timeout(Some(std::time::Duration::from_secs(10))).unwrap();
    let mut b = [0u8; 1];
    assert_eq!(std::io::Read::read(&mut peer, &mut b).unwrap(), 0);

    let _ = std::fs::remove_dir_all(&dir);
}
