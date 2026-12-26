// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Concurrency, ordering, budget-limit, and hostile-server tests for the pipelined NBD transport.

use std::collections::HashSet;
use std::net::Shutdown;
use std::sync::Barrier;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use super::*;

pub(super) struct ParsedReq {
    pub(super) kind: u16,
    pub(super) cookie: u64,
    pub(super) offset: u64,
    pub(super) length: u32,
    pub(super) payload: Vec<u8>,
}

pub(super) fn read_req(stream: &mut UnixStream) -> Option<ParsedReq> {
    let mut req = [0u8; 28];
    if !mock_read_exact(stream, &mut req) {
        return None;
    }
    assert_eq!(u32::from_be_bytes(req[0..4].try_into().unwrap()), REQUEST_MAGIC);
    let kind = u16::from_be_bytes(req[6..8].try_into().unwrap());
    let cookie = u64::from_be_bytes(req[8..16].try_into().unwrap());
    let offset = u64::from_be_bytes(req[16..24].try_into().unwrap());
    let length = u32::from_be_bytes(req[24..28].try_into().unwrap());
    let mut payload = Vec::new();
    if kind == CMD_WRITE {
        payload.resize(length as usize, 0);
        if !mock_read_exact(stream, &mut payload) {
            return None;
        }
    }
    Some(ParsedReq { kind, cookie, offset, length, payload })
}

pub(super) fn send_reply(stream: &mut UnixStream, code: u32, cookie: u64, body: &[u8]) -> bool {
    let mut msg = Vec::with_capacity(16 + body.len());
    msg.extend(SIMPLE_REPLY_MAGIC.to_be_bytes());
    msg.extend(code.to_be_bytes());
    msg.extend(cookie.to_be_bytes());
    msg.extend(body);
    stream.write_all(&msg).is_ok()
}

#[test]
fn out_of_order_replies_and_unique_cookies_deliver_exact_data_to_each_caller() {
    const WORKERS: usize = 16;
    const SECTOR: usize = 512;

    let (ours, mut theirs) = UnixStream::pair().unwrap();
    let srv = thread::spawn(move || {
        let mut disk = vec![0u8; WORKERS * SECTOR];
        let mut seen_cookies = HashSet::new();
        assert!(mock_handshake(&mut theirs, &MockExport { size: disk.len() as u64, ..Default::default() }));

        // Collect all 16 concurrent writes BEFORE replying to any of them (proves true pipelining),
        // then send their replies in reverse order.
        let mut writes = Vec::new();
        while writes.len() < WORKERS {
            let req = read_req(&mut theirs).expect("all concurrent writes arrive");
            assert_eq!(req.kind, CMD_WRITE);
            assert_ne!(req.cookie, 0, "cookies must be non-zero");
            assert!(seen_cookies.insert(req.cookie), "duplicate cookie {}", req.cookie);
            let at = req.offset as usize;
            disk[at..at + req.payload.len()].copy_from_slice(&req.payload);
            writes.push(req);
        }
        for req in writes.into_iter().rev() {
            assert!(send_reply(&mut theirs, 0, req.cookie, &[]));
        }

        // Now collect all 16 concurrent reads and reply in shuffled order (odds then evens reversed).
        let mut reads = Vec::new();
        while reads.len() < WORKERS {
            let req = read_req(&mut theirs).expect("all concurrent reads arrive");
            assert_eq!(req.kind, CMD_READ);
            assert!(seen_cookies.insert(req.cookie), "duplicate cookie {}", req.cookie);
            reads.push(req);
        }
        let mut order: Vec<usize> = (0..WORKERS).filter(|i| i % 2 == 1).collect();
        order.extend((0..WORKERS).filter(|i| i % 2 == 0).rev());
        for idx in order {
            let req = &reads[idx];
            let at = req.offset as usize;
            assert!(send_reply(&mut theirs, 0, req.cookie, &disk[at..at + req.length as usize]));
        }

        let disc = read_req(&mut theirs).expect("disconnect");
        assert_eq!(disc.kind, CMD_DISC);
    });

    let img = Arc::new(NbdBackend::connect_image(ours, "ooo".into(), false).unwrap());
    let start_w = Arc::new(Barrier::new(WORKERS));
    let start_r = Arc::new(Barrier::new(WORKERS));
    thread::scope(|scope| {
        for i in 0..WORKERS {
            let (img, start_w, start_r) = (Arc::clone(&img), Arc::clone(&start_w), Arc::clone(&start_r));
            scope.spawn(move || {
                let offset = (i * SECTOR) as u64;
                let pattern: Vec<u8> = (0..SECTOR).map(|b| ((i * 31 + b) & 0xff) as u8).collect();
                start_w.wait();
                // SAFETY: `pattern` lives for the entire call.
                unsafe { img.writev(offset, &[(pattern.as_ptr(), pattern.len())]) }.unwrap();

                let mut back = vec![0u8; SECTOR];
                start_r.wait();
                // SAFETY: `back` is writable for `SECTOR` bytes.
                unsafe { img.readv(offset, &mut [(back.as_mut_ptr(), back.len())]) }.unwrap();
                assert_eq!(back, pattern, "worker {i} received wrong data");
            });
        }
    });
    drop(img);
    srv.join().unwrap();
}

#[test]
fn in_flight_request_count_and_byte_limits_are_enforced() {
    // Part A: cap concurrent request count at 4 while 12 callers submit concurrently.
    let (ours, mut theirs) = UnixStream::pair().unwrap();
    let max_active = Arc::new(AtomicUsize::new(0));
    let max_active_srv = Arc::clone(&max_active);
    let srv = thread::spawn(move || {
        assert!(mock_handshake(&mut theirs, &MockExport { size: 64 * 1024, ..Default::default() }));
        let mut active = Vec::new();
        let mut completed = 0usize;
        theirs.set_read_timeout(Some(Duration::from_millis(15))).unwrap();
        while completed < 12 {
            // Drain everything the client is allowed to send before answering one.
            let mut req_buf = [0u8; 28];
            match theirs.read_exact(&mut req_buf) {
                Ok(()) => {
                    let cookie = u64::from_be_bytes(req_buf[8..16].try_into().unwrap());
                    let length = u32::from_be_bytes(req_buf[24..28].try_into().unwrap());
                    active.push((cookie, length));
                    max_active_srv.fetch_max(active.len(), Ordering::SeqCst);
                }
                Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => {
                    if let Some((cookie, length)) = active.pop() {
                        assert!(send_reply(&mut theirs, 0, cookie, &vec![0x42; length as usize]));
                        completed += 1;
                    }
                }
                Err(e) => panic!("unexpected read error: {e}"),
            }
        }
        theirs.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let _ = read_req(&mut theirs);
    });

    let img = Arc::new(
        NbdBackend::connect_with_options(
            ours,
            "cap-count".into(),
            NbdMode::Image { read_only: false },
            Duration::from_secs(2),
            4,
            64 * 1024,
        )
        .unwrap(),
    );
    let barrier = Arc::new(Barrier::new(12));
    thread::scope(|s| {
        for i in 0..12usize {
            let (img, barrier) = (Arc::clone(&img), Arc::clone(&barrier));
            s.spawn(move || {
                let mut buf = [0u8; 512];
                barrier.wait();
                // SAFETY: `buf` is writable for 512 bytes.
                unsafe { img.readv((i * 512) as u64, &mut [(buf.as_mut_ptr(), 512)]) }.unwrap();
                assert_eq!(buf, [0x42; 512]);
            });
        }
    });
    drop(img);
    srv.join().unwrap();
    let peak = max_active.load(Ordering::SeqCst);
    assert!((2..=4).contains(&peak), "expected peak in-flight count in 2..=4, got {peak}");

    // Part B: cap combined in-flight bytes at 8 KiB while 6 callers read 4 KiB each (max 2 live).
    let (ours, mut theirs) = UnixStream::pair().unwrap();
    let max_bytes_seen = Arc::new(AtomicUsize::new(0));
    let max_bytes_srv = Arc::clone(&max_bytes_seen);
    let srv = thread::spawn(move || {
        assert!(mock_handshake(&mut theirs, &MockExport { size: 64 * 1024, ..Default::default() }));
        let mut active: Vec<(u64, usize)> = Vec::new();
        let mut completed = 0usize;
        theirs.set_read_timeout(Some(Duration::from_millis(15))).unwrap();
        while completed < 6 {
            let mut req_buf = [0u8; 28];
            match theirs.read_exact(&mut req_buf) {
                Ok(()) => {
                    let cookie = u64::from_be_bytes(req_buf[8..16].try_into().unwrap());
                    let length = u32::from_be_bytes(req_buf[24..28].try_into().unwrap()) as usize;
                    active.push((cookie, length));
                    let sum: usize = active.iter().map(|(_, l)| *l).sum();
                    max_bytes_srv.fetch_max(sum, Ordering::SeqCst);
                }
                Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => {
                    if let Some((cookie, length)) = active.pop() {
                        assert!(send_reply(&mut theirs, 0, cookie, &vec![0x24; length]));
                        completed += 1;
                    }
                }
                Err(e) => panic!("unexpected read error: {e}"),
            }
        }
        theirs.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let _ = read_req(&mut theirs);
    });

    let img = Arc::new(
        NbdBackend::connect_with_options(
            ours,
            "cap-bytes".into(),
            NbdMode::Image { read_only: false },
            Duration::from_secs(2),
            64,
            8192,
        )
        .unwrap(),
    );
    let barrier = Arc::new(Barrier::new(6));
    thread::scope(|s| {
        for i in 0..6usize {
            let (img, barrier) = (Arc::clone(&img), Arc::clone(&barrier));
            s.spawn(move || {
                let mut buf = [0u8; 4096];
                barrier.wait();
                // SAFETY: `buf` is writable for 4096 bytes.
                unsafe { img.readv((i * 4096) as u64, &mut [(buf.as_mut_ptr(), 4096)]) }.unwrap();
                assert_eq!(buf, [0x24; 4096]);
            });
        }
    });
    drop(img);
    srv.join().unwrap();
    let peak_bytes = max_bytes_seen.load(Ordering::SeqCst);
    assert!(peak_bytes <= 8192, "peak in-flight bytes {peak_bytes} exceeded 8192");
    assert_eq!(peak_bytes, 8192, "expected 2 x 4096 bytes in flight concurrently");
}

#[test]
fn flush_does_not_block_on_unrelated_writes_while_split_writes_finish_before_fua_flush() {
    // 1. CMD_FLUSH is sent immediately even while an unrelated write is still held by the server.
    let (ours, mut theirs) = UnixStream::pair().unwrap();
    let write_arrived = Arc::new(ReleaseGate::default());
    let write_arrived_srv = Arc::clone(&write_arrived);
    let srv = thread::spawn(move || {
        assert!(mock_handshake(&mut theirs, &MockExport { size: 64 * 1024, ..Default::default() }));
        let w = read_req(&mut theirs).unwrap();
        assert_eq!(w.kind, CMD_WRITE);
        write_arrived_srv.release();

        // CMD_FLUSH must arrive promptly without waiting for `w` to be answered.
        theirs.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let fl = read_req(&mut theirs).expect("CMD_FLUSH sent while unrelated write is in flight");
        assert_eq!(fl.kind, CMD_FLUSH);
        assert!(send_reply(&mut theirs, 0, fl.cookie, &[]));
        assert!(send_reply(&mut theirs, 0, w.cookie, &[]));
        let _ = read_req(&mut theirs);
    });

    let img = Arc::new(NbdBackend::connect_image(ours, "no-drain".into(), false).unwrap());
    thread::scope(|s| {
        let img_w = Arc::clone(&img);
        let tw = s.spawn(move || {
            let b = [1u8; 512];
            // SAFETY: `b` is readable for 512 bytes.
            unsafe { img_w.writev(0, &[(b.as_ptr(), 512)]) }.unwrap();
        });
        write_arrived.wait();
        let started = Instant::now();
        img.flush().unwrap();
        assert!(started.elapsed() < Duration::from_secs(1), "flush stalled behind unrelated write");
        tw.join().unwrap();
    });
    drop(img);
    srv.join().unwrap();

    // 2. A split multi-chunk write does not return (and a following FUA flush is not sent) until
    //    the server has replied to every chunk.
    let (ours, mut theirs) = UnixStream::pair().unwrap();
    let last_chunk_held = Arc::new(ReleaseGate::default());
    let last_chunk_held_srv = Arc::clone(&last_chunk_held);
    let release_last = Arc::new(ReleaseGate::default());
    let release_last_srv = Arc::clone(&release_last);
    let srv = thread::spawn(move || {
        let export = MockExport { size: 64 * 1024, max_block: 2048, ..Default::default() };
        assert!(mock_handshake(&mut theirs, &export));
        let c1 = read_req(&mut theirs).unwrap();
        assert_eq!((c1.kind, c1.offset, c1.length), (CMD_WRITE, 0, 2048));
        assert!(send_reply(&mut theirs, 0, c1.cookie, &[]));

        let c2 = read_req(&mut theirs).unwrap();
        assert_eq!((c2.kind, c2.offset, c2.length), (CMD_WRITE, 2048, 2048));
        last_chunk_held_srv.release();
        release_last_srv.wait();
        assert!(send_reply(&mut theirs, 0, c2.cookie, &[]));

        let fl = read_req(&mut theirs).unwrap();
        assert_eq!(fl.kind, CMD_FLUSH);
        assert!(send_reply(&mut theirs, 0, fl.cookie, &[]));
        let _ = read_req(&mut theirs);
    });

    let img = Arc::new(NbdBackend::connect_image(ours, "split-order".into(), false).unwrap());
    let write_done = Arc::new(AtomicBool::new(false));
    thread::scope(|s| {
        let (img_w, done_w) = (Arc::clone(&img), Arc::clone(&write_done));
        let tw = s.spawn(move || {
            let payload = [0xab; 4096];
            // SAFETY: `payload` is readable for 4096 bytes.
            unsafe { img_w.writev(0, &[(payload.as_ptr(), payload.len())]) }.unwrap();
            done_w.store(true, Ordering::Release);
            // Models a controller's FUA flush immediately following `writev`.
            img_w.flush().unwrap();
        });
        last_chunk_held.wait();
        thread::sleep(Duration::from_millis(30));
        assert!(!write_done.load(Ordering::Acquire), "split write returned before final chunk reply");
        release_last.release();
        tw.join().unwrap();
        assert!(write_done.load(Ordering::Acquire));
    });
    drop(img);
    srv.join().unwrap();
}

#[test]
fn hostile_server_wrong_cookie_duplicate_cookie_and_bad_magic_never_hang_or_corrupt() {
    #[derive(Clone, Copy)]
    enum Attack {
        WrongCookie,
        DuplicateCookie,
        BadMagic,
    }
    for attack in [Attack::WrongCookie, Attack::DuplicateCookie, Attack::BadMagic] {
        let (ours, mut theirs) = UnixStream::pair().unwrap();
        let srv = thread::spawn(move || {
            assert!(mock_handshake(&mut theirs, &MockExport { size: 64 * 1024, ..Default::default() }));
            let r1 = read_req(&mut theirs).unwrap();
            let r2 = read_req(&mut theirs).unwrap();
            match attack {
                Attack::WrongCookie => {
                    let _ = send_reply(&mut theirs, 0, 0xdead_beef_cafe, &[0x11; 512]);
                }
                Attack::DuplicateCookie => {
                    let _ = send_reply(&mut theirs, 0, r1.cookie, &[0xaa; 512]);
                    // Reply to r1 a second time instead of r2.
                    let _ = send_reply(&mut theirs, 0, r1.cookie, &[0xbb; 512]);
                }
                Attack::BadMagic => {
                    let mut bogus = [0u8; 16];
                    bogus[..4].copy_from_slice(&0x1234_5678u32.to_be_bytes());
                    bogus[8..16].copy_from_slice(&r2.cookie.to_be_bytes());
                    let _ = theirs.write_all(&bogus);
                }
            }
        });

        let img = Arc::new(
            NbdBackend::connect_with_options(
                ours,
                "hostile".into(),
                NbdMode::Image { read_only: false },
                Duration::from_secs(2),
                MAX_IN_FLIGHT_REQUESTS,
                MAX_IN_FLIGHT_BYTES,
            )
            .unwrap(),
        );
        let barrier = Arc::new(Barrier::new(2));
        let started = Instant::now();
        let outcomes = thread::scope(|s| {
            let mut handles = Vec::new();
            for i in 0..2usize {
                let (img, barrier) = (Arc::clone(&img), Arc::clone(&barrier));
                handles.push(s.spawn(move || {
                    let mut guarded = [0xccu8; 64 + 512 + 64];
                    barrier.wait();
                    // SAFETY: interior 512 bytes lie within `guarded`.
                    let res =
                        unsafe { img.readv((i * 512) as u64, &mut [(guarded[64..576].as_mut_ptr(), 512)]) };
                    assert!(guarded[..64].iter().all(|&b| b == 0xcc), "leading guard overwritten");
                    assert!(guarded[576..].iter().all(|&b| b == 0xcc), "trailing guard overwritten");
                    res
                }));
            }
            handles.into_iter().map(|h| h.join().unwrap()).collect::<Vec<_>>()
        });
        assert!(started.elapsed() < Duration::from_secs(1), "hostile reply stalled callers");
        match attack {
            Attack::WrongCookie | Attack::BadMagic => {
                assert!(outcomes.iter().all(Result::is_err), "all callers must fail");
            }
            Attack::DuplicateCookie => {
                // At least the second caller must fail; neither hangs and guards stay intact.
                assert!(outcomes.iter().any(Result::is_err), "duplicate cookie must fail");
            }
        }
        assert_eq!(img.flush().unwrap_err().kind(), io::ErrorKind::BrokenPipe);
        drop(img);
        srv.join().unwrap();
    }
}

#[test]
fn hostile_server_excess_bytes_never_overwrite_memory_and_poison_session() {
    // 1. Server sends 512 + 1024 extra bytes for a 512-byte read.
    let (ours, mut theirs) = UnixStream::pair().unwrap();
    let srv = thread::spawn(move || {
        assert!(mock_handshake(&mut theirs, &MockExport { size: 64 * 1024, ..Default::default() }));
        let req = read_req(&mut theirs).unwrap();
        let mut oversized = vec![0x99u8; 512 + 1024];
        oversized[..512].fill(0x55);
        let _ = send_reply(&mut theirs, 0, req.cookie, &oversized);
    });
    let img = NbdBackend::connect_image(ours, "excess-rd".into(), false).unwrap();
    let mut guarded = [0xeeu8; 128 + 512 + 128];
    // SAFETY: middle 512 bytes are valid writable memory inside `guarded`.
    let res = unsafe { img.readv(0, &mut [(guarded[128..640].as_mut_ptr(), 512)]) };
    assert!(guarded[..128].iter().all(|&b| b == 0xee), "leading canary untouched");
    assert!(guarded[640..].iter().all(|&b| b == 0xee), "trailing canary untouched");
    assert!(res.is_err(), "oversized reply must be rejected");
    assert_eq!(img.flush().unwrap_err().kind(), io::ErrorKind::BrokenPipe);
    drop(img);
    srv.join().unwrap();

    // 2. Server sends unexpected payload bytes after a WRITE reply.
    let (ours, mut theirs) = UnixStream::pair().unwrap();
    let srv = thread::spawn(move || {
        assert!(mock_handshake(&mut theirs, &MockExport { size: 64 * 1024, ..Default::default() }));
        let req = read_req(&mut theirs).unwrap();
        let _ = send_reply(&mut theirs, 0, req.cookie, &[0xfa; 64]);
    });
    let img = NbdBackend::connect_image(ours, "excess-wr".into(), false).unwrap();
    let data = [0x11u8; 512];
    // SAFETY: `data` is readable for 512 bytes.
    assert!(unsafe { img.writev(0, &[(data.as_ptr(), 512)]) }.is_err());
    assert_eq!(img.flush().unwrap_err().kind(), io::ErrorKind::BrokenPipe);
    drop(img);
    srv.join().unwrap();

    // 3. Server appends bogus payload bytes after a failed READ (code = EIO).
    let (ours, mut theirs) = UnixStream::pair().unwrap();
    let srv = thread::spawn(move || {
        assert!(mock_handshake(&mut theirs, &MockExport { size: 64 * 1024, ..Default::default() }));
        let req = read_req(&mut theirs).unwrap();
        let _ = send_reply(&mut theirs, EIO, req.cookie, &[0xab; 512]);
    });
    let img = NbdBackend::connect_image(ours, "excess-err".into(), false).unwrap();
    let mut back = [0xeeu8; 512];
    // SAFETY: `back` is writable for 512 bytes.
    assert!(unsafe { img.readv(0, &mut [(back.as_mut_ptr(), 512)]) }.is_err());
    assert!(back.iter().all(|&b| b == 0xee), "failed read must not touch destination buffer");
    assert_eq!(img.flush().unwrap_err().kind(), io::ErrorKind::BrokenPipe);
    drop(img);
    srv.join().unwrap();
}

#[test]
fn socket_drop_mid_batch_fails_all_pending_writes_without_retry() {
    const WORKERS: usize = 4;
    let (ours, mut theirs) = UnixStream::pair().unwrap();
    let writes_seen = Arc::new(AtomicUsize::new(0));
    let writes_seen_srv = Arc::clone(&writes_seen);
    let srv = thread::spawn(move || {
        assert!(mock_handshake(&mut theirs, &MockExport { size: 64 * 1024, ..Default::default() }));
        for _ in 0..WORKERS {
            let req = read_req(&mut theirs).unwrap();
            assert_eq!(req.kind, CMD_WRITE);
            writes_seen_srv.fetch_add(1, Ordering::SeqCst);
        }
        // Crash after absorbing all 4 writes before replying to any of them.
        let _ = theirs.shutdown(Shutdown::Both);
    });

    let img = Arc::new(NbdBackend::connect_image(ours, "crash-batch".into(), false).unwrap());
    let barrier = Arc::new(Barrier::new(WORKERS));
    let results = thread::scope(|s| {
        let mut handles = Vec::new();
        for i in 0..WORKERS {
            let (img, barrier) = (Arc::clone(&img), Arc::clone(&barrier));
            handles.push(s.spawn(move || {
                let data = [i as u8; 512];
                barrier.wait();
                // SAFETY: `data` is readable for 512 bytes.
                unsafe { img.writev((i * 512) as u64, &[(data.as_ptr(), 512)]) }
            }));
        }
        handles.into_iter().map(|h| h.join().unwrap()).collect::<Vec<_>>()
    });
    assert!(results.iter().all(Result::is_err), "every pending write must fail");
    assert_eq!(writes_seen.load(Ordering::SeqCst), WORKERS, "no write may be retried");
    assert_eq!(img.flush().unwrap_err().kind(), io::ErrorKind::BrokenPipe);
    drop(img);
    srv.join().unwrap();
}

#[test]
fn image_connect_is_lazy_and_partitions_stay_serial() {
    let (_disk, part, srv_part) = served(512);
    assert!(matches!(part.session, Session::Serial(_)));
    drop(part);
    assert_eq!(srv_part.join().unwrap(), Ended::Done);

    let (ours, _stats, srv_img) = start_mock_image_server(MockExport::default(), vec![0; 64 * 1024]);
    let img = NbdBackend::connect_image(ours, "lazy".into(), false).unwrap();
    assert!(matches!(img.session, Session::Pipelined(_)));
    assert!(
        !img.session.is_reader_started_for_test(),
        "connect_image must not spawn threads before enter_strict"
    );
    img.flush().unwrap();
    assert!(img.session.is_reader_started_for_test(), "reader starts lazily on first I/O");
    drop(img);
    let _ = srv_img.join();
}

#[test]
fn a_failed_concurrent_flush_marks_lost_for_a_back_to_back_succeeding_flush() {
    let (ours, mut theirs) = UnixStream::pair().unwrap();
    let srv = thread::spawn(move || {
        assert!(mock_handshake(&mut theirs, &MockExport { size: 64 * 1024, ..Default::default() }));
        let f1 = read_req(&mut theirs).unwrap();
        let f2 = read_req(&mut theirs).unwrap();
        assert_eq!((f1.kind, f2.kind), (CMD_FLUSH, CMD_FLUSH));
        // Fail the first flush, then immediately reply OK to the second in the same burst.
        assert!(send_reply(&mut theirs, EIO, f1.cookie, &[]));
        assert!(send_reply(&mut theirs, 0, f2.cookie, &[]));
        let _ = read_req(&mut theirs);
    });

    let img = Arc::new(NbdBackend::connect_image(ours, "race-flush".into(), false).unwrap());
    let start = Arc::new(Barrier::new(2));
    let (r1, r2) = thread::scope(|s| {
        let (img1, start1) = (Arc::clone(&img), Arc::clone(&start));
        let t1 = s.spawn(move || {
            start1.wait();
            img1.flush()
        });
        let (img2, start2) = (Arc::clone(&img), Arc::clone(&start));
        let t2 = s.spawn(move || {
            start2.wait();
            img2.flush()
        });
        (t1.join().unwrap(), t2.join().unwrap())
    });
    assert!(r1.is_err() && r2.is_err(), "both flushes must report failure: {r1:?} {r2:?}");
    drop(img);
    srv.join().unwrap();
}
