#![cfg(unix)]

use guesthouse_agent_broker::{Broker, BrokerConfig, BrokerHandle, run_mock_guest};
use guesthouse_agent_proto::{
    CLIENT_STREAM_ID, ExecError, ExecResult, Frame, FrameType, Hello, MAX_PAYLOAD, OpenRequest,
    PROTOCOL_VERSION, STREAM_CONTROL, read_frame, write_frame,
};
use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

static COUNTER: AtomicUsize = AtomicUsize::new(0);

fn temp_socket(name: &str) -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::SeqCst);
    let path = std::env::temp_dir().join(format!("gh-broker-{name}-{}-{n}.sock", std::process::id()));
    let _ = fs::remove_file(&path);
    path
}

fn spawn_mock_broker(name: &str) -> (BrokerHandle, thread::JoinHandle<()>) {
    let sock = temp_socket(name);
    let (host_end, guest_end) = UnixStream::pair().unwrap();
    let guest_r = guest_end.try_clone().unwrap();
    let guest_thread = thread::spawn(move || {
        let _ = run_mock_guest(Box::new(guest_r), Box::new(guest_end));
    });
    let broker = Broker::start_unix(BrokerConfig::new(sock), host_end).unwrap();
    (broker, guest_thread)
}

fn handshake_fake_guest(guest_end: &mut UnixStream) {
    let host_hello = read_frame(guest_end).unwrap();
    assert_eq!(host_hello.frame_type, FrameType::Hello);
    assert_eq!(host_hello.stream_id, STREAM_CONTROL);
    let reply = Hello {
        version: PROTOCOL_VERSION,
        features: vec!["exec".into()],
        max_streams: 32,
        initial_window: 256 * 1024,
        session: None,
    };
    write_frame(guest_end, &Frame::json(FrameType::Hello, STREAM_CONTROL, &reply).unwrap()).unwrap();
}

fn exec_req(argv: &[&str]) -> OpenRequest {
    OpenRequest::Exec {
        argv: argv.iter().map(|s| (*s).to_owned()).collect(),
        cwd: None,
        env: BTreeMap::new(),
        admin: false,
        unprivileged: false,
        desktop: false,
        stdin: false,
        timeout_ms: Some(5000),
        lens: None,
    }
}

#[test]
fn socket_permissions_are_owner_only() {
    let (broker, guest_thread) = spawn_mock_broker("perms");
    let mode = fs::metadata(broker.socket_path()).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
    broker.shutdown();
    guest_thread.join().unwrap();
}

#[test]
fn concurrent_exec_not_blocked_by_large_cp() {
    let (broker, guest_thread) = spawn_mock_broker("fair");
    let sock = broker.socket_path().to_path_buf();
    let cp_sock = sock.clone();
    let (cp_tx, cp_rx) = mpsc::channel();
    let cp_thread = thread::spawn(move || {
        let mut client = UnixStream::connect(&cp_sock).unwrap();
        let req = OpenRequest::CpOut { path: "size:1048576".into(), recursive: false };
        write_frame(&mut client, &Frame::json(FrameType::Open, CLIENT_STREAM_ID, &req).unwrap()).unwrap();
        let (mut total, mut saw_eof, mut got_result) = (0usize, false, false);
        while let Ok(frame) = read_frame(&mut client) {
            match frame.frame_type {
                FrameType::Data if frame.is_eof() => saw_eof = true,
                FrameType::Data => {
                    total += frame.payload.len();
                    thread::sleep(Duration::from_millis(5));
                }
                FrameType::Result => {
                    got_result = true;
                    break;
                }
                _ => {}
            }
        }
        cp_tx.send((total, saw_eof, got_result, Instant::now())).unwrap();
    });

    thread::sleep(Duration::from_millis(10));
    let mut exec_client = UnixStream::connect(&sock).unwrap();
    write_frame(
        &mut exec_client,
        &Frame::json(FrameType::Open, CLIENT_STREAM_ID, &exec_req(&["echo", "hello"])).unwrap(),
    )
    .unwrap();
    let mut stdout = Vec::new();
    let mut exec_res = None;
    while let Ok(frame) = read_frame(&mut exec_client) {
        match frame.frame_type {
            FrameType::Stdout => stdout.extend_from_slice(&frame.payload),
            FrameType::Result => {
                exec_res = Some(frame.decode_json::<ExecResult>().unwrap());
                break;
            }
            _ => {}
        }
    }
    let exec_done = Instant::now();
    let (cp_bytes, saw_eof, cp_result, cp_done) = cp_rx.recv().unwrap();
    cp_thread.join().unwrap();

    assert_eq!(String::from_utf8_lossy(&stdout), "mock exec: echo hello\n");
    assert_eq!(exec_res.unwrap().exit_code, Some(0));
    assert_eq!(cp_bytes, 1_048_576);
    assert!(saw_eof && cp_result);
    assert!(exec_done < cp_done);

    broker.shutdown();
    guest_thread.join().unwrap();
}

#[test]
fn slow_reader_does_not_stall_other_stream() {
    let (broker, guest_thread) = spawn_mock_broker("slow");
    let sock = broker.socket_path().to_path_buf();
    let mut slow_client = UnixStream::connect(&sock).unwrap();
    let cp_req = OpenRequest::CpOut { path: "size:524288".into(), recursive: false };
    write_frame(&mut slow_client, &Frame::json(FrameType::Open, CLIENT_STREAM_ID, &cp_req).unwrap()).unwrap();
    thread::sleep(Duration::from_millis(50));

    let mut fast_client = UnixStream::connect(&sock).unwrap();
    fast_client.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    write_frame(
        &mut fast_client,
        &Frame::json(FrameType::Open, CLIENT_STREAM_ID, &exec_req(&["fast"])).unwrap(),
    )
    .unwrap();
    let mut ok = false;
    while let Ok(frame) = read_frame(&mut fast_client) {
        if frame.frame_type == FrameType::Result {
            ok = frame.decode_json::<ExecResult>().unwrap().exit_code == Some(0);
            break;
        }
    }
    assert!(ok);
    drop(slow_client);
    broker.shutdown();
    guest_thread.join().unwrap();
}

#[test]
fn cancel_tombstone_drops_trailing_frames_without_killing_other_streams() {
    let sock = temp_socket("tombstone");
    let (host_end, mut guest_end) = UnixStream::pair().unwrap();
    let (open_tx, open_rx) = mpsc::channel();
    let (cancel_tx, cancel_rx) = mpsc::channel();
    let guest_thread = thread::spawn(move || {
        handshake_fake_guest(&mut guest_end);
        let sid_a = read_frame(&mut guest_end).unwrap().stream_id;
        open_tx.send(()).unwrap();
        let cancel_a = read_frame(&mut guest_end).unwrap();
        assert_eq!(cancel_a.frame_type, FrameType::Cancel);
        assert_eq!(cancel_a.stream_id, sid_a);
        write_frame(&mut guest_end, &Frame::new(FrameType::Stdout, sid_a, b"late".to_vec())).unwrap();
        let late_res = ExecResult::failed(ExecError::Timeout, 1);
        write_frame(&mut guest_end, &Frame::json(FrameType::Result, sid_a, &late_res).unwrap()).unwrap();
        cancel_tx.send(()).unwrap();

        let sid_b = read_frame(&mut guest_end).unwrap().stream_id;
        assert_ne!(sid_a, sid_b);
        write_frame(&mut guest_end, &Frame::new(FrameType::Stdout, sid_b, b"ok-b".to_vec())).unwrap();
        let res_b = ExecResult { exit_code: Some(0), duration_ms: 2, ..ExecResult::default() };
        write_frame(&mut guest_end, &Frame::json(FrameType::Result, sid_b, &res_b).unwrap()).unwrap();
    });

    let broker = Broker::start_unix(BrokerConfig::new(&sock), host_end).unwrap();
    let mut client_a = UnixStream::connect(&sock).unwrap();
    write_frame(
        &mut client_a,
        &Frame::json(FrameType::Open, CLIENT_STREAM_ID, &exec_req(&["sleep"])).unwrap(),
    )
    .unwrap();
    // The guest hears nothing of a client that leaves before that.
    open_rx.recv_timeout(Duration::from_secs(10)).unwrap();
    drop(client_a);
    cancel_rx.recv_timeout(Duration::from_secs(2)).unwrap();

    let mut client_b = UnixStream::connect(&sock).unwrap();
    client_b.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    write_frame(&mut client_b, &Frame::json(FrameType::Open, CLIENT_STREAM_ID, &exec_req(&["ok"])).unwrap())
        .unwrap();
    assert_eq!(read_frame(&mut client_b).unwrap().payload, b"ok-b");
    assert_eq!(read_frame(&mut client_b).unwrap().decode_json::<ExecResult>().unwrap().exit_code, Some(0));

    broker.shutdown();
    guest_thread.join().unwrap();
}

#[test]
fn untrusted_guest_unknown_stream_id_closes_connection() {
    let sock = temp_socket("unknown-sid");
    let (host_end, mut guest_end) = UnixStream::pair().unwrap();
    let guest_thread = thread::spawn(move || {
        handshake_fake_guest(&mut guest_end);
        let _ = read_frame(&mut guest_end).unwrap();
        write_frame(&mut guest_end, &Frame::new(FrameType::Stdout, 9999, b"spoof".to_vec())).unwrap();
    });

    let broker = Broker::start_unix(BrokerConfig::new(&sock), host_end).unwrap();
    let mut client = UnixStream::connect(&sock).unwrap();
    client.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    write_frame(&mut client, &Frame::json(FrameType::Open, CLIENT_STREAM_ID, &exec_req(&["run"])).unwrap())
        .unwrap();
    let res: ExecResult = read_frame(&mut client).unwrap().decode_json().unwrap();
    assert_eq!(res, ExecResult::connection_lost());
    assert!(!broker.is_alive());
    broker.shutdown();
    guest_thread.join().unwrap();
}

#[test]
fn untrusted_guest_oversize_frame_closes_connection() {
    let sock = temp_socket("oversize");
    let (host_end, mut guest_end) = UnixStream::pair().unwrap();
    let guest_thread = thread::spawn(move || {
        handshake_fake_guest(&mut guest_end);
        let _ = read_frame(&mut guest_end).unwrap();
        let mut bad = (MAX_PAYLOAD as u32 + 1).to_le_bytes().to_vec();
        bad.extend_from_slice(&[FrameType::Stdout as u8, 1, 0, 0, 0]);
        let _ = guest_end.write_all(&bad);
        let _ = guest_end.flush();
    });

    let broker = Broker::start_unix(BrokerConfig::new(&sock), host_end).unwrap();
    let mut client = UnixStream::connect(&sock).unwrap();
    client.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    write_frame(&mut client, &Frame::json(FrameType::Open, CLIENT_STREAM_ID, &exec_req(&["run"])).unwrap())
        .unwrap();
    let res: ExecResult = read_frame(&mut client).unwrap().decode_json().unwrap();
    assert_eq!(res, ExecResult::connection_lost());
    assert!(!broker.is_alive());
    broker.shutdown();
    guest_thread.join().unwrap();
}
