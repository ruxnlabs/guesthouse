use super::connect::{ConnectError, GuestConnector, GuestPathStyle, GuestStream, WireMode};
use super::copy::CpOptions;
use super::mock::{MockStream, stream_pair};
use super::tests::{command, quick};
use super::{Output, Timing, run_exec};
use guesthouse_guest_exec::frame::{CONNECTION_STREAM, HEADER_LEN};
use guesthouse_guest_exec::v2::{
    CLIENT_STREAM_ID, DEFAULT_INITIAL_WINDOW, HelloV2, OpenRequestV2, V2FrameDecoder, encode_exec_result_v2,
    encode_open_v2,
};
use guesthouse_guest_exec::{
    CreditPayload, ExecError, ExecOpen, ExecResultPayload, Frame, FrameType, MAX_PAYLOAD_LEN, OpenKind,
    encode_frame, map_cli_exit_code,
};
use std::collections::BTreeMap;
use std::fs;
use std::io::{self, ErrorKind, Read, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

pub(super) fn quick_cp() -> CpOptions {
    CpOptions {
        cancel: Arc::new(AtomicBool::new(false)),
        timing: Timing {
            hello: Duration::from_millis(500),
            late: Duration::from_millis(100),
            after_cancel: Duration::from_millis(300),
            look: Duration::from_millis(5),
            write: Duration::from_secs(5),
        },
        wait: None,
        each_try: None,
        put_cancel_wait: Some(Duration::from_millis(200)),
        put_frame_wait: None,
    }
}

#[derive(Clone, Default)]
pub(super) struct SharedBuf(Arc<Mutex<Vec<u8>>>);

impl SharedBuf {
    pub(super) fn bytes(&self) -> Vec<u8> {
        self.0.lock().unwrap().clone()
    }
}

impl Write for SharedBuf {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// One-shot v2 broker connector wrapping any `GuestStream`.
pub(super) struct V2Connector<S: GuestStream + 'static> {
    stream: Mutex<Option<S>>,
    path_style: GuestPathStyle,
}

impl<S: GuestStream + 'static> V2Connector<S> {
    pub(super) fn new(stream: S) -> Self {
        Self { stream: Mutex::new(Some(stream)), path_style: GuestPathStyle::Posix }
    }
}

impl<S: GuestStream + 'static> GuestConnector for V2Connector<S> {
    fn connect(&self) -> Result<Box<dyn GuestStream>, ConnectError> {
        let stream = self.stream.lock().unwrap().take().expect("stream used once");
        Ok(Box::new(stream))
    }

    fn connect_unprivileged(&self) -> Result<Box<dyn GuestStream>, ConnectError> {
        self.connect()
    }

    fn path_style(&self) -> GuestPathStyle {
        self.path_style
    }

    fn wire_mode(&self) -> WireMode {
        WireMode::V2Broker
    }
}

/// Broker end of a v2 client connection enforcing the contract of the broker's `broker.rs`:
/// NO `HELLO` frame but for an unprivileged command, all client frames on `CLIENT_STREAM_ID` (`1`).
pub(super) struct MockV2BrokerEnd {
    pub(super) stream: UnixStream,
    decoder: V2FrameDecoder,
    pending: Vec<u8>,
}

impl MockV2BrokerEnd {
    pub(super) fn from_stream(stream: UnixStream) -> Self {
        Self { stream, decoder: V2FrameDecoder::new(), pending: Vec::new() }
    }

    pub(super) fn pair() -> (V2Connector<UnixStream>, Self) {
        let (client, broker) = UnixStream::pair().unwrap();
        (V2Connector::new(client), Self::from_stream(broker))
    }

    pub(super) fn try_next(&mut self) -> Option<Frame> {
        loop {
            let mut left = &self.pending[..];
            let frame = self.decoder.next_frame(&mut left).unwrap();
            self.pending = left.to_vec();
            if let Some(frame) = frame {
                assert_ne!(frame.kind, FrameType::Hello, "only an unprivileged command starts with HELLO");
                assert_eq!(frame.stream_id, CLIENT_STREAM_ID, "v2 client must use stream_id = 1");
                return Some(frame);
            }
            let mut buf = [0u8; 4096];
            match self.stream.read(&mut buf) {
                Ok(0) => return None,
                Ok(n) => self.pending.extend_from_slice(&buf[..n]),
                Err(err) if err.kind() == ErrorKind::Interrupted => {}
                Err(_) => return None,
            }
        }
    }

    pub(super) fn next(&mut self) -> Frame {
        self.try_next().expect("client closed unexpectedly")
    }

    pub(super) fn read_open(&mut self) -> OpenRequestV2 {
        let frame = self.next();
        assert_eq!(frame.kind, FrameType::Open, "first v2 client frame must be OPEN");
        serde_json::from_slice(&frame.payload).expect("valid OpenRequestV2 JSON")
    }

    pub(super) fn handshake_hello(&mut self, features: &[&str]) {
        loop {
            let mut left = &self.pending[..];
            let frame = self.decoder.next_frame(&mut left).unwrap();
            self.pending = left.to_vec();
            if let Some(frame) = frame {
                assert_eq!(frame.kind, FrameType::Hello, "expected promise HELLO");
                assert_eq!(frame.stream_id, CONNECTION_STREAM);
                let mut reply = HelloV2::new(1, DEFAULT_INITIAL_WINDOW);
                reply.features = features.iter().map(|feature| (*feature).to_owned()).collect();
                self.send_on(FrameType::Hello, CONNECTION_STREAM, &reply.encode().unwrap());
                return;
            }
            let mut buf = [0u8; 4096];
            let n = self.stream.read(&mut buf).expect("client closed before HELLO");
            assert!(n > 0, "client closed before HELLO");
            self.pending.extend_from_slice(&buf[..n]);
        }
    }

    pub(super) fn send(&mut self, kind: FrameType, payload: &[u8]) {
        self.send_on(kind, CLIENT_STREAM_ID, payload);
    }

    pub(super) fn send_on(&mut self, kind: FrameType, stream_id: u32, payload: &[u8]) {
        let _ = self.stream.write_all(&encode_frame(kind, stream_id, payload).unwrap());
    }

    pub(super) fn close_immediately(&self) {
        let _ = self.stream.shutdown(Shutdown::Both);
    }
}

pub(super) fn dir_entries(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

pub(super) fn fail_all_json() -> Vec<u8> {
    br#"{"exit_code":null,"error":"agent_unreachable","duration_ms":0,"stdout":"","stderr":"","truncated":false}"#
        .to_vec()
}

/// Stream wrapper that accepts `left` bytes then fails with `BrokenPipe` (and optionally fails `flush`).
pub(super) struct BreaksAfter {
    pub(super) stream: MockStream,
    pub(super) left: usize,
    pub(super) fails_to_flush: bool,
}

impl Read for BreaksAfter {
    fn read(&mut self, into: &mut [u8]) -> io::Result<usize> {
        self.stream.read(into)
    }
}

impl Write for BreaksAfter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if self.left == 0 {
            return Err(ErrorKind::BrokenPipe.into());
        }
        let written = self.stream.write(&bytes[..bytes.len().min(self.left)])?;
        self.left -= written;
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        if self.left == 0 && self.fails_to_flush {
            return Err(ErrorKind::BrokenPipe.into());
        }
        Ok(())
    }
}

impl GuestStream for BreaksAfter {
    fn set_timeouts(&self, read: Duration, write: Duration) -> io::Result<()> {
        self.stream.set_timeouts(read, write)
    }

    fn shutdown_both(&self) -> io::Result<()> {
        self.stream.shutdown_both()
    }
}

pub(super) struct NeverConnectV2;

impl GuestConnector for NeverConnectV2 {
    fn connect(&self) -> Result<Box<dyn GuestStream>, ConnectError> {
        panic!("oversized OPEN must fail before connect()");
    }

    fn wire_mode(&self) -> WireMode {
        WireMode::V2Broker
    }
}

#[test]
fn v2_exec_live_and_kept_verify_open_json_binary_output_and_ignore_credit() {
    let raw_out = b"a\xFF\x00\xC3b".to_vec();
    let raw_err = b"warn\x80\n".to_vec();
    let open = ExecOpen {
        command: "python3".into(),
        args: vec!["-c".into(), "print(1)".into()],
        cwd: Some("/work".into()),
        env: vec![("KEY".into(), "val".into())],
        admin: true,
        unprivileged: false,
        desktop: false,
        stdin: false,
        timeout_ms: Some(5000),
        lens: None,
    };

    // 1. Live mode preserves exact bytes and verifies OpenRequestV2 JSON.
    let (connector, mut broker) = MockV2BrokerEnd::pair();
    let out_server = raw_out.clone();
    let err_server = raw_err.clone();
    let server = thread::spawn(move || {
        let mut req = broker.read_open();
        let OpenRequestV2::Exec { timeout_ms, .. } = &mut req else { panic!("{req:?}") };
        // What is left of it.
        assert!(timeout_ms.replace(5000).is_some_and(|left| left <= 5000), "{req:?}");
        assert_eq!(
            req,
            OpenRequestV2::Exec {
                argv: vec!["python3".into(), "-c".into(), "print(1)".into()],
                cwd: Some("/work".into()),
                env: BTreeMap::from([("KEY".into(), "val".into())]),
                admin: true,
                unprivileged: false,
                desktop: false,
                stdin: false,
                timeout_ms: Some(5000),
                lens: None,
            }
        );
        // Incoming CREDIT frames are accepted and ignored cleanly.
        broker.send(FrameType::Credit, &CreditPayload(65_536).encode());
        broker.send(FrameType::Stdout, &out_server);
        broker.send(FrameType::Stderr, &err_server);
        let payload = encode_exec_result_v2(&ExecResultPayload {
            exit_code: Some(7),
            duration_ms: 19,
            ..Default::default()
        })
        .unwrap();
        broker.send(FrameType::Result, &payload);
    });
    let live_out = SharedBuf::default();
    let live_err = SharedBuf::default();
    let res = run_exec(
        &connector,
        open.clone(),
        Output::Live { stdout: Box::new(live_out.clone()), stderr: Box::new(live_err.clone()) },
        &quick(),
    );
    server.join().unwrap();
    assert_eq!(res.error(), None);
    assert_eq!(res.exit_code(), Some(7));
    assert_eq!(res.duration_ms, 19);
    assert_eq!(live_out.bytes(), raw_out);
    assert_eq!(live_err.bytes(), raw_err);

    // 2. Kept mode converts invalid UTF-8 to U+FFFD and fills duration_ms when guest sends 0.
    let (connector, mut broker) = MockV2BrokerEnd::pair();
    let out_server = raw_out.clone();
    let server = thread::spawn(move || {
        let _ = broker.read_open();
        broker.send(FrameType::Stdout, &out_server);
        let payload = encode_exec_result_v2(&ExecResultPayload {
            exit_code: Some(0),
            duration_ms: 0,
            ..Default::default()
        })
        .unwrap();
        broker.send(FrameType::Result, &payload);
    });
    let kept = run_exec(&connector, open, Output::Kept { limit: 1024 }, &quick());
    server.join().unwrap();
    assert_eq!(kept.error(), None);
    assert_eq!(kept.exit_code(), Some(0));
    assert_eq!(kept.stdout, "a\u{FFFD}\0\u{FFFD}b");
}

#[test]
fn v2_exec_result_fallback_stdout_stderr_and_truncated_flag() {
    let fallback_json =
        br#"{"exit_code":0,"error":null,"duration_ms":5,"stdout":"from-result-out","stderr":"from-result-err","truncated":true}"#;

    // 1. Kept mode: zero streamed frames -> uses Result stdout/stderr and preserves truncated=true.
    let (connector, mut broker) = MockV2BrokerEnd::pair();
    let server = thread::spawn(move || {
        let _ = broker.read_open();
        broker.send(FrameType::Result, fallback_json);
    });
    let kept = run_exec(&connector, command("echo", &[]), Output::Kept { limit: 4096 }, &quick());
    server.join().unwrap();
    assert_eq!(kept.exit_code(), Some(0));
    assert_eq!(kept.stdout, "from-result-out");
    assert_eq!(kept.stderr, "from-result-err");
    assert!(kept.truncated, "Result.truncated must be preserved in Kept mode");

    // 2. Live mode: zero streamed frames -> writes Result stdout/stderr to live sinks and preserves truncated.
    let (connector, mut broker) = MockV2BrokerEnd::pair();
    let server = thread::spawn(move || {
        let _ = broker.read_open();
        broker.send(FrameType::Result, fallback_json);
    });
    let out = SharedBuf::default();
    let err = SharedBuf::default();
    let live = run_exec(
        &connector,
        command("echo", &[]),
        Output::Live { stdout: Box::new(out.clone()), stderr: Box::new(err.clone()) },
        &quick(),
    );
    server.join().unwrap();
    assert_eq!(live.exit_code(), Some(0));
    assert!(live.truncated, "Result.truncated must be preserved in Live mode");
    assert_eq!(out.bytes(), b"from-result-out");
    assert_eq!(err.bytes(), b"from-result-err");

    // 3. Streamed frames already arrived -> Result stdout/stderr must NOT be duplicated.
    let (connector, mut broker) = MockV2BrokerEnd::pair();
    let server = thread::spawn(move || {
        let _ = broker.read_open();
        broker.send(FrameType::Stdout, b"streamed-out");
        broker.send(FrameType::Stderr, b"streamed-err");
        broker.send(FrameType::Result, fallback_json);
    });
    let kept2 = run_exec(&connector, command("echo", &[]), Output::Kept { limit: 4096 }, &quick());
    server.join().unwrap();
    assert_eq!(kept2.stdout, "streamed-out");
    assert_eq!(kept2.stderr, "streamed-err");
    assert!(kept2.truncated);
}

#[test]
fn v2_exec_reason_restores_connection_lost_cleanup_warning_and_busy() {
    // 1. Guest reports ConnectionLost via `error: "start_failed", reason: "connection_lost"` after Cancel.
    let options = quick();
    let cancel = options.cancel.clone();
    let warning = "cgroup cleanup unconfirmed; processes may still be running";
    let (connector, mut broker) = MockV2BrokerEnd::pair();
    let server = thread::spawn(move || {
        let _ = broker.read_open();
        cancel.store(true, Ordering::Release);
        let cancel_frame = broker.next();
        assert_eq!(cancel_frame.kind, FrameType::Cancel);
        let payload = encode_exec_result_v2(&ExecResultPayload {
            error: Some(ExecError::ConnectionLost),
            message: Some(warning.into()),
            duration_ms: 14,
            killed_children: false,
            ..Default::default()
        })
        .unwrap();
        let val: serde_json::Value = serde_json::from_slice(&payload).unwrap();
        assert_eq!(val["error"], "start_failed");
        assert_eq!(val["reason"], "connection_lost");
        broker.send(FrameType::Result, &payload);
    });
    let res = run_exec(&connector, command("sleep", &[]), Output::Kept { limit: 1024 }, &options);
    server.join().unwrap();
    assert_eq!(res.error(), Some(ExecError::ConnectionLost));
    assert_eq!(res.message.as_deref(), Some(warning));
    assert_eq!(map_cli_exit_code(&res), (125, None));

    // 2. Busy restored via reason field.
    let (connector, mut broker) = MockV2BrokerEnd::pair();
    let server = thread::spawn(move || {
        let _ = broker.read_open();
        let payload = encode_exec_result_v2(&ExecResultPayload {
            error: Some(ExecError::Busy),
            message: Some("32 commands running".into()),
            ..Default::default()
        })
        .unwrap();
        broker.send(FrameType::Result, &payload);
    });
    let busy = run_exec(&connector, command("echo", &[]), Output::Kept { limit: 1024 }, &quick());
    server.join().unwrap();
    assert_eq!(busy.error(), Some(ExecError::Busy));
    assert_eq!(map_cli_exit_code(&busy), (125, None));
}

#[test]
fn v2_exec_cancel_and_timeout_with_immediate_broker_eof_return_cancelled_and_timeout() {
    // 1. User cancel: broker closes socket immediately on CANCEL without sending RESULT.
    let options = quick();
    let cancel = options.cancel.clone();
    let (connector, mut broker) = MockV2BrokerEnd::pair();
    let server = thread::spawn(move || {
        let _ = broker.read_open();
        broker.send(FrameType::Stdout, b"partial");
        cancel.store(true, Ordering::Release);
        let frame = broker.next();
        assert_eq!(frame.kind, FrameType::Cancel);
        broker.close_immediately();
    });
    let res = run_exec(&connector, command("sleep", &[]), Output::Kept { limit: 1024 }, &options);
    server.join().unwrap();
    assert_eq!(res.error(), Some(ExecError::Cancelled), "{res:?}");
    assert_eq!(res.exit_code(), None);
    assert_eq!(res.stdout, "partial");
    assert_eq!(map_cli_exit_code(&res), (130, None));

    // 2. Client timeout: client sends CANCEL after timeout + late; broker closes immediately -> Timeout (124).
    let (connector, mut broker) = MockV2BrokerEnd::pair();
    let server = thread::spawn(move || {
        let _ = broker.read_open();
        let frame = broker.next();
        assert_eq!(frame.kind, FrameType::Cancel);
        broker.close_immediately();
    });
    let open = ExecOpen { timeout_ms: Some(300), ..command("hang", &[]) };
    let res = run_exec(&connector, open, Output::Kept { limit: 1024 }, &quick());
    server.join().unwrap();
    assert_eq!(res.error(), Some(ExecError::Timeout), "{res:?}");
    assert_eq!(res.exit_code(), None);
    assert_eq!(map_cli_exit_code(&res), (124, None));
}

#[test]
fn v2_exec_fail_all_distinguishes_immediate_unreachable_from_mid_stream_connection_lost() {
    // 1. Immediate broker rejection before any output or runtime stays AgentUnreachable.
    {
        let (connector, mut broker) = MockV2BrokerEnd::pair();
        let server = thread::spawn(move || {
            let _ = broker.read_open();
            broker.send(FrameType::Result, &fail_all_json());
            broker.close_immediately();
        });
        let res = run_exec(&connector, command("echo", &["hi"]), Output::Kept { limit: 1024 }, &quick());
        server.join().unwrap();
        assert_eq!(res.error(), Some(ExecError::AgentUnreachable), "{res:?}");
        assert_eq!(res.exit_code(), None);
    }

    // 2. Mid-command broker fail_all() after streamed stdout downgrades to ConnectionLost.
    {
        let (connector, mut broker) = MockV2BrokerEnd::pair();
        let server = thread::spawn(move || {
            let _ = broker.read_open();
            broker.send(FrameType::Stdout, b"started\n");
            broker.send(FrameType::Result, &fail_all_json());
            broker.close_immediately();
        });
        let res = run_exec(&connector, command("echo", &["hi"]), Output::Kept { limit: 1024 }, &quick());
        server.join().unwrap();
        assert_eq!(res.error(), Some(ExecError::ConnectionLost), "{res:?}");
        assert_eq!(res.exit_code(), None);
        assert_eq!(res.stdout, "started\n");
    }

    // 3. Mid-command broker fail_all() after streamed stderr downgrades to ConnectionLost.
    {
        let (connector, mut broker) = MockV2BrokerEnd::pair();
        let server = thread::spawn(move || {
            let _ = broker.read_open();
            broker.send(FrameType::Stderr, b"warn\n");
            broker.send(FrameType::Result, &fail_all_json());
            broker.close_immediately();
        });
        let res = run_exec(&connector, command("echo", &["hi"]), Output::Kept { limit: 1024 }, &quick());
        server.join().unwrap();
        assert_eq!(res.error(), Some(ExecError::ConnectionLost), "{res:?}");
        assert_eq!(res.stderr, "warn\n");
    }

    // 4. Non-zero duration_ms, fallback stdout, or fallback stderr in RESULT downgrade to ConnectionLost.
    let cases: [(&[u8], &str, &str); 3] = [
        (
            br#"{"exit_code":null,"error":"agent_unreachable","duration_ms":15,"stdout":"","stderr":"","truncated":false}"#,
            "",
            "",
        ),
        (
            br#"{"exit_code":null,"error":"agent_unreachable","duration_ms":0,"stdout":"partial-out","stderr":"","truncated":false}"#,
            "partial-out",
            "",
        ),
        (
            br#"{"exit_code":null,"error":"agent_unreachable","duration_ms":0,"stdout":"","stderr":"partial-err","truncated":false}"#,
            "",
            "partial-err",
        ),
    ];
    for (payload, expected_out, expected_err) in cases {
        let (connector, mut broker) = MockV2BrokerEnd::pair();
        let server = thread::spawn(move || {
            let _ = broker.read_open();
            broker.send(FrameType::Result, payload);
            broker.close_immediately();
        });
        let res = run_exec(&connector, command("run", &[]), Output::Kept { limit: 1024 }, &quick());
        server.join().unwrap();
        assert_eq!(res.error(), Some(ExecError::ConnectionLost), "{res:?}");
        assert_eq!(res.stdout, expected_out);
        assert_eq!(res.stderr, expected_err);
    }
}

#[test]
fn v2_exec_oversized_open_never_connects_and_first_byte_invariant() {
    // Oversized OPEN fails with StartFailed without touching connect().
    let too_big = command("a", &[&"x".repeat(MAX_PAYLOAD_LEN)]);
    let res = run_exec(&NeverConnectV2, too_big, Output::Kept { limit: 1024 }, &quick());
    assert_eq!(res.error(), Some(ExecError::StartFailed));

    // Pre-cancelled before sending byte 0 returns Cancelled ("Nothing was started.").
    let options = quick();
    options.cancel.store(true, Ordering::Release);
    let (connector, _broker) = MockV2BrokerEnd::pair();
    let cancelled = run_exec(&connector, command("a", &[]), Output::Kept { limit: 1024 }, &options);
    assert_eq!(cancelled.error(), Some(ExecError::Cancelled));
    assert_eq!(cancelled.message.as_deref(), Some("Nothing was started."));

    // First-byte invariant: 0 bytes written -> AgentUnreachable; >= 1 byte (or flush error) -> ConnectionLost.
    let open = command("a", &["b"]);
    let whole = HEADER_LEN + encode_open_v2(&OpenKind::Exec(open.clone())).unwrap().len();
    for (left, fails_to_flush) in (0..=whole).map(|left| (left, false)).chain([(whole, true)]) {
        let (near, mut far) = stream_pair();
        let server = thread::spawn(move || {
            if left == whole {
                let mut buf = vec![0u8; whole];
                let _ = far.read_exact(&mut buf);
                let _ = far.shutdown_both();
            }
        });
        let connector = V2Connector::new(BreaksAfter { stream: near, left, fails_to_flush });
        let result = run_exec(&connector, open.clone(), Output::Kept { limit: 1024 }, &quick());
        server.join().unwrap();
        let expected = if left > 0 { ExecError::ConnectionLost } else { ExecError::AgentUnreachable };
        assert_eq!(result.error(), Some(expected), "left={left} flush_fail={fails_to_flush}: {result:?}");
    }
}

#[test]
fn v2_exec_rejects_unexpected_frames_and_wrong_stream_id() {
    let bad_frames = [
        encode_frame(FrameType::Stdout, 2, b"wrong-sid").unwrap(),
        encode_frame(FrameType::Hello, 0, b"{}").unwrap(),
        encode_frame(FrameType::Open, CLIENT_STREAM_ID, b"{}").unwrap(),
        encode_frame(FrameType::Cancel, CLIENT_STREAM_ID, b"").unwrap(),
        encode_frame(FrameType::Data, CLIENT_STREAM_ID, b"unexpected").unwrap(),
        encode_frame(FrameType::Result, CLIENT_STREAM_ID, b"not-json").unwrap(),
    ];
    for raw in bad_frames {
        let (connector, mut broker) = MockV2BrokerEnd::pair();
        let server = thread::spawn(move || {
            let _ = broker.read_open();
            let _ = broker.stream.write_all(&raw);
        });
        let res = run_exec(&connector, command("a", &[]), Output::Kept { limit: 1024 }, &quick());
        server.join().unwrap();
        assert_eq!(res.error(), Some(ExecError::ConnectionLost), "{res:?}");
    }
}
