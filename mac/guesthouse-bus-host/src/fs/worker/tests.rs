// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
use super::*;
use crate::fs::shm::{GHFS_DB_FLAG_FULL_INVAL, GHFS_DB_INVAL, init_fs_rings};
use crate::fs::supervisor_client::SupervisorClient;
use crate::fs::supervisor_proto::{SendMsgOutcome, SupRepMsg, send_msg_with_fds};
use crate::shm::{set_nonblock, shm_read_bytes, shm_write_bytes};
use guesthouse_bus_proto::{GH_BUS_BAR4_FS_SIZE, GhFsReqDesc};
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;

fn read_doorbells(fd: std::os::fd::RawFd, out: &mut Vec<GhfsDoorbell>, leftover: &mut Vec<u8>) {
    let mut buf = [0u8; 4096];
    loop {
        // SAFETY: `fd` is a valid non-blocking pipe read end and `buf` is writable.
        let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
        if n > 0 {
            leftover.extend_from_slice(&buf[..n as usize]);
            while leftover.len() >= size_of::<GhfsDoorbell>() {
                let mut db = GhfsDoorbell::default();
                // SAFETY: copying 24 bytes into `#[repr(C)]` POD `GhfsDoorbell`.
                unsafe {
                    std::ptr::copy_nonoverlapping(
                        leftover.as_ptr(),
                        (&mut db as *mut GhfsDoorbell).cast::<u8>(),
                        size_of::<GhfsDoorbell>(),
                    );
                }
                out.push(db);
                leftover.drain(..size_of::<GhfsDoorbell>());
            }
            continue;
        }
        break;
    }
}

fn make_supervised_worker() -> (FsWorker, UnixStream, OwnedFd, OwnedFd) {
    let shm = Arc::new(PshmRegion::create_unlinked(GH_BUS_BAR4_FS_SIZE as usize).unwrap());
    init_fs_rings(&shm);
    let ctrl_auth = FsCtrlAuthority { flags: 0, cache_ms: 1000, tag: b"test".to_vec() };
    let doorbells = Arc::new([Doorbell::new().unwrap(), Doorbell::new().unwrap()]);
    let stop_pipe = Arc::new(PipePair::new().unwrap());
    let inval_pipe = Arc::new(PipePair::new().unwrap());
    let reset_pending = Arc::new(AtomicU8::new(NO_RESET));
    let telemetry = FsWorkerTelemetry {
        fsd_epoch: Arc::new(AtomicU64::new(1)),
        current_fsd_pid: Arc::new(AtomicI32::new(1234)),
        spawn_count: Arc::new(AtomicU64::new(1)),
    };

    let (sup_client_sock, sup_peer) = UnixStream::pair().unwrap();
    set_nonblock(sup_client_sock.as_raw_fd()).unwrap();
    let kq = Poller::new().unwrap();
    kq.add_read(sup_client_sock.as_raw_fd(), TAG_SUP_SOCK).unwrap();

    let (req_rx, req_tx) = PipePair::new().unwrap().into_fds();
    let (rep_rx, rep_tx) = PipePair::new().unwrap().into_fds();
    kq.add_read(rep_rx.as_raw_fd(), TAG_FSD_REP).unwrap();

    let sup_client = SupervisorClient::from_connected_socket_for_test(OwnedFd::from(sup_client_sock), 1);
    let backend = FsBackend::supervised(sup_client, Some(ActivePipes { req_tx, rep_rx }), true);

    let worker = FsWorker::new(
        kq,
        shm,
        ctrl_auth,
        doorbells,
        stop_pipe,
        inval_pipe,
        reset_pending,
        telemetry,
        Arc::new(HostCallbacks::default()),
        None,
        backend,
    );
    (worker, sup_peer, req_rx, rep_tx)
}

fn fill_request_pipe(worker: &FsWorker) -> usize {
    let req_tx_fd = worker.backend.req_tx_fd().unwrap();
    let filler = [0u8; 4096];
    let mut filler_bytes = 0usize;
    loop {
        // SAFETY: non-blocking write to owned pipe to create deterministic backpressure.
        let n = unsafe { libc::write(req_tx_fd, filler.as_ptr().cast(), filler.len()) };
        if n > 0 {
            filler_bytes += n as usize;
            continue;
        }
        break;
    }
    assert!(filler_bytes > 0);
    filler_bytes
}

fn drain_filler(req_rx: &OwnedFd, filler_bytes: usize) {
    let mut drained = 0usize;
    let mut sink = [0u8; 4096];
    while drained < filler_bytes {
        let want = (filler_bytes - drained).min(sink.len());
        // SAFETY: reading exact filler bytes from owned non-blocking pipe.
        let n = unsafe { libc::read(req_rx.as_raw_fd(), sink.as_mut_ptr().cast(), want) };
        assert!(n > 0);
        drained += n as usize;
    }
}

#[test]
fn full_inval_burst_pauses_at_the_high_watermark_then_delivers_every_token() {
    use std::io::Write;
    let (mut worker, mut sup_peer, req_rx, _rep_tx) = make_supervised_worker();
    let filler = fill_request_pipe(&worker);
    sup_peer.set_write_timeout(Some(Duration::from_secs(2))).unwrap();
    // Start with a partially occupied queue so the second read must use the remaining budget.
    for tokens in [0..17, 17..337] {
        let burst: Vec<u8> = tokens
            .flat_map(|token| SupRepMsg::inval_ready(GHFS_DB_FLAG_FULL_INVAL, 0, 0, 1, token).to_bytes())
            .collect();
        sup_peer.write_all(&burst).unwrap();
        worker.handle_supervisor_readable();
    }
    assert_eq!(worker.inval_tx_queue.len(), INVAL_TX_HIGH_WATERMARK);
    assert!(worker.sup_read_paused);
    worker.handle_supervisor_readable(); // Stale readiness in the same poll batch.
    assert_eq!(worker.inval_tx_queue.len(), INVAL_TX_HIGH_WATERMARK);
    let mut events = [crate::os_poll::Event::default(); 4];
    let n = worker.kq.wait(&mut events, Some(Duration::ZERO)).unwrap();
    assert!(!events[..n].iter().any(|e| e.tag == TAG_SUP_SOCK));

    drain_filler(&req_rx, filler);
    let mut got = Vec::new();
    let mut leftover = Vec::new();
    for _ in 0..32 {
        let n = worker.kq.wait(&mut events, Some(Duration::from_secs(1))).unwrap();
        assert!(n > 0, "stalled after {} invalidations", got.len());
        for event in &events[..n] {
            match event.tag {
                TAG_FSD_REQ => worker.flush_tx_queue(),
                TAG_SUP_SOCK => worker.handle_supervisor_readable(),
                tag => panic!("unexpected readiness tag {tag}"),
            }
            assert!(worker.inval_tx_queue.len() <= INVAL_TX_HIGH_WATERMARK);
        }
        read_doorbells(req_rx.as_raw_fd(), &mut got, &mut leftover);
        if got.len() >= 337 {
            break;
        }
    }
    assert!(!worker.sup_read_paused);
    assert!(worker.inval_tx_queue.is_empty());
    assert!(leftover.is_empty());
    assert_eq!(got.len(), 337);
    for (i, db) in got.iter().enumerate() {
        assert_eq!((db.kind, db.flags, db.token), (GHFS_DB_INVAL, GHFS_DB_FLAG_FULL_INVAL, i as u64));
    }
}

#[test]
fn saturated_tx_queue_never_drops_supervisor_inval_ready_events() {
    let (mut worker, sup_peer, req_rx, _rep_tx) = make_supervised_worker();
    let filler_bytes = fill_request_pipe(&worker);

    for i in 0..TX_QUEUE_CAP {
        worker.tx_queue.push_back(GhfsDoorbell {
            token: 10_000 + i as u64,
            len: 40,
            error: 0,
            slot: (i % GH_FS_DEPTH as usize) as u16,
            kind: GHFS_DB_REQ,
            flags: 0,
            aux: 0,
        });
    }
    assert_eq!(worker.tx_queue.len(), TX_QUEUE_CAP);

    // Send all 64 `GH_FS_INVAL_RING` slot invalidations plus a `FULL_INVAL`
    // while `tx_queue` is completely saturated and the pipe is backed up.
    let inval_count = GH_FS_INVAL_RING as usize + 1;
    for slot in 0..GH_FS_INVAL_RING {
        let msg = SupRepMsg::inval_ready(0, slot as u16, 12, 1, 100 + u64::from(slot)).to_bytes();
        assert_eq!(send_msg_with_fds(sup_peer.as_raw_fd(), &msg, &[]).unwrap(), SendMsgOutcome::Sent);
    }
    let full_msg = SupRepMsg::inval_ready(GHFS_DB_FLAG_FULL_INVAL, 0, 0, 1, 999).to_bytes();
    assert_eq!(send_msg_with_fds(sup_peer.as_raw_fd(), &full_msg, &[]).unwrap(), SendMsgOutcome::Sent);

    worker.handle_supervisor_readable();
    assert_eq!(
        worker.inval_tx_queue.len(),
        inval_count,
        "every InvalReady must be retained even when tx_queue is at TX_QUEUE_CAP"
    );
    assert_eq!(worker.tx_queue.len(), TX_QUEUE_CAP);
    assert!(worker.tx_write_armed);

    // Drain the pipe filler so `fsd` can consume doorbells again.
    drain_filler(&req_rx, filler_bytes);

    // Flush and collect every delivered doorbell from the `fsd` request pipe.
    let mut got = Vec::new();
    let mut leftover = Vec::new();
    for _ in 0..32 {
        worker.flush_tx_queue();
        read_doorbells(req_rx.as_raw_fd(), &mut got, &mut leftover);
        if worker.inval_tx_queue.is_empty() && worker.tx_queue.is_empty() {
            break;
        }
    }
    assert!(leftover.is_empty());
    assert!(worker.inval_tx_queue.is_empty());
    assert!(worker.tx_queue.is_empty());
    assert_eq!(got.len(), inval_count + TX_QUEUE_CAP);

    // Invalidations are prioritized ahead of queued guest FUSE requests with zero drops.
    for (slot, db) in got.iter().enumerate().take(GH_FS_INVAL_RING as usize) {
        assert_eq!(db.kind, GHFS_DB_INVAL);
        assert_eq!(db.slot, slot as u16);
        assert_eq!(db.token, 100 + slot as u64);
    }
    let full_db = got[GH_FS_INVAL_RING as usize];
    assert_eq!(full_db.kind, GHFS_DB_INVAL);
    assert_eq!(full_db.flags, GHFS_DB_FLAG_FULL_INVAL);
    assert_eq!(full_db.token, 999);

    for i in 0..TX_QUEUE_CAP {
        let req_db = got[inval_count + i];
        assert_eq!(req_db.kind, GHFS_DB_REQ);
        assert_eq!(req_db.token, 10_000 + i as u64);
    }
}

#[test]
fn prioritized_flush_preserves_framing_across_partial_req_doorbell() {
    let (mut worker, sup_peer, req_rx, _rep_tx) = make_supervised_worker();

    let first_req =
        GhfsDoorbell { token: 42, len: 64, error: 0, slot: 1, kind: GHFS_DB_REQ, flags: 0, aux: 7 };
    let second_req =
        GhfsDoorbell { token: 43, len: 80, error: 0, slot: 2, kind: GHFS_DB_REQ, flags: 0, aux: 8 };
    worker.tx_queue.push_back(first_req);
    worker.tx_queue.push_back(second_req);

    // Simulate 10 bytes of `first_req` already written to the `fsd` pipe.
    let req_tx_fd = worker.backend.req_tx_fd().unwrap();
    // SAFETY: `first_req` is 24-byte POD; writing its first 10 bytes to the pipe.
    let raw_first = unsafe {
        std::slice::from_raw_parts(
            (&first_req as *const GhfsDoorbell).cast::<u8>(),
            size_of::<GhfsDoorbell>(),
        )
    };
    assert_eq!(unsafe { libc::write(req_tx_fd, raw_first.as_ptr().cast(), 10) }, 10);
    worker.tx_partial_off = 10;
    worker.tx_partial_inval = false;

    // Now deliver an InvalReady from the supervisor.
    let msg = SupRepMsg::inval_ready(0, 5, 16, 1, 777).to_bytes();
    assert_eq!(send_msg_with_fds(sup_peer.as_raw_fd(), &msg, &[]).unwrap(), SendMsgOutcome::Sent);
    worker.handle_supervisor_readable();

    let mut got = Vec::new();
    let mut leftover = Vec::new();
    read_doorbells(req_rx.as_raw_fd(), &mut got, &mut leftover);
    assert!(leftover.is_empty());
    assert_eq!(got.len(), 3);
    assert_eq!((got[0].kind, got[0].token, got[0].slot), (GHFS_DB_REQ, 42, 1));
    assert_eq!((got[1].kind, got[1].token, got[1].slot), (GHFS_DB_INVAL, 777, 5));
    assert_eq!((got[2].kind, got[2].token, got[2].slot), (GHFS_DB_REQ, 43, 2));
}

#[test]
fn atomic_shm_descriptors_and_error_headers_roundtrip() {
    let (mut worker, _sup_peer, req_rx, _rep_tx) = make_supervised_worker();
    let req_hdr = worker.shm.ring_hdr_at(GH_FS_REQ_RING_OFF);

    // 1. Valid request descriptor + FUSE in-header is forwarded to fsd.
    let slot3 = worker.shm.slot_ptr(3).unwrap();
    let mut fuse_in = [0u8; 8];
    fuse_in[0..4].copy_from_slice(&48u32.to_ne_bytes());
    fuse_in[4..8].copy_from_slice(&26u32.to_ne_bytes()); // FUSE_INIT
    // SAFETY: slot 3 has GH_FS_SLOT_BYTES >= 8 writable bytes.
    unsafe { shm_write_bytes(slot3, &fuse_in) };

    let valid_req = GhFsReqDesc {
        token: 0x1122_3344_5566_7788,
        len: 48,
        aux: 9,
        slot: 3,
        flags: 0,
        _pad: 0,
        _reserved: 0,
    };
    let mut req_raw = [0u8; 32];
    req_raw[0..8].copy_from_slice(&valid_req.token.to_ne_bytes());
    req_raw[8..12].copy_from_slice(&valid_req.len.to_ne_bytes());
    req_raw[12..16].copy_from_slice(&valid_req.aux.to_ne_bytes());
    req_raw[16..18].copy_from_slice(&valid_req.slot.to_ne_bytes());
    req_raw[18..20].copy_from_slice(&valid_req.flags.to_ne_bytes());
    // SAFETY: req ring slot 0 is mapped writable SHM.
    unsafe { shm_write_bytes(worker.shm.req_desc_at(0).cast_mut().cast::<u8>(), &req_raw) };

    // 2. Invalid FORGET descriptor (non-FORGET wire opcode) gets atomic FuseOutHeader + GhFsRepDesc error.
    let slot4 = worker.shm.slot_ptr(4).unwrap();
    let mut bad_in = [0u8; 8];
    bad_in[0..4].copy_from_slice(&48u32.to_ne_bytes());
    bad_in[4..8].copy_from_slice(&1u32.to_ne_bytes()); // FUSE_LOOKUP, invalid with FORGET flag
    // SAFETY: slot 4 has GH_FS_SLOT_BYTES >= 8 writable bytes.
    unsafe { shm_write_bytes(slot4, &bad_in) };

    let bad_req = GhFsReqDesc {
        token: 0xABCD_EF01,
        len: 48,
        aux: 0,
        slot: 4,
        flags: GH_FS_REQ_F_FORGET,
        _pad: 0,
        _reserved: 0,
    };
    req_raw.fill(0);
    req_raw[0..8].copy_from_slice(&bad_req.token.to_ne_bytes());
    req_raw[8..12].copy_from_slice(&bad_req.len.to_ne_bytes());
    req_raw[16..18].copy_from_slice(&bad_req.slot.to_ne_bytes());
    req_raw[18..20].copy_from_slice(&bad_req.flags.to_ne_bytes());
    // SAFETY: req ring slot 1 is mapped writable SHM.
    unsafe { shm_write_bytes(worker.shm.req_desc_at(1).cast_mut().cast::<u8>(), &req_raw) };

    req_hdr.head.store(2, Ordering::Release);
    worker.drain_req_ring();

    let mut got = Vec::new();
    let mut leftover = Vec::new();
    read_doorbells(req_rx.as_raw_fd(), &mut got, &mut leftover);
    assert!(leftover.is_empty());
    assert_eq!(got.len(), 1);
    assert_eq!(
        (got[0].kind, got[0].token, got[0].len, got[0].slot, got[0].aux),
        (GHFS_DB_REQ, 0x1122_3344_5566_7788, 48, 3, 9)
    );

    // Verify atomic FuseOutHeader in slot 4 and GhFsRepDesc in rep slot 0.
    let mut out_raw = [0u8; 16];
    // SAFETY: slot 4 has GH_FS_SLOT_BYTES >= 16 readable bytes.
    unsafe { shm_read_bytes(slot4, &mut out_raw) };
    assert_eq!(u32::from_ne_bytes(out_raw[0..4].try_into().unwrap()), FUSE_OUT_HEADER_LEN);
    assert_eq!(i32::from_ne_bytes(out_raw[4..8].try_into().unwrap()), LINUX_EINVAL);
    assert_eq!(u64::from_ne_bytes(out_raw[8..16].try_into().unwrap()), 0xABCD_EF01);

    let mut rep_raw = [0u8; 32];
    // SAFETY: rep ring slot 0 is mapped readable SHM.
    unsafe { shm_read_bytes(worker.shm.rep_desc_at(0).cast::<u8>(), &mut rep_raw) };
    assert_eq!(u64::from_ne_bytes(rep_raw[0..8].try_into().unwrap()), 0xABCD_EF01);
    assert_eq!(u32::from_ne_bytes(rep_raw[8..12].try_into().unwrap()), FUSE_OUT_HEADER_LEN);
    assert_eq!(i32::from_ne_bytes(rep_raw[12..16].try_into().unwrap()), LINUX_EINVAL);
    assert_eq!(u16::from_ne_bytes(rep_raw[16..18].try_into().unwrap()), 4);

    // 3. Normal FSD reply writes GhFsRepDesc at rep slot 1.
    assert!(worker.handle_fsd_rep(GhfsDoorbell {
        token: 0x1122_3344_5566_7788,
        len: 64,
        error: 0,
        slot: 3,
        kind: GHFS_DB_REP,
        flags: 0,
        aux: 0,
    }));
    // SAFETY: rep ring slot 1 is mapped readable SHM.
    unsafe { shm_read_bytes(worker.shm.rep_desc_at(1).cast::<u8>(), &mut rep_raw) };
    assert_eq!(u64::from_ne_bytes(rep_raw[0..8].try_into().unwrap()), 0x1122_3344_5566_7788);
    assert_eq!(u32::from_ne_bytes(rep_raw[8..12].try_into().unwrap()), 64);
    assert_eq!(i32::from_ne_bytes(rep_raw[12..16].try_into().unwrap()), 0);
    assert_eq!(u16::from_ne_bytes(rep_raw[16..18].try_into().unwrap()), 3);

    // 4. FSD notify writes GhFsNotifyDesc at notify slot 0.
    let mut pushed_notify = false;
    assert!(worker.handle_fsd_notify(
        GhfsDoorbell { token: 77, len: 32, error: 3, slot: 2, kind: GHFS_DB_NOTIFY, flags: 1, aux: 0 },
        &mut pushed_notify,
    ));
    assert!(pushed_notify);
    let mut notify_raw = [0u8; 32];
    // SAFETY: notify ring slot 0 is mapped readable SHM.
    unsafe { shm_read_bytes(worker.shm.notify_desc_at(0).cast::<u8>(), &mut notify_raw) };
    assert_eq!(u64::from_ne_bytes(notify_raw[0..8].try_into().unwrap()), 77);
    assert_eq!(u32::from_ne_bytes(notify_raw[8..12].try_into().unwrap()), 32);
    assert_eq!(i32::from_ne_bytes(notify_raw[12..16].try_into().unwrap()), 3);
    assert_eq!(u16::from_ne_bytes(notify_raw[16..18].try_into().unwrap()), 2);
    assert_eq!(u16::from_ne_bytes(notify_raw[18..20].try_into().unwrap()), 1);
}

/// Leaves in the rings' guest-written fields what no driver would.
fn overwrite_guest_indices(worker: &FsWorker) {
    let ring = |offset| worker.shm.ring_hdr_at(offset);
    ring(GH_FS_REQ_RING_OFF).head.store(u64::MAX / 3, Ordering::Release);
    ring(GH_FS_REP_RING_OFF).tail.store(u64::MAX / 5, Ordering::Release);
    ring(GH_FS_NOTIFY_RING_OFF).tail.store(u64::MAX / 7, Ordering::Release);
}

fn cursors(worker: &FsWorker) -> [(u64, u64); 3] {
    [GH_FS_REQ_RING_OFF, GH_FS_REP_RING_OFF, GH_FS_NOTIFY_RING_OFF].map(|offset| {
        let ring = worker.shm.ring_hdr_at(offset);
        (ring.head.load(Ordering::Acquire), ring.tail.load(Ordering::Acquire))
    })
}

#[test]
fn a_machine_reset_leaves_the_next_guest_empty_rings() {
    let (mut worker, _sup_peer, _req_rx, _rep_tx) = make_supervised_worker();
    (worker.req_tail, worker.rep_head, worker.notify_head) = (70, 68, 5);
    worker.in_flight[3] = Some(InFlightSlot { token: 1, jumbo: true, forget: false });
    worker.jumbo_busy = true;
    overwrite_guest_indices(&worker);
    // A service reset at the same time takes nothing from the machine's.
    worker.reset_pending.fetch_max(RESET_MACHINE, Ordering::Release);
    worker.reset_pending.fetch_max(RESET_SERVICE, Ordering::Release);
    worker.handle_pending_reset();
    assert_eq!(cursors(&worker), [(70, 70), (68, 68), (5, 5)], "with no answer for the last guest either");
    assert!(worker.in_flight.iter().all(Option::is_none) && !worker.jumbo_busy);
    let req = worker.shm.ring_hdr_at(GH_FS_REQ_RING_OFF);
    assert_eq!(req.cons_sleeping.load(Ordering::Acquire), 1, "the next guest's first request rings");
    assert_eq!(worker.reset_pending.load(Ordering::Acquire), NO_RESET);
}

#[test]
fn a_reset_the_guest_asked_for_keeps_what_it_has_queued() {
    let (mut worker, _sup_peer, _req_rx, _rep_tx) = make_supervised_worker();
    worker.req_tail = 70;
    worker.shm.ring_hdr_at(GH_FS_REQ_RING_OFF).head.store(72, Ordering::Release);
    worker.reset_pending.fetch_max(RESET_SERVICE, Ordering::Release);
    worker.handle_pending_reset();
    assert_eq!(cursors(&worker)[0], (72, 70));
}

#[test]
fn a_helper_that_ended_leaves_the_running_guests_indices_alone() {
    let (mut worker, _sup_peer, _req_rx, _rep_tx) = make_supervised_worker();
    worker.req_tail = 70;
    worker.shm.ring_hdr_at(GH_FS_REQ_RING_OFF).head.store(72, Ordering::Release);
    worker.handle_fsd_crash();
    assert_eq!(cursors(&worker)[0], (72, 70));
}
