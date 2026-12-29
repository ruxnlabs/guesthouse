//! What a copy that is cancelled still tells the guest, and what it says of how that ended.

use super::*;

#[test]
fn v2_cp_in_cancelled_ends_as_the_guest_says_and_a_refusal_leaves_nothing_to_warn_of() {
    let run_after_cancel = |reply: Vec<u8>, close_after: bool| {
        let opts = quick_cp();
        let cancel = opts.cancel.clone();
        let (connector, mut broker) = MockV2BrokerEnd::pair();
        let (first_tx, first_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let server = thread::spawn(move || {
            let _ = broker.read_open();
            let data = broker.next();
            assert_eq!(data.kind, FrameType::Data);
            assert!(!data.payload.is_empty());
            let _ = first_tx.send(());
            assert_eq!(broker.next().kind, FrameType::Cancel);
            broker.send(FrameType::Result, &reply);
            if close_after {
                broker.close_immediately();
            }
        });
        let worker = thread::spawn(move || {
            let reader = GateReader { release: Some(release_rx), sent_first: false };
            run_cp_put_from_reader(&connector, reader, "/guest/cancel-reply", Some(8192), &opts).0
        });
        first_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        cancel.store(true, Ordering::Release);
        let res = worker.join().unwrap();
        let _ = release_tx.send(());
        server.join().unwrap();
        res
    };

    // 1. DATA sent + cancel sets self.ending + refused, so its OPEN was never taken -> Cancelled (130), no warning.
    let res = run_after_cancel(fail_all_json(), true);
    assert_eq!(res.error, Some(ExecError::Cancelled), "{res:?}");
    assert_eq!(res.error.unwrap().cli_exit_code(), 130);
    assert_eq!(res.message.as_deref(), Some("It was cancelled. Nothing was started."));

    // 2. DATA sent + concurrent cancel + refused before the CANCEL is read -> the same.
    {
        let opts = quick_cp();
        let cancel = opts.cancel.clone();
        let (connector, mut broker) = MockV2BrokerEnd::pair();
        let (release_tx, release_rx) = mpsc::channel();
        let server = thread::spawn(move || {
            let _ = broker.read_open();
            let data = broker.next();
            assert_eq!(data.kind, FrameType::Data);
            assert!(!data.payload.is_empty());
            cancel.store(true, Ordering::Release);
            broker.send(FrameType::Result, &fail_all_json());
            broker.close_immediately();
        });
        let reader = GateReader { release: Some(release_rx), sent_first: false };
        let (res, _) =
            run_cp_put_from_reader(&connector, reader, "/guest/cancel-race-fail-all", Some(8192), &opts);
        let _ = release_tx.send(());
        server.join().unwrap();
        assert_eq!(res.error, Some(ExecError::Cancelled), "{res:?}");
        assert_eq!(res.error.unwrap().cli_exit_code(), 130);
        assert_eq!(res.message.as_deref(), Some("It was cancelled. Nothing was started."));
    }

    // 3. Real guest-confirmed Cancelled (clean cleanup) still wins without a false cleanup warning.
    let confirmed = encode_cp_result_v2(&CpResultPayload {
        error: Some(ExecError::Cancelled),
        message: Some("The copy was cancelled.".into()),
        ..Default::default()
    })
    .unwrap();
    let res = run_after_cancel(confirmed, false);
    assert_eq!(res.error, Some(ExecError::Cancelled), "{res:?}");
    assert_eq!(res.message.as_deref(), Some("The copy was cancelled."));
    assert!(
        !res.message.as_deref().unwrap_or("").contains(PUT_UNCONFIRMED_CLEANUP_WARNING),
        "confirmed guest cancel must not emit unconfirmed cleanup warning: {res:?}"
    );

    // 4. Real guest ConnectionLost during cancel is preserved with or without a message (upload & download).
    for reply in [
        encode_cp_result_v2(&CpResultPayload {
            error: Some(ExecError::ConnectionLost),
            message: Some("guest cleanup timed out".into()),
            ..Default::default()
        })
        .unwrap(),
        br#"{"bytes":0,"error":"connection_lost"}"#.to_vec(),
        br#"{"bytes":0,"error":"connection_lost","message":""}"#.to_vec(),
    ] {
        let res = run_after_cancel(reply.clone(), false);
        assert_eq!(res.error, Some(ExecError::ConnectionLost), "{res:?}");
        assert_eq!(res.error.unwrap().cli_exit_code(), 125);
        let opts = quick_cp();
        let cancel = opts.cancel.clone();
        let (connector, mut broker) = MockV2BrokerEnd::pair();
        let server = thread::spawn(move || {
            let _ = broker.read_open();
            broker.send(FrameType::Data, b"chunk");
            assert_eq!(broker.next().kind, FrameType::Cancel);
            broker.send(FrameType::Result, &reply);
        });
        let scratch = Scratch::new();
        let dir = scratch.path("dl-dir");
        fs::create_dir_all(&dir).unwrap();
        let dst = dir.join("dl.bin");
        let sink = CancelOnFirstWriteSink {
            inner: AnchoredFileSink::new(AnchoredDir::open(&dir).unwrap(), "dl.bin".into()),
            cancel,
            triggered: false,
        };
        let (dl, _) = run_cp_get_to_sink(&connector, "/guest/dl", sink, &opts);
        server.join().unwrap();
        assert_eq!(dl.error, Some(ExecError::ConnectionLost), "{dl:?}");
        assert_eq!(dl.error.unwrap().cli_exit_code(), 125);
        assert!(!dst.exists());
    }
}

/// Takes the rest of a frame in small bites, each of them in time, and there is a Ctrl+C in the middle of it.
struct SmallBites {
    stream: UnixStream,
    cancel: Arc<AtomicBool>,
    asked: Arc<OnceLock<Instant>>,
}

impl Read for SmallBites {
    fn read(&mut self, into: &mut [u8]) -> io::Result<usize> {
        self.stream.read(into)
    }
}

impl Write for SmallBites {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if self.asked.get().is_some() {
            thread::sleep(Duration::from_millis(50));
        } else if bytes.len() > MAX_PAYLOAD_LEN {
            self.cancel.store(true, Ordering::Release);
            self.asked.set(Instant::now()).unwrap();
        } else {
            return self.stream.write(bytes);
        }
        self.stream.write(&bytes[..bytes.len().min(1024)])
    }

    fn flush(&mut self) -> io::Result<()> {
        self.stream.flush()
    }
}

impl GuestStream for SmallBites {
    fn set_timeouts(&self, read: Duration, write: Duration) -> io::Result<()> {
        self.stream.set_timeouts(read, write)
    }

    fn shutdown_both(&self) -> io::Result<()> {
        self.stream.shutdown_both()
    }

    fn has_readable(&self) -> bool {
        self.stream.has_readable()
    }

    fn is_all_taken(&self) -> bool {
        self.stream.is_all_taken()
    }
}

/// All of it would take more than three seconds, and then the guest has its own time for the CANCEL.
#[test]
fn the_rest_of_a_frame_has_its_time_as_a_whole_however_it_goes_out() {
    let options = CpOptions::default();
    let asked = Arc::new(OnceLock::new());
    let (stream, server) = UnixStream::pair().unwrap();
    let bites = SmallBites { stream, cancel: options.cancel.clone(), asked: asked.clone() };
    let connector = V2Connector::new(bites);
    let mut broker = MockV2BrokerEnd::from_stream(server);
    let guest = thread::spawn(move || {
        broker.read_open();
        // It never gets all of that frame.
        broker.try_next().is_none()
    });
    let file = io::Cursor::new(vec![b'x'; MAX_PAYLOAD_LEN]);
    let (result, _) =
        run_cp_put_from_reader(&connector, file, "/guest/up", Some(MAX_PAYLOAD_LEN as u64), &options);
    let took = asked.get().unwrap().elapsed();
    assert!(took < Duration::from_millis(1500), "it took {took:?}");
    assert_eq!(result.error, Some(ExecError::Cancelled));
    let message = result.message.unwrap();
    assert!(message.contains("The guest didn't confirm that it ended."), "{message}");
    drop(connector);
    assert!(guest.join().unwrap());
}

/// No agent says so today. If one ever does, it did begin something.
#[test]
fn a_file_that_began_to_come_after_the_cancel_was_started_whatever_the_guest_says() {
    for came in [&b"contents"[..], b""] {
        let scratch = Scratch::new();
        let target = scratch.path("target");
        let options = CpOptions::default();
        let cancel = options.cancel.clone();
        let (connector, mut broker) = MockV2BrokerEnd::pair();
        let guest = thread::spawn(move || {
            broker.read_open();
            cancel.store(true, Ordering::Release);
            assert_eq!(broker.next().kind, FrameType::Cancel);
            broker.send(FrameType::Data, came);
            broker.send(FrameType::Result, &fail_all_json());
        });
        let result = run_cp_get(&connector, "/file", target.to_str().unwrap(), &options);
        guest.join().unwrap();
        assert_eq!(result.error, Some(ExecError::Cancelled));
        let message = result.message.unwrap();
        assert!(!message.contains("Nothing was started"), "{message}");
        assert!(!target.exists());
    }
}

#[test]
fn v2_cp_in_waits_for_writable_socket_so_cancel_sends_cleanly_on_backpressure() {
    let mut opts = quick_cp();
    opts.timing.write = Duration::from_secs(2);
    opts.put_frame_wait = Some(Duration::from_millis(300));
    opts.put_cancel_wait = Some(Duration::from_secs(5));
    let cancel = opts.cancel.clone();
    let (client_stream, server_stream) = UnixStream::pair().unwrap();
    let connector = V2Connector::new(client_stream);
    let mut broker = MockV2BrokerEnd::from_stream(server_stream);

    let (ready_tx, ready_rx) = mpsc::channel();
    let (cancelled_tx, cancelled_rx) = mpsc::channel();
    let server = thread::spawn(move || {
        let _ = broker.read_open();
        // Wait deterministically until the client has queued at least one DATA frame into the socket,
        // then give it a brief moment to hit backpressure (`!is_writable()`) without draining anything.
        let wait_deadline = Instant::now() + Duration::from_secs(2);
        while !broker.stream.has_readable() && Instant::now() < wait_deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert!(broker.stream.has_readable(), "client should write DATA after OPEN");
        thread::sleep(Duration::from_millis(80));
        let _ = ready_tx.send(());

        // Wait until cancel has had time to write CANCEL into the free headroom of the socket
        // without draining any DATA frames first.
        cancelled_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        thread::sleep(Duration::from_millis(120));

        // Now read all bytes already buffered in the socket non-blocking and verify they end cleanly
        // with a complete FrameType::Cancel (no torn mid-frame DATA stall).
        let mut raw = Vec::new();
        broker.stream.set_nonblocking(true).unwrap();
        let mut buf = [0u8; 65_536];
        loop {
            match broker.stream.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => raw.extend_from_slice(&buf[..n]),
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => break,
                Err(err) => panic!("unexpected read error: {err}"),
            }
        }
        broker.stream.set_nonblocking(false).unwrap();

        let mut decoder = guesthouse_guest_exec::v2::V2FrameDecoder::new();
        let mut slice = raw.as_slice();
        let mut saw_data = false;
        let mut saw_cancel = false;
        while let Some(frame) = decoder.next_frame(&mut slice).unwrap() {
            match frame.kind {
                FrameType::Data => saw_data = true,
                FrameType::Cancel => {
                    saw_cancel = true;
                    break;
                }
                _ => {}
            }
        }
        assert!(saw_data, "client should have sent at least one DATA frame before backpressure");
        assert!(
            saw_cancel,
            "CANCEL frame must already sit cleanly in the socket under backpressure (held_len={})",
            decoder.held_len()
        );
        assert_eq!(decoder.held_len(), 0, "no torn partial DATA frame may block CANCEL");

        let reply = encode_cp_result_v2(&CpResultPayload {
            error: Some(ExecError::Cancelled),
            message: Some("The copy was cancelled.".into()),
            ..Default::default()
        })
        .unwrap();
        broker.send(FrameType::Result, &reply);
    });

    let worker = thread::spawn(move || {
        let data = io::Cursor::new(vec![b'A'; 1024 * 1024]);
        run_cp_put_from_reader(&connector, data, "/guest/backpressure-cancel", Some(1024 * 1024), &opts).0
    });

    ready_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    cancel.store(true, Ordering::Release);
    let _ = cancelled_tx.send(());

    let res = worker.join().unwrap();
    server.join().unwrap();
    assert_eq!(res.error, Some(ExecError::Cancelled), "{res:?}");
    assert_eq!(res.message.as_deref(), Some("The copy was cancelled."));
}

#[test]
fn v2_cp_in_times_out_without_writing_when_socket_stays_unwritable() {
    struct UnwritableAfterOpen {
        inner: UnixStream,
        open_done: AtomicBool,
        data_write_attempted: Arc<AtomicBool>,
    }

    impl Read for UnwritableAfterOpen {
        fn read(&mut self, into: &mut [u8]) -> io::Result<usize> {
            self.inner.read(into)
        }
    }

    impl Write for UnwritableAfterOpen {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if self.open_done.load(Ordering::Acquire) {
                self.data_write_attempted.store(true, Ordering::Release);
            }
            let written = self.inner.write(bytes)?;
            // OPEN goes out in one bounded write without checking is_writable(); mark unwritable right after.
            self.open_done.store(true, Ordering::Release);
            Ok(written)
        }

        fn flush(&mut self) -> io::Result<()> {
            self.inner.flush()
        }
    }

    impl GuestStream for UnwritableAfterOpen {
        fn set_timeouts(&self, read: Duration, write: Duration) -> io::Result<()> {
            self.inner.set_timeouts(read, write)
        }

        fn shutdown_both(&self) -> io::Result<()> {
            self.inner.shutdown_both()
        }

        fn has_readable(&self) -> bool {
            self.inner.has_readable()
        }

        fn is_writable(&self) -> bool {
            !self.open_done.load(Ordering::Acquire)
        }

        fn is_all_taken(&self) -> bool {
            self.inner.is_all_taken()
        }
    }

    let mut opts = quick_cp();
    opts.timing.look = Duration::from_millis(15);
    opts.timing.write = Duration::from_millis(80);
    opts.timing.after_cancel = Duration::from_millis(80);

    let data_write_attempted = Arc::new(AtomicBool::new(false));
    let (client_stream, server_stream) = UnixStream::pair().unwrap();
    let stream = UnwritableAfterOpen {
        inner: client_stream,
        open_done: AtomicBool::new(false),
        data_write_attempted: data_write_attempted.clone(),
    };
    let connector = V2Connector::new(stream);
    let mut broker = MockV2BrokerEnd::from_stream(server_stream);

    let server = thread::spawn(move || {
        let _ = broker.read_open();
        // Stay silent while client times out on unwritable socket, then drain EOF on close.
        while broker.try_next().is_some() {}
    });

    let (res, _) = run_cp_put_from_reader(
        &connector,
        io::Cursor::new(vec![b'Z'; 1024]),
        "/guest/unwritable",
        Some(1024),
        &opts,
    );
    drop(connector);
    server.join().unwrap();

    assert!(
        !data_write_attempted.load(Ordering::Acquire),
        "must not call write() while is_writable() is false"
    );
    assert_eq!(res.error, Some(ExecError::ConnectionLost), "{res:?}");
    assert!(res.message.as_deref().unwrap_or("").contains("Timed out writing to the guest."), "{res:?}");
}
