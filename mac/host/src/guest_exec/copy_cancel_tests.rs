// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Regression tests for cancelled `cp` / `cp -r` messaging, mid-frame CANCEL delivery,
//! full-socket cancel gating, and PAX metadata-limit mapping to MCP `size_limit_exceeded`.

use super::agent_sock::AgentSockConnector;
use super::connect::GuestPathStyle;
use super::copy::{CpOptions, run_cp_get, run_cp_put};
use super::copy_dir::{DirCopyOutcome, run_cp_dir_get, run_cp_dir_put};
use super::copy_dir_get::pax_unpack_error_to_outcome;
use super::copy_dir_put::{DirPackError, dir_pack_error_to_outcome};
use super::copy_fs::PUT_UNCONFIRMED_CLEANUP_WARNING;
use super::v2_client::Timing;
use guesthouse_guest_exec::pax::{MAX_SEEN_PATH_BYTES, MAX_TOTAL_PAX_BYTES, PaxError};
use guesthouse_guest_exec::v2::{
    CLIENT_STREAM_ID, FEATURE_CP_DIR, HelloV2, V2FrameDecoder, encode_cp_result_v2,
};
use guesthouse_guest_exec::{CpResultPayload, ExecError, Frame, FrameType, MAX_PAYLOAD_LEN, encode_frame};
use std::fs;
use std::io::{Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

fn quick_timing() -> Timing {
    Timing {
        look: Duration::from_millis(20),
        write: Duration::from_secs(2),
        after_cancel: Duration::from_secs(2),
        ..Timing::default()
    }
}

fn quick_cp() -> CpOptions {
    CpOptions {
        cancel: Arc::new(AtomicBool::new(false)),
        timing: quick_timing(),
        put_cancel_wait: Some(Duration::from_secs(2)),
        put_frame_wait: Some(Duration::from_secs(2)),
    }
}

struct FramePeer {
    stream: UnixStream,
    dec: V2FrameDecoder,
    buf: Vec<u8>,
    pos: usize,
}

impl FramePeer {
    fn new(stream: UnixStream) -> Self {
        stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        Self { stream, dec: V2FrameDecoder::new(), buf: Vec::new(), pos: 0 }
    }

    fn next_frame(&mut self) -> Frame {
        let mut scratch = [0u8; 4096];
        loop {
            if self.pos < self.buf.len() {
                let before = self.buf.len() - self.pos;
                let mut slice = &self.buf[self.pos..];
                let res = self.dec.next_frame(&mut slice).unwrap();
                let consumed = before - slice.len();
                self.pos += consumed;
                if self.pos == self.buf.len() {
                    self.buf.clear();
                    self.pos = 0;
                }
                if let Some(frame) = res {
                    return frame;
                }
            }
            let n = self.stream.read(&mut scratch).unwrap();
            assert!(n > 0, "unexpected EOF waiting for frame");
            self.buf.extend_from_slice(&scratch[..n]);
        }
    }

    fn send(&mut self, kind: FrameType, payload: &[u8]) {
        let raw = encode_frame(kind, CLIENT_STREAM_ID, payload).unwrap();
        self.stream.write_all(&raw).unwrap();
        self.stream.flush().unwrap();
    }

    fn serve_hello_with_cp_dir(&mut self) {
        let hello = self.next_frame();
        assert_eq!(hello.kind, FrameType::Hello);
        let reply = serde_json::to_vec(&HelloV2 {
            version: 2,
            features: vec!["exec".into(), "cp_in".into(), "cp_out".into(), FEATURE_CP_DIR.into()],
            max_streams: 8,
            initial_window: 256 * 1024,
            session: None,
        })
        .unwrap();
        let raw = encode_frame(FrameType::Hello, 0, &reply).unwrap();
        self.stream.write_all(&raw).unwrap();
        self.stream.flush().unwrap();
    }
}

#[test]
fn v2_cp_cancelled_refusal_and_guest_confirmation_messages() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let src = dir.path().join("upload.bin");
    fs::write(&src, vec![b'x'; 8192]).unwrap();

    // 1. Single-file upload cancelled + guest/broker refusal (AgentUnreachable) -> Nothing was started,
    //    no false cleanup warning.
    for (reply_bytes, expect_msg) in [
        (br#"{"bytes":0,"error":"agent_unreachable"}"#.to_vec(), "It was cancelled. Nothing was started."),
        (
            encode_cp_result_v2(&CpResultPayload {
                error: Some(ExecError::Cancelled),
                message: Some("the copy was cancelled".into()),
                ..Default::default()
            })
            .unwrap(),
            "the copy was cancelled",
        ),
    ] {
        let sock = dir.path().join(format!("cp-put-{}.sock", expect_msg.len()));
        let listener = UnixListener::bind(&sock).unwrap();
        let opts = quick_cp();
        let cancel = opts.cancel.clone();
        let (got_open_tx, got_open_rx) = mpsc::channel();
        let server = thread::spawn(move || {
            let (conn, _) = listener.accept().unwrap();
            let mut peer = FramePeer::new(conn);
            let open = peer.next_frame();
            assert_eq!(open.kind, FrameType::Open);
            got_open_tx.send(()).unwrap();
            loop {
                let frame = peer.next_frame();
                if frame.kind == FrameType::Cancel {
                    break;
                }
            }
            peer.send(FrameType::Result, &reply_bytes);
        });

        let conn = AgentSockConnector::for_socket(sock, GuestPathStyle::Posix);
        let src_str = src.to_str().unwrap().to_owned();
        let opts_clone = opts.clone();
        let worker = thread::spawn(move || run_cp_put(&conn, &src_str, "/guest/out", &opts_clone));
        got_open_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        cancel.store(true, Ordering::Release);
        let res = worker.join().unwrap();
        server.join().unwrap();

        assert_eq!(res.error, Some(ExecError::Cancelled), "{res:?}");
        assert_eq!(res.message.as_deref(), Some(expect_msg));
        assert!(
            !res.message.as_deref().unwrap_or("").contains(PUT_UNCONFIRMED_CLEANUP_WARNING),
            "unexpected cleanup warning: {res:?}"
        );
    }

    // 2. Download cancelled before any data + refusal -> Nothing was started.
    let sock = dir.path().join("cp-get-refuse.sock");
    let listener = UnixListener::bind(&sock).unwrap();
    let opts = quick_cp();
    let cancel = opts.cancel.clone();
    let (got_open_tx, got_open_rx) = mpsc::channel();
    let server = thread::spawn(move || {
        let (conn, _) = listener.accept().unwrap();
        let mut peer = FramePeer::new(conn);
        assert_eq!(peer.next_frame().kind, FrameType::Open);
        got_open_tx.send(()).unwrap();
        assert_eq!(peer.next_frame().kind, FrameType::Cancel);
        peer.send(FrameType::Result, br#"{"bytes":0,"error":"agent_unreachable"}"#);
    });
    let conn = AgentSockConnector::for_socket(sock, GuestPathStyle::Posix);
    let dst = dir.path().join("downloaded.bin");
    let dst_str = dst.to_str().unwrap().to_owned();
    let opts_clone = opts.clone();
    let worker = thread::spawn(move || run_cp_get(&conn, "/guest/file", &dst_str, &opts_clone));
    got_open_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    cancel.store(true, Ordering::Release);
    let res = worker.join().unwrap();
    server.join().unwrap();
    assert_eq!(res.error, Some(ExecError::Cancelled));
    assert_eq!(res.message.as_deref(), Some("It was cancelled. Nothing was started."));
    assert!(!dst.exists());
}

#[test]
fn v2_cp_in_and_cp_dir_mid_frame_cancel_drains_current_frame_sends_cancel_and_hears_guest() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let big_len = 24 * MAX_PAYLOAD_LEN;
    let src_file = dir.path().join("large.bin");
    fs::write(&src_file, vec![b'A'; big_len]).unwrap();

    let src_dir = dir.path().join("tree");
    fs::create_dir_all(&src_dir).unwrap();
    fs::write(src_dir.join("big.bin"), vec![b'B'; big_len]).unwrap();

    // Test both single-file upload and recursive directory upload over a saturated Unix socket:
    // the server stops reading until after cancel is raised (leaving the writer blocked mid-frame),
    // then drains the socket and expects a well-formed CANCEL frame followed by confirming RESULT.
    for is_dir in [false, true] {
        let sock = dir.path().join(if is_dir { "mid-dir.sock" } else { "mid-file.sock" });
        let listener = UnixListener::bind(&sock).unwrap();
        let opts = quick_cp();
        let cancel = opts.cancel.clone();
        let (opened_tx, opened_rx) = mpsc::channel();
        let (resume_tx, resume_rx) = mpsc::channel();

        let server = thread::spawn(move || {
            let (conn, _) = listener.accept().unwrap();
            let mut peer = FramePeer::new(conn);
            if is_dir {
                peer.serve_hello_with_cp_dir();
            }
            let open = peer.next_frame();
            assert_eq!(open.kind, FrameType::Open);
            opened_tx.send(()).unwrap();

            // Hold reading until client has saturated the socket mid-frame and triggered cancel.
            resume_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            loop {
                let frame = peer.next_frame();
                if frame.kind == FrameType::Cancel {
                    break;
                }
                assert_eq!(frame.kind, FrameType::Data, "expected only DATA before CANCEL");
            }
            let reply = encode_cp_result_v2(&CpResultPayload {
                error: Some(ExecError::Cancelled),
                message: Some("the copy was cancelled".into()),
                ..Default::default()
            })
            .unwrap();
            peer.send(FrameType::Result, &reply);
        });

        let conn = AgentSockConnector::for_socket(sock, GuestPathStyle::Posix);
        let path_str =
            if is_dir { src_dir.to_str().unwrap().to_owned() } else { src_file.to_str().unwrap().to_owned() };
        let opts_clone = opts.clone();
        let worker = thread::spawn(move || {
            if is_dir {
                run_cp_dir_put(&conn, &path_str, "/guest/tree", &opts_clone)
            } else {
                run_cp_put(&conn, &path_str, "/guest/large.bin", &opts_clone)
            }
        });

        opened_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        // Give the uploader time to fill the Unix socket buffer mid-frame.
        thread::sleep(Duration::from_millis(120));
        cancel.store(true, Ordering::Release);
        thread::sleep(Duration::from_millis(40));
        resume_tx.send(()).unwrap();

        let res = worker.join().unwrap();
        server.join().unwrap();
        assert_eq!(res.error, Some(ExecError::Cancelled), "is_dir={is_dir}: {res:?}");
        assert_eq!(res.message.as_deref(), Some("the copy was cancelled"), "is_dir={is_dir}: {res:?}");
    }
}

#[test]
fn v2_cp_dir_get_cancelled_refusal_leaves_no_staging_and_says_nothing_started() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let sock = dir.path().join("cp-dir-get-refuse.sock");
    let listener = UnixListener::bind(&sock).unwrap();
    let opts = quick_cp();
    let cancel = opts.cancel.clone();
    let (opened_tx, opened_rx) = mpsc::channel();

    let server = thread::spawn(move || {
        let (conn, _) = listener.accept().unwrap();
        let mut peer = FramePeer::new(conn);
        peer.serve_hello_with_cp_dir();
        assert_eq!(peer.next_frame().kind, FrameType::Open);
        opened_tx.send(()).unwrap();
        assert_eq!(peer.next_frame().kind, FrameType::Cancel);
        peer.send(FrameType::Result, br#"{"bytes":0,"error":"agent_unreachable"}"#);
    });

    let conn = AgentSockConnector::for_socket(sock, GuestPathStyle::Posix);
    let dst = dir.path().join("out_dir");
    let dst_str = dst.to_str().unwrap().to_owned();
    let opts_clone = opts.clone();
    let worker = thread::spawn(move || run_cp_dir_get(&conn, "/guest/dir", &dst_str, &opts_clone));
    opened_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    cancel.store(true, Ordering::Release);
    let res = worker.join().unwrap();
    server.join().unwrap();

    assert_eq!(res.error, Some(ExecError::Cancelled), "{res:?}");
    assert_eq!(res.message.as_deref(), Some("It was cancelled. Nothing was started."));
    assert!(!dst.exists());
    let leftovers: Vec<_> = fs::read_dir(dir.path())
        .unwrap()
        .filter_map(Result::ok)
        .filter(|e| e.file_name().to_string_lossy().contains(".gh-cp-"))
        .collect();
    assert!(leftovers.is_empty(), "leftover staging dirs: {leftovers:?}");
}

#[test]
fn pax_metadata_limits_map_to_too_large_for_both_put_and_get() {
    let pax_cap = PaxError::PaxHeaderLimitExceeded { max_bytes: MAX_TOTAL_PAX_BYTES };
    let path_cap = PaxError::PathTableLimitExceeded { max_bytes: MAX_SEEN_PATH_BYTES };

    for err in [pax_cap, path_cap] {
        let pack_err = DirPackError::from_pax(err.clone());
        assert!(matches!(pack_err, DirPackError::MetadataLimit(_)), "{pack_err:?}");
        let put_outcome = dir_pack_error_to_outcome(pack_err);
        assert!(
            matches!(put_outcome, DirCopyOutcome::TooLarge(ref m) if m.contains("smaller subfolders")),
            "{put_outcome:?}"
        );

        let get_outcome = pax_unpack_error_to_outcome(err);
        assert!(
            matches!(get_outcome, DirCopyOutcome::TooLarge(ref m) if m.contains("smaller subfolders")),
            "{get_outcome:?}"
        );
    }
}

#[test]
fn v2_cp_put_preserves_undispatched_agent_unreachable_for_nonempty_and_zero_byte_files() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    for (name, bytes) in [("empty.bin", Vec::new()), ("nonempty.bin", vec![b'Z'; 4096])] {
        let src = dir.path().join(name);
        fs::write(&src, &bytes).unwrap();
        let sock = dir.path().join(format!("refuse-{name}.sock"));
        let listener = UnixListener::bind(&sock).unwrap();

        let server = thread::spawn(move || {
            let (conn, _) = listener.accept().unwrap();
            let mut peer = FramePeer::new(conn);
            assert_eq!(peer.next_frame().kind, FrameType::Open);
            // Drain DATA + EOF locally as a broker socket buffer would before sending an explicit
            // undispatched AgentUnreachable refusal.
            loop {
                let frame = peer.next_frame();
                assert_eq!(frame.kind, FrameType::Data);
                if frame.payload.is_empty() {
                    break;
                }
            }
            peer.send(FrameType::Result, br#"{"bytes":0,"error":"agent_unreachable"}"#);
        });

        let conn = AgentSockConnector::for_socket(sock, GuestPathStyle::Posix);
        let res = run_cp_put(&conn, src.to_str().unwrap(), "/guest/out", &quick_cp());
        server.join().unwrap();
        assert_eq!(
            res.error,
            Some(ExecError::AgentUnreachable),
            "{name}: explicit undispatched refusal must stay AgentUnreachable: {res:?}"
        );
    }
}
