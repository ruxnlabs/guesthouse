// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
use super::{AsyncStdinReader, StdinPoll, StdinSource};
use crate::cli::Problem;
use crate::cli::exec as cli_exec;
use crate::guest_exec::agent_sock::{AGENT_V2_SOCKET_NAME, AgentSockConnector};
use crate::guest_exec::connect::{ConnectError, GuestConnector, GuestPathStyle, GuestStream};
use crate::guest_exec::mock_v2::{MockBroker, MockExecReply, MockOutcome, dummy_exec};
use crate::guest_exec::promise::NO_STDIN_MESSAGE;
use crate::guest_exec::v2_client::{ExecOptions, Output, Timing, run_exec, run_exec_with_stdin};
use guesthouse_guest_exec::frame::CONNECTION_STREAM;
use guesthouse_guest_exec::v2::{
    CLIENT_STREAM_ID, DEFAULT_INITIAL_WINDOW, FEATURE_EXEC_STDIN, HelloV2, OpenRequestV2, V2FrameDecoder,
    encode_exec_result_v2,
};
use guesthouse_guest_exec::{
    CreditPayload, ExecError, ExecResultPayload, Frame, FrameType, MAX_PAYLOAD_LEN, OpenKind, encode_frame,
};
use std::io::{self, ErrorKind, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

struct SharedBuf(Arc<Mutex<Vec<u8>>>);

impl Write for SharedBuf {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct ChunkedReader {
    data: Vec<u8>,
    pos: usize,
    chunk_size: usize,
}

impl Read for ChunkedReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.pos >= self.data.len() {
            return Ok(0);
        }
        let take = (self.data.len() - self.pos).min(self.chunk_size).min(buf.len());
        buf[..take].copy_from_slice(&self.data[self.pos..self.pos + take]);
        self.pos += take;
        Ok(take)
    }
}

struct EndlessReader {
    chunk: Vec<u8>,
}

impl Read for EndlessReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let take = buf.len().min(self.chunk.len());
        buf[..take].copy_from_slice(&self.chunk[..take]);
        Ok(take)
    }
}

struct FailingReader {
    first_chunk: Option<Vec<u8>>,
    error_message: &'static str,
}

impl Read for FailingReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if let Some(chunk) = self.first_chunk.take() {
            let take = chunk.len().min(buf.len());
            buf[..take].copy_from_slice(&chunk[..take]);
            return Ok(take);
        }
        Err(io::Error::other(self.error_message))
    }
}

fn fast_timing() -> Timing {
    Timing {
        late: Duration::from_millis(40),
        after_cancel: Duration::from_secs(2),
        look: Duration::from_millis(15),
        write: Duration::from_secs(2),
    }
}

fn send_v2(stream: &mut UnixStream, kind: FrameType, stream_id: u32, payload: &[u8]) -> io::Result<()> {
    let raw = encode_frame(kind, stream_id, payload).map_err(io::Error::other)?;
    stream.write_all(&raw)?;
    stream.flush()
}

fn read_next_frame(
    stream: &mut UnixStream,
    decoder: &mut V2FrameDecoder,
    pending: &mut Vec<u8>,
    buf: &mut [u8],
) -> io::Result<Option<Frame>> {
    loop {
        if !pending.is_empty() {
            let mut slice = pending.as_slice();
            let res = decoder.next_frame(&mut slice);
            let consumed = pending.len() - slice.len();
            pending.drain(..consumed);
            match res {
                Ok(Some(frame)) => return Ok(Some(frame)),
                Ok(None) => {}
                Err(err) => return Err(io::Error::new(ErrorKind::InvalidData, err.to_string())),
            }
        }
        match stream.read(buf) {
            Ok(0) => return Ok(None),
            Ok(n) => pending.extend_from_slice(&buf[..n]),
            Err(err) if err.kind() == ErrorKind::Interrupted => {}
            Err(err) => return Err(err),
        }
    }
}

struct RecordedFrames {
    saw_hello: bool,
    open_stdin: Option<bool>,
    data_chunks: Vec<Vec<u8>>,
    saw_eof_data: bool,
    saw_cancel: bool,
}

fn spawn_recording_cancel_server(
    socket: &Path,
    hello: HelloV2,
) -> (Arc<Mutex<RecordedFrames>>, thread::JoinHandle<()>) {
    let _ = std::fs::remove_file(socket);
    let listener = UnixListener::bind(socket).unwrap();
    let rec = Arc::new(Mutex::new(RecordedFrames {
        saw_hello: false,
        open_stdin: None,
        data_chunks: Vec::new(),
        saw_eof_data: false,
        saw_cancel: false,
    }));
    let rec_bg = rec.clone();
    let handle = thread::spawn(move || {
        let Ok((mut stream, _)) = listener.accept() else { return };
        let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(3)));
        let mut decoder = V2FrameDecoder::new();
        let mut pending = Vec::new();
        let mut buf = vec![0u8; MAX_PAYLOAD_LEN];
        while let Ok(Some(frame)) = read_next_frame(&mut stream, &mut decoder, &mut pending, &mut buf) {
            match frame.kind {
                FrameType::Hello if frame.stream_id == CONNECTION_STREAM => {
                    rec_bg.lock().unwrap().saw_hello = true;
                    let payload = hello.encode().unwrap();
                    let _ = send_v2(&mut stream, FrameType::Hello, CONNECTION_STREAM, &payload);
                }
                FrameType::Open if frame.stream_id == CLIENT_STREAM_ID => {
                    if let Ok(OpenRequestV2::Exec { stdin, .. }) =
                        serde_json::from_slice::<OpenRequestV2>(&frame.payload)
                    {
                        rec_bg.lock().unwrap().open_stdin = Some(stdin);
                    }
                }
                FrameType::Data if frame.stream_id == CLIENT_STREAM_ID => {
                    let mut guard = rec_bg.lock().unwrap();
                    if frame.payload.is_empty() {
                        guard.saw_eof_data = true;
                    } else {
                        let len = frame.payload.len() as u32;
                        guard.data_chunks.push(frame.payload);
                        drop(guard);
                        let _ = send_v2(
                            &mut stream,
                            FrameType::Credit,
                            CLIENT_STREAM_ID,
                            &CreditPayload(len).encode(),
                        );
                    }
                }
                FrameType::Cancel if frame.stream_id == CLIENT_STREAM_ID => {
                    rec_bg.lock().unwrap().saw_cancel = true;
                    let payload = encode_exec_result_v2(&ExecResultPayload {
                        exit_code: None,
                        error: Some(ExecError::Cancelled),
                        message: Some("cancelled".into()),
                        duration_ms: 5,
                        killed_children: true,
                        lens: None,
                    })
                    .unwrap();
                    let _ = send_v2(&mut stream, FrameType::Result, CLIENT_STREAM_ID, &payload);
                    break;
                }
                _ => break,
            }
        }
    });
    (rec, handle)
}

#[test]
fn stdin_source_debug_never_leaks_bytes_and_abandon_does_not_hang_open_pipe() {
    let secret = b"SUPER_SECRET_STDIN_CONTENT_42".to_vec();
    let src = StdinSource::Bytes(secret.clone());
    assert!(src.is_enabled());
    assert!(!StdinSource::None.is_enabled());
    let dbg = format!("{src:?}");
    assert!(!dbg.contains("SUPER_SECRET_STDIN_CONTENT_42"), "Debug leaked stdin: {dbg}");
    assert!(dbg.contains(&secret.len().to_string()), "Debug missing byte length: {dbg}");

    let poll_dbg = format!("{:?}", StdinPoll::Data(secret));
    assert!(!poll_dbg.contains("SUPER_SECRET_STDIN_CONTENT_42"), "StdinPoll Debug leaked: {poll_dbg}");

    let (pipe_rx, _pipe_tx) = UnixStream::pair().unwrap();
    let mut reader = AsyncStdinReader::start(StdinSource::Reader(Box::new(pipe_rx))).unwrap().unwrap();
    assert!(matches!(reader.poll_chunk(Duration::from_millis(10)), StdinPoll::Pending));
    let start = Instant::now();
    reader.abandon();
    drop(reader);
    assert!(start.elapsed() < Duration::from_secs(1), "abandon hung on open pipe");
}

#[test]
fn binary_round_trip_all_256_bytes_multi_chunk_exceeding_initial_window() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let sock = dir.path().join(AGENT_V2_SOCKET_NAME);
    let initial_window = MAX_PAYLOAD_LEN as u32;
    let payload: Vec<u8> = (0u8..=255).cycle().take(MAX_PAYLOAD_LEN * 4 + 319).collect();
    assert!(payload.contains(&0x00));
    assert!(payload.contains(&0xFF));
    assert!(std::str::from_utf8(&payload).is_err());

    let broker = MockBroker::start_with_hello(&sock, 2, HelloV2::new(8, initial_window), |_| {
        MockOutcome::Exec(MockExecReply::EchoStdin { exit_code: 0, stderr: b"ok-err".to_vec() })
    });
    let conn = AgentSockConnector::for_socket(sock, GuestPathStyle::Posix);

    // 1. StdinSource::Bytes
    let stdout_bytes = Arc::new(Mutex::new(Vec::new()));
    let stderr_bytes = Arc::new(Mutex::new(Vec::new()));
    let res = run_exec_with_stdin(
        &conn,
        dummy_exec("cat"),
        StdinSource::Bytes(payload.clone()),
        Output::Live {
            stdout: Box::new(SharedBuf(stdout_bytes.clone())),
            stderr: Box::new(SharedBuf(stderr_bytes.clone())),
        },
        &ExecOptions::default(),
    );
    assert_eq!(res.error(), None);
    assert_eq!(res.exit_code(), Some(0));
    assert_eq!(*stdout_bytes.lock().unwrap(), payload);
    assert_eq!(*stderr_bytes.lock().unwrap(), b"ok-err");

    // 2. StdinSource::Reader with non-power-of-two chunk sizes
    let stdout_reader = Arc::new(Mutex::new(Vec::new()));
    let stderr_reader = Arc::new(Mutex::new(Vec::new()));
    let chunked = ChunkedReader { data: payload.clone(), pos: 0, chunk_size: 7_777 };
    let res2 = run_exec_with_stdin(
        &conn,
        dummy_exec("cat"),
        StdinSource::Reader(Box::new(chunked)),
        Output::Live {
            stdout: Box::new(SharedBuf(stdout_reader.clone())),
            stderr: Box::new(SharedBuf(stderr_reader.clone())),
        },
        &ExecOptions::default(),
    );
    assert_eq!(res2.error(), None);
    assert_eq!(res2.exit_code(), Some(0));
    assert_eq!(*stdout_reader.lock().unwrap(), payload);
    assert_eq!(*stderr_reader.lock().unwrap(), b"ok-err");

    let recorded = broker.recorded_v2.clone();
    broker.join();
    let opens = recorded.lock().unwrap();
    assert_eq!(opens.len(), 2);
    for open in opens.iter() {
        assert!(
            matches!(open, OpenRequestV2::Exec { stdin: true, .. }),
            "expected stdin: true, got {open:?}"
        );
    }
}

#[test]
fn empty_bytes_stdin_negotiates_and_sends_eof() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let sock = dir.path().join(AGENT_V2_SOCKET_NAME);
    let broker = MockBroker::start(&sock, 1, |_| {
        MockOutcome::Exec(MockExecReply::EchoStdin { exit_code: 0, stderr: vec![] })
    });
    let conn = AgentSockConnector::for_socket(sock, GuestPathStyle::Posix);
    let res = run_exec_with_stdin(
        &conn,
        dummy_exec("cat"),
        StdinSource::Bytes(vec![]),
        Output::Kept { limit: 1024 },
        &ExecOptions::default(),
    );
    assert_eq!(res.error(), None);
    assert_eq!(res.exit_code(), Some(0));
    assert_eq!(res.stdout, "");

    let recorded = broker.recorded_v2.clone();
    broker.join();
    let opens = recorded.lock().unwrap();
    assert_eq!(opens.len(), 1);
    assert!(matches!(&opens[0], OpenRequestV2::Exec { stdin: true, .. }));
}

#[test]
fn older_guest_without_exec_stdin_fails_without_sending_open() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let sock = dir.path().join(AGENT_V2_SOCKET_NAME);
    let mut old_hello = HelloV2::new(8, DEFAULT_INITIAL_WINDOW);
    old_hello.features.retain(|f| f != FEATURE_EXEC_STDIN);
    assert!(!old_hello.has(FEATURE_EXEC_STDIN));

    let broker = MockBroker::start_with_hello(&sock, 2, old_hello, |_| {
        panic!("OPEN must never be sent to an older guest lacking exec_stdin")
    });
    let conn = AgentSockConnector::for_socket(sock, GuestPathStyle::Posix);

    for source in [StdinSource::Bytes(b"payload".to_vec()), StdinSource::Bytes(vec![])] {
        let res = run_exec_with_stdin(
            &conn,
            dummy_exec("cat"),
            source,
            Output::Kept { limit: 1024 },
            &ExecOptions::default(),
        );
        assert_eq!(res.error(), Some(ExecError::StartFailed));
        assert_eq!(res.exit_code(), None);
        assert_eq!(res.message.as_deref(), Some(NO_STDIN_MESSAGE));
    }

    let recorded = broker.recorded.clone();
    broker.join();
    assert!(recorded.lock().unwrap().is_empty(), "OPEN must not be sent when exec_stdin is unsupported");
}

#[test]
fn default_stdin_none_sends_stdin_false_without_hello_and_works_on_older_guest() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let sock = dir.path().join(AGENT_V2_SOCKET_NAME);
    let listener = UnixListener::bind(&sock).unwrap();
    let saw_first_kind = Arc::new(Mutex::new(None::<FrameType>));
    let saw_stdin_flag = Arc::new(Mutex::new(None::<bool>));
    let kind_bg = saw_first_kind.clone();
    let stdin_bg = saw_stdin_flag.clone();

    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
        let mut decoder = V2FrameDecoder::new();
        let mut pending = Vec::new();
        let mut buf = vec![0u8; MAX_PAYLOAD_LEN];
        let first = read_next_frame(&mut stream, &mut decoder, &mut pending, &mut buf).unwrap().unwrap();
        *kind_bg.lock().unwrap() = Some(first.kind);
        if first.kind == FrameType::Open
            && let Ok(OpenRequestV2::Exec { stdin, .. }) =
                serde_json::from_slice::<OpenRequestV2>(&first.payload)
        {
            *stdin_bg.lock().unwrap() = Some(stdin);
        }
        let _ = send_v2(&mut stream, FrameType::Stdout, CLIENT_STREAM_ID, b"hello-old");
        let payload = encode_exec_result_v2(&ExecResultPayload {
            exit_code: Some(0),
            error: None,
            message: None,
            duration_ms: 2,
            killed_children: false,
            lens: None,
        })
        .unwrap();
        let _ = send_v2(&mut stream, FrameType::Result, CLIENT_STREAM_ID, &payload);
    });

    let conn = AgentSockConnector::for_socket(sock, GuestPathStyle::Posix);
    let cmd = dummy_exec("echo");
    let res = run_exec(&conn, cmd, Output::Kept { limit: 1024 }, &ExecOptions::default());
    server.join().unwrap();

    assert_eq!(res.error(), None);
    assert_eq!(res.exit_code(), Some(0));
    assert_eq!(res.stdout, "hello-old");
    assert_eq!(*saw_first_kind.lock().unwrap(), Some(FrameType::Open), "no HELLO when StdinSource::None");
    assert_eq!(*saw_stdin_flag.lock().unwrap(), Some(false), "stdin must be false when StdinSource::None");
}

#[test]
fn early_guest_exit_returns_guest_result_without_hanging_blocked_or_flooding_stdin() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let sock = dir.path().join(AGENT_V2_SOCKET_NAME);
    let broker = MockBroker::start(&sock, 2, |open| match open {
        OpenKind::Exec(req) if req.command == "blocked" => MockOutcome::Exec(MockExecReply::EarlyExit {
            stop_after: 32,
            stdout: b"early-blocked".to_vec(),
            exit_code: 0,
        }),
        _ => MockOutcome::Exec(MockExecReply::EarlyExit {
            stop_after: 1024,
            stdout: b"early-flood".to_vec(),
            exit_code: 42,
        }),
    });
    let conn = AgentSockConnector::for_socket(sock, GuestPathStyle::Posix);

    // 1. Open pipe sends 64 bytes then stays open (blocking reader indefinitely).
    let (pipe_rx, mut pipe_tx) = UnixStream::pair().unwrap();
    pipe_tx.write_all(&[b'x'; 64]).unwrap();
    let start = Instant::now();
    let res = run_exec_with_stdin(
        &conn,
        dummy_exec("blocked"),
        StdinSource::Reader(Box::new(pipe_rx)),
        Output::Kept { limit: 1024 },
        &ExecOptions { cancel: Arc::new(AtomicBool::new(false)), timing: fast_timing() },
    );
    assert!(start.elapsed() < Duration::from_secs(2), "early exit hung on blocked pipe");
    assert_eq!(res.error(), None);
    assert_eq!(res.exit_code(), Some(0));
    assert_eq!(res.stdout, "early-blocked");
    drop(pipe_tx);

    // 2. Endless stdin stream triggers socket write error after guest exits early; result is preserved.
    let endless = EndlessReader { chunk: vec![b'Z'; MAX_PAYLOAD_LEN] };
    let res2 = run_exec_with_stdin(
        &conn,
        dummy_exec("flood"),
        StdinSource::Reader(Box::new(endless)),
        Output::Kept { limit: 1024 },
        &ExecOptions { cancel: Arc::new(AtomicBool::new(false)), timing: fast_timing() },
    );
    assert_eq!(res2.error(), None);
    assert_eq!(res2.exit_code(), Some(42));
    assert_eq!(res2.stdout, "early-flood");

    broker.join();
}

#[test]
fn explicit_cancel_while_stdin_blocked_does_not_hang_or_send_eof() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let sock = dir.path().join(AGENT_V2_SOCKET_NAME);
    let (recorded, server) = spawn_recording_cancel_server(&sock, HelloV2::new(8, DEFAULT_INITIAL_WINDOW));

    let (pipe_rx, _pipe_tx) = UnixStream::pair().unwrap();
    let cancel = Arc::new(AtomicBool::new(false));
    let cancel_bg = cancel.clone();
    thread::spawn(move || {
        thread::sleep(Duration::from_millis(60));
        cancel_bg.store(true, Ordering::Release);
    });

    let conn = AgentSockConnector::for_socket(sock, GuestPathStyle::Posix);
    let start = Instant::now();
    let res = run_exec_with_stdin(
        &conn,
        dummy_exec("cat"),
        StdinSource::Reader(Box::new(pipe_rx)),
        Output::Kept { limit: 1024 },
        &ExecOptions { cancel, timing: fast_timing() },
    );
    server.join().unwrap();

    assert!(start.elapsed() < Duration::from_secs(2), "cancel hung on blocked stdin");
    assert_eq!(res.error(), Some(ExecError::Cancelled));
    assert_eq!(res.exit_code(), None);
    let rec = recorded.lock().unwrap();
    assert!(rec.saw_hello);
    assert_eq!(rec.open_stdin, Some(true));
    assert!(rec.saw_cancel, "expected CANCEL frame");
    assert!(!rec.saw_eof_data, "must not send 0-byte EOF after cancel");
}

#[test]
fn timeout_while_stdin_blocked_does_not_hang_or_send_eof() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let sock = dir.path().join(AGENT_V2_SOCKET_NAME);
    let (recorded, server) = spawn_recording_cancel_server(&sock, HelloV2::new(8, DEFAULT_INITIAL_WINDOW));

    let (pipe_rx, _pipe_tx) = UnixStream::pair().unwrap();
    let conn = AgentSockConnector::for_socket(sock, GuestPathStyle::Posix);
    let mut cmd = dummy_exec("cat");
    cmd.timeout_ms = Some(60);

    let start = Instant::now();
    let res = run_exec_with_stdin(
        &conn,
        cmd,
        StdinSource::Reader(Box::new(pipe_rx)),
        Output::Kept { limit: 1024 },
        &ExecOptions { cancel: Arc::new(AtomicBool::new(false)), timing: fast_timing() },
    );
    server.join().unwrap();

    assert!(start.elapsed() < Duration::from_secs(2), "timeout hung on blocked stdin");
    assert_eq!(res.error(), Some(ExecError::Timeout));
    assert_eq!(res.exit_code(), None);
    let rec = recorded.lock().unwrap();
    assert!(rec.saw_hello);
    assert_eq!(rec.open_stdin, Some(true));
    assert!(rec.saw_cancel, "expected CANCEL frame on timeout");
    assert!(!rec.saw_eof_data, "must not send 0-byte EOF after timeout");
}

#[test]
fn local_stdin_read_error_cancels_without_eof_and_never_leaks_stdin() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let sock = dir.path().join(AGENT_V2_SOCKET_NAME);
    let (recorded, server) = spawn_recording_cancel_server(&sock, HelloV2::new(8, DEFAULT_INITIAL_WINDOW));

    let secret = b"TOP_SECRET_STDIN_PAYLOAD_999".to_vec();
    let reader =
        FailingReader { first_chunk: Some(secret.clone()), error_message: "simulated pipe read failure" };
    let conn = AgentSockConnector::for_socket(sock, GuestPathStyle::Posix);

    let res = run_exec_with_stdin(
        &conn,
        dummy_exec("cat"),
        StdinSource::Reader(Box::new(reader)),
        Output::Kept { limit: 1024 },
        &ExecOptions { cancel: Arc::new(AtomicBool::new(false)), timing: fast_timing() },
    );
    server.join().unwrap();

    assert_eq!(res.error(), Some(ExecError::StartFailed));
    assert_eq!(res.exit_code(), None);
    let msg = res.message.as_deref().unwrap_or("");
    assert!(msg.contains("Could not read standard input"), "unexpected message: {msg}");
    assert!(msg.contains("simulated pipe read failure"), "unexpected message: {msg}");
    assert!(!msg.contains("TOP_SECRET_STDIN_PAYLOAD_999"), "stdin content leaked in error: {msg}");

    let rec = recorded.lock().unwrap();
    assert!(rec.data_chunks.is_empty() || rec.data_chunks == vec![secret]);
    assert!(rec.saw_cancel, "expected CANCEL after local stdin error");
    assert!(!rec.saw_eof_data, "must never send 0-byte EOF on local stdin read error");
}

#[test]
fn slow_guest_credit_backpressure_exceeding_write_timeout_does_not_fail() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let sock = dir.path().join(AGENT_V2_SOCKET_NAME);
    let listener = UnixListener::bind(&sock).unwrap();
    let initial_window = MAX_PAYLOAD_LEN as u32;
    let payload: Vec<u8> = (0u8..=255).cycle().take(MAX_PAYLOAD_LEN * 2).collect();

    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(3)));
        let mut decoder = V2FrameDecoder::new();
        let mut pending = Vec::new();
        let mut buf = vec![0u8; MAX_PAYLOAD_LEN];

        let hello = read_next_frame(&mut stream, &mut decoder, &mut pending, &mut buf).unwrap().unwrap();
        assert_eq!(hello.kind, FrameType::Hello);
        let reply = HelloV2::new(8, initial_window).encode().unwrap();
        send_v2(&mut stream, FrameType::Hello, CONNECTION_STREAM, &reply).unwrap();

        let open = read_next_frame(&mut stream, &mut decoder, &mut pending, &mut buf).unwrap().unwrap();
        assert_eq!(open.kind, FrameType::Open);

        // Read first full window without granting credit, sleep past client `timing.write` while emitting stdout.
        let mut received = Vec::new();
        while received.len() < initial_window as usize {
            let f = read_next_frame(&mut stream, &mut decoder, &mut pending, &mut buf).unwrap().unwrap();
            assert_eq!(f.kind, FrameType::Data);
            received.extend_from_slice(&f.payload);
        }
        send_v2(&mut stream, FrameType::Stdout, CLIENT_STREAM_ID, b"slow-guest-working:").unwrap();
        thread::sleep(Duration::from_millis(150));
        send_v2(&mut stream, FrameType::Credit, CLIENT_STREAM_ID, &CreditPayload(initial_window).encode())
            .unwrap();

        loop {
            let f = read_next_frame(&mut stream, &mut decoder, &mut pending, &mut buf).unwrap().unwrap();
            assert_eq!(f.kind, FrameType::Data);
            if f.payload.is_empty() {
                break;
            }
            received.extend_from_slice(&f.payload);
        }
        let summary = format!("len={}", received.len());
        send_v2(&mut stream, FrameType::Stdout, CLIENT_STREAM_ID, summary.as_bytes()).unwrap();
        let result = encode_exec_result_v2(&ExecResultPayload {
            exit_code: Some(0),
            error: None,
            message: None,
            duration_ms: 160,
            killed_children: false,
            lens: None,
        })
        .unwrap();
        send_v2(&mut stream, FrameType::Result, CLIENT_STREAM_ID, &result).unwrap();
    });

    let conn = AgentSockConnector::for_socket(sock, GuestPathStyle::Posix);
    let opts = ExecOptions {
        cancel: Arc::new(AtomicBool::new(false)),
        timing: Timing {
            late: Duration::from_secs(1),
            after_cancel: Duration::from_secs(1),
            look: Duration::from_millis(15),
            write: Duration::from_millis(50),
        },
    };
    let res = run_exec_with_stdin(
        &conn,
        dummy_exec("slow"),
        StdinSource::Bytes(payload),
        Output::Kept { limit: 1024 },
        &opts,
    );
    server.join().unwrap();

    assert_eq!(res.error(), None);
    assert_eq!(res.exit_code(), Some(0));
    assert_eq!(res.stdout, format!("slow-guest-working:len={}", MAX_PAYLOAD_LEN * 2));
}

struct MidFrameCancelStream {
    hello_reply: Vec<u8>,
    read_pos: usize,
    writes_after_open: Arc<Mutex<Vec<u8>>>,
    saw_hello: bool,
    saw_open: bool,
    partial_written: bool,
    shutdown_called: Arc<AtomicBool>,
    cancel: Arc<AtomicBool>,
}

impl Read for MidFrameCancelStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.shutdown_called.load(Ordering::Acquire) {
            return Ok(0);
        }
        if self.saw_hello && self.read_pos < self.hello_reply.len() {
            let take = (self.hello_reply.len() - self.read_pos).min(buf.len());
            buf[..take].copy_from_slice(&self.hello_reply[self.read_pos..self.read_pos + take]);
            self.read_pos += take;
            return Ok(take);
        }
        Err(ErrorKind::WouldBlock.into())
    }
}

impl Write for MidFrameCancelStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if !self.saw_hello {
            self.saw_hello = true;
            return Ok(buf.len());
        }
        if !self.saw_open {
            self.saw_open = true;
            return Ok(buf.len());
        }
        if !self.partial_written {
            self.partial_written = true;
            let partial = buf.len().min(4);
            self.writes_after_open.lock().unwrap().extend_from_slice(&buf[..partial]);
            self.cancel.store(true, Ordering::Release);
            return Ok(partial);
        }
        self.writes_after_open.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl GuestStream for MidFrameCancelStream {
    fn set_timeouts(&mut self, _read: Duration, _write: Duration) -> io::Result<()> {
        Ok(())
    }

    fn shutdown_both(&mut self) -> io::Result<()> {
        self.shutdown_called.store(true, Ordering::Release);
        Ok(())
    }

    fn has_readable(&self) -> bool {
        self.shutdown_called.load(Ordering::Acquire)
            || (self.saw_hello && self.read_pos < self.hello_reply.len())
    }

    fn is_writable(&self) -> bool {
        !self.partial_written
    }
}

struct SingleStreamConnector(Mutex<Option<Box<dyn GuestStream>>>);

impl GuestConnector for SingleStreamConnector {
    fn connect(&self) -> Result<Box<dyn GuestStream>, ConnectError> {
        Ok(self.0.lock().unwrap().take().expect("stream already taken"))
    }
}

#[test]
fn cancel_mid_data_frame_does_not_inject_cancel_frame_into_partial_write() {
    let cancel = Arc::new(AtomicBool::new(false));
    let writes_after_open = Arc::new(Mutex::new(Vec::new()));
    let shutdown_called = Arc::new(AtomicBool::new(false));
    let hello_payload = HelloV2::new(8, DEFAULT_INITIAL_WINDOW).encode().unwrap();
    let hello_reply = encode_frame(FrameType::Hello, CONNECTION_STREAM, &hello_payload).unwrap();

    let stream = MidFrameCancelStream {
        hello_reply,
        read_pos: 0,
        writes_after_open: writes_after_open.clone(),
        saw_hello: false,
        saw_open: false,
        partial_written: false,
        shutdown_called: shutdown_called.clone(),
        cancel: cancel.clone(),
    };
    let conn = SingleStreamConnector(Mutex::new(Some(Box::new(stream))));
    let res = run_exec_with_stdin(
        &conn,
        dummy_exec("cat"),
        StdinSource::Bytes(vec![b'A'; 64]),
        Output::Kept { limit: 1024 },
        &ExecOptions { cancel, timing: fast_timing() },
    );

    assert_eq!(res.error(), Some(ExecError::Cancelled));
    assert!(shutdown_called.load(Ordering::Acquire), "expected clean shutdown when cancelled mid-frame");
    assert_eq!(
        writes_after_open.lock().unwrap().len(),
        4,
        "must not write CANCEL or EOF into a partially written DATA frame"
    );
}

#[test]
fn cli_exec_parse_handles_stdin_flag_rejects_value_and_redacts_debug() {
    let args = |words: &[&str]| words.iter().map(|w| (*w).to_owned()).collect::<Vec<_>>();

    let with_stdin = cli_exec::parse(&args(&[
        "dev",
        "--stdin",
        "--admin",
        "--env",
        "API_TOKEN=super_secret_val",
        "--json",
        "--",
        "cat",
        "--stdin",
    ]))
    .unwrap();
    assert!(with_stdin.stdin);
    assert!(with_stdin.admin);
    assert!(with_stdin.json);
    assert_eq!(with_stdin.command, "cat");
    assert_eq!(with_stdin.args, vec!["--stdin"]);
    assert_eq!(with_stdin.to_open().command, "cat");

    let dbg = format!("{with_stdin:?}");
    assert!(dbg.contains("stdin: true"), "Debug missing stdin field: {dbg}");
    assert!(dbg.contains("<redacted>"), "Debug must redact env values: {dbg}");
    assert!(!dbg.contains("super_secret_val"), "Debug leaked env secret: {dbg}");

    let without_stdin = cli_exec::parse(&args(&["dev", "--", "cat", "--stdin"])).unwrap();
    assert!(!without_stdin.stdin);
    assert_eq!(without_stdin.args, vec!["--stdin"]);

    let err = cli_exec::parse(&args(&["dev", "--stdin=foo", "--", "cat"])).unwrap_err();
    assert_eq!(err, Problem::Usage("--stdin takes no value.".into()));

    let err_empty = cli_exec::parse(&args(&["dev", "--stdin=", "--", "cat"])).unwrap_err();
    assert_eq!(err_empty, Problem::Usage("--stdin takes no value.".into()));

    let parsed = crate::cli::args::parse(&args(&["exec", "dev", "--stdin", "--", "cat"])).unwrap();
    assert!(matches!(parsed, crate::cli::args::Command::Exec(req) if req.stdin && req.command == "cat"));
}

#[test]
fn invalid_credit_frame_reports_connection_lost() {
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

        // Granting 0 bytes is a protocol error (`CreditError::EmptyGrant`).
        send_v2(&mut stream, FrameType::Credit, CLIENT_STREAM_ID, &CreditPayload(0).encode()).unwrap();
        let _ = stream.read(&mut buf);
    });

    let conn = AgentSockConnector::for_socket(sock, GuestPathStyle::Posix);
    let (pipe_rx, _pipe_tx) = UnixStream::pair().unwrap();
    let res = run_exec_with_stdin(
        &conn,
        dummy_exec("cat"),
        StdinSource::Reader(Box::new(pipe_rx)),
        Output::Kept { limit: 1024 },
        &ExecOptions { cancel: Arc::new(AtomicBool::new(false)), timing: fast_timing() },
    );
    server.join().unwrap();

    assert_eq!(res.error(), Some(ExecError::ConnectionLost));
    assert!(
        res.message.as_deref().unwrap_or("").contains("credit"),
        "expected credit protocol error, got {:?}",
        res.message
    );
}

#[test]
fn stdin_write_error_followed_by_cancel_does_not_deadlock() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let sock = dir.path().join(AGENT_V2_SOCKET_NAME);
    let listener = UnixListener::bind(&sock).unwrap();
    let (got_open_tx, got_open_rx) = std::sync::mpsc::channel();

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
        // Shut down peer read side so client's stdin DATA write fails with BrokenPipe while peer keeps write side open.
        let _ = stream.shutdown(std::net::Shutdown::Read);
        let _ = got_open_tx.send(());
        thread::sleep(Duration::from_millis(450));
    });

    let cancel = Arc::new(AtomicBool::new(false));
    let cancel_bg = cancel.clone();
    thread::spawn(move || {
        if got_open_rx.recv_timeout(Duration::from_secs(2)).is_ok() {
            thread::sleep(Duration::from_millis(40));
            cancel_bg.store(true, Ordering::Release);
        }
    });

    let conn = AgentSockConnector::for_socket(sock, GuestPathStyle::Posix);
    let start = Instant::now();
    let res = run_exec_with_stdin(
        &conn,
        dummy_exec("cat"),
        StdinSource::Reader(Box::new(EndlessReader { chunk: vec![b'B'; MAX_PAYLOAD_LEN] })),
        Output::Kept { limit: 1024 },
        &ExecOptions {
            cancel,
            timing: Timing {
                late: Duration::from_millis(50),
                after_cancel: Duration::from_millis(300),
                look: Duration::from_millis(15),
                write: Duration::from_secs(1),
            },
        },
    );
    server.join().unwrap();

    assert!(start.elapsed() < Duration::from_secs(2), "deaf + cancel deadlocked");
    assert_eq!(res.error(), Some(ExecError::Cancelled));
}

#[path = "stdin_edge_tests.rs"]
mod edge_tests;
