// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Edge-case tests for `exec --stdin`: post-credit disconnect and blocked live-output backpressure.

use super::*;

#[test]
fn guest_disconnect_after_stdin_credit_without_output_reports_connection_lost() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let sock = dir.path().join(AGENT_V2_SOCKET_NAME);
    let listener = UnixListener::bind(&sock).unwrap();

    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
        let mut decoder = V2FrameDecoder::new();
        let mut pending = Vec::new();
        let mut buf = vec![0u8; MAX_PAYLOAD_LEN];

        let hello = read_next_frame(&mut stream, &mut decoder, &mut pending, &mut buf).unwrap().unwrap();
        assert_eq!(hello.kind, FrameType::Hello);
        let reply = HelloV2::new(8, DEFAULT_INITIAL_WINDOW).encode().unwrap();
        send_v2(&mut stream, FrameType::Hello, CONNECTION_STREAM, &reply).unwrap();

        let open = read_next_frame(&mut stream, &mut decoder, &mut pending, &mut buf).unwrap().unwrap();
        assert_eq!(open.kind, FrameType::Open);
        let data = read_next_frame(&mut stream, &mut decoder, &mut pending, &mut buf).unwrap().unwrap();
        assert_eq!(data.kind, FrameType::Data);
        // Grant CREDIT with zero stdout/stderr, then report AgentUnreachable (simulating guest disconnect).
        send_v2(
            &mut stream,
            FrameType::Credit,
            CLIENT_STREAM_ID,
            &CreditPayload(data.payload.len() as u32).encode(),
        )
        .unwrap();
        let result = encode_exec_result_v2(&ExecResultPayload {
            exit_code: None,
            error: Some(ExecError::AgentUnreachable),
            message: Some("guest disconnected".into()),
            duration_ms: 0,
            killed_children: false,
            lens: None,
        })
        .unwrap();
        send_v2(&mut stream, FrameType::Result, CLIENT_STREAM_ID, &result).unwrap();
    });

    let conn = AgentSockConnector::for_socket(sock, GuestPathStyle::Posix);
    let (pipe_rx, mut pipe_tx) = UnixStream::pair().unwrap();
    pipe_tx.write_all(b"first-chunk").unwrap();
    let res = run_exec_with_stdin(
        &conn,
        dummy_exec("side-effect"),
        StdinSource::Reader(Box::new(pipe_rx)),
        Output::Kept { limit: 1024 },
        &ExecOptions { cancel: Arc::new(AtomicBool::new(false)), timing: fast_timing() },
    );
    drop(pipe_tx);
    server.join().unwrap();

    assert_eq!(res.error(), Some(ExecError::ConnectionLost));
    assert_eq!(res.exit_code(), None);
}

struct GatedWriter {
    release: Arc<AtomicBool>,
    buf: Arc<Mutex<Vec<u8>>>,
}

impl Write for GatedWriter {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let deadline = Instant::now() + Duration::from_secs(3);
        while !self.release.load(Ordering::Acquire) {
            assert!(Instant::now() < deadline, "blocked live writer deadlocked stdin delivery");
            thread::sleep(Duration::from_millis(5));
        }
        self.buf.lock().unwrap().extend_from_slice(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn blocked_live_output_writer_does_not_deadlock_stdin_delivery() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let sock = dir.path().join(AGENT_V2_SOCKET_NAME);
    let listener = UnixListener::bind(&sock).unwrap();
    let release_stdout = Arc::new(AtomicBool::new(false));
    let release_bg = release_stdout.clone();
    let payload: Vec<u8> = (0u8..=255).cycle().take(MAX_PAYLOAD_LEN * 2 + 123).collect();
    let expected_len = payload.len();

    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
        let mut decoder = V2FrameDecoder::new();
        let mut pending = Vec::new();
        let mut buf = vec![0u8; MAX_PAYLOAD_LEN];

        let hello = read_next_frame(&mut stream, &mut decoder, &mut pending, &mut buf).unwrap().unwrap();
        assert_eq!(hello.kind, FrameType::Hello);
        let reply = HelloV2::new(8, MAX_PAYLOAD_LEN as u32).encode().unwrap();
        send_v2(&mut stream, FrameType::Hello, CONNECTION_STREAM, &reply).unwrap();

        let open = read_next_frame(&mut stream, &mut decoder, &mut pending, &mut buf).unwrap().unwrap();
        assert_eq!(open.kind, FrameType::Open);

        // Emit 20 stdout chunks (>16!) BEFORE reading > 2x initial_window of stdin, and send ZERO
        // client CREDIT frames (matching Fedora's broker, which consumes guest CREDIT internally).
        for idx in 0..20u8 {
            send_v2(&mut stream, FrameType::Stdout, CLIENT_STREAM_ID, &[b'A' + idx]).unwrap();
        }
        let mut received = 0usize;
        loop {
            let f = read_next_frame(&mut stream, &mut decoder, &mut pending, &mut buf).unwrap().unwrap();
            assert_eq!(f.kind, FrameType::Data);
            if f.payload.is_empty() {
                break;
            }
            received += f.payload.len();
        }
        assert_eq!(received, expected_len);
        // Only now unblock the caller's live stdout consumer (simulating caller draining stdout after stdin EOF).
        release_bg.store(true, Ordering::Release);
        send_v2(&mut stream, FrameType::Stdout, CLIENT_STREAM_ID, b"done").unwrap();
        let result = encode_exec_result_v2(&ExecResultPayload {
            exit_code: Some(0),
            error: None,
            message: None,
            duration_ms: 5,
            killed_children: false,
            lens: None,
        })
        .unwrap();
        send_v2(&mut stream, FrameType::Result, CLIENT_STREAM_ID, &result).unwrap();
    });

    let captured_stdout = Arc::new(Mutex::new(Vec::new()));
    let captured_stderr = Arc::new(Mutex::new(Vec::new()));
    let conn = AgentSockConnector::for_socket(sock, GuestPathStyle::Posix);
    let res = run_exec_with_stdin(
        &conn,
        dummy_exec("banner-then-read"),
        StdinSource::Bytes(payload),
        Output::Live {
            stdout: Box::new(GatedWriter { release: release_stdout, buf: captured_stdout.clone() }),
            stderr: Box::new(SharedBuf(captured_stderr)),
        },
        &ExecOptions { cancel: Arc::new(AtomicBool::new(false)), timing: fast_timing() },
    );
    server.join().unwrap();

    assert_eq!(res.error(), None);
    assert_eq!(res.exit_code(), Some(0));
    let mut expected_stdout: Vec<u8> = (0..20u8).map(|i| b'A' + i).collect();
    expected_stdout.extend_from_slice(b"done");
    assert_eq!(*captured_stdout.lock().unwrap(), expected_stdout);
}

#[test]
fn early_disconnect_with_blocked_live_writer_does_not_hang_on_close() {
    struct ForeverBlockedWriter(Arc<AtomicBool>);
    impl Write for ForeverBlockedWriter {
        fn write(&mut self, _data: &[u8]) -> io::Result<usize> {
            while !self.0.load(Ordering::Acquire) {
                thread::sleep(Duration::from_millis(10));
            }
            Ok(_data.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let sock = dir.path().join(AGENT_V2_SOCKET_NAME);
    let listener = UnixListener::bind(&sock).unwrap();

    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
        let mut decoder = V2FrameDecoder::new();
        let mut pending = Vec::new();
        let mut buf = vec![0u8; MAX_PAYLOAD_LEN];

        let hello = read_next_frame(&mut stream, &mut decoder, &mut pending, &mut buf).unwrap().unwrap();
        assert_eq!(hello.kind, FrameType::Hello);
        let reply = HelloV2::new(8, DEFAULT_INITIAL_WINDOW).encode().unwrap();
        send_v2(&mut stream, FrameType::Hello, CONNECTION_STREAM, &reply).unwrap();

        let open = read_next_frame(&mut stream, &mut decoder, &mut pending, &mut buf).unwrap().unwrap();
        assert_eq!(open.kind, FrameType::Open);
        // Send one stdout chunk to block the live writer, then immediately drop the connection.
        send_v2(&mut stream, FrameType::Stdout, CLIENT_STREAM_ID, b"blocked").unwrap();
        thread::sleep(Duration::from_millis(40));
        drop(stream);
    });

    let unblock = Arc::new(AtomicBool::new(false));
    let conn = AgentSockConnector::for_socket(sock, GuestPathStyle::Posix);
    let started = Instant::now();
    let res = run_exec_with_stdin(
        &conn,
        dummy_exec("drop-mid-output"),
        StdinSource::Bytes(vec![]),
        Output::Live {
            stdout: Box::new(ForeverBlockedWriter(unblock.clone())),
            stderr: Box::new(SharedBuf(Arc::new(Mutex::new(Vec::new())))),
        },
        &ExecOptions {
            cancel: Arc::new(AtomicBool::new(false)),
            timing: Timing {
                late: Duration::from_millis(100),
                after_cancel: Duration::from_millis(100),
                look: Duration::from_millis(15),
                write: Duration::from_millis(200),
            },
        },
    );
    let elapsed = started.elapsed();
    unblock.store(true, Ordering::Release);
    server.join().unwrap();

    assert!(elapsed < Duration::from_secs(2), "LiveOutput::close hung on blocked writer: {elapsed:?}");
    assert!(matches!(res.error(), Some(ExecError::ConnectionLost | ExecError::Timeout)), "{res:?}");
}

#[test]
fn two_output_frames_without_timeout_detect_disconnect_and_error_result_while_live_writer_blocked() {
    struct ForeverBlockedWriter(Arc<AtomicBool>);
    impl Write for ForeverBlockedWriter {
        fn write(&mut self, _data: &[u8]) -> io::Result<usize> {
            while !self.0.load(Ordering::Acquire) {
                thread::sleep(Duration::from_millis(10));
            }
            Ok(_data.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    for send_error_result in [false, true] {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let sock = dir.path().join(AGENT_V2_SOCKET_NAME);
        let listener = UnixListener::bind(&sock).unwrap();

        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
            let mut decoder = V2FrameDecoder::new();
            let mut pending = Vec::new();
            let mut buf = vec![0u8; MAX_PAYLOAD_LEN];

            let hello = read_next_frame(&mut stream, &mut decoder, &mut pending, &mut buf).unwrap().unwrap();
            assert_eq!(hello.kind, FrameType::Hello);
            let reply = HelloV2::new(8, DEFAULT_INITIAL_WINDOW).encode().unwrap();
            send_v2(&mut stream, FrameType::Hello, CONNECTION_STREAM, &reply).unwrap();

            let open = read_next_frame(&mut stream, &mut decoder, &mut pending, &mut buf).unwrap().unwrap();
            assert_eq!(open.kind, FrameType::Open);
            // Wait for completed empty stdin EOF so stdin is finished.
            let eof = read_next_frame(&mut stream, &mut decoder, &mut pending, &mut buf).unwrap().unwrap();
            assert_eq!(eof.kind, FrameType::Data);
            assert!(eof.payload.is_empty());

            // Send TWO stdout frames to saturate in_flight + pending_output, then disconnect or send error RESULT.
            send_v2(&mut stream, FrameType::Stdout, CLIENT_STREAM_ID, b"frame-1").unwrap();
            send_v2(&mut stream, FrameType::Stdout, CLIENT_STREAM_ID, b"frame-2").unwrap();
            thread::sleep(Duration::from_millis(40));
            if send_error_result {
                let err_res = encode_exec_result_v2(&ExecResultPayload {
                    exit_code: None,
                    error: Some(ExecError::ConnectionLost),
                    message: Some("guest dropped".into()),
                    duration_ms: 5,
                    killed_children: false,
                    lens: None,
                })
                .unwrap();
                send_v2(&mut stream, FrameType::Result, CLIENT_STREAM_ID, &err_res).unwrap();
                thread::sleep(Duration::from_millis(200));
            }
            drop(stream);
        });

        let unblock = Arc::new(AtomicBool::new(false));
        let conn = AgentSockConnector::for_socket(sock, GuestPathStyle::Posix);
        let mut cmd = dummy_exec("no-timeout-blocked");
        cmd.timeout_ms = None;
        let started = Instant::now();
        let res = run_exec_with_stdin(
            &conn,
            cmd,
            StdinSource::Bytes(vec![]),
            Output::Live {
                stdout: Box::new(ForeverBlockedWriter(unblock.clone())),
                stderr: Box::new(SharedBuf(Arc::new(Mutex::new(Vec::new())))),
            },
            &ExecOptions {
                cancel: Arc::new(AtomicBool::new(false)),
                timing: Timing {
                    late: Duration::from_millis(100),
                    after_cancel: Duration::from_millis(120),
                    look: Duration::from_millis(15),
                    write: Duration::from_millis(200),
                },
            },
        );
        let elapsed = started.elapsed();
        unblock.store(true, Ordering::Release);
        server.join().unwrap();

        assert!(
            elapsed < Duration::from_secs(2),
            "hung on 2-frame blocked live output (send_error_result={send_error_result}): {elapsed:?}"
        );
        assert_eq!(res.error(), Some(ExecError::ConnectionLost), "{res:?}");
    }
}

#[test]
fn pre_open_broker_busy_result_is_preserved_as_busy() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let sock = dir.path().join(AGENT_V2_SOCKET_NAME);
    let listener = UnixListener::bind(&sock).unwrap();

    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
        let mut decoder = V2FrameDecoder::new();
        let mut pending = Vec::new();
        let mut buf = vec![0u8; MAX_PAYLOAD_LEN];

        let hello = read_next_frame(&mut stream, &mut decoder, &mut pending, &mut buf).unwrap().unwrap();
        assert_eq!(hello.kind, FrameType::Hello);
        let busy = encode_exec_result_v2(&ExecResultPayload {
            exit_code: None,
            error: Some(ExecError::Busy),
            message: Some("too many streams".into()),
            duration_ms: 0,
            killed_children: false,
            lens: None,
        })
        .unwrap();
        send_v2(&mut stream, FrameType::Result, CLIENT_STREAM_ID, &busy).unwrap();
    });

    let conn = AgentSockConnector::for_socket(sock, GuestPathStyle::Posix);
    let res = run_exec_with_stdin(
        &conn,
        dummy_exec("cat"),
        StdinSource::Bytes(b"hi".to_vec()),
        Output::Kept { limit: 1024 },
        &ExecOptions { cancel: Arc::new(AtomicBool::new(false)), timing: fast_timing() },
    );
    server.join().unwrap();

    assert_eq!(res.error(), Some(ExecError::Busy), "{res:?}");
}

#[test]
fn blocked_live_output_preserves_early_result_after_broken_pipe_past_after_cancel() {
    struct GateWriter {
        unblock: Arc<AtomicBool>,
        buf: Arc<Mutex<Vec<u8>>>,
    }
    impl Write for GateWriter {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            while !self.unblock.load(Ordering::Acquire) {
                thread::sleep(Duration::from_millis(5));
            }
            self.buf.lock().unwrap().extend_from_slice(data);
            Ok(data.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let sock = dir.path().join(AGENT_V2_SOCKET_NAME);
    let listener = UnixListener::bind(&sock).unwrap();

    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
        let mut decoder = V2FrameDecoder::new();
        let mut pending = Vec::new();
        let mut buf = vec![0u8; MAX_PAYLOAD_LEN];

        let hello = read_next_frame(&mut stream, &mut decoder, &mut pending, &mut buf).unwrap().unwrap();
        assert_eq!(hello.kind, FrameType::Hello);
        let reply = HelloV2::new(8, DEFAULT_INITIAL_WINDOW).encode().unwrap();
        send_v2(&mut stream, FrameType::Hello, CONNECTION_STREAM, &reply).unwrap();

        let open = read_next_frame(&mut stream, &mut decoder, &mut pending, &mut buf).unwrap().unwrap();
        assert_eq!(open.kind, FrameType::Open);
        // Emit two stdout chunks + successful RESULT, then close socket immediately so subsequent
        // stdin writes from the client hit BrokenPipe while live output is still blocked past after_cancel.
        send_v2(&mut stream, FrameType::Stdout, CLIENT_STREAM_ID, b"early-1").unwrap();
        send_v2(&mut stream, FrameType::Stdout, CLIENT_STREAM_ID, b"early-2").unwrap();
        let ok = encode_exec_result_v2(&ExecResultPayload {
            exit_code: Some(0),
            error: None,
            message: None,
            duration_ms: 4,
            killed_children: false,
            lens: None,
        })
        .unwrap();
        send_v2(&mut stream, FrameType::Result, CLIENT_STREAM_ID, &ok).unwrap();
        drop(stream);
    });

    let unblock = Arc::new(AtomicBool::new(false));
    let out = Arc::new(Mutex::new(Vec::new()));
    let unblock_bg = unblock.clone();
    // Stay blocked well past `after_cancel` (80ms) before releasing the live writer.
    thread::spawn(move || {
        thread::sleep(Duration::from_millis(220));
        unblock_bg.store(true, Ordering::Release);
    });

    let conn = AgentSockConnector::for_socket(sock, GuestPathStyle::Posix);
    let mut cmd = dummy_exec("early-ok");
    cmd.timeout_ms = None;
    let res = run_exec_with_stdin(
        &conn,
        cmd,
        StdinSource::Bytes(vec![b'A'; MAX_PAYLOAD_LEN * 4]),
        Output::Live {
            stdout: Box::new(GateWriter { unblock, buf: out.clone() }),
            stderr: Box::new(SharedBuf(Arc::new(Mutex::new(Vec::new())))),
        },
        &ExecOptions {
            cancel: Arc::new(AtomicBool::new(false)),
            timing: Timing {
                late: Duration::from_millis(100),
                after_cancel: Duration::from_millis(80),
                look: Duration::from_millis(15),
                write: Duration::from_millis(200),
            },
        },
    );
    server.join().unwrap();

    assert_eq!(res.error(), None, "{res:?}");
    assert_eq!(res.exit_code(), Some(0));
    assert_eq!(*out.lock().unwrap(), b"early-1early-2");
}

#[test]
fn local_stdin_read_error_surfaces_promptly_while_data_is_backpressured() {
    struct BurstThenFailReader {
        chunks_left: usize,
    }
    impl Read for BurstThenFailReader {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if self.chunks_left > 0 {
                self.chunks_left -= 1;
                buf.fill(b'Q');
                return Ok(buf.len());
            }
            Err(io::Error::other("backpressured local pipe error"))
        }
    }

    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let sock = dir.path().join(AGENT_V2_SOCKET_NAME);
    let listener = UnixListener::bind(&sock).unwrap();
    let (done_tx, done_rx) = std::sync::mpsc::channel();

    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
        let mut decoder = V2FrameDecoder::new();
        let mut pending = Vec::new();
        let mut buf = vec![0u8; MAX_PAYLOAD_LEN];

        let hello = read_next_frame(&mut stream, &mut decoder, &mut pending, &mut buf).unwrap().unwrap();
        assert_eq!(hello.kind, FrameType::Hello);
        let reply = HelloV2::new(8, DEFAULT_INITIAL_WINDOW).encode().unwrap();
        send_v2(&mut stream, FrameType::Hello, CONNECTION_STREAM, &reply).unwrap();

        let open = read_next_frame(&mut stream, &mut decoder, &mut pending, &mut buf).unwrap().unwrap();
        assert_eq!(open.kind, FrameType::Open);
        // Stop reading completely so the client's DATA write fills the socket buffer and stalls
        // while the reader thread fills its bounded channel and then hits a local read error.
        let _ = done_rx.recv_timeout(Duration::from_secs(5));
    });

    let conn = AgentSockConnector::for_socket(sock, GuestPathStyle::Posix);
    let mut cmd = dummy_exec("backpressured-err");
    cmd.timeout_ms = None;
    let started = Instant::now();
    let res = run_exec_with_stdin(
        &conn,
        cmd,
        StdinSource::Reader(Box::new(BurstThenFailReader { chunks_left: 4 })),
        Output::Kept { limit: 1024 },
        &ExecOptions {
            cancel: Arc::new(AtomicBool::new(false)),
            timing: Timing {
                late: Duration::from_millis(100),
                after_cancel: Duration::from_millis(120),
                look: Duration::from_millis(15),
                write: Duration::from_millis(200),
            },
        },
    );
    let elapsed = started.elapsed();
    let _ = done_tx.send(());
    server.join().unwrap();

    assert!(elapsed < Duration::from_secs(2), "local read error hung under backpressure: {elapsed:?}");
    assert_eq!(res.error(), Some(ExecError::StartFailed), "{res:?}");
    assert!(res.message.as_deref().is_some_and(|m| m.contains("backpressured local pipe error")), "{res:?}");
}

#[test]
fn three_output_frames_with_error_result_preserves_third_frame_when_writer_recovers() {
    struct DelayedWriter {
        unblock: Arc<AtomicBool>,
        buf: Arc<Mutex<Vec<u8>>>,
    }
    impl Write for DelayedWriter {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            while !self.unblock.load(Ordering::Acquire) {
                thread::sleep(Duration::from_millis(5));
            }
            self.buf.lock().unwrap().extend_from_slice(data);
            Ok(data.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let sock = dir.path().join(AGENT_V2_SOCKET_NAME);
    let listener = UnixListener::bind(&sock).unwrap();

    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
        let mut decoder = V2FrameDecoder::new();
        let mut pending = Vec::new();
        let mut buf = vec![0u8; MAX_PAYLOAD_LEN];

        let hello = read_next_frame(&mut stream, &mut decoder, &mut pending, &mut buf).unwrap().unwrap();
        assert_eq!(hello.kind, FrameType::Hello);
        let reply = HelloV2::new(8, DEFAULT_INITIAL_WINDOW).encode().unwrap();
        send_v2(&mut stream, FrameType::Hello, CONNECTION_STREAM, &reply).unwrap();

        let open = read_next_frame(&mut stream, &mut decoder, &mut pending, &mut buf).unwrap().unwrap();
        assert_eq!(open.kind, FrameType::Open);
        let eof = read_next_frame(&mut stream, &mut decoder, &mut pending, &mut buf).unwrap().unwrap();
        assert_eq!(eof.kind, FrameType::Data);
        assert!(eof.payload.is_empty());

        send_v2(&mut stream, FrameType::Stdout, CLIENT_STREAM_ID, b"diag-1|").unwrap();
        send_v2(&mut stream, FrameType::Stdout, CLIENT_STREAM_ID, b"diag-2|").unwrap();
        send_v2(&mut stream, FrameType::Stdout, CLIENT_STREAM_ID, b"diag-3").unwrap();
        let err_res = encode_exec_result_v2(&ExecResultPayload {
            exit_code: None,
            error: Some(ExecError::ConnectionLost),
            message: Some("guest dropped".into()),
            duration_ms: 5,
            killed_children: false,
            lens: None,
        })
        .unwrap();
        send_v2(&mut stream, FrameType::Result, CLIENT_STREAM_ID, &err_res).unwrap();
        thread::sleep(Duration::from_millis(300));
    });

    let unblock = Arc::new(AtomicBool::new(false));
    let out = Arc::new(Mutex::new(Vec::new()));
    let unblock_bg = unblock.clone();
    // Recover within `after_cancel` (400ms) so all three diagnostic frames must be written.
    thread::spawn(move || {
        thread::sleep(Duration::from_millis(80));
        unblock_bg.store(true, Ordering::Release);
    });

    let conn = AgentSockConnector::for_socket(sock, GuestPathStyle::Posix);
    let mut cmd = dummy_exec("diag-3");
    cmd.timeout_ms = None;
    let res = run_exec_with_stdin(
        &conn,
        cmd,
        StdinSource::Bytes(vec![]),
        Output::Live {
            stdout: Box::new(DelayedWriter { unblock, buf: out.clone() }),
            stderr: Box::new(SharedBuf(Arc::new(Mutex::new(Vec::new())))),
        },
        &ExecOptions {
            cancel: Arc::new(AtomicBool::new(false)),
            timing: Timing {
                late: Duration::from_millis(100),
                after_cancel: Duration::from_millis(400),
                look: Duration::from_millis(15),
                write: Duration::from_millis(200),
            },
        },
    );
    server.join().unwrap();

    assert_eq!(res.error(), Some(ExecError::ConnectionLost), "{res:?}");
    assert_eq!(*out.lock().unwrap(), b"diag-1|diag-2|diag-3");
}

#[test]
fn legacy_broker_clean_eof_on_hello_returns_start_failed() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let sock = dir.path().join(AGENT_V2_SOCKET_NAME);
    let listener = UnixListener::bind(&sock).unwrap();

    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
        let mut decoder = V2FrameDecoder::new();
        let mut pending = Vec::new();
        let mut buf = vec![0u8; MAX_PAYLOAD_LEN];

        let hello = read_next_frame(&mut stream, &mut decoder, &mut pending, &mut buf).unwrap().unwrap();
        assert_eq!(hello.kind, FrameType::Hello);
        // Older broker hangs up cleanly upon seeing HELLO instead of OPEN.
        drop(stream);
    });

    let conn = AgentSockConnector::for_socket(sock, GuestPathStyle::Posix);
    let res = run_exec_with_stdin(
        &conn,
        dummy_exec("cat"),
        StdinSource::Bytes(b"hi".to_vec()),
        Output::Kept { limit: 1024 },
        &ExecOptions { cancel: Arc::new(AtomicBool::new(false)), timing: fast_timing() },
    );
    server.join().unwrap();

    assert_eq!(res.error(), Some(ExecError::StartFailed), "{res:?}");
    assert_eq!(res.message.as_deref(), Some(NO_STDIN_MESSAGE));

    // Header-only EOF (valid 9-byte HELLO header declaring 16-byte payload, then EOF) must report
    // AgentUnreachable (broken transport), NOT legacy-broker StartFailed.
    let dir2 = tempfile::tempdir_in("/tmp").unwrap();
    let sock2 = dir2.path().join(AGENT_V2_SOCKET_NAME);
    let listener2 = UnixListener::bind(&sock2).unwrap();
    let server2 = thread::spawn(move || {
        let (mut stream, _) = listener2.accept().unwrap();
        let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
        let mut decoder = V2FrameDecoder::new();
        let mut pending = Vec::new();
        let mut buf = vec![0u8; MAX_PAYLOAD_LEN];
        let hello = read_next_frame(&mut stream, &mut decoder, &mut pending, &mut buf).unwrap().unwrap();
        assert_eq!(hello.kind, FrameType::Hello);
        let truncated_hdr = [16u8, 0, 0, 0, FrameType::Hello as u8, 0, 0, 0, 0];
        stream.write_all(&truncated_hdr).unwrap();
        stream.flush().unwrap();
        drop(stream);
    });
    let conn2 = AgentSockConnector::for_socket(sock2, GuestPathStyle::Posix);
    let res2 = run_exec_with_stdin(
        &conn2,
        dummy_exec("cat"),
        StdinSource::Bytes(b"hi".to_vec()),
        Output::Kept { limit: 1024 },
        &ExecOptions { cancel: Arc::new(AtomicBool::new(false)), timing: fast_timing() },
    );
    server2.join().unwrap();
    assert_eq!(res2.error(), Some(ExecError::AgentUnreachable), "{res2:?}");
}
