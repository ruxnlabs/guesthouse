use super::connect::GuestStream;
use super::mock::{MockStream, stream_pair};
use super::stdin::StdinSource;
use super::tests::{command, quick};
use super::v2_client_tests::{MockV2BrokerEnd, SharedBuf, V2Connector};
use super::{Output, run_exec_with_stdin};
use guesthouse_guest_exec::frame::{CONNECTION_STREAM, HEADER_LEN};
use guesthouse_guest_exec::v2::{
    DEFAULT_INITIAL_WINDOW, FEATURE_EXEC_STDIN, HelloV2, OpenRequestV2, V2FrameDecoder,
    encode_exec_result_v2, encode_open_v2,
};
use guesthouse_guest_exec::{
    ExecError, ExecOpen, ExecResultPayload, FrameType, MAX_PAYLOAD_LEN, OpenKind, encode_frame,
};
use std::io::{self, ErrorKind, Read, Write};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::Duration;

#[test]
fn v2_exec_stdin_streams_binary_large_concurrent_stdout_stderr_and_eof() {
    // 300 KiB binary payload containing NULs, 0xFF, and non-UTF-8 bytes (> 4 frames of 64 KiB).
    let payload: Vec<u8> = (0..(300 * 1024 + 37)).map(|i| ((i * 31 + 7) & 0xFF) as u8).collect();
    let expected_err = b"stderr-\x00-\xFF-progress\n".to_vec();

    // 1. Live mode with Stream source: verifies multi-frame DATA, concurrent STDOUT/STDERR, and 0-byte EOF.
    let (connector, mut broker) = MockV2BrokerEnd::pair();
    let expected_in = payload.clone();
    let err_for_server = expected_err.clone();
    let server = thread::spawn(move || {
        broker.handshake_hello(&["exec", FEATURE_EXEC_STDIN]);
        let req = broker.read_open();
        assert!(matches!(req, OpenRequestV2::Exec { stdin: true, .. }), "{req:?}");

        let mut received = Vec::new();
        let mut frame_count = 0usize;
        loop {
            let frame = broker.next();
            assert_eq!(frame.kind, FrameType::Data);
            if frame.payload.is_empty() {
                break;
            }
            assert!(frame.payload.len() <= MAX_PAYLOAD_LEN);
            frame_count += 1;
            // Echo back on STDOUT concurrently while still reading stdin DATA.
            broker.send(FrameType::Stdout, &frame.payload);
            if frame_count == 2 {
                broker.send(FrameType::Stderr, &err_for_server);
            }
            received.extend_from_slice(&frame.payload);
        }
        assert!(frame_count >= 5, "expected multi-frame stdin, got {frame_count}");
        assert_eq!(received, expected_in);

        // Client must NOT half-close write side before receiving RESULT.
        broker.stream.set_read_timeout(Some(Duration::from_millis(20))).unwrap();
        let mut probe = [0u8; 1];
        assert!(
            matches!(
                broker.stream.read(&mut probe),
                Err(ref e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut)
            ),
            "client closed stream prematurely after 0-byte stdin EOF"
        );
        let result = encode_exec_result_v2(&ExecResultPayload {
            exit_code: Some(0),
            duration_ms: 11,
            ..Default::default()
        })
        .unwrap();
        broker.send(FrameType::Result, &result);
    });

    let live_out = SharedBuf::default();
    let live_err = SharedBuf::default();
    let res = run_exec_with_stdin(
        &connector,
        command("cat", &[]),
        StdinSource::Stream(Box::new(io::Cursor::new(payload.clone()))),
        Output::Live { stdout: Box::new(live_out.clone()), stderr: Box::new(live_err.clone()) },
        &quick(),
    );
    server.join().unwrap();
    assert_eq!((res.exit_code(), res.error()), (Some(0), None), "{res:?}");
    assert_eq!(live_out.bytes(), payload);
    assert_eq!(live_err.bytes(), expected_err);

    // 2. Explicit empty stdin (Bytes([])) still negotiates exec_stdin, sets stdin:true, sends 0-byte DATA EOF.
    let (connector, mut broker) = MockV2BrokerEnd::pair();
    let server = thread::spawn(move || {
        broker.handshake_hello(&["exec", FEATURE_EXEC_STDIN]);
        let req = broker.read_open();
        assert!(matches!(req, OpenRequestV2::Exec { stdin: true, .. }), "{req:?}");
        let eof = broker.next();
        assert_eq!((eof.kind, eof.payload.len()), (FrameType::Data, 0));
        let result =
            encode_exec_result_v2(&ExecResultPayload { exit_code: Some(0), ..Default::default() }).unwrap();
        broker.send(FrameType::Result, &result);
    });
    let res = run_exec_with_stdin(
        &connector,
        command("cat", &[]),
        StdinSource::Bytes(Arc::from([])),
        Output::Kept { limit: 1024 },
        &quick(),
    );
    server.join().unwrap();
    assert_eq!((res.exit_code(), res.error()), (Some(0), None), "{res:?}");
}

#[test]
fn v2_exec_stdin_early_exit_drains_result_without_hanging_on_open_pipe() {
    let (pipe_rx, _pipe_tx_kept_open) = io::pipe().unwrap();
    let (connector, mut broker) = MockV2BrokerEnd::pair();
    let server = thread::spawn(move || {
        broker.handshake_hello(&["exec", FEATURE_EXEC_STDIN]);
        let req = broker.read_open();
        assert!(matches!(req, OpenRequestV2::Exec { stdin: true, .. }), "{req:?}");
        // Guest exits immediately without reading any stdin.
        broker.send(FrameType::Stdout, b"done-early");
        let result = encode_exec_result_v2(&ExecResultPayload {
            exit_code: Some(0),
            duration_ms: 2,
            ..Default::default()
        })
        .unwrap();
        broker.send(FrameType::Result, &result);
        broker.close_immediately();
    });

    let started = std::time::Instant::now();
    let res = run_exec_with_stdin(
        &connector,
        command("true", &[]),
        StdinSource::Stream(Box::new(pipe_rx)),
        Output::Kept { limit: 1024 },
        &quick(),
    );
    server.join().unwrap();
    assert_eq!((res.exit_code(), res.error()), (Some(0), None), "{res:?}");
    assert_eq!(res.stdout, "done-early");
    assert!(started.elapsed() < Duration::from_secs(2), "hung on open stdin pipe: {:?}", started.elapsed());
}

#[test]
fn v2_exec_stdin_slow_consumer_does_not_false_timeout_on_write_budget() {
    // Send > 1 MiB so the Unix socket send buffer fills under backpressure.
    let payload = vec![0x5Au8; 1024 * 1024 + 17];
    let expected_len = payload.len();
    let (connector, mut broker) = MockV2BrokerEnd::pair();
    let server = thread::spawn(move || {
        broker.handshake_hello(&["exec", FEATURE_EXEC_STDIN]);
        let req = broker.read_open();
        assert!(matches!(req, OpenRequestV2::Exec { stdin: true, .. }), "{req:?}");
        // Sleep 4x longer than timing.write before draining stdin (simulates `sleep N; wc -c`).
        thread::sleep(Duration::from_millis(240));
        let mut total = 0usize;
        loop {
            let frame = broker.next();
            assert_eq!(frame.kind, FrameType::Data);
            if frame.payload.is_empty() {
                break;
            }
            total += frame.payload.len();
        }
        assert_eq!(total, expected_len);
        let result = encode_exec_result_v2(&ExecResultPayload {
            exit_code: Some(0),
            duration_ms: 250,
            ..Default::default()
        })
        .unwrap();
        broker.send(FrameType::Result, &result);
    });

    let mut opts = quick();
    opts.timing.write = Duration::from_millis(60);
    let res = run_exec_with_stdin(
        &connector,
        command("wc", &["-c"]),
        StdinSource::Bytes(Arc::from(payload)),
        Output::Kept { limit: 1024 },
        &opts,
    );
    server.join().unwrap();
    assert_eq!((res.exit_code(), res.error()), (Some(0), None), "{res:?}");
}

#[test]
fn v2_exec_stdin_cancel_and_timeout_under_backpressure() {
    /// Deterministic stream that delivers HELLO + OPEN cleanly, accepts exactly `stall_after`
    /// bytes of the first DATA frame (forcing `out_pos > 0`), signals `stalled_tx`, and then
    /// stalls all further writes with `WouldBlock` while recording every byte written after OPEN.
    struct PartialWriteStallStream {
        inner: MockStream,
        open_bytes_left: usize,
        data_bytes_left: usize,
        stalled_tx: Option<std::sync::mpsc::Sender<()>>,
        after_open: Arc<Mutex<Vec<u8>>>,
        attempted_after_open: Arc<Mutex<Vec<Vec<u8>>>>,
    }
    impl Read for PartialWriteStallStream {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            self.inner.read(buf)
        }
    }
    impl Write for PartialWriteStallStream {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            if self.open_bytes_left > 0 {
                let take = buf.len().min(self.open_bytes_left);
                let n = self.inner.write(&buf[..take])?;
                self.open_bytes_left -= n;
                return Ok(n);
            }
            self.attempted_after_open.lock().unwrap().push(buf.to_vec());
            if self.data_bytes_left > 0 {
                let take = buf.len().min(self.data_bytes_left);
                self.after_open.lock().unwrap().extend_from_slice(&buf[..take]);
                self.data_bytes_left -= take;
                if self.data_bytes_left == 0
                    && let Some(tx) = self.stalled_tx.take()
                {
                    let _ = tx.send(());
                }
                return Ok(take);
            }
            Err(ErrorKind::WouldBlock.into())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    impl GuestStream for PartialWriteStallStream {
        fn set_timeouts(&self, read: Duration, write: Duration) -> io::Result<()> {
            self.inner.set_timeouts(read, write)
        }
        fn shutdown_both(&self) -> io::Result<()> {
            self.inner.shutdown_both()
        }
        fn is_writable(&self) -> bool {
            self.open_bytes_left > 0 || self.data_bytes_left > 0
        }
    }

    let hello_len = HEADER_LEN + HelloV2::new(1, DEFAULT_INITIAL_WINDOW).encode().unwrap().len();
    let run_mid_frame = |is_cancel: bool| {
        let cmd = ExecOpen {
            stdin: true,
            timeout_ms: if is_cancel { None } else { Some(80) },
            ..command("sleep", &["60"])
        };
        let open_len = HEADER_LEN + encode_open_v2(&OpenKind::Exec(cmd.clone())).unwrap().len();
        let (near, mut far) = stream_pair();
        let (stalled_tx, stalled_rx) = std::sync::mpsc::channel();
        let after_open = Arc::new(Mutex::new(Vec::new()));
        let attempted_after_open = Arc::new(Mutex::new(Vec::new()));
        let stream = PartialWriteStallStream {
            inner: near,
            open_bytes_left: hello_len + open_len,
            data_bytes_left: 20,
            stalled_tx: Some(stalled_tx),
            after_open: after_open.clone(),
            attempted_after_open: attempted_after_open.clone(),
        };
        let server = thread::spawn(move || {
            let mut decoder = V2FrameDecoder::new();
            let mut pending = Vec::new();
            let mut next = |far: &mut MockStream| loop {
                let mut left = &pending[..];
                let frame = decoder.next_frame(&mut left).unwrap();
                pending = left.to_vec();
                if let Some(frame) = frame {
                    return frame;
                }
                let mut buf = [0u8; 4096];
                let n = far.read(&mut buf).unwrap();
                assert!(n > 0, "unexpected EOF");
                pending.extend_from_slice(&buf[..n]);
            };
            let hello = next(&mut far);
            assert_eq!(hello.kind, FrameType::Hello);
            let mut reply = HelloV2::new(1, DEFAULT_INITIAL_WINDOW);
            reply.features = vec!["exec".into(), FEATURE_EXEC_STDIN.into()];
            far.write_all(
                &encode_frame(FrameType::Hello, CONNECTION_STREAM, &reply.encode().unwrap()).unwrap(),
            )
            .unwrap();
            let open = next(&mut far);
            assert_eq!(open.kind, FrameType::Open);
            // Wait until the client shuts down the socket on mid-frame abort.
            let mut drain = [0u8; 64];
            while matches!(far.read(&mut drain), Ok(1..)) {}
        });

        let opts = quick();
        let cancel_flag = opts.cancel.clone();
        let mut stalled_rx = Some(stalled_rx);
        let trigger = is_cancel.then(|| {
            let rx = stalled_rx.take().unwrap();
            thread::spawn(move || {
                rx.recv_timeout(Duration::from_secs(2)).expect("mid-frame stall reached");
                cancel_flag.store(true, Ordering::Release);
            })
        });
        let started = std::time::Instant::now();
        let res = run_exec_with_stdin(
            &V2Connector::new(stream),
            cmd,
            StdinSource::Bytes(Arc::from(vec![0x42u8; 4096])),
            Output::Kept { limit: 1024 },
            &opts,
        );
        if let Some(handle) = trigger {
            handle.join().unwrap();
        } else {
            stalled_rx.unwrap().recv_timeout(Duration::from_secs(2)).expect("mid-frame stall reached");
        }
        server.join().unwrap();
        let expected = if is_cancel { ExecError::Cancelled } else { ExecError::Timeout };
        assert_eq!(res.error(), Some(expected), "{res:?}");
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "mid-frame abort stalled: {:?}",
            started.elapsed()
        );
        // Exactly the 20 partial DATA bytes were written; no CANCEL frame was even attempted mid-frame.
        let written = after_open.lock().unwrap();
        assert_eq!(written.len(), 20, "unexpected bytes written after mid-frame stall: {}", written.len());
        assert_eq!(written[4], FrameType::Data as u8);
        let attempts = attempted_after_open.lock().unwrap();
        assert!(
            attempts.iter().all(|buf| !(buf.len() >= 5 && buf[4] == FrameType::Cancel as u8)),
            "CANCEL write was attempted mid-frame: {attempts:?}"
        );
    };
    run_mid_frame(true);
    run_mid_frame(false);

    // Frame-boundary cancel: when out_pos == 0 (waiting on open pipe), clean FrameType::Cancel IS sent.
    let (pipe_rx, _pipe_tx_open) = io::pipe().unwrap();
    let opts = quick();
    let cancel_flag = opts.cancel.clone();
    let (connector, mut broker) = MockV2BrokerEnd::pair();
    let server = thread::spawn(move || {
        broker.handshake_hello(&["exec", FEATURE_EXEC_STDIN]);
        let _ = broker.read_open();
        cancel_flag.store(true, Ordering::Release);
        let cancel = broker.next();
        assert_eq!(cancel.kind, FrameType::Cancel);
        broker.close_immediately();
    });
    let res = run_exec_with_stdin(
        &connector,
        command("cat", &[]),
        StdinSource::Fd(pipe_rx.into()),
        Output::Kept { limit: 1024 },
        &opts,
    );
    server.join().unwrap();
    assert_eq!(res.error(), Some(ExecError::Cancelled), "{res:?}");
}

#[test]
fn v2_exec_stdin_blocked_live_output_never_deadlocks_stdin_streaming() {
    /// Live writer that blocks on its very first write until `release_rx` signals that the guest
    /// has already received the entire stdin stream (including EOF).
    struct GatedLiveWriter {
        started_tx: Option<std::sync::mpsc::Sender<()>>,
        release_rx: Option<std::sync::mpsc::Receiver<()>>,
        buf: SharedBuf,
    }
    impl Write for GatedLiveWriter {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            if let Some(tx) = self.started_tx.take() {
                let _ = tx.send(());
            }
            if let Some(rx) = self.release_rx.take() {
                rx.recv_timeout(Duration::from_secs(5))
                    .expect("deadlock: guest never finished receiving stdin while live stdout was blocked");
            }
            self.buf.write(data)
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    let payload: Vec<u8> = (0..(256 * 1024 + 19)).map(|i| (i % 251) as u8).collect();
    let expected_in = payload.clone();
    let (started_tx, started_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let (connector, mut broker) = MockV2BrokerEnd::pair();
    let server = thread::spawn(move || {
        broker.handshake_hello(&["exec", FEATURE_EXEC_STDIN]);
        let req = broker.read_open();
        assert!(matches!(req, OpenRequestV2::Exec { stdin: true, .. }));
        // Emit 64 KiB stdout FIRST (blocking the host's LiveWriter), then wait for ALL stdin!
        broker.send(FrameType::Stdout, &vec![b'O'; 65_536]);
        started_rx.recv_timeout(Duration::from_secs(2)).expect("live writer started blocking");
        let mut got = Vec::new();
        loop {
            let frame = broker.next();
            assert_eq!(frame.kind, FrameType::Data);
            if frame.payload.is_empty() {
                break;
            }
            got.extend_from_slice(&frame.payload);
        }
        assert_eq!(got, expected_in);
        // Only now release the blocked stdout writer (simulates caller finishing stdin write then reading stdout).
        release_tx.send(()).unwrap();
        broker.send(FrameType::Stdout, b"tail");
        let res =
            encode_exec_result_v2(&ExecResultPayload { exit_code: Some(0), ..Default::default() }).unwrap();
        broker.send(FrameType::Result, &res);
    });

    let out_buf = SharedBuf::default();
    let live_out =
        GatedLiveWriter { started_tx: Some(started_tx), release_rx: Some(release_rx), buf: out_buf.clone() };
    let res = run_exec_with_stdin(
        &connector,
        command("cat", &[]),
        StdinSource::Stream(Box::new(io::Cursor::new(payload))),
        Output::Live { stdout: Box::new(live_out), stderr: Box::new(io::sink()) },
        &quick(),
    );
    server.join().unwrap();
    assert_eq!((res.exit_code(), res.error()), (Some(0), None), "{res:?}");
    let got_out = out_buf.bytes();
    assert_eq!(got_out.len(), 65_536 + 4);
    assert!(got_out[..65_536].iter().all(|&b| b == b'O'));
    assert_eq!(&got_out[65_536..], b"tail");
}

#[test]
fn v2_exec_stdin_blocked_live_output_preserves_early_result_after_broken_pipe_past_after_cancel() {
    struct TwoStageDelayedWriter {
        stage: usize,
        started_tx: [Option<std::sync::mpsc::Sender<()>>; 2],
        release_rx: [Option<std::sync::mpsc::Receiver<()>>; 2],
        buf: SharedBuf,
    }
    impl Write for TwoStageDelayedWriter {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            if self.stage < 2 {
                let idx = self.stage;
                self.stage += 1;
                if let Some(tx) = self.started_tx[idx].take() {
                    let _ = tx.send(());
                }
                if let Some(rx) = self.release_rx[idx].take() {
                    rx.recv_timeout(Duration::from_secs(5)).expect("release writer");
                }
            }
            self.buf.write(data)
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    let (started1_tx, started1_rx) = std::sync::mpsc::channel();
    let (started2_tx, started2_rx) = std::sync::mpsc::channel();
    let (release1_tx, release1_rx) = std::sync::mpsc::channel();
    let (release2_tx, release2_rx) = std::sync::mpsc::channel();
    let (connector, mut broker) = MockV2BrokerEnd::pair();
    let server = thread::spawn(move || {
        broker.handshake_hello(&["exec", FEATURE_EXEC_STDIN]);
        let _ = broker.read_open();
        // Emit two STDOUT frames + RESULT(exit_code: 0) and close both directions like the real
        // broker, so BrokenPipe/deaf starts and a second live write blocks past after_cancel too.
        broker.send(FrameType::Stdout, b"early-");
        broker.send(FrameType::Stdout, b"output");
        let res =
            encode_exec_result_v2(&ExecResultPayload { exit_code: Some(0), ..Default::default() }).unwrap();
        broker.send(FrameType::Result, &res);
        broker.close_immediately();
    });

    let mut opts = quick();
    opts.timing.after_cancel = Duration::from_millis(80);
    let releaser = thread::spawn(move || {
        started1_rx.recv_timeout(Duration::from_secs(2)).expect("first live writer started");
        // Hold first write blocked past after_cancel, then release it so the second frame starts
        // writing after deaf.until is initialized, and hold the second write past after_cancel too.
        thread::sleep(Duration::from_millis(200));
        release1_tx.send(()).unwrap();
        started2_rx.recv_timeout(Duration::from_secs(2)).expect("second live writer started");
        thread::sleep(Duration::from_millis(200));
        release2_tx.send(()).unwrap();
    });

    let out_buf = SharedBuf::default();
    let live_out = TwoStageDelayedWriter {
        stage: 0,
        started_tx: [Some(started1_tx), Some(started2_tx)],
        release_rx: [Some(release1_rx), Some(release2_rx)],
        buf: out_buf.clone(),
    };
    let res = run_exec_with_stdin(
        &connector,
        command("true", &[]),
        StdinSource::Bytes(Arc::from(vec![b'A'; 512 * 1024])),
        Output::Live { stdout: Box::new(live_out), stderr: Box::new(io::sink()) },
        &opts,
    );
    releaser.join().unwrap();
    server.join().unwrap();
    assert_eq!((res.exit_code(), res.error()), (Some(0), None), "{res:?}");
    assert_eq!(out_buf.bytes(), b"early-output");
}

#[test]
fn v2_exec_stdin_local_read_error_surfaces_promptly_while_data_is_backpressured() {
    /// Stream that lets HELLO and OPEN through, accepts 10 bytes of the first DATA frame, signals
    /// `stalled_tx` once backpressured, then stalls every subsequent write with `WouldBlock`.
    struct StallingDataStream {
        inner: MockStream,
        open_bytes_left: usize,
        data_bytes_left: usize,
        stalled_tx: Option<std::sync::mpsc::Sender<()>>,
    }
    impl Read for StallingDataStream {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            self.inner.read(buf)
        }
    }
    impl Write for StallingDataStream {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            if self.open_bytes_left > 0 {
                let take = buf.len().min(self.open_bytes_left);
                let n = self.inner.write(&buf[..take])?;
                self.open_bytes_left -= n;
                return Ok(n);
            }
            if self.data_bytes_left > 0 {
                let take = buf.len().min(self.data_bytes_left);
                self.data_bytes_left -= take;
                if self.data_bytes_left == 0
                    && let Some(tx) = self.stalled_tx.take()
                {
                    let _ = tx.send(());
                }
                return Ok(take);
            }
            Err(ErrorKind::WouldBlock.into())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    impl GuestStream for StallingDataStream {
        fn set_timeouts(&self, read: Duration, write: Duration) -> io::Result<()> {
            self.inner.set_timeouts(read, write)
        }
        fn shutdown_both(&self) -> io::Result<()> {
            self.inner.shutdown_both()
        }
        fn is_writable(&self) -> bool {
            self.open_bytes_left > 0 || self.data_bytes_left > 0
        }
    }

    struct ChunkThenFail {
        step: u8,
        stalled_rx: std::sync::mpsc::Receiver<()>,
    }
    impl Read for ChunkThenFail {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if self.step == 0 {
                self.step = 1;
                buf[..128].fill(b'X');
                Ok(128)
            } else {
                // Only fail AFTER the client has written part of chunk 1 and hit WouldBlock backpressure.
                self.stalled_rx.recv_timeout(Duration::from_secs(2)).expect("backpressure reached");
                Err(io::Error::new(ErrorKind::BrokenPipe, "stdin-broke-under-backpressure"))
            }
        }
    }

    let cmd = ExecOpen { stdin: true, ..command("sleep", &["60"]) };
    let hello_len = HEADER_LEN + HelloV2::new(1, DEFAULT_INITIAL_WINDOW).encode().unwrap().len();
    let open_len = HEADER_LEN + encode_open_v2(&OpenKind::Exec(cmd.clone())).unwrap().len();
    let (near, mut far) = stream_pair();
    let (stalled_tx, stalled_rx) = std::sync::mpsc::channel();
    let stream = StallingDataStream {
        inner: near,
        open_bytes_left: hello_len + open_len,
        data_bytes_left: 10,
        stalled_tx: Some(stalled_tx),
    };
    let server = thread::spawn(move || {
        let mut decoder = V2FrameDecoder::new();
        let mut pending = Vec::new();
        let mut next = |far: &mut MockStream| loop {
            let mut left = &pending[..];
            let frame = decoder.next_frame(&mut left).unwrap();
            pending = left.to_vec();
            if let Some(frame) = frame {
                return frame;
            }
            let mut buf = [0u8; 4096];
            let n = far.read(&mut buf).unwrap();
            assert!(n > 0);
            pending.extend_from_slice(&buf[..n]);
        };
        let _hello = next(&mut far);
        let mut reply = HelloV2::new(1, DEFAULT_INITIAL_WINDOW);
        reply.features = vec!["exec".into(), FEATURE_EXEC_STDIN.into()];
        far.write_all(&encode_frame(FrameType::Hello, CONNECTION_STREAM, &reply.encode().unwrap()).unwrap())
            .unwrap();
        let _open = next(&mut far);
        let mut drain = [0u8; 64];
        while matches!(far.read(&mut drain), Ok(1..)) {}
    });

    let started = std::time::Instant::now();
    let res = run_exec_with_stdin(
        &V2Connector::new(stream),
        cmd,
        StdinSource::Stream(Box::new(ChunkThenFail { step: 0, stalled_rx })),
        Output::Kept { limit: 1024 },
        &quick(),
    );
    server.join().unwrap();
    assert_eq!(res.error(), Some(ExecError::StartFailed), "{res:?}");
    assert!(res.message.as_deref().unwrap_or("").contains("stdin-broke-under-backpressure"), "{res:?}");
    assert!(started.elapsed() < Duration::from_secs(2), "read error stalled under backpressure");
}

#[test]
fn v2_exec_stdin_local_read_error_cancels_guest_and_never_sends_fake_eof() {
    /// Fails once the broker has the first part: an error goes before input that still waits to be sent.
    struct FailMidway {
        started: bool,
        part_arrived: mpsc::Receiver<()>,
    }
    impl Read for FailMidway {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if !self.started {
                self.started = true;
                buf[..4].copy_from_slice(b"part");
                Ok(4)
            } else {
                let _ = self.part_arrived.recv();
                Err(io::Error::new(ErrorKind::PermissionDenied, "disk read failed"))
            }
        }
    }

    let (connector, mut broker) = MockV2BrokerEnd::pair();
    let (arrived, part_arrived) = mpsc::channel();
    let server = thread::spawn(move || {
        broker.handshake_hello(&["exec", FEATURE_EXEC_STDIN]);
        let _ = broker.read_open();
        let first = broker.next();
        assert_eq!((first.kind, first.payload.as_slice()), (FrameType::Data, &b"part"[..]));
        arrived.send(()).unwrap();
        let cancel = broker.next();
        assert_eq!(cancel.kind, FrameType::Cancel, "local stdin error must cancel, not send 0-byte EOF");
        broker.close_immediately();
    });

    let res = run_exec_with_stdin(
        &connector,
        command("cat", &[]),
        StdinSource::Stream(Box::new(FailMidway { started: false, part_arrived })),
        Output::Kept { limit: 1024 },
        &quick(),
    );
    server.join().unwrap();
    assert_eq!(res.error(), Some(ExecError::StartFailed), "{res:?}");
    assert!(res.message.as_deref().unwrap_or("").contains("Could not read standard input"), "{res:?}");
}

#[test]
fn v2_exec_stdin_reset_after_data_is_connection_lost_not_untaken() {
    struct ResetOnReadAfterData {
        inner: MockStream,
        reads: usize,
        writes: usize,
    }
    impl Read for ResetOnReadAfterData {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            self.reads += 1;
            if self.reads == 1 { self.inner.read(buf) } else { Err(ErrorKind::ConnectionReset.into()) }
        }
    }
    impl Write for ResetOnReadAfterData {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.writes += 1;
            self.inner.write(buf)
        }
        fn flush(&mut self) -> io::Result<()> {
            self.inner.flush()
        }
    }
    impl GuestStream for ResetOnReadAfterData {
        fn set_timeouts(&self, read: Duration, write: Duration) -> io::Result<()> {
            self.inner.set_timeouts(read, write)
        }
        fn shutdown_both(&self) -> io::Result<()> {
            self.inner.shutdown_both()
        }
    }

    let (near, mut far) = stream_pair();
    let server = thread::spawn(move || {
        let mut decoder = V2FrameDecoder::new();
        let mut pending = Vec::new();
        let mut next = |far: &mut MockStream| loop {
            let mut left = &pending[..];
            let frame = decoder.next_frame(&mut left).unwrap();
            pending = left.to_vec();
            if let Some(frame) = frame {
                return frame;
            }
            let mut buf = [0u8; 4096];
            let n = far.read(&mut buf).unwrap();
            assert!(n > 0, "unexpected EOF");
            pending.extend_from_slice(&buf[..n]);
        };
        let hello = next(&mut far);
        assert_eq!(hello.kind, FrameType::Hello);
        let mut reply = HelloV2::new(1, DEFAULT_INITIAL_WINDOW);
        reply.features = vec!["exec".into(), FEATURE_EXEC_STDIN.into()];
        far.write_all(&encode_frame(FrameType::Hello, CONNECTION_STREAM, &reply.encode().unwrap()).unwrap())
            .unwrap();
        let open = next(&mut far);
        assert_eq!(open.kind, FrameType::Open);
        let data = next(&mut far);
        assert_eq!(data.kind, FrameType::Data);
    });
    let connector = V2Connector::new(ResetOnReadAfterData { inner: near, reads: 0, writes: 0 });
    let res = run_exec_with_stdin(
        &connector,
        command("cat", &[]),
        StdinSource::Bytes(Arc::from(&b"hello"[..])),
        Output::Kept { limit: 1024 },
        &quick(),
    );
    server.join().unwrap();
    assert_eq!(res.error(), Some(ExecError::ConnectionLost), "{res:?}");
}

/// Cancelling mid-stdin-`DATA`-frame caps the remainder at ~500 ms even when the peer trickles small bites.
#[test]
fn stdin_mid_frame_cancel_caps_small_bites_at_500ms() {
    use std::os::unix::net::UnixStream;
    use std::sync::OnceLock;
    use std::sync::atomic::AtomicBool;
    use std::time::Instant;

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
        fn is_writable(&self) -> bool {
            self.stream.is_writable()
        }
        fn wait_ready(&self, want_read: bool, want_write: bool, timeout: Duration) -> bool {
            self.stream.wait_ready(want_read, want_write, timeout)
        }
        fn is_all_taken(&self) -> bool {
            self.stream.is_all_taken()
        }
    }

    let options = super::ExecOptions::default();
    let asked = Arc::new(OnceLock::new());
    let (stream, server) = UnixStream::pair().unwrap();
    let bites = SmallBites { stream, cancel: options.cancel.clone(), asked: asked.clone() };
    let connector = V2Connector::new(bites);
    let mut broker = MockV2BrokerEnd::from_stream(server);
    let guest = thread::spawn(move || {
        broker.handshake_hello(&["exec", FEATURE_EXEC_STDIN]);
        let _ = broker.read_open();
        // The partial 64 KiB DATA frame never finishes within 500 ms.
        broker.try_next().is_none()
    });
    let res = run_exec_with_stdin(
        &connector,
        command("cat", &[]),
        StdinSource::Bytes(Arc::from(vec![b'x'; MAX_PAYLOAD_LEN])),
        Output::Kept { limit: 1024 },
        &options,
    );
    let took = asked.get().unwrap().elapsed();
    assert!(took < Duration::from_millis(1500), "mid-frame cancel took {took:?}");
    assert_eq!(res.error(), Some(ExecError::Cancelled), "{res:?}");
    let message = res.message.unwrap();
    assert!(message.contains("The guest didn't confirm that it ended."), "{message}");
    drop(connector);
    assert!(guest.join().unwrap());
}
