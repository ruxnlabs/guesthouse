// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
use super::*;
use guesthouse_bus_proto::{
    GH_STREAM_AGENT_RX_DATA_SIZE, GH_STREAM_AGENT_RX_OFFSET, GH_STREAM_AGENT_TX_DATA_SIZE,
    GH_STREAM_AGENT_TX_OFFSET, GH_STREAM_DROP_RX_OFFSET, GH_STREAM_DROP_TX_OFFSET,
};
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::thread;
use std::time::Instant;

struct ScratchDir(PathBuf);

impl ScratchDir {
    fn new(label: &str) -> Self {
        let dir = PathBuf::from(format!("/tmp/gh-stream-{label}-{:016x}", crate::shm::csprng_u64().unwrap()));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn guest_write_all(shm: &ShmRegion, ring_off: usize, cap: usize, data: &[u8], kick_tx: impl Fn()) {
    let hdr = shm.ring_hdr_at(ring_off);
    let data_base = shm.ptr_at(ring_off + GH_STREAM_RING_DATA_OFFSET as usize, cap).unwrap();
    let mask = (cap - 1) as u64;
    let mut written = 0usize;
    let deadline = Instant::now() + Duration::from_secs(5);

    while written < data.len() {
        assert!(Instant::now() < deadline, "guest TX stalled at {written}/{}", data.len());
        let head = hdr.head.load(Ordering::Relaxed);
        let tail = hdr.tail.load(Ordering::Acquire);
        let used = head.wrapping_sub(tail) as usize;
        let free = cap - used;
        if free == 0 {
            dekker_mark_sleeping(&hdr.prod_sleeping);
            if (head.wrapping_sub(hdr.tail.load(Ordering::Acquire)) as usize) < cap {
                dekker_clear_sleeping(&hdr.prod_sleeping);
                continue;
            }
            kick_tx();
            thread::sleep(Duration::from_millis(1));
            continue;
        }
        let chunk = free.min(data.len() - written);
        let pos = (head & mask) as usize;
        let first = chunk.min(cap - pos);
        let second = chunk - first;
        // SAFETY: `pos + first <= cap` and `second <= cap` inside `data_base[0..cap]`.
        unsafe {
            shm_write_bytes(data_base.add(pos), &data[written..written + first]);
            if second > 0 {
                shm_write_bytes(data_base, &data[written + first..written + chunk]);
            }
        }
        hdr.head.store(head.wrapping_add(chunk as u64), Ordering::Release);
        if dekker_try_wake(&hdr.cons_sleeping) {
            kick_tx();
        }
        written += chunk;
    }
}

fn guest_read_exact(
    shm: &ShmRegion,
    ring_off: usize,
    cap: usize,
    total: usize,
    kick_rx: impl Fn(),
) -> Vec<u8> {
    let hdr = shm.ring_hdr_at(ring_off);
    let data_base = shm.ptr_at(ring_off + GH_STREAM_RING_DATA_OFFSET as usize, cap).unwrap();
    let mask = (cap - 1) as u64;
    let mut out = vec![0u8; total];
    let mut got = 0usize;
    let deadline = Instant::now() + Duration::from_secs(5);

    while got < total {
        assert!(Instant::now() < deadline, "guest RX stalled at {got}/{total}");
        let tail = hdr.tail.load(Ordering::Relaxed);
        let head = hdr.head.load(Ordering::Acquire);
        let avail = head.wrapping_sub(tail) as usize;
        if avail == 0 {
            thread::sleep(Duration::from_millis(1));
            continue;
        }
        let chunk = avail.min(total - got);
        let pos = (tail & mask) as usize;
        let first = chunk.min(cap - pos);
        let second = chunk - first;
        // SAFETY: `pos + first <= cap` and `second <= cap` inside `data_base[0..cap]`.
        unsafe {
            shm_read_bytes(data_base.add(pos), &mut out[got..got + first]);
            if second > 0 {
                shm_read_bytes(data_base, &mut out[got + first..got + chunk]);
            }
        }
        hdr.tail.store(tail.wrapping_add(chunk as u64), Ordering::Release);
        if dekker_try_wake(&hdr.prod_sleeping) {
            kick_rx();
        }
        got += chunk;
    }
    out
}

fn wait_host_conn(hdr: &GhRingHdr, expected: u32) {
    let deadline = Instant::now() + Duration::from_secs(2);
    while hdr.svc_state_load_u32(GH_STREAM_STATE_HOST_CONN_OFF, Ordering::Acquire) != expected {
        assert!(Instant::now() < deadline, "timed out waiting for host_connected={expected}");
        thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn a_tx_wakeup_covers_the_whole_burst_even_when_the_socket_fills() {
    let dir = ScratchDir::new("tx");
    let svc = StreamService::prepare(&dir.0, Arc::new(HostCallbacks::default())).unwrap();
    let (writer, _reader) = UnixStream::pair().unwrap();
    writer.set_nonblocking(true).unwrap();
    let kq = Poller::new().unwrap();
    let listener = UnixStreamListener::bind(dir.0.join("test.sock")).unwrap();
    let mut bc = BridgedChannel {
        ch: GH_STREAM_CH_AGENT,
        layout: STREAM_CHANNEL_LAYOUTS[GH_STREAM_CH_AGENT as usize],
        listener: AcceptListener::new(listener, TAG_LISTENER_BASE),
        client: Some(writer.into()),
        read_paused: false,
        write_armed: false,
        tx_tail: 0,
        rx_head: 0,
        tx_cons_batches: 0,
        tx_cons_irqs: 0,
        rx_prod_kicks: 0,
        rx_prod_full: 0,
        rx_cons_irqs: 0,
    };
    let seen = Arc::new(Mutex::new(Vec::new()));
    let tails = Arc::clone(&seen);
    let shm = Arc::clone(&svc.shm);
    let off = GH_STREAM_AGENT_TX_OFFSET as usize;
    let callbacks = HostCallbacks {
        raise_msix: crate::RaiseMsixHandler::Rust(Arc::new(move |_| {
            tails.lock().unwrap().push(shm.ring_hdr_at(off).tail.load(Ordering::Acquire));
        })),
        ..HostCallbacks::default()
    };
    let hdr = svc.shm.ring_hdr_at(off);
    for bytes in [32, GH_STREAM_AGENT_TX_DATA_SIZE] {
        let start = bc.tx_tail;
        hdr.head.store(start + u64::from(bytes), Ordering::Release);
        dekker_mark_sleeping(&hdr.prod_sleeping);
        pump_tx(&kq, &mut bc, &svc.epochs, &svc.shm, &mut [0; 8], &callbacks);
        assert!(bc.tx_tail > start + 8);
        assert_eq!(*seen.lock().unwrap(), [bc.tx_tail]);
        seen.lock().unwrap().clear();
        assert_eq!(bc.write_armed, bc.tx_tail < start + u64::from(bytes));
    }
}

#[test]
fn reset_finishes_on_the_caller_when_the_worker_stops_during_the_wait() {
    let dir = ScratchDir::new("stopped");
    let svc = StreamService::prepare(&dir.0, Arc::new(HostCallbacks::default())).unwrap();
    let hdr = svc.shm.ring_hdr_at(GH_STREAM_DROP_RX_OFFSET as usize);
    hdr.head.store(42, Ordering::Release);
    hdr.tail.store(17, Ordering::Release);
    let epoch = hdr.epoch.load(Ordering::Acquire);
    svc.kick_doorbell(0);

    // Stand in for a worker that gets TAG_STOP and TAG_RESET in the same batch.
    thread::scope(|scope| {
        let waiter = scope.spawn(|| svc.request_stream_reset(RESET_SYNC_TIMEOUT));
        let poller = Poller::new().unwrap();
        poller.add_read(svc.reset_pipe.read_fd(), TAG_RESET).unwrap();
        let mut events = [crate::os_poll::Event::default(); 2];
        assert_eq!(poller.wait(&mut events, Some(RESET_SYNC_TIMEOUT)).unwrap(), 1);
        let mut st = svc.reset_sync.0.lock().unwrap();
        assert_eq!((st.requested, st.completed), (1, 0));
        st.stopped = true;
        svc.reset_sync.1.notify_all();
        drop(st);
        waiter.join().unwrap();
    });
    assert_eq!(svc.reset_sync.0.lock().unwrap().completed, 1);
    assert_eq!(hdr.head.load(Ordering::Acquire), 0);
    assert_eq!(hdr.tail.load(Ordering::Acquire), 0);
    assert_ne!(hdr.epoch.load(Ordering::Acquire), epoch);
    assert!(!svc.doorbells[0].as_ref().unwrap().drain());
}

#[test]
fn a_late_worker_skips_cancelled_reset_and_honours_the_next_one() {
    let dir = ScratchDir::new("cancelled");
    let svc = StreamService::prepare(&dir.0, Arc::new(HostCallbacks::default())).unwrap();
    // Delay the real worker until the request has timed out and new data is present.
    svc.request_stream_reset(Duration::ZERO);
    assert_eq!(svc.reset_sync.0.lock().unwrap().cancelled_up_to, 1);
    let hdr = svc.shm.ring_hdr_at(GH_STREAM_DROP_RX_OFFSET as usize);
    let epoch = hdr.epoch.load(Ordering::Acquire);
    hdr.head.store(42, Ordering::Release);
    svc.start_workers().unwrap();
    let _client = UnixStream::connect(dir.0.join(GH_STREAM_AGENT_SOCK)).unwrap();
    let agent = svc.shm.ring_hdr_at(GH_STREAM_AGENT_RX_OFFSET as usize);
    wait_host_conn(agent, 1);
    assert_eq!(hdr.head.load(Ordering::Acquire), 42);
    assert_eq!(hdr.epoch.load(Ordering::Acquire), epoch);
    assert_eq!(svc.reset_sync.0.lock().unwrap().completed, 0);

    svc.reset();
    assert_eq!(svc.reset_sync.0.lock().unwrap().completed, 2);
    assert_eq!(hdr.head.load(Ordering::Acquire), 0);
    assert_ne!(hdr.epoch.load(Ordering::Acquire), epoch);
    wait_host_conn(agent, 0);
}

#[test]
fn reset_clears_bridged_worker_cursors_and_resumes_tx_rx_after_guest_cursor_zero() {
    let dir = ScratchDir::new("reset");
    let svc = Arc::new(StreamService::prepare(&dir.0, Arc::new(HostCallbacks::default())).unwrap());
    svc.start_workers().unwrap();

    let tx_off = GH_STREAM_AGENT_TX_OFFSET as usize;
    let rx_off = GH_STREAM_AGENT_RX_OFFSET as usize;
    let tx_cap = GH_STREAM_AGENT_TX_DATA_SIZE as usize;
    let rx_cap = GH_STREAM_AGENT_RX_DATA_SIZE as usize;
    let tx_q = GH_STREAM_CH_AGENT * 2;
    let rx_q = GH_STREAM_CH_AGENT * 2 + 1;
    let tx_hdr = svc.shm.ring_hdr_at(tx_off);
    let rx_hdr = svc.shm.ring_hdr_at(rx_off);

    // Connect host client 1 and transfer >1x ring capacity in both directions so
    // worker-private `tx_tail` and `rx_head` both exceed ring capacity before reset.
    let sock_path = dir.0.join(GH_STREAM_AGENT_SOCK);
    let mut client1 = UnixStream::connect(&sock_path).unwrap();
    client1.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    client1.set_write_timeout(Some(Duration::from_secs(5))).unwrap();
    wait_host_conn(tx_hdr, 1);

    let pre_tx: Vec<u8> = (0..(tx_cap + 64 * 1024)).map(|i| (i as u8).wrapping_mul(13)).collect();
    let pre_rx: Vec<u8> = (0..(rx_cap + 64 * 1024)).map(|i| (i as u8).wrapping_mul(29)).collect();

    let mut c1_reader = client1.try_clone().unwrap();
    let pre_tx_expected = pre_tx.clone();
    let host_read_thr = thread::spawn(move || {
        let mut got = vec![0u8; pre_tx_expected.len()];
        c1_reader.read_exact(&mut got).unwrap();
        assert_eq!(got, pre_tx_expected);
    });
    let pre_rx_send = pre_rx.clone();
    let mut c1_writer = client1.try_clone().unwrap();
    let host_write_thr = thread::spawn(move || {
        c1_writer.write_all(&pre_rx_send).unwrap();
    });

    let svc_tx = Arc::clone(&svc);
    let guest_tx_thr = thread::spawn(move || {
        guest_write_all(&svc_tx.shm, tx_off, tx_cap, &pre_tx, || svc_tx.kick_doorbell(tx_q));
    });
    let got_pre_rx = guest_read_exact(&svc.shm, rx_off, rx_cap, pre_rx.len(), || svc.kick_doorbell(rx_q));
    assert_eq!(got_pre_rx, pre_rx);
    guest_tx_thr.join().unwrap();
    host_read_thr.join().unwrap();
    host_write_thr.join().unwrap();

    // Fill RX ring without guest draining to also engage `read_paused = true` on the worker.
    let fill_rx = vec![0x5Au8; rx_cap];
    let mut c1_fill = client1.try_clone().unwrap();
    let fill_thr = thread::spawn(move || {
        let _ = c1_fill.write_all(&fill_rx);
    });
    let pause_deadline = Instant::now() + Duration::from_secs(2);
    while rx_hdr.prod_sleeping.load(Ordering::Acquire) == 0 {
        assert!(Instant::now() < pause_deadline, "RX ring did not enter read_paused before reset");
        thread::sleep(Duration::from_millis(2));
    }

    let epoch_before = tx_hdr.epoch.load(Ordering::Acquire);
    svc.reset();
    fill_thr.join().unwrap();

    // Immediately after reset(), epochs must be bumped, SHM cursors zeroed, bridged
    // HOST_CONN cleared (while direct-SHM drop stays connected), and old client closed.
    assert!(tx_hdr.epoch.load(Ordering::Acquire) > epoch_before);
    assert!(rx_hdr.epoch.load(Ordering::Acquire) > epoch_before);
    assert_eq!(tx_hdr.head.load(Ordering::Acquire), 0);
    assert_eq!(tx_hdr.tail.load(Ordering::Acquire), 0);
    assert_eq!(rx_hdr.head.load(Ordering::Acquire), 0);
    assert_eq!(rx_hdr.tail.load(Ordering::Acquire), 0);
    assert_eq!(tx_hdr.svc_state_load_u32(GH_STREAM_STATE_HOST_CONN_OFF, Ordering::Acquire), 0);
    assert_eq!(rx_hdr.svc_state_load_u32(GH_STREAM_STATE_HOST_CONN_OFF, Ordering::Acquire), 0);
    assert_eq!(
        svc.shm
            .ring_hdr_at(GH_STREAM_DROP_TX_OFFSET as usize)
            .svc_state_load_u32(GH_STREAM_STATE_HOST_CONN_OFF, Ordering::Acquire),
        1
    );
    assert_eq!(
        svc.shm
            .ring_hdr_at(GH_STREAM_DROP_RX_OFFSET as usize)
            .svc_state_load_u32(GH_STREAM_STATE_HOST_CONN_OFF, Ordering::Acquire),
        1
    );

    let mut eof_buf = [0u8; 16];
    let eof_read = client1.read(&mut eof_buf);
    assert!(matches!(eof_read, Ok(0) | Err(_)), "stale client must be disconnected on reset: {eof_read:?}");
    drop(client1);

    // Simulate rebooted guest resetting its ring cursors to 0, then reconnect host client 2.
    tx_hdr.head.store(0, Ordering::Release);
    tx_hdr.tail.store(0, Ordering::Release);
    rx_hdr.head.store(0, Ordering::Release);
    rx_hdr.tail.store(0, Ordering::Release);

    let mut client2 = UnixStream::connect(&sock_path).unwrap();
    client2.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    client2.set_write_timeout(Some(Duration::from_secs(5))).unwrap();
    wait_host_conn(tx_hdr, 1);

    let post_tx: Vec<u8> = (0..64 * 1024).map(|i| (i as u8).wrapping_add(0x41)).collect();
    let post_rx: Vec<u8> = (0..64 * 1024).map(|i| (i as u8).wrapping_add(0x99)).collect();

    guest_write_all(&svc.shm, tx_off, tx_cap, &post_tx, || svc.kick_doorbell(tx_q));
    let mut host_got = vec![0u8; post_tx.len()];
    client2.read_exact(&mut host_got).unwrap();
    assert_eq!(host_got, post_tx);

    client2.write_all(&post_rx).unwrap();
    let guest_got = guest_read_exact(&svc.shm, rx_off, rx_cap, post_rx.len(), || svc.kick_doorbell(rx_q));
    assert_eq!(guest_got, post_rx);
}
