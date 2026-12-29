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
