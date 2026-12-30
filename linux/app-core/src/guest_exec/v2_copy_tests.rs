use super::agent_sock_tests::CancelOnFirstWriteSink;
use super::connect::GuestStream;
use super::copy::{CpOptions, run_cp_get, run_cp_get_to_sink, run_cp_put, run_cp_put_from_reader};
use super::copy_fs::{
    AnchoredDir, AnchoredFileSink, CommitError, CommitGate, CommitHooks, CpSink,
    PUT_UNCONFIRMED_CLEANUP_WARNING, StagedFileCleanup,
};
use super::mock::stream_pair;
use super::v2_client_tests::{
    BreaksAfter, MockV2BrokerEnd, NeverConnectV2, V2Connector, dir_entries, fail_all_json, quick_cp,
};
use crate::testing::Scratch;
use guesthouse_guest_exec::frame::HEADER_LEN;
use guesthouse_guest_exec::v2::{CLIENT_STREAM_ID, OpenRequestV2, encode_cp_result_v2, encode_open_v2};
use guesthouse_guest_exec::{
    CpOpen, CpPutOpen, CpResultPayload, CreditPayload, ExecError, FrameType, MAX_PAYLOAD_LEN, OpenKind,
    encode_frame,
};
use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

#[path = "v2_copy_cancel_tests.rs"]
mod cancel;

struct GateReader {
    release: Option<mpsc::Receiver<()>>,
    sent_first: bool,
}

impl Read for GateReader {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if !self.sent_first {
            self.sent_first = true;
            let n = out.len().min(4096);
            out[..n].fill(b'Q');
            return Ok(n);
        }
        if let Some(rx) = self.release.take() {
            let _ = rx.recv_timeout(Duration::from_secs(5));
        }
        Ok(0)
    }
}

/// Reader that optionally sends one 4 KiB chunk first, then waits on `release` before streaming
/// `remaining_after_release` bytes so tests can deterministically queue upload data in `AsyncCpSource`.
struct StagedUploadReader {
    send_first_chunk: bool,
    sent_first: bool,
    release: Option<mpsc::Receiver<()>>,
    remaining_after_release: usize,
    chunks_served: Arc<AtomicUsize>,
}

impl Read for StagedUploadReader {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if self.send_first_chunk && !self.sent_first {
            self.sent_first = true;
            let n = out.len().min(4096);
            out[..n].fill(b'A');
            self.chunks_served.fetch_add(1, Ordering::AcqRel);
            return Ok(n);
        }
        if let Some(rx) = self.release.take() {
            let _ = rx.recv_timeout(Duration::from_secs(5));
        }
        if self.remaining_after_release == 0 {
            return Ok(0);
        }
        let take = out.len().min(self.remaining_after_release);
        out[..take].fill(b'B');
        self.remaining_after_release -= take;
        self.chunks_served.fetch_add(1, Ordering::AcqRel);
        Ok(take)
    }
}

/// Stream wrapper that signals once at least `notify_after_bytes` have been read from the peer and
/// counts any outgoing `write()` calls attempted afterwards.
struct ObservingStream {
    inner: UnixStream,
    notify_after_bytes: usize,
    bytes_read: usize,
    header_seen: Arc<AtomicBool>,
    header_tx: Option<mpsc::Sender<()>>,
    writes_after_header: Arc<AtomicUsize>,
}

impl Read for ObservingStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        if n > 0 {
            self.bytes_read += n;
            if self.bytes_read >= self.notify_after_bytes {
                self.header_seen.store(true, Ordering::Release);
                if let Some(tx) = self.header_tx.take() {
                    let _ = tx.send(());
                }
            }
        }
        Ok(n)
    }
}

impl Write for ObservingStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.header_seen.load(Ordering::Acquire) {
            self.writes_after_header.fetch_add(1, Ordering::AcqRel);
        }
        self.inner.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

impl GuestStream for ObservingStream {
    fn set_timeouts(&self, read: Duration, write: Duration) -> io::Result<()> {
        self.inner.set_timeouts(read, write)
    }

    fn shutdown_both(&self) -> io::Result<()> {
        self.inner.shutdown_both()
    }

    fn has_readable(&self) -> bool {
        self.inner.has_readable()
    }
}

/// Sink wrapper that registers a channel notifier on `CommitGate` so tests can deterministically
/// observe `AsyncCpSink` hitting `gate.try_cancel() == false` and waiting on `done_rx`.
struct AfterClaimWaitSink {
    inner: AnchoredFileSink,
    on_wait_after_claim: Option<mpsc::Sender<()>>,
}

impl CpSink for AfterClaimWaitSink {
    fn prepare(&mut self) -> io::Result<()> {
        self.inner.prepare()
    }

    fn write_chunk(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.inner.write_chunk(bytes)
    }

    fn commit(&mut self, is_cancelled: &dyn Fn() -> bool, gate: &CommitGate) -> Result<(), CommitError> {
        self.inner.commit(is_cancelled, gate)
    }

    fn staged_cleanup(&self) -> Option<StagedFileCleanup> {
        self.inner.staged_cleanup()
    }

    fn set_gate(&mut self, gate: CommitGate) {
        if let Some(tx) = self.on_wait_after_claim.take() {
            gate.set_on_wait_after_claim(tx);
        }
        self.inner.set_gate(gate);
    }
}

#[test]
fn v2_cp_in_streams_zero_64k_and_multi_mib_without_client_credit() {
    let scratch = Scratch::new();
    for size in [0usize, 65_536, 2 * 1024 * 1024 + 137] {
        let data: Vec<u8> = (0..size).map(|i| (i.wrapping_mul(31) & 0xFF) as u8).collect();
        let src = scratch.write(&format!("put-{size}.bin"), &data);
        let (connector, mut broker) = MockV2BrokerEnd::pair();
        let expected = data.clone();
        let server = thread::spawn(move || {
            let req = broker.read_open();
            assert_eq!(
                req,
                OpenRequestV2::CpIn {
                    path: format!("/guest/dst-{size}.bin"),
                    mode: None,
                    size: Some(size as u64),
                    recursive: false,
                }
            );
            // Send an optional Credit frame for the 64 KiB case to verify it is ignored cleanly;
            // send ZERO Credit frames for the > 2 MiB case to prove no stall without client CREDIT.
            if size == 65_536 {
                broker.send(FrameType::Credit, &CreditPayload(65_536).encode());
            }
            let mut got = Vec::with_capacity(size);
            loop {
                let frame = broker.next();
                assert_eq!(frame.kind, FrameType::Data);
                if frame.payload.is_empty() {
                    break;
                }
                assert!(frame.payload.len() <= MAX_PAYLOAD_LEN);
                got.extend_from_slice(&frame.payload);
            }
            assert_eq!(got.len(), expected.len());
            assert_eq!(got, expected);
            // Minimal Nick `CpResult` shape: `{"bytes":N,"error":null}` (no `files` field).
            let res = format!(r#"{{"bytes":{size},"error":null}}"#);
            broker.send(FrameType::Result, res.as_bytes());
        });

        let result =
            run_cp_put(&connector, src.to_str().unwrap(), &format!("/guest/dst-{size}.bin"), &quick_cp());
        server.join().unwrap();
        assert_eq!(result.error, None, "size {size}: {result:?}");
        assert_eq!(result.files, 1);
        assert_eq!(result.bytes, size as u64);
    }
}

#[test]
fn v2_cp_in_early_result_refusal_stops_with_exact_frame_behavior() {
    let (connector, mut broker) = MockV2BrokerEnd::pair();
    let (release_tx, release_rx) = mpsc::channel();
    let chunks_served = Arc::new(AtomicUsize::new(0));
    let server = thread::spawn(move || {
        let _ = broker.read_open();
        let first = broker.next();
        assert_eq!(first.kind, FrameType::Data);
        assert_eq!(first.payload.len(), 4096);
        let refusal = encode_cp_result_v2(&CpResultPayload {
            error: Some(ExecError::StartFailed),
            message: Some("permission denied on guest".into()),
            ..Default::default()
        })
        .unwrap();
        broker.send(FrameType::Result, &refusal);
        let _ = release_tx.send(());
        assert_eq!(
            broker.try_next(),
            None,
            "client must stop immediately on early refusal with zero extra DATA frames"
        );
    });
    let reader = StagedUploadReader {
        send_first_chunk: true,
        sent_first: false,
        release: Some(release_rx),
        remaining_after_release: 16 * 1024 * 1024,
        chunks_served,
    };
    let (res, _) = run_cp_put_from_reader(
        &connector,
        reader,
        "/guest/denied",
        Some(16 * 1024 * 1024 + 4096),
        &quick_cp(),
    );
    server.join().unwrap();
    assert_eq!(res.error, Some(ExecError::StartFailed), "{res:?}");
    assert_eq!(res.message.as_deref(), Some("permission denied on guest"));
}

#[test]
fn v2_cp_in_pauses_data_writes_while_early_result_header_is_partial() {
    // Test both an exact 9-byte header split (where V2FrameDecoder clears its header buffer and
    // awaits payload bytes) and a mid-header split (4 bytes, then 5 bytes, then payload).
    for first_piece in [HEADER_LEN, 4usize] {
        let (client_sock, broker_sock) = UnixStream::pair().unwrap();
        let mut broker = MockV2BrokerEnd::from_stream(broker_sock);
        let (header_tx, header_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let writes_after_header = Arc::new(AtomicUsize::new(0));
        let chunks_served = Arc::new(AtomicUsize::new(0));
        let chunks_for_server = chunks_served.clone();

        let stream = ObservingStream {
            inner: client_sock,
            notify_after_bytes: first_piece,
            bytes_read: 0,
            header_seen: Arc::new(AtomicBool::new(false)),
            header_tx: Some(header_tx),
            writes_after_header: writes_after_header.clone(),
        };
        let connector = V2Connector::new(stream);

        let server = thread::spawn(move || {
            let _ = broker.read_open();
            let first = broker.next();
            assert_eq!(first.kind, FrameType::Data);
            assert_eq!(first.payload.len(), 4096);

            let refusal = encode_cp_result_v2(&CpResultPayload {
                error: Some(ExecError::StartFailed),
                message: Some("disk full on guest".into()),
                ..Default::default()
            })
            .unwrap();
            let raw = encode_frame(FrameType::Result, CLIENT_STREAM_ID, &refusal).unwrap();

            // Send ONLY the initial header bytes first (9-byte full header or 4-byte prefix).
            broker.stream.write_all(&raw[..first_piece]).unwrap();
            broker.stream.flush().unwrap();
            header_rx.recv_timeout(Duration::from_secs(2)).expect("client read initial RESULT header");

            // Unblock the upload reader so chunks are actively queued in AsyncCpSource while paused.
            release_tx.send(()).unwrap();
            let queued_deadline = Instant::now() + Duration::from_secs(2);
            while chunks_for_server.load(Ordering::Acquire) < 2 {
                assert!(Instant::now() < queued_deadline, "upload reader did not queue data");
                thread::sleep(Duration::from_millis(1));
            }

            if first_piece < HEADER_LEN {
                thread::sleep(Duration::from_millis(20));
                broker.stream.write_all(&raw[first_piece..HEADER_LEN]).unwrap();
                broker.stream.flush().unwrap();
                thread::sleep(Duration::from_millis(20));
            } else {
                thread::sleep(Duration::from_millis(40));
            }

            // Now deliver the RESULT payload.
            broker.stream.write_all(&raw[HEADER_LEN..]).unwrap();
            broker.stream.flush().unwrap();
            assert_eq!(
                broker.try_next(),
                None,
                "first_piece={first_piece}: ZERO additional DATA frames may be written after RESULT header"
            );
        });

        let reader = StagedUploadReader {
            send_first_chunk: true,
            sent_first: false,
            release: Some(release_rx),
            remaining_after_release: 1024 * 1024,
            chunks_served: chunks_served.clone(),
        };
        let (res, _) = run_cp_put_from_reader(
            &connector,
            reader,
            "/guest/partial-header",
            Some(1024 * 1024 + 4096),
            &quick_cp(),
        );
        server.join().unwrap();

        assert_eq!(res.error, Some(ExecError::StartFailed), "first_piece={first_piece}: {res:?}");
        assert_eq!(res.message.as_deref(), Some("disk full on guest"));
        assert!(chunks_served.load(Ordering::Acquire) >= 2, "upload data must have been queued");
        assert_eq!(
            writes_after_header.load(Ordering::Acquire),
            0,
            "first_piece={first_piece}: ZERO stream writes allowed after RESULT header arrived"
        );
    }
}

#[test]
fn v2_cp_in_and_cp_out_fail_all_tell_what_was_never_begun_from_what_was_lost() {
    let scratch = Scratch::new();

    // 1. cp_in immediate broker fail_all() before any DATA written -> AgentUnreachable.
    {
        let (connector, mut broker) = MockV2BrokerEnd::pair();
        let (release_tx, release_rx) = mpsc::channel();
        let server = thread::spawn(move || {
            let _ = broker.read_open();
            broker.send(FrameType::Result, &fail_all_json());
            let _ = release_tx.send(());
            broker.close_immediately();
        });
        let reader = StagedUploadReader {
            send_first_chunk: false,
            sent_first: false,
            release: Some(release_rx),
            remaining_after_release: 64 * 1024,
            chunks_served: Arc::new(AtomicUsize::new(0)),
        };
        let (res, _) =
            run_cp_put_from_reader(&connector, reader, "/guest/immediate-fail", Some(65_536), &quick_cp());
        server.join().unwrap();
        assert_eq!(res.error, Some(ExecError::AgentUnreachable), "{res:?}");
    }

    // 2. cp_in broker fail_all() after DATA written -> still AgentUnreachable, as the broker said so.
    {
        let (connector, mut broker) = MockV2BrokerEnd::pair();
        let server = thread::spawn(move || {
            let _ = broker.read_open();
            let first_data = broker.next();
            assert_eq!(first_data.kind, FrameType::Data);
            assert!(!first_data.payload.is_empty());
            broker.send(FrameType::Result, &fail_all_json());
            broker.close_immediately();
        });
        let big_reader = io::repeat(b'B').take(8 * 1024 * 1024);
        let (res, _) = run_cp_put_from_reader(
            &connector,
            big_reader,
            "/guest/midstream-fail",
            Some(8 * 1024 * 1024),
            &quick_cp(),
        );
        server.join().unwrap();
        assert_eq!(res.error, Some(ExecError::AgentUnreachable), "{res:?}");
    }

    // 3. cp_in broker fail_all() after 0-byte EOF DATA sent -> the same.
    {
        let (connector, mut broker) = MockV2BrokerEnd::pair();
        let server = thread::spawn(move || {
            let _ = broker.read_open();
            let eof = broker.next();
            assert_eq!(eof.kind, FrameType::Data);
            assert!(eof.payload.is_empty());
            broker.send(FrameType::Result, &fail_all_json());
            broker.close_immediately();
        });
        let (res, _) =
            run_cp_put_from_reader(&connector, io::empty(), "/guest/zero-eof-fail", Some(0), &quick_cp());
        server.join().unwrap();
        assert_eq!(res.error, Some(ExecError::AgentUnreachable), "{res:?}");
    }

    // 4. cp_out immediate broker fail_all() before any DATA -> AgentUnreachable; destination untouched.
    {
        let dir = scratch.path("get-failall-immediate");
        fs::create_dir_all(&dir).unwrap();
        let dst = dir.join("keep.bin");
        fs::write(&dst, b"untouched").unwrap();
        let (connector, mut broker) = MockV2BrokerEnd::pair();
        let server = thread::spawn(move || {
            let _ = broker.read_open();
            broker.send(FrameType::Result, &fail_all_json());
            broker.close_immediately();
        });
        let res = run_cp_get(&connector, "/guest/failall-immediate", dst.to_str().unwrap(), &quick_cp());
        server.join().unwrap();
        assert_eq!(res.error, Some(ExecError::AgentUnreachable), "{res:?}");
        assert_eq!(fs::read(&dst).unwrap(), b"untouched");
        assert_eq!(dir_entries(&dir), vec!["keep.bin".to_owned()]);
    }

    // 5. cp_out mid-stream broker fail_all() after DATA -> ConnectionLost; destination untouched.
    {
        let dir = scratch.path("get-failall-midstream");
        fs::create_dir_all(&dir).unwrap();
        let dst = dir.join("keep.bin");
        fs::write(&dst, b"untouched").unwrap();
        let (connector, mut broker) = MockV2BrokerEnd::pair();
        let server = thread::spawn(move || {
            let _ = broker.read_open();
            broker.send(FrameType::Data, b"partial");
            broker.send(FrameType::Result, &fail_all_json());
            broker.close_immediately();
        });
        let res = run_cp_get(&connector, "/guest/failall-midstream", dst.to_str().unwrap(), &quick_cp());
        server.join().unwrap();
        assert_eq!(res.error, Some(ExecError::ConnectionLost), "{res:?}");
        assert_eq!(fs::read(&dst).unwrap(), b"untouched");
        assert_eq!(dir_entries(&dir), vec!["keep.bin".to_owned()]);
    }

    // 6. cp_out broker fail_all() after empty EOF DATA (0-byte file) -> ConnectionLost; untouched.
    {
        let dir = scratch.path("get-failall-eof");
        fs::create_dir_all(&dir).unwrap();
        let dst = dir.join("keep.bin");
        fs::write(&dst, b"untouched").unwrap();
        let (connector, mut broker) = MockV2BrokerEnd::pair();
        let server = thread::spawn(move || {
            let _ = broker.read_open();
            broker.send(FrameType::Data, &[]);
            broker.send(FrameType::Result, &fail_all_json());
            broker.close_immediately();
        });
        let res = run_cp_get(&connector, "/guest/failall-eof", dst.to_str().unwrap(), &quick_cp());
        server.join().unwrap();
        assert_eq!(res.error, Some(ExecError::ConnectionLost), "{res:?}");
        assert_eq!(fs::read(&dst).unwrap(), b"untouched");
        assert_eq!(dir_entries(&dir), vec!["keep.bin".to_owned()]);
    }
}

#[test]
fn v2_cp_in_cancel_before_eof_warns_and_post_eof_preserves_confirmed_commit() {
    // 1. Pre-EOF cancel with immediate broker EOF returns Cancelled + PUT_UNCONFIRMED_CLEANUP_WARNING.
    {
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
            let cancel_frame = broker.next();
            assert_eq!(cancel_frame.kind, FrameType::Cancel);
            broker.close_immediately();
        });
        let worker = thread::spawn(move || {
            let reader = GateReader { release: Some(release_rx), sent_first: false };
            run_cp_put_from_reader(&connector, reader, "/guest/pre-eof", Some(8192), &opts).0
        });
        first_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        cancel.store(true, Ordering::Release);
        let res = worker.join().unwrap();
        let _ = release_tx.send(());
        server.join().unwrap();
        assert_eq!(res.error, Some(ExecError::Cancelled), "{res:?}");
        assert_eq!(res.error.unwrap().cli_exit_code(), 130);
        assert!(
            res.message.as_deref().unwrap_or("").contains(PUT_UNCONFIRMED_CLEANUP_WARNING),
            "expected cleanup warning: {res:?}"
        );
    }

    // 2. Post-eof_sent cancel racing with confirmed guest commit preserves success!
    {
        let opts = quick_cp();
        let cancel = opts.cancel.clone();
        let (connector, mut broker) = MockV2BrokerEnd::pair();
        let payload = b"already-sent-whole-file".to_vec();
        let len = payload.len() as u64;
        let server = thread::spawn(move || {
            let _ = broker.read_open();
            let data = broker.next();
            assert_eq!(data.kind, FrameType::Data);
            assert_eq!(data.payload, payload);
            let eof = broker.next();
            assert_eq!(eof.kind, FrameType::Data);
            assert!(eof.payload.is_empty());
            // Send confirmed RESULT and trigger cancel simultaneously.
            let ok = format!(r#"{{"bytes":{len},"error":null}}"#);
            broker.send(FrameType::Result, ok.as_bytes());
            cancel.store(true, Ordering::Release);
            let _ = broker.try_next();
        });
        let (res, _) = run_cp_put_from_reader(
            &connector,
            io::Cursor::new(b"already-sent-whole-file".to_vec()),
            "/guest/post-eof",
            Some(len),
            &opts,
        );
        server.join().unwrap();
        assert_eq!(res.error, None, "confirmed post-EOF commit must be preserved: {res:?}");
        assert_eq!(res.files, 1);
        assert_eq!(res.bytes, len);
    }

    // 3. Pre-EOF cancel when peer stays silent past `put_cancel_wait` returns Cancelled + warning.
    {
        let mut opts = quick_cp();
        opts.put_cancel_wait = Some(Duration::from_millis(60));
        let cancel = opts.cancel.clone();
        let (connector, mut broker) = MockV2BrokerEnd::pair();
        let (first_tx, first_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        let server = thread::spawn(move || {
            let _ = broker.read_open();
            let data = broker.next();
            assert_eq!(data.kind, FrameType::Data);
            let _ = first_tx.send(());
            let cancel_frame = broker.next();
            assert_eq!(cancel_frame.kind, FrameType::Cancel);
            // Keep socket open without replying until test completes.
            let _ = done_rx.recv_timeout(Duration::from_secs(5));
        });
        let worker = thread::spawn(move || {
            let reader = GateReader { release: Some(release_rx), sent_first: false };
            run_cp_put_from_reader(&connector, reader, "/guest/silent-cancel", Some(8192), &opts).0
        });
        first_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        cancel.store(true, Ordering::Release);
        let res = worker.join().unwrap();
        let _ = release_tx.send(());
        let _ = done_tx.send(());
        server.join().unwrap();
        assert_eq!(res.error, Some(ExecError::Cancelled), "{res:?}");
        assert!(
            res.message.as_deref().unwrap_or("").contains(PUT_UNCONFIRMED_CLEANUP_WARNING),
            "expected cleanup warning on silent peer: {res:?}"
        );
    }
}

#[test]
fn v2_cp_out_zero_multi_mib_and_protocol_violations() {
    let scratch = Scratch::new();

    // 1. 0 B and > 1 MiB (2 MiB) exact round-trip to real disk files, zero staging leftovers.
    for size in [0usize, 2 * 1024 * 1024 + 91] {
        let dir = scratch.path(&format!("get-{size}"));
        fs::create_dir_all(&dir).unwrap();
        let dst = dir.join("out.bin");
        let expected: Vec<u8> = (0..size).map(|i| (i.wrapping_mul(17) & 0xFF) as u8).collect();
        let server_data = expected.clone();
        let (connector, mut broker) = MockV2BrokerEnd::pair();
        let server = thread::spawn(move || {
            let req = broker.read_open();
            assert_eq!(
                req,
                OpenRequestV2::CpOut { path: format!("/guest/src-{size}.bin"), recursive: false }
            );
            for chunk in server_data.chunks(MAX_PAYLOAD_LEN) {
                broker.send(FrameType::Data, chunk);
            }
            broker.send(FrameType::Data, &[]);
            let ok = format!(r#"{{"bytes":{size},"error":null}}"#);
            broker.send(FrameType::Result, ok.as_bytes());
        });
        let res =
            run_cp_get(&connector, &format!("/guest/src-{size}.bin"), dst.to_str().unwrap(), &quick_cp());
        server.join().unwrap();
        assert_eq!(res.error, None, "size {size}: {res:?}");
        assert_eq!(res.files, 1);
        assert_eq!(res.bytes, size as u64);
        assert_eq!(fs::read(&dst).unwrap(), expected);
        assert_eq!(dir_entries(&dir), vec!["out.bin".to_owned()]);
    }

    // 2. Missing EOF rejected with ConnectionLost; destination untouched, zero staging leftovers.
    {
        let dir = scratch.path("get-no-eof");
        fs::create_dir_all(&dir).unwrap();
        let dst = dir.join("keep.bin");
        fs::write(&dst, b"untouched").unwrap();
        let (connector, mut broker) = MockV2BrokerEnd::pair();
        let server = thread::spawn(move || {
            let _ = broker.read_open();
            broker.send(FrameType::Data, b"new-bytes");
            broker.send(FrameType::Result, br#"{"bytes":9,"error":null}"#);
        });
        let res = run_cp_get(&connector, "/guest/no-eof", dst.to_str().unwrap(), &quick_cp());
        server.join().unwrap();
        assert_eq!(res.error, Some(ExecError::ConnectionLost), "{res:?}");
        assert_eq!(fs::read(&dst).unwrap(), b"untouched");
        assert_eq!(dir_entries(&dir), vec!["keep.bin".to_owned()]);
    }

    // 3. Byte-count mismatch rejected with ConnectionLost; destination untouched.
    {
        let dir = scratch.path("get-mismatch");
        fs::create_dir_all(&dir).unwrap();
        let dst = dir.join("keep.bin");
        fs::write(&dst, b"untouched").unwrap();
        let (connector, mut broker) = MockV2BrokerEnd::pair();
        let server = thread::spawn(move || {
            let _ = broker.read_open();
            broker.send(FrameType::Data, b"abc");
            broker.send(FrameType::Data, &[]);
            broker.send(FrameType::Result, br#"{"bytes":99,"error":null}"#);
        });
        let res = run_cp_get(&connector, "/guest/mismatch", dst.to_str().unwrap(), &quick_cp());
        server.join().unwrap();
        assert_eq!(res.error, Some(ExecError::ConnectionLost), "{res:?}");
        assert_eq!(fs::read(&dst).unwrap(), b"untouched");
        assert_eq!(dir_entries(&dir), vec!["keep.bin".to_owned()]);
    }
}

#[test]
fn v2_cp_out_cancel_on_broker_eof_and_commit_gate_races() {
    let scratch = Scratch::new();

    // 1. Mid-transfer cancel: broker closes socket immediately on CANCEL -> Cancelled (130), untouched.
    {
        let dir = scratch.path("get-cancel-eof");
        fs::create_dir_all(&dir).unwrap();
        let dst = dir.join("keep.bin");
        fs::write(&dst, b"original").unwrap();
        let opts = quick_cp();
        let cancel = opts.cancel.clone();
        let (connector, mut broker) = MockV2BrokerEnd::pair();
        let server = thread::spawn(move || {
            let _ = broker.read_open();
            broker.send(FrameType::Data, b"chunk-1");
            cancel.store(true, Ordering::Release);
            let frame = broker.next();
            assert_eq!(frame.kind, FrameType::Cancel);
            broker.close_immediately();
        });
        let res = run_cp_get(&connector, "/guest/big", dst.to_str().unwrap(), &opts);
        server.join().unwrap();
        assert_eq!(res.error, Some(ExecError::Cancelled), "{res:?}");
        assert_eq!(res.error.unwrap().cli_exit_code(), 130);
        assert_eq!(fs::read(&dst).unwrap(), b"original");
        assert_eq!(dir_entries(&dir), vec!["keep.bin".to_owned()]);
    }

    // 2. CommitGate race BEFORE claim_commit(): cancel wins deterministically without any sleep!
    for iter in 0..50 {
        let dir = scratch.path(&format!("gate-before-claim-{iter}"));
        fs::create_dir_all(&dir).unwrap();
        let dst = dir.join("target.bin");
        fs::write(&dst, b"before-race").unwrap();
        let opts = quick_cp();
        let cancel = opts.cancel.clone();
        let (connector, mut broker) = MockV2BrokerEnd::pair();
        let server = thread::spawn(move || {
            let _ = broker.read_open();
            broker.send(FrameType::Data, b"replacement");
            broker.send(FrameType::Data, &[]);
            broker.send(FrameType::Result, br#"{"bytes":11,"error":null}"#);
        });
        let anchored = AnchoredDir::open(&dir).unwrap();
        let sink = AnchoredFileSink::new(anchored, "target.bin".into()).with_commit_hooks(CommitHooks {
            before_claim: Some(Box::new(move || {
                cancel.store(true, Ordering::Release);
            })),
            ..Default::default()
        });
        let (res, _) = run_cp_get_to_sink(&connector, "/guest/race", sink, &opts);
        server.join().unwrap();
        assert_eq!(res.error, Some(ExecError::Cancelled), "iter {iter}: {res:?}");
        assert_eq!(fs::read(&dst).unwrap(), b"before-race", "iter {iter}");
        assert_eq!(dir_entries(&dir), vec!["target.bin".to_owned()], "iter {iter}");
    }

    // 3a. CommitGate race AFTER claim_commit() (50-iteration immediate-cancel loop, zero sleep):
    //     commit already crossed point of no return -> truthful Ok and published destination.
    for iter in 0..50 {
        let dir = scratch.path(&format!("gate-after-claim-{iter}"));
        fs::create_dir_all(&dir).unwrap();
        let dst = dir.join("target.bin");
        fs::write(&dst, b"old-data").unwrap();
        let opts = quick_cp();
        let cancel = opts.cancel.clone();
        let (connector, mut broker) = MockV2BrokerEnd::pair();
        let server = thread::spawn(move || {
            let _ = broker.read_open();
            broker.send(FrameType::Data, b"new-committed");
            broker.send(FrameType::Data, &[]);
            broker.send(FrameType::Result, br#"{"bytes":13,"error":null}"#);
        });
        let anchored = AnchoredDir::open(&dir).unwrap();
        let sink = AnchoredFileSink::new(anchored, "target.bin".into()).with_commit_hooks(CommitHooks {
            after_claim_before_rename: Some(Box::new(move || {
                cancel.store(true, Ordering::Release);
            })),
            ..Default::default()
        });
        let (res, _) = run_cp_get_to_sink(&connector, "/guest/race-ok", sink, &opts);
        server.join().unwrap();
        assert_eq!(res.error, None, "iter {iter}: commit after gate claim must report Ok: {res:?}");
        assert_eq!(res.files, 1, "iter {iter}");
        assert_eq!(res.bytes, 13, "iter {iter}");
        assert_eq!(fs::read(&dst).unwrap(), b"new-committed", "iter {iter}");
        assert_eq!(dir_entries(&dir), vec!["target.bin".to_owned()], "iter {iter}");
    }

    // 3b. Channel-synchronized case (zero fixed sleep): worker pauses after claim_commit() until
    //     AsyncCpSink proves it hit `gate.try_cancel() == false` and waited on `done_rx` for Ok(()).
    {
        let dir = scratch.path("gate-after-claim-sync");
        fs::create_dir_all(&dir).unwrap();
        let dst = dir.join("target.bin");
        fs::write(&dst, b"old-data").unwrap();
        let mut opts = quick_cp();
        opts.timing.look = Duration::from_millis(1);
        let cancel = opts.cancel.clone();
        let (wait_tx, wait_rx) = mpsc::channel();
        let waited_on_done = Arc::new(AtomicBool::new(false));
        let waited_flag = waited_on_done.clone();
        let (connector, mut broker) = MockV2BrokerEnd::pair();
        let server = thread::spawn(move || {
            let _ = broker.read_open();
            broker.send(FrameType::Data, b"new-committed");
            broker.send(FrameType::Data, &[]);
            broker.send(FrameType::Result, br#"{"bytes":13,"error":null}"#);
        });
        let anchored = AnchoredDir::open(&dir).unwrap();
        let inner = AnchoredFileSink::new(anchored, "target.bin".into()).with_commit_hooks(CommitHooks {
            after_claim_before_rename: Some(Box::new(move || {
                cancel.store(true, Ordering::Release);
                wait_rx
                    .recv_timeout(Duration::from_secs(5))
                    .expect("AsyncCpSink did not hit gate.try_cancel() == false and wait on done_rx");
                waited_flag.store(true, Ordering::Release);
            })),
            ..Default::default()
        });
        let sink = AfterClaimWaitSink { inner, on_wait_after_claim: Some(wait_tx) };
        let (res, _) = run_cp_get_to_sink(&connector, "/guest/race-ok-sync", sink, &opts);
        server.join().unwrap();
        assert!(
            waited_on_done.load(Ordering::Acquire),
            "AsyncCpSink must hit gate.try_cancel() == false and wait on done_rx"
        );
        assert_eq!(res.error, None, "commit after gate claim must report Ok: {res:?}");
        assert_eq!(res.files, 1);
        assert_eq!(res.bytes, 13);
        assert_eq!(fs::read(&dst).unwrap(), b"new-committed");
        assert_eq!(dir_entries(&dir), vec!["target.bin".to_owned()]);
    }
}

#[test]
fn v2_cp_oversized_open_never_connects_and_first_byte_invariant() {
    let scratch = Scratch::new();

    // Oversized CpGet and CpPut OPEN never call connect().
    let long_remote = format!("/{}", "a".repeat(MAX_PAYLOAD_LEN));
    let get_dst = scratch.path("unused-get.bin");
    let get_res = run_cp_get(&NeverConnectV2, &long_remote, get_dst.to_str().unwrap(), &quick_cp());
    assert_eq!(get_res.error, Some(ExecError::StartFailed));

    let put_src = scratch.write("small.bin", b"hi");
    let put_res = run_cp_put(&NeverConnectV2, put_src.to_str().unwrap(), &long_remote, &quick_cp());
    assert_eq!(put_res.error, Some(ExecError::StartFailed));

    // First-byte invariant on CpGet: 0 bytes -> AgentUnreachable, >= 1 byte -> ConnectionLost.
    let get_open = OpenKind::CpGet(CpOpen { path: "/guest/a".into(), recursive: false });
    let get_whole = HEADER_LEN + encode_open_v2(&get_open).unwrap().len();
    for left in [0usize, 1, get_whole - 1, get_whole] {
        let (near, mut far) = stream_pair();
        let server = thread::spawn(move || {
            if left == get_whole {
                let mut buf = vec![0u8; get_whole];
                let _ = far.read_exact(&mut buf);
                let _ = far.shutdown_both();
            }
        });
        let dst = scratch.path(&format!("get-fb-{left}.bin"));
        let connector = V2Connector::new(BreaksAfter { stream: near, left, fails_to_flush: false });
        let res = run_cp_get(&connector, "/guest/a", dst.to_str().unwrap(), &quick_cp());
        server.join().unwrap();
        let expected = if left > 0 { ExecError::ConnectionLost } else { ExecError::AgentUnreachable };
        assert_eq!(res.error, Some(expected), "cp_get left={left}: {res:?}");
    }

    // First-byte invariant on CpPut: 0 bytes -> AgentUnreachable, >= 1 byte -> ConnectionLost.
    let put_open = OpenKind::CpPut(CpPutOpen {
        path: "/guest/b".into(),
        size_hint: Some(2),
        mode: None,
        recursive: false,
    });
    let put_whole = HEADER_LEN + encode_open_v2(&put_open).unwrap().len();
    for left in [0usize, 1, put_whole - 1, put_whole] {
        let (near, mut far) = stream_pair();
        let server = thread::spawn(move || {
            if left == put_whole {
                let mut buf = vec![0u8; put_whole];
                let _ = far.read_exact(&mut buf);
                let _ = far.shutdown_both();
            }
        });
        let connector = V2Connector::new(BreaksAfter { stream: near, left, fails_to_flush: false });
        let (res, _) = run_cp_put_from_reader(
            &connector,
            io::Cursor::new(b"hi".to_vec()),
            "/guest/b",
            Some(2),
            &quick_cp(),
        );
        server.join().unwrap();
        let expected = if left > 0 { ExecError::ConnectionLost } else { ExecError::AgentUnreachable };
        assert_eq!(res.error, Some(expected), "cp_put left={left}: {res:?}");
    }
}
