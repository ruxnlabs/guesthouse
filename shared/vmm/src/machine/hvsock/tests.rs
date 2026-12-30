// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1

use super::*;
use crate::devices::vmbus::{
    HV_X64_MSR_EOM, HVCALL_POST_MESSAGE, HypercallInfo, InMemoryVmbusChannel, NoopSynicBackend, SynicBackend,
    SynicMsrUpdate, VMBUS_VERSION_WIN10_V5_3, VmbusExitHandler,
};
use crate::mem::GuestMemory;
use std::collections::VecDeque;
use std::io::{Read, Write};
use std::os::fd::RawFd;
use std::os::unix::fs::{FileTypeExt, symlink};
use std::sync::Condvar;

fn bridge() -> Arc<VmbusBridge> {
    let mem = Arc::new(GuestMemory::new_shm(0, 2 << 20).unwrap());
    VmbusBridge::new(mem, Arc::new(NoopSynicBackend), 7, 0, 0).unwrap()
}

/// A client that has gone for good. A child that another test starts has a copy of it until its program runs.
fn come_and_go(address: &Path) {
    UnixStream::connect(address).unwrap().shutdown(Shutdown::Both).unwrap();
}

fn directory() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    super::super::validate_or_create_run_dir(&dir.path().join("run")).unwrap();
    dir
}

#[test]
fn the_private_listeners_never_replace_a_link_or_another_live_machine() {
    let dir = directory();
    let run = dir.path().join("run");
    let share = run.join("hv-share.sock");
    let victim = run.join("other");
    fs::write(&victim, b"keep").unwrap();
    symlink(&victim, &share).unwrap();
    assert!(Hub::bind(&run, bridge()).is_err());
    assert_eq!(fs::read(&victim).unwrap(), b"keep");
    assert!(!run.join("hv-agent.sock").exists());
    fs::remove_file(&share).unwrap();
    let hub = Hub::bind(&run, bridge()).unwrap();
    assert!(hub.worker.lock().unwrap().is_none());
    for path in paths(&run) {
        let meta = fs::symlink_metadata(path).unwrap();
        assert!(meta.file_type().is_socket());
        assert_eq!(meta.mode() & 0o777, 0o600);
    }
    assert!(Hub::bind(&run, bridge()).is_err());
    drop(hub);
    assert!(paths(&run).all(|p| !p.exists()));
}

#[test]
fn only_the_exact_share_guid_takes_a_waiting_peer_and_reset_discards_the_backlog() {
    let dir = directory();
    let run = dir.path().join("run");
    let hub = Hub::bind(&run, bridge()).unwrap();
    let endpoint = VmbusGuid([7; 16]);
    let share = Service::Share.id();
    let mut wrong = share;
    wrong.0[15] ^= 1;
    let ask = |id| hub.shared.connect(id, endpoint);
    assert!(ask(share).is_none());
    let mut peers: Vec<_> =
        (0..BACKLOG).map(|_| UnixStream::connect(run.join("hv-share.sock")).unwrap()).collect();
    for id in [Service::Agent.id(), Service::Clipboard.id(), Service::Session.id(), wrong] {
        assert!(ask(id).is_none());
    }
    let device = ask(share).unwrap();
    assert_eq!(device.config().instance_id, endpoint);
    let channel = InMemoryVmbusChannel::new(1, 1024);
    device.on_open(channel.handle(), &[0; 120]).unwrap();
    peers[0].write_all(b"first").unwrap();
    let mut connection = hub.shared.peers.lock().unwrap().incoming.pop().unwrap();
    connection.device.service(&mut connection.stream).unwrap();
    assert_eq!(&channel.pop_to_guest().unwrap().payload[8..], b"first");
    drop(connection);
    hub.bus.reset();
    assert!(ask(share).is_none());
    for mut peer in peers {
        peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        assert_eq!(peer.read(&mut [0]).unwrap(), 0);
    }
}

#[test]
fn replies_that_outlive_their_channel_still_count_towards_the_limit_and_end_on_reset() {
    use crate::devices::vmbus::{VmbusPacket, VmbusPacketKind};
    let dir = directory();
    let run = dir.path().join("run");
    let hub = Hub::bind(&run, bridge()).unwrap();
    let connect = || hub.shared.connect(Service::Share.id(), VmbusGuid([7; 16]));
    let max_single = MAX_DYNAMIC_CHANNELS - (SERVICES.len() - 1) * SERVICE_RESERVE;
    let mut connections = Vec::new();
    for _ in 0..max_single {
        let peer = UnixStream::connect(run.join("hv-share.sock")).unwrap();
        let device = connect().unwrap();
        let guest = InMemoryVmbusChannel::new(1, 128);
        device.on_open(guest.handle(), &[0; 120]).unwrap();
        guest.push_from_guest(VmbusPacket {
            kind: VmbusPacketKind::Inband,
            flags: 0,
            transaction_id: 0,
            ranges: vec![],
            payload: b"\x01\0\0\0\x08\0\0\0response".to_vec(),
        });
        device.on_guest_closing();
        device.on_close();
        let conn = hub.shared.peers.lock().unwrap().incoming.pop().unwrap();
        assert!(!conn.device.is_closed());
        connections.push((peer, conn));
    }
    let _waiting = UnixStream::connect(run.join("hv-share.sock")).unwrap();
    assert!(connect().is_none());
    connections.pop();
    assert!(connect().is_some());
    hub.bus.reset();
    assert!(connections.iter().all(|(_, c)| c.device.is_closed()));
}

#[test]
fn an_unopened_offer_and_a_stalled_pipe_expire_but_an_idle_socket_can_wait() {
    let (stream, mut peer) = UnixStream::pair().unwrap();
    stream.set_nonblocking(true).unwrap();
    let poller = EventPoller::new().unwrap();
    let mut conn =
        Connection::new(stream, Service::Agent, VmbusGuid([8; 16]), Arc::new(WakePipe::new().unwrap()));
    let now = Instant::now();
    assert_eq!(conn.service(&poller, now).unwrap(), Some(OPEN_TIMEOUT));
    assert_eq!(conn.service(&poller, now + OPEN_TIMEOUT).unwrap_err().kind(), ErrorKind::TimedOut);
    let guest = InMemoryVmbusChannel::new(1, 8);
    conn.device.on_open(guest.handle(), &[0; 120]).unwrap();
    assert!(conn.service(&poller, now).unwrap().is_none());
    peer.write_all(b"too big").unwrap();
    assert_eq!(conn.service(&poller, now).unwrap(), Some(DRAIN_RETRY));
    assert_eq!(conn.service(&poller, now + STALL_TIMEOUT).unwrap_err().kind(), ErrorKind::TimedOut);
}

#[test]
fn a_guest_that_stops_reading_expires_even_when_the_ring_has_room() {
    let (stream, mut peer) = UnixStream::pair().unwrap();
    stream.set_nonblocking(true).unwrap();
    let poller = EventPoller::new().unwrap();
    let mut conn =
        Connection::new(stream, Service::Agent, VmbusGuid([8; 16]), Arc::new(WakePipe::new().unwrap()));
    let guest = InMemoryVmbusChannel::new(1, 4096);
    conn.device.on_open(guest.handle(), &[0; 120]).unwrap();
    peer.write_all(b"one").unwrap();
    let now = Instant::now();
    assert_eq!(conn.service(&poller, now).unwrap(), Some(DRAIN_RETRY));
    guest.pop_to_guest().unwrap();
    assert_eq!(conn.service(&poller, now + STALL_TIMEOUT).unwrap(), None);
    peer.write_all(b"two").unwrap();
    assert_eq!(conn.service(&poller, now + STALL_TIMEOUT).unwrap(), Some(DRAIN_RETRY));
    assert_eq!(conn.service(&poller, now + 2 * STALL_TIMEOUT).unwrap_err().kind(), ErrorKind::TimedOut);
}

#[test]
fn a_paused_worker_can_reset_and_stop_with_local_clients_waiting() {
    let dir = directory();
    let run = dir.path().join("run");
    let hub = Hub::bind(&run, bridge()).unwrap();
    hub.set_paused(true);
    hub.start().unwrap();
    let mut peer = UnixStream::connect(run.join("hv-agent.sock")).unwrap();
    peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    hub.bus.reset();
    assert_eq!(peer.read(&mut [0]).unwrap(), 0);
    hub.bus.shutdown();
    hub.shutdown();
    assert!(hub.worker.lock().unwrap().is_none());
    for path in paths(&run) {
        assert_eq!(UnixStream::connect(path).unwrap_err().kind(), ErrorKind::ConnectionRefused);
    }
}

#[derive(Default)]
struct RecordingSynic {
    replies: Mutex<VecDeque<Vec<u8>>>,
    posted: Condvar,
}

impl RecordingSynic {
    fn recv_within(&self, wait: Duration) -> Option<Vec<u8>> {
        let mut replies = self.replies.lock().unwrap();
        let deadline = Instant::now() + wait;
        loop {
            if let Some(msg) = replies.pop_front() {
                return Some(msg);
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return None;
            }
            let (guard, timeout) = self.posted.wait_timeout(replies, left).unwrap();
            replies = guard;
            if timeout.timed_out() {
                return replies.pop_front();
            }
        }
    }
}

impl SynicBackend for RecordingSynic {
    fn num_vcpus(&self) -> Option<u32> {
        Some(2)
    }

    fn post_message(&self, _: u32, _: u8, _: u32, payload: &[u8]) -> Result<(), crate::error::VmmError> {
        self.replies.lock().unwrap().push_back(payload.to_vec());
        self.posted.notify_all();
        Ok(())
    }

    fn signal_event_flag(&self, _: u32, _: u8, _: u16) -> Result<(), crate::error::VmmError> {
        Ok(())
    }

    fn register_eventfd(&self, _: u32, _: RawFd) -> Result<(), crate::error::VmmError> {
        Err(crate::error::VmmError::NoDevice)
    }

    fn unregister_eventfd(&self, _: u32, _: RawFd) -> Result<(), crate::error::VmmError> {
        Ok(())
    }

    fn on_synic_msr(&self, update: SynicMsrUpdate) {
        let _ = update.msr == HV_X64_MSR_EOM;
    }
}

struct GuestBus {
    mem: Arc<GuestMemory>,
    synic: Arc<RecordingSynic>,
    bridge: Arc<VmbusBridge>,
}

impl GuestBus {
    fn new() -> Self {
        let mem = Arc::new(GuestMemory::new_shm(0, 2 << 20).unwrap());
        let synic = Arc::new(RecordingSynic::default());
        let bridge = VmbusBridge::new(mem.clone(), synic.clone(), 7, 0, 0).unwrap();
        Self { mem, synic, bridge }
    }

    fn post(&self, kind: u32, body: &[u8]) -> u64 {
        let size = (8 + body.len()) as u32;
        let mut msg = Vec::with_capacity(24 + body.len());
        for w in [1u32, 0, 1, size, kind, 0] {
            msg.extend_from_slice(&w.to_le_bytes());
        }
        msg.extend_from_slice(body);
        self.mem.write_bytes(0x1000, &msg).unwrap();
        self.bridge.on_hypercall(HypercallInfo {
            input: u64::from(HVCALL_POST_MESSAGE),
            params: [0x1000, 0],
            longmode: true,
            ..Default::default()
        })
    }

    fn post_words(&self, kind: u32, words: &[u32]) -> u64 {
        let mut body = Vec::with_capacity(words.len() * 4);
        for w in words {
            body.extend_from_slice(&w.to_le_bytes());
        }
        self.post(kind, &body)
    }

    fn connect_vmbus(&self) {
        assert_eq!(self.post_words(14, &[VMBUS_VERSION_WIN10_V5_3, 0, 0, 0, 0x3000, 0, 0x4000, 0]), 0);
        let version = self.synic.recv_within(Duration::from_secs(1)).unwrap();
        assert_eq!(u32::from_le_bytes(version[..4].try_into().unwrap()), 15);
        assert_eq!(self.post_words(3, &[]), 0);
        let done = self.synic.recv_within(Duration::from_secs(1)).unwrap();
        assert_eq!(u32::from_le_bytes(done[..4].try_into().unwrap()), 4);
    }

    fn open_channel(&self, relid: u32, gpadl: u32) {
        let mut hdr = vec![relid, gpadl, (1 << 16) | 40, 4 * 4096, 0, 8, 0, 9, 0, 10, 0, 11, 0];
        assert_eq!(self.post_words(8, &hdr), 0);
        hdr.clear();
        let created = self.synic.recv_within(Duration::from_secs(1)).unwrap();
        assert_eq!(u32::from_le_bytes(created[..4].try_into().unwrap()), 10);
        assert_eq!(u32::from_le_bytes(created[16..20].try_into().unwrap()), 0);
        let mut open = [0u32; 35];
        open[..5].copy_from_slice(&[relid, gpadl, gpadl, 0, 2]);
        assert_eq!(self.post_words(5, &open), 0);
        let result = self.synic.recv_within(Duration::from_secs(1)).unwrap();
        assert_eq!(u32::from_le_bytes(result[..4].try_into().unwrap()), 6);
        assert_eq!(u32::from_le_bytes(result[16..20].try_into().unwrap()), 0);
    }
}

#[test]
fn per_service_limits_keep_other_services_reachable_and_queue_excess_without_spinning() {
    let dir = directory();
    let run = dir.path().join("run");
    let guest = GuestBus::new();
    let hub = Hub::bind(&run, guest.bridge.clone()).unwrap();
    hub.start().unwrap();
    guest.connect_vmbus();

    // Simulate the app polling all three host-initiated services while no guest listener exists.
    let mut queued = Vec::new();
    for name in ["hv-agent.sock", "hv-clipboard.sock", "hv-session.sock"] {
        let mut streams = Vec::new();
        for _ in 0..8 {
            let stream = UnixStream::connect(run.join(name)).unwrap();
            stream.set_read_timeout(Some(Duration::from_millis(20))).unwrap();
            streams.push(stream);
        }
        queued.push((name, streams));
    }

    // Only four unopened offers per service (12 total) should reach VMBus; the rest stay queued.
    let mut agent_relids = Vec::new();
    let mut offer_count = 0;
    while let Some(msg) = guest.synic.recv_within(Duration::from_millis(150)) {
        assert_eq!(u32::from_le_bytes(msg[..4].try_into().unwrap()), 1);
        let class = VmbusGuid(msg[8..24].try_into().unwrap());
        let relid = u32::from_le_bytes(msg[184..188].try_into().unwrap());
        if class == Service::Agent.id() {
            agent_relids.push(relid);
        }
        offer_count += 1;
    }
    assert_eq!(offer_count, 12, "three unanswered services must cap pending offers at 4 each");
    assert_eq!(agent_relids.len(), 4);

    // None of the queued clients were accepted and dropped.
    for (_, streams) in &mut queued {
        for stream in streams {
            let err = stream.read(&mut [0]).unwrap_err();
            assert!(
                matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut),
                "queued client was dropped early: {err}"
            );
        }
    }

    // Wait while clients sit in the backlog and confirm the worker stays idle (not busy-spinning).
    let turns_before = hub.shared.turns.load(Ordering::Relaxed);
    thread::sleep(Duration::from_millis(120));
    let turns_used = hub.shared.turns.load(Ordering::Relaxed) - turns_before;
    assert!(turns_used <= 2, "worker spun while clients waited in backlog: {turns_used} turns");

    // The fourth service (Share) must still work immediately.
    let _share_server = UnixStream::connect(run.join("hv-share.sock")).unwrap();
    let mut req = Vec::with_capacity(32);
    req.extend_from_slice(&[9u8; 16]);
    req.extend_from_slice(&Service::Share.id().0);
    assert_eq!(guest.post(21, &req), 0);
    let share_offer = guest.synic.recv_within(Duration::from_secs(1)).unwrap();
    assert_eq!(u32::from_le_bytes(share_offer[..4].try_into().unwrap()), 1);
    let share_relid = u32::from_le_bytes(share_offer[184..188].try_into().unwrap());
    assert_eq!(guest.post_words(7, &[share_relid]), 0);
    let _ = guest.synic.recv_within(Duration::from_secs(1)).unwrap(); // RESCIND
    assert_eq!(guest.post_words(13, &[share_relid]), 0); // RELID_RELEASED

    // Rescinding an unanswered Agent offer without RELID_RELEASED still holds the slot.
    let first_agent = agent_relids[0];
    assert_eq!(guest.post_words(7, &[first_agent]), 0);
    let rescind = guest.synic.recv_within(Duration::from_secs(1)).unwrap();
    assert_eq!(u32::from_le_bytes(rescind[..4].try_into().unwrap()), 2);
    assert!(
        guest.synic.recv_within(Duration::from_millis(100)).is_none(),
        "unreleased slot must not admit another offer before RELID_RELEASED"
    );

    // Releasing the relid wakes the worker, which immediately accepts the next queued client.
    assert_eq!(guest.post_words(13, &[first_agent]), 0);
    let next_offer =
        guest.synic.recv_within(Duration::from_secs(1)).expect("RELID_RELEASED must wake worker");
    assert_eq!(u32::from_le_bytes(next_offer[..4].try_into().unwrap()), 1);
    assert_eq!(VmbusGuid(next_offer[8..24].try_into().unwrap()), Service::Agent.id());
    let fifth_agent = u32::from_le_bytes(next_offer[184..188].try_into().unwrap());

    // Opening one of the pending Agent offers frees a pending slot and admits the 6th client.
    guest.open_channel(fifth_agent, 1);
    let sixth_offer = guest.synic.recv_within(Duration::from_secs(1)).expect("open must free a pending slot");
    assert_eq!(u32::from_le_bytes(sixth_offer[..4].try_into().unwrap()), 1);
    assert_eq!(VmbusGuid(sixth_offer[8..24].try_into().unwrap()), Service::Agent.id());
}

#[test]
fn one_busy_service_cannot_exhaust_the_reserved_slots_of_other_services() {
    let mut peers = Peers::default();
    let max_single = MAX_DYNAMIC_CHANNELS - (SERVICES.len() - 1) * SERVICE_RESERVE;
    let mut held = Vec::new();
    for _ in 0..max_single {
        let (stream, peer) = UnixStream::pair().unwrap();
        assert!(peers.can_admit(Service::Agent));
        let conn =
            Connection::new(stream, Service::Agent, VmbusGuid([1; 16]), Arc::new(WakePipe::new().unwrap()));
        peers.live.push((Service::Agent, Arc::downgrade(&conn.device)));
        let guest = InMemoryVmbusChannel::new(1, 128);
        conn.device.on_open(guest.handle(), &[0; 120]).unwrap();
        held.push((peer, conn, guest));
    }
    assert!(!peers.can_admit(Service::Agent));
    for service in [Service::Clipboard, Service::Session, Service::Share] {
        for _ in 0..SERVICE_RESERVE {
            assert!(peers.can_admit(service));
            let (stream, peer) = UnixStream::pair().unwrap();
            let conn =
                Connection::new(stream, service, VmbusGuid([2; 16]), Arc::new(WakePipe::new().unwrap()));
            peers.live.push((service, Arc::downgrade(&conn.device)));
            let guest = InMemoryVmbusChannel::new(1, 128);
            conn.device.on_open(guest.handle(), &[0; 120]).unwrap();
            held.push((peer, conn, guest));
        }
    }
    for (service, _) in SERVICES {
        assert!(!peers.can_admit(service));
    }
}

#[test]
fn a_guest_connect_skips_dead_servers_but_keeps_a_half_closed_reader() {
    let dir = directory();
    let run = dir.path().join("run");
    let hub = Hub::bind(&run, bridge()).unwrap();
    let address = run.join("hv-share.sock");
    let ask = || hub.shared.connect(Service::Share.id(), VmbusGuid([7; 16]));
    for _ in 0..BACKLOG {
        come_and_go(&address);
    }
    assert!(ask().is_none());
    come_and_go(&address);
    let mut reader = UnixStream::connect(&address).unwrap();
    reader.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    reader.shutdown(Shutdown::Write).unwrap();
    assert!(ask().is_some());
    let mut connection = hub.shared.peers.lock().unwrap().incoming.pop().unwrap();
    connection.stream.write_all(b"hi").unwrap();
    let mut buf = [0; 2];
    reader.read_exact(&mut buf).unwrap();
    assert_eq!(&buf, b"hi");
}

#[test]
fn a_host_accept_skips_dead_queued_clients_without_wasting_offers() {
    let dir = directory();
    let run = dir.path().join("run");
    let guest = GuestBus::new();
    let hub = Hub::bind(&run, guest.bridge.clone()).unwrap();
    hub.start().unwrap();
    guest.connect_vmbus();

    let address = run.join("hv-agent.sock");
    let _live: Vec<_> = (0..MAX_SERVICE_PENDING).map(|_| UnixStream::connect(&address).unwrap()).collect();
    let mut relids = Vec::new();
    for _ in 0..MAX_SERVICE_PENDING {
        let offer = guest.synic.recv_within(Duration::from_secs(5)).unwrap();
        relids.push(u32::from_le_bytes(offer[184..188].try_into().unwrap()));
    }
    assert!(guest.synic.recv_within(Duration::from_millis(80)).is_none());

    // Queue four dead clients and one live half-closed reader while the service is at its pending cap.
    for _ in 0..4 {
        come_and_go(&address);
    }
    let reader = UnixStream::connect(&address).unwrap();
    reader.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
    reader.shutdown(Shutdown::Write).unwrap();

    // Free two slots: all four dead clients must be skipped, yielding only one offer for `reader`.
    // The worker may offer `reader` as soon as the first slot is released, so collect the two
    // RESCINDs (type 2) and the single OFFER_CHANNEL (type 1) in any order.
    let mut rescinds = Vec::new();
    let mut offers = 0usize;
    for &relid in &relids[..2] {
        assert_eq!(guest.post_words(7, &[relid]), 0);
        loop {
            let msg = guest.synic.recv_within(Duration::from_secs(5)).expect("expected RESCIND or OFFER");
            match u32::from_le_bytes(msg[..4].try_into().unwrap()) {
                2 => {
                    rescinds.push(u32::from_le_bytes(msg[8..12].try_into().unwrap()));
                    break;
                }
                1 => offers += 1,
                other => panic!("unexpected VMBus message type {other}"),
            }
        }
        assert_eq!(guest.post_words(13, &[relid]), 0); // RELID_RELEASED
    }
    while offers == 0 {
        let msg =
            guest.synic.recv_within(Duration::from_secs(5)).expect("live queued reader must be offered");
        match u32::from_le_bytes(msg[..4].try_into().unwrap()) {
            1 => offers += 1,
            other => panic!("unexpected VMBus message type {other} while waiting for offer"),
        }
    }
    assert_eq!(rescinds, relids[..2], "expected RESCIND for both closed relids");
    assert_eq!(offers, 1, "expected exactly one offer for live queued reader");
    assert!(
        guest.synic.recv_within(Duration::from_millis(100)).is_none(),
        "dead queued clients must not consume offers"
    );
}

#[test]
fn an_accept_error_does_not_stop_the_worker_or_other_services() {
    use std::os::fd::OwnedFd;
    let dir = directory();
    let run = dir.path().join("run");
    let guest = GuestBus::new();

    let (stream, mut writer) = UnixStream::pair().unwrap();
    stream.set_nonblocking(true).unwrap();
    writer.write_all(b"x").unwrap();
    let mut bad = Some(UnixListener::from(OwnedFd::from(stream)));
    let mut listeners = Vec::new();
    for (service, name) in SERVICES {
        let mut listener = Listener::bind(service, run.join(name)).unwrap();
        if service == Service::Clipboard {
            listener.socket = bad.take().unwrap();
        }
        listeners.push(listener);
    }
    let shared = Arc::new(Shared {
        listeners,
        peers: Mutex::default(),
        wake: Arc::new(WakePipe::new().unwrap()),
        clock: Mutex::default(),
        stopped: AtomicBool::new(false),
        turns: AtomicU64::new(0),
    });
    guest.bridge.register_socket_provider(shared.clone()).unwrap();
    let hub = Arc::new(Hub { shared, bus: guest.bridge.clone(), worker: Mutex::default() });
    hub.start().unwrap();
    guest.connect_vmbus();

    thread::sleep(Duration::from_millis(80));
    let _agent = UnixStream::connect(run.join("hv-agent.sock")).unwrap();
    let offer = guest
        .synic
        .recv_within(Duration::from_secs(1))
        .expect("agent must stay reachable after an accept error on another listener");
    assert_eq!(u32::from_le_bytes(offer[..4].try_into().unwrap()), 1);
    assert_eq!(VmbusGuid(offer[8..24].try_into().unwrap()), Service::Agent.id());

    let turns_before = hub.shared.turns.load(Ordering::Relaxed);
    thread::sleep(Duration::from_millis(150));
    let turns_used = hub.shared.turns.load(Ordering::Relaxed) - turns_before;
    assert!(turns_used <= 4, "accept retry backoff must not busy-spin: {turns_used} turns");
}

#[test]
fn share_can_open_a_burst_above_the_host_pending_cap_while_keeping_reserves() {
    let dir = directory();
    let run = dir.path().join("run");
    let hub = Hub::bind(&run, bridge()).unwrap();
    let address = run.join("hv-share.sock");
    let max_single = MAX_DYNAMIC_CHANNELS - (SERVICES.len() - 1) * SERVICE_RESERVE;
    let _servers: Vec<_> = (0..max_single + 2).map(|_| UnixStream::connect(&address).unwrap()).collect();

    let mut opened = Vec::new();
    for i in 0..max_single {
        let mut ep = [0u8; 16];
        ep[0] = (i + 1) as u8;
        let device = hub
            .shared
            .connect(Service::Share.id(), VmbusGuid(ep))
            .unwrap_or_else(|| panic!("share connect {i} must succeed up to {max_single}"));
        opened.push(device);
    }
    // The 21st Share connect must be refused so the other three services keep their reserved slots.
    assert!(hub.shared.connect(Service::Share.id(), VmbusGuid([0xff; 16])).is_none());
    let mut peers = hub.shared.peers.lock().unwrap();
    for service in [Service::Agent, Service::Clipboard, Service::Session] {
        assert!(peers.can_admit(service), "{service:?} must retain its reserved slots");
    }
}

#[test]
fn abandoned_clients_are_reaped_while_full_without_blocking_connect_or_spinning() {
    use std::sync::mpsc;

    let dir = directory();
    let run = dir.path().join("run");
    let guest = GuestBus::new();
    let hub = Hub::bind(&run, guest.bridge.clone()).unwrap();
    hub.start().unwrap();
    guest.connect_vmbus();

    let address = run.join("hv-agent.sock");
    let _offered: Vec<_> = (0..MAX_SERVICE_PENDING).map(|_| UnixStream::connect(&address).unwrap()).collect();
    let mut relids = Vec::new();
    for _ in 0..MAX_SERVICE_PENDING {
        let offer = guest.synic.recv_within(Duration::from_secs(1)).unwrap();
        relids.push(u32::from_le_bytes(offer[184..188].try_into().unwrap()));
    }

    // Keep two live waiting clients: one with unread request bytes, one half-closed for writes.
    let mut writer_client = UnixStream::connect(&address).unwrap();
    writer_client.set_read_timeout(Some(Duration::from_millis(20))).unwrap();
    writer_client.write_all(b"early request").unwrap();
    let mut half_closed_client = UnixStream::connect(&address).unwrap();
    half_closed_client.set_read_timeout(Some(Duration::from_millis(20))).unwrap();
    half_closed_client.shutdown(Shutdown::Write).unwrap();

    // Connect and abandon far more clients than BACKLOG while all four pending slots stay occupied.
    let (done_tx, done_rx) = mpsc::channel();
    let addr = address.clone();
    let churn = thread::spawn(move || {
        for i in 0..(BACKLOG * 2 + 16) {
            let Ok(stream) = UnixStream::connect(&addr) else { return };
            if i % 4 == 0 {
                // Let the worker accept and park this client before it closes (tests EPOLLHUP reaping).
                thread::sleep(Duration::from_millis(5));
            }
            drop(stream);
        }
        let _ = done_tx.send(());
    });
    if done_rx.recv_timeout(Duration::from_secs(3)).is_err() {
        hub.shutdown();
        let _ = churn.join();
        panic!("abandoned clients filled the queue and blocked connect()");
    }
    churn.join().unwrap();

    // Neither live waiting client was dropped, and the worker must not busy-spin on them.
    for client in [&mut writer_client, &mut half_closed_client] {
        let err = client.read(&mut [0]).unwrap_err();
        assert!(
            matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut),
            "live client dropped: {err}"
        );
    }
    let settle_deadline = Instant::now() + Duration::from_secs(5);
    while hub.shared.peers.lock().unwrap().waiting[service_index(Service::Agent)].len() != 2 {
        assert!(Instant::now() < settle_deadline, "abandoned waiting clients were not reaped in time");
        thread::sleep(Duration::from_millis(5));
    }
    thread::sleep(Duration::from_millis(40));
    let turns_before = hub.shared.turns.load(Ordering::Relaxed);
    thread::sleep(Duration::from_millis(150));
    let turns_used = hub.shared.turns.load(Ordering::Relaxed) - turns_before;
    assert!(turns_used <= 2, "worker spun with live waiting clients: {turns_used} turns");

    // Releasing two offers promotes only the two live waiting clients, with zero offers wasted on dead ones.
    // Releasing the first closed slot wakes the worker, which may deliver OFFER_CHANNEL (type 1)
    // before the second RESCIND (type 2) arrives, so collect both by message type in any order.
    let mut rescinds = Vec::new();
    let mut offers = 0usize;
    for &relid in &relids[..2] {
        assert_eq!(guest.post_words(7, &[relid]), 0);
        loop {
            let msg = guest.synic.recv_within(Duration::from_secs(5)).expect("expected RESCIND or OFFER");
            match u32::from_le_bytes(msg[..4].try_into().unwrap()) {
                2 => {
                    rescinds.push(u32::from_le_bytes(msg[8..12].try_into().unwrap()));
                    break;
                }
                1 => offers += 1,
                other => panic!("unexpected VMBus message type {other}"),
            }
        }
        assert_eq!(guest.post_words(13, &[relid]), 0); // RELID_RELEASED
    }
    while offers < 2 {
        let msg =
            guest.synic.recv_within(Duration::from_secs(5)).expect("live waiting client must be offered");
        match u32::from_le_bytes(msg[..4].try_into().unwrap()) {
            1 => offers += 1,
            other => panic!("unexpected VMBus message type {other} while waiting for offer"),
        }
    }
    assert_eq!(rescinds, relids[..2], "expected RESCIND for both closed relids");
    assert_eq!(offers, 2, "expected exactly two offers for live waiting clients");
    assert!(
        guest.synic.recv_within(Duration::from_millis(100)).is_none(),
        "abandoned clients must not consume offers"
    );

    // Warm reset must also disconnect any still-waiting clients cleanly.
    let mut reset_waiter = UnixStream::connect(&address).unwrap();
    reset_waiter.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    thread::sleep(Duration::from_millis(20));
    guest.bridge.reset();
    assert_eq!(reset_waiter.read(&mut [0]).unwrap(), 0);
}

#[test]
fn abandoned_share_servers_are_reaped_without_guest_connects_or_spinning() {
    use std::sync::mpsc;

    let dir = directory();
    let run = dir.path().join("run");
    let guest = GuestBus::new();
    let hub = Hub::bind(&run, guest.bridge.clone()).unwrap();
    hub.start().unwrap();
    guest.connect_vmbus();

    let share = run.join("hv-share.sock");
    let live_server = UnixStream::connect(&share).unwrap();
    let (done_tx, done_rx) = mpsc::channel();
    let addr = share.clone();
    let churn = thread::spawn(move || {
        for i in 0..(BACKLOG * 2 + 16) {
            let Ok(dead) = UnixStream::connect(&addr) else { return };
            if i % 4 == 0 {
                thread::sleep(Duration::from_millis(5));
            }
            let _ = dead.shutdown(Shutdown::Both);
        }
        let _ = done_tx.send(());
    });
    if done_rx.recv_timeout(Duration::from_secs(3)).is_err() {
        hub.shutdown();
        let _ = churn.join();
        panic!("abandoned share servers filled the backlog");
    }
    churn.join().unwrap();

    thread::sleep(Duration::from_millis(40));
    let turns_before = hub.shared.turns.load(Ordering::Relaxed);
    thread::sleep(Duration::from_millis(150));
    let turns_used = hub.shared.turns.load(Ordering::Relaxed) - turns_before;
    assert!(turns_used <= 2, "worker spun with live waiting share server: {turns_used} turns");

    // The live parked server is handed to the next guest connect.
    assert!(hub.shared.connect(Service::Share.id(), VmbusGuid([0x55; 16])).is_some());
    drop(live_server);
}
