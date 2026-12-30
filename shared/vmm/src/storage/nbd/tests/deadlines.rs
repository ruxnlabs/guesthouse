// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Deadline, stall-recovery, full-socket drop, and reader-panic guard tests for the NBD backend.

use std::os::fd::AsRawFd;
use std::sync::Barrier;
use std::time::Instant;

use super::pipeline::{read_req, send_reply};
use super::*;
use crate::storage::last_saves::tests::a_dead_disk_is_given_up_and_a_slow_one_is_saved;
use crate::storage::patience::Aside;

/// Fills a Unix socket's kernel send buffer without touching `O_NONBLOCK` on the open file
/// description so a subsequent `Drop` must contend with a full buffer.
fn fill_send_buffer(fd: std::os::fd::RawFd) {
    let chunk = [0x42u8; 4096];
    let flags = libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL;
    loop {
        // SAFETY: `chunk` is readable for its length and `fd` is a live socket descriptor.
        let rc = unsafe { libc::send(fd, chunk.as_ptr().cast(), chunk.len(), flags) };
        if rc <= 0 {
            break;
        }
    }
}

fn shrink_socket_buffers(a: &UnixStream, b: &UnixStream) {
    let small: libc::c_int = 4096;
    for (fd, opt) in [(a.as_raw_fd(), libc::SO_SNDBUF), (b.as_raw_fd(), libc::SO_RCVBUF)] {
        // SAFETY: `small` is a valid `c_int` option value for `SO_SNDBUF`/`SO_RCVBUF`.
        unsafe {
            libc::setsockopt(
                fd,
                libc::SOL_SOCKET,
                opt,
                (&raw const small).cast(),
                std::mem::size_of_val(&small) as libc::socklen_t,
            );
        }
    }
}

#[test]
fn handshake_deadlines_non_socket_rejection_and_drop_on_full_socket_are_bounded() {
    let short = Duration::from_millis(120);

    // 1. Silent handshake times out within `handshake_wait`.
    let (ours, _silent) = UnixStream::pair().unwrap();
    let started = Instant::now();
    let err = NbdBackend::connect_with_options(
        ours,
        "hang".into(),
        NbdMode::Image { read_only: false },
        short,
        MAX_IN_FLIGHT_REQUESTS,
        MAX_IN_FLIGHT_BYTES,
    )
    .err()
    .unwrap();
    assert_eq!(err.kind(), io::ErrorKind::TimedOut);
    assert!(started.elapsed() < Duration::from_secs(2), "handshake took {:?}", started.elapsed());

    // 2. Slowloris handshake dripping 1 byte every 35 ms cannot stretch the 120 ms deadline.
    let (ours, mut theirs) = UnixStream::pair().unwrap();
    let srv = thread::spawn(move || {
        for byte in NBDMAGIC.to_be_bytes() {
            if theirs.write_all(&[byte]).is_err() {
                break;
            }
            thread::sleep(Duration::from_millis(35));
        }
    });
    let started = Instant::now();
    let err = NbdBackend::connect_with_options(
        ours,
        "drip-hs".into(),
        NbdMode::Image { read_only: false },
        short,
        MAX_IN_FLIGHT_REQUESTS,
        MAX_IN_FLIGHT_BYTES,
    )
    .err()
    .unwrap();
    assert_eq!(err.kind(), io::ErrorKind::TimedOut);
    assert!(started.elapsed() < Duration::from_secs(2), "slow handshake took {:?}", started.elapsed());
    srv.join().unwrap();

    // 3. Non-socket descriptor is refused immediately.
    let file = tempfile::tempfile().unwrap();
    let fd = std::os::fd::IntoRawFd::into_raw_fd(file);
    // SAFETY: `fd` is an owned descriptor solely for testing rejection of non-sockets.
    let bogus = unsafe { std::os::fd::FromRawFd::from_raw_fd(fd) };
    assert!(NbdBackend::connect_image(bogus, "file".into(), false).is_err());

    // 4. Dropping either an image or a partitions backend whose server stopped reading and whose
    //    socket buffer is completely full never hangs past `DISC_WAIT`.
    for mode in [NbdMode::Image { read_only: false }, NbdMode::Partitions] {
        let gate = Arc::new(ReleaseGate::default());
        let gate_srv = Arc::clone(&gate);
        let (ours, mut theirs) = UnixStream::pair().unwrap();
        shrink_socket_buffers(&ours, &theirs);
        let filler = ours.try_clone().unwrap();
        let export = MockExport { min_block: 512, ..Default::default() };
        let srv = thread::spawn(move || {
            if !mock_handshake(&mut theirs, &export) {
                return;
            }
            // Answer one flush so the image reader thread is running, then stop reading forever.
            if let Some(req) = read_req(&mut theirs) {
                let _ = send_reply(&mut theirs, 0, req.cookie, &[]);
                gate_srv.wait();
            }
        });
        let backend = NbdBackend::connect_with_options(
            ours,
            "full-drop".into(),
            mode,
            Duration::from_secs(2),
            MAX_IN_FLIGHT_REQUESTS,
            MAX_IN_FLIGHT_BYTES,
        )
        .unwrap();
        backend.flush().unwrap();
        fill_send_buffer(filler.as_raw_fd());

        let drop_start = Instant::now();
        drop(backend);
        assert!(
            drop_start.elapsed() < Duration::from_secs(1),
            "drop on full socket ({mode:?}) took {:?}",
            drop_start.elapsed()
        );
        drop(filler);
        gate.release();
        srv.join().unwrap();
    }
}

#[test]
fn stalled_requests_wait_for_server_recovery_while_pause_and_last_saves_keep_their_own_limits() {
    // 1. A temporary server stall longer than handshake_wait (and longer than an Aside pause wait)
    //    does NOT kill the disk: once the server resumes, the request succeeds and the disk stays alive.
    let gate = Arc::new(ReleaseGate::default());
    let gate_srv = Arc::clone(&gate);
    let arrived = Arc::new(ReleaseGate::default());
    let arrived_srv = Arc::clone(&arrived);
    let (ours, mut theirs) = UnixStream::pair().unwrap();
    let srv = thread::spawn(move || {
        assert!(mock_handshake(&mut theirs, &MockExport { size: 64 * 1024, ..Default::default() }));
        let req1 = read_req(&mut theirs).unwrap();
        assert_eq!(req1.kind, CMD_FLUSH);
        arrived_srv.release();
        gate_srv.wait();
        assert!(send_reply(&mut theirs, 0, req1.cookie, &[]));

        // Disk must still be healthy afterwards for subsequent reads and flushes.
        let req2 = read_req(&mut theirs).unwrap();
        assert_eq!(req2.kind, CMD_READ);
        assert!(send_reply(&mut theirs, 0, req2.cookie, &vec![0x5c; req2.length as usize]));
        let _ = read_req(&mut theirs);
    });

    let img = Arc::new(
        NbdBackend::connect_with_options(
            ours,
            "stall-ok".into(),
            NbdMode::Image { read_only: false },
            Duration::from_millis(80),
            MAX_IN_FLIGHT_REQUESTS,
            MAX_IN_FLIGHT_BYTES,
        )
        .unwrap(),
    );
    let aside = Aside::default();
    let img_flush = Arc::clone(&img);
    let flush_result = Arc::new(Mutex::new(None));
    let flush_result_w = Arc::clone(&flush_result);
    aside.run("stall-pause", Duration::from_millis(120), move || {
        *flush_result_w.lock().unwrap() = Some(img_flush.flush());
    });
    arrived.wait();
    // Pause's own wait expired without killing the NBD session.
    assert!(!aside.wait(Duration::from_millis(100)));
    assert!(!img.session.is_dead_for_test(), "stall must not kill the NBD session");

    // Server resumes (like SIGCONT): the in-flight flush completes cleanly and the disk keeps working.
    gate.release();
    assert!(aside.wait(Duration::from_secs(2)), "flush completes after server resumes");
    assert!(flush_result.lock().unwrap().take().unwrap().is_ok());

    let mut back = [0u8; 512];
    // SAFETY: `back` is writable for 512 bytes.
    unsafe { img.readv(0, &mut [(back.as_mut_ptr(), 512)]) }.unwrap();
    assert_eq!(back, [0x5c; 512]);
    drop(img);
    srv.join().unwrap();

    // 2. A permanently hanging server at shutdown is given up by `LastSaves` within its own limit,
    //    without delaying healthy disks.
    let shut_gate = Arc::new(ReleaseGate::default());
    let shut_gate_srv = Arc::clone(&shut_gate);
    let (ours, mut theirs) = UnixStream::pair().unwrap();
    let srv = thread::spawn(move || {
        if !mock_handshake(&mut theirs, &MockExport { size: 64 * 1024, ..Default::default() }) {
            return;
        }
        if let Some(req) = read_req(&mut theirs) {
            shut_gate_srv.wait();
            let _ = send_reply(&mut theirs, 0, req.cookie, &[]);
        }
        let _ = read_req(&mut theirs);
    });
    let img = Arc::new(NbdBackend::connect_image(ours, "hung-end".into(), false).unwrap());
    let img_save = Arc::clone(&img);
    a_dead_disk_is_given_up_and_a_slow_one_is_saved(
        move || last_flush(img_save.as_ref()),
        move || shut_gate.release(),
    );
    drop(img);
    srv.join().unwrap();
}

#[test]
fn reader_thread_panic_fails_all_waiters_and_unblocks_full_socket_sender() {
    let both_arrived = Arc::new(ReleaseGate::default());
    let both_arrived_srv = Arc::clone(&both_arrived);
    let release_reply = Arc::new(ReleaseGate::default());
    let release_reply_srv = Arc::clone(&release_reply);
    let all_failed = Arc::new(ReleaseGate::default());
    let all_failed_srv = Arc::clone(&all_failed);

    let (ours, mut theirs) = UnixStream::pair().unwrap();
    shrink_socket_buffers(&ours, &theirs);
    let srv = thread::spawn(move || {
        assert!(mock_handshake(&mut theirs, &MockExport { size: 2 << 20, ..Default::default() }));
        let r1 = read_req(&mut theirs).unwrap();
        let r2 = read_req(&mut theirs).unwrap();
        assert_eq!((r1.kind, r2.kind), (CMD_READ, CMD_READ));
        both_arrived_srv.release();

        // Stop reading so worker 3 fills the socket send buffer and blocks in `poll(POLLOUT)`.
        release_reply_srv.wait();
        // Reply to r1; the reader pops r1 from `in_flight` and panics before completing it.
        let _ = send_reply(&mut theirs, 0, r1.cookie, &[0xaa; 512]);
        // Closing the socket would wake the callers too, and hide a guard that doesn't.
        all_failed_srv.wait();
    });

    // Slot cap = 3: workers 1 & 2 occupy 2 slots, worker 3 occupies slot 3 while blocked sending
    // 512 KiB into the full socket, and worker 4 blocks in `reserve()` waiting for a slot.
    let img = Arc::new(
        NbdBackend::connect_with_options(
            ours,
            "panic-guard".into(),
            NbdMode::Image { read_only: false },
            Duration::from_secs(2),
            3,
            1 << 20,
        )
        .unwrap(),
    );

    let started_pair = Arc::new(Barrier::new(2));
    let (r1, r2, r3, r4) = thread::scope(|s| {
        let (img1, bar1) = (Arc::clone(&img), Arc::clone(&started_pair));
        let t1 = s.spawn(move || {
            let mut buf = [0u8; 512];
            bar1.wait();
            // SAFETY: `buf` is writable for 512 bytes.
            unsafe { img1.readv(0, &mut [(buf.as_mut_ptr(), 512)]) }
        });
        let (img2, bar2) = (Arc::clone(&img), Arc::clone(&started_pair));
        let t2 = s.spawn(move || {
            let mut buf = [0u8; 512];
            bar2.wait();
            // SAFETY: `buf` is writable for 512 bytes.
            unsafe { img2.readv(512, &mut [(buf.as_mut_ptr(), 512)]) }
        });
        both_arrived.wait();

        let img3 = Arc::clone(&img);
        let t3 = s.spawn(move || {
            let big = vec![0x77u8; 512 * 1024];
            // SAFETY: `big` is readable for 512 KiB.
            unsafe { img3.writev(4096, &[(big.as_ptr(), big.len())]) }
        });
        let wait_slot = Instant::now();
        while img.session.in_flight_count_for_test() < 3 {
            assert!(wait_slot.elapsed() < Duration::from_secs(2), "worker 3 never reserved slot 3");
            thread::sleep(Duration::from_millis(1));
        }
        // Let worker 3 fill the socket send buffer and block in `poll(POLLOUT)`.
        thread::sleep(Duration::from_millis(30));

        let img4 = Arc::clone(&img);
        let t4 = s.spawn(move || {
            let mut buf = [0u8; 512];
            // SAFETY: `buf` is writable for 512 bytes.
            unsafe { img4.readv(1024, &mut [(buf.as_mut_ptr(), 512)]) }
        });
        thread::sleep(Duration::from_millis(30));

        let panic_at = Instant::now();
        img.session.panic_reader_on_next_reply_for_test();
        release_reply.release();

        let res = (t1.join().unwrap(), t2.join().unwrap(), t3.join().unwrap(), t4.join().unwrap());
        all_failed.release();
        assert!(panic_at.elapsed() < Duration::from_secs(2), "panic recovery took {:?}", panic_at.elapsed());
        res
    });

    assert!(r1.is_err(), "panicked in-flight caller must fail: {r1:?}");
    assert!(r2.is_err(), "sibling in-flight caller must fail: {r2:?}");
    assert!(r3.is_err(), "blocked full-socket sender must fail: {r3:?}");
    assert!(r4.is_err(), "reserve waiter must fail: {r4:?}");
    assert_eq!(img.flush().unwrap_err().kind(), io::ErrorKind::BrokenPipe);

    let drop_start = Instant::now();
    drop(img);
    assert!(
        drop_start.elapsed() < Duration::from_secs(1),
        "drop after panic took {:?}",
        drop_start.elapsed()
    );
    srv.join().unwrap();
}
