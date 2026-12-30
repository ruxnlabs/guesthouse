//! End-to-end local round-trip tests through the real `guesthouse_agent_broker::Broker` and
//! `AgentSockConnector` over a Unix `agent.sock`, exercising full v2 `HELLO` feature negotiation,
//! bidirectional `V2GuestSession` credit replenishment across multiple windows, empty directories,
//! long paths, permissions, older-guest refusal, and single-file backward compatibility.

use super::copy::CpOptions;
use super::copy_dir::{run_cp_get_dir, run_cp_put_dir};
use super::copy_dir_fs::{AnchoredDirSink, DirPackReader, new_shared_dir_state, open_local_source_dir};
use super::copy_fs::{AnchoredDir, CpSink};
use super::copy_stage::CommitGate;
use super::promise::NO_CP_DIR;
use super::{AgentSockConnector, GuestPathStyle, run_cp_get, run_cp_put};
use crate::testing::Scratch;
use guesthouse_agent_broker::{Broker, BrokerConfig, BrokerHandle};
use guesthouse_guest_exec::pax::PaxLimits;
use guesthouse_guest_exec::v2::{
    FEATURE_CP_DIR, HelloV2, V2FrameDecoder, V2GuestEvent, V2GuestSession, encode_cp_result_v2,
};
use guesthouse_guest_exec::{
    CpResultPayload, CreditPayload, ExecError, FrameType, INITIAL_CREDIT, MAX_PAYLOAD_LEN, OpenKind,
    encode_frame,
};
use std::collections::HashMap;
use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::thread::{self, JoinHandle};
use std::time::Duration;

struct RealBrokerGuest {
    broker: BrokerHandle,
    agent: JoinHandle<()>,
    opens: Arc<AtomicUsize>,
    put_credits_granted: Arc<AtomicU64>,
    get_credits_received: Arc<AtomicU64>,
}

impl RealBrokerGuest {
    fn start(socket: &Path, advertise_cp_dir: bool) -> Self {
        let (host, guest) = UnixStream::pair().unwrap();
        let opens = Arc::new(AtomicUsize::new(0));
        let put_credits_granted = Arc::new(AtomicU64::new(0));
        let get_credits_received = Arc::new(AtomicU64::new(0));
        let (o, p, g) = (opens.clone(), put_credits_granted.clone(), get_credits_received.clone());
        let agent = thread::spawn(move || serve_guest(guest, advertise_cp_dir, o, p, g));
        let broker = Broker::start_unix(BrokerConfig::new(socket), host).unwrap();
        Self { broker, agent, opens, put_credits_granted, get_credits_received }
    }

    fn shutdown(self) -> (usize, u64, u64) {
        self.broker.shutdown();
        self.agent.join().unwrap();
        (
            self.opens.load(Ordering::Acquire),
            self.put_credits_granted.load(Ordering::Acquire),
            self.get_credits_received.load(Ordering::Acquire),
        )
    }
}

enum ActivePut {
    Dir { sink: Box<AnchoredDirSink>, state: super::copy_dir_fs::SharedDirState, gate: CommitGate },
    File { path: PathBuf, data: Vec<u8> },
}

enum ActiveGet {
    Dir { reader: Box<DirPackReader>, state: super::copy_dir_fs::SharedDirState, buf: Vec<u8>, pos: usize },
    File { data: Vec<u8>, pos: usize },
}

fn serve_guest(
    mut port: UnixStream,
    advertise_cp_dir: bool,
    opens: Arc<AtomicUsize>,
    put_credits_granted: Arc<AtomicU64>,
    get_credits_received: Arc<AtomicU64>,
) {
    let (mut session, mut decoder) = (V2GuestSession::new(32, INITIAL_CREDIT), V2FrameDecoder::new());
    let mut puts: HashMap<u32, ActivePut> = HashMap::new();
    let mut gets: HashMap<u32, ActiveGet> = HashMap::new();
    let mut piece = [0u8; 65_536];
    while let Ok(read @ 1..) = port.read(&mut piece) {
        let mut left = &piece[..read];
        while let Some(frame) = decoder.next_frame(&mut left).unwrap() {
            match session.receive(frame).unwrap() {
                V2GuestEvent::Connected { reply, .. } => {
                    let mut reply: HelloV2 = reply;
                    if !advertise_cp_dir {
                        reply.features.retain(|f| f != FEATURE_CP_DIR);
                    }
                    let _ =
                        port.write_all(&encode_frame(FrameType::Hello, 0, &reply.encode().unwrap()).unwrap());
                }
                V2GuestEvent::Open { stream_id, open } => {
                    opens.fetch_add(1, Ordering::AcqRel);
                    match open {
                        OpenKind::CpPut(put) if put.recursive => {
                            let target = Path::new(&put.path);
                            let Some(parent) = target.parent() else {
                                finish_err(&mut port, &mut session, stream_id, "missing parent");
                                continue;
                            };
                            let Some(name) = target.file_name().and_then(|s| s.to_str()) else {
                                finish_err(&mut port, &mut session, stream_id, "invalid target name");
                                continue;
                            };
                            if fs::symlink_metadata(target).is_ok() {
                                finish_err(&mut port, &mut session, stream_id, "destination already exists");
                                continue;
                            }
                            let Ok(anchor) = AnchoredDir::open_parent(parent) else {
                                finish_err(&mut port, &mut session, stream_id, "cannot open parent");
                                continue;
                            };
                            let state = new_shared_dir_state();
                            let gate = CommitGate::new();
                            let mut sink = Box::new(AnchoredDirSink::new(
                                anchor,
                                name.to_owned(),
                                PaxLimits::default(),
                                state.clone(),
                            ));
                            sink.set_gate(gate.clone());
                            puts.insert(stream_id, ActivePut::Dir { sink, state, gate });
                        }
                        OpenKind::CpPut(put) => {
                            puts.insert(
                                stream_id,
                                ActivePut::File { path: PathBuf::from(put.path), data: Vec::new() },
                            );
                        }
                        OpenKind::CpGet(get) if get.recursive => match start_dir_get(&get.path) {
                            Ok(active) => {
                                gets.insert(stream_id, active);
                                pump_get(&mut port, &mut session, &mut gets, stream_id);
                            }
                            Err(msg) => finish_err(&mut port, &mut session, stream_id, &msg),
                        },
                        OpenKind::CpGet(get) => match fs::read(&get.path) {
                            Ok(data) => {
                                gets.insert(stream_id, ActiveGet::File { data, pos: 0 });
                                pump_get(&mut port, &mut session, &mut gets, stream_id);
                            }
                            Err(err) => finish_err(&mut port, &mut session, stream_id, &err.to_string()),
                        },
                        OpenKind::Exec(_) => {
                            finish_err(&mut port, &mut session, stream_id, "exec not handled in cp test");
                        }
                    }
                }
                V2GuestEvent::Data { stream_id, bytes: payload } => {
                    let Some(active) = puts.get_mut(&stream_id) else {
                        continue;
                    };
                    if payload.is_empty() {
                        let active = puts.remove(&stream_id).unwrap();
                        match active {
                            ActivePut::Dir { mut sink, state, gate } => {
                                if let Err(err) = sink.prepare() {
                                    finish_err(&mut port, &mut session, stream_id, &err.to_string());
                                    continue;
                                }
                                if let Err(err) = sink.commit(&|| false, &gate) {
                                    finish_err(&mut port, &mut session, stream_id, &format!("{err:?}"));
                                    continue;
                                }
                                let (stats, _) = super::copy_dir_fs::dir_state_snapshot(&state);
                                finish_ok(&mut port, &mut session, stream_id, stats.files, stats.bytes);
                            }
                            ActivePut::File { path, data } => {
                                fs::write(&path, &data).unwrap();
                                finish_ok(&mut port, &mut session, stream_id, 1, data.len() as u64);
                            }
                        }
                    } else {
                        let len = payload.len() as u32;
                        match active {
                            ActivePut::Dir { sink, .. } => {
                                if let Err(err) = sink.write_chunk(&payload) {
                                    puts.remove(&stream_id);
                                    finish_err(&mut port, &mut session, stream_id, &err.to_string());
                                    continue;
                                }
                            }
                            ActivePut::File { data, .. } => data.extend_from_slice(&payload),
                        }
                        if session.grant(stream_id, len).unwrap() {
                            put_credits_granted.fetch_add(u64::from(len), Ordering::AcqRel);
                            let _ = port.write_all(
                                &encode_frame(FrameType::Credit, stream_id, &CreditPayload(len).encode())
                                    .unwrap(),
                            );
                        }
                    }
                }
                V2GuestEvent::Credit { stream_id, bytes } => {
                    get_credits_received.fetch_add(u64::from(bytes), Ordering::AcqRel);
                    pump_get(&mut port, &mut session, &mut gets, stream_id);
                }
                V2GuestEvent::Cancel { stream_id } => {
                    puts.remove(&stream_id);
                    gets.remove(&stream_id);
                    session.finish(stream_id);
                    let res = CpResultPayload {
                        error: Some(ExecError::Cancelled),
                        message: Some("cancelled".into()),
                        ..Default::default()
                    };
                    let _ = port.write_all(
                        &encode_frame(FrameType::Result, stream_id, &encode_cp_result_v2(&res).unwrap())
                            .unwrap(),
                    );
                }
                _ => {}
            }
        }
    }
}

fn start_dir_get(path: &str) -> Result<ActiveGet, String> {
    let opened =
        open_local_source_dir(path).map_err(|res| res.message.unwrap_or_else(|| "open failed".into()))?;
    let state = new_shared_dir_state();
    let reader = DirPackReader::new(opened.dir_fd, PaxLimits::default(), state.clone())
        .map_err(|err| err.to_string())?;
    Ok(ActiveGet::Dir { reader: Box::new(reader), state, buf: Vec::new(), pos: 0 })
}

/// Pumps outgoing `DATA` frames strictly within `session.sending_credit(stream_id)`, pausing
/// whenever send credit reaches zero and resuming when the broker grants more `CREDIT`.
fn pump_get(
    port: &mut UnixStream,
    session: &mut V2GuestSession,
    gets: &mut HashMap<u32, ActiveGet>,
    stream_id: u32,
) {
    loop {
        let Some(credit) = session.sending_credit(stream_id) else {
            gets.remove(&stream_id);
            return;
        };
        let Some(active) = gets.get_mut(&stream_id) else {
            return;
        };
        match active {
            ActiveGet::Dir { reader, state, buf, pos } => {
                if *pos == buf.len() {
                    buf.resize(MAX_PAYLOAD_LEN, 0);
                    match reader.read(buf) {
                        Ok(0) => {
                            let state = state.clone();
                            gets.remove(&stream_id);
                            let _ = port.write_all(&encode_frame(FrameType::Data, stream_id, &[]).unwrap());
                            let (stats, _) = super::copy_dir_fs::dir_state_snapshot(&state);
                            finish_ok(port, session, stream_id, stats.files, stats.bytes);
                            return;
                        }
                        Ok(n) => {
                            buf.truncate(n);
                            *pos = 0;
                        }
                        Err(err) => {
                            gets.remove(&stream_id);
                            finish_err(port, session, stream_id, &err.to_string());
                            return;
                        }
                    }
                }
                if credit == 0 {
                    return;
                }
                let take = (buf.len() - *pos).min(credit as usize).min(MAX_PAYLOAD_LEN);
                session.send_output(stream_id, take).unwrap();
                if port
                    .write_all(&encode_frame(FrameType::Data, stream_id, &buf[*pos..*pos + take]).unwrap())
                    .is_err()
                {
                    gets.remove(&stream_id);
                    return;
                }
                *pos += take;
            }
            ActiveGet::File { data, pos } => {
                if *pos == data.len() {
                    let len = data.len() as u64;
                    gets.remove(&stream_id);
                    let _ = port.write_all(&encode_frame(FrameType::Data, stream_id, &[]).unwrap());
                    finish_ok(port, session, stream_id, 1, len);
                    return;
                }
                if credit == 0 {
                    return;
                }
                let take = (data.len() - *pos).min(credit as usize).min(MAX_PAYLOAD_LEN);
                session.send_output(stream_id, take).unwrap();
                if port
                    .write_all(&encode_frame(FrameType::Data, stream_id, &data[*pos..*pos + take]).unwrap())
                    .is_err()
                {
                    gets.remove(&stream_id);
                    return;
                }
                *pos += take;
            }
        }
    }
}

fn finish_ok(port: &mut UnixStream, session: &mut V2GuestSession, stream_id: u32, files: u64, bytes: u64) {
    session.finish(stream_id);
    let res = CpResultPayload { files, bytes, ..Default::default() };
    let _ = port
        .write_all(&encode_frame(FrameType::Result, stream_id, &encode_cp_result_v2(&res).unwrap()).unwrap());
}

fn finish_err(port: &mut UnixStream, session: &mut V2GuestSession, stream_id: u32, message: &str) {
    session.finish(stream_id);
    let res = CpResultPayload {
        error: Some(ExecError::StartFailed),
        message: Some(message.to_owned()),
        ..Default::default()
    };
    let _ = port
        .write_all(&encode_frame(FrameType::Result, stream_id, &encode_cp_result_v2(&res).unwrap()).unwrap());
}

fn opts() -> CpOptions {
    let mut options = CpOptions::default();
    options.timing.hello = Duration::from_secs(5);
    options
}

#[test]
fn real_broker_e2e_round_trip_nested_empty_long_names_and_multi_window_credit() {
    let scratch = Scratch::new();
    let socket = scratch.path("agent.sock");
    let guest = RealBrokerGuest::start(&socket, true);
    let connector = AgentSockConnector::for_socket(socket.clone(), GuestPathStyle::Posix);

    // 1. Build a rich source tree exceeding two full 256 KiB credit windows (~640 KiB) so both
    // directions genuinely exhaust initial credit and require broker CREDIT replenishment.
    let src = scratch.path("host-src");
    let seg120 = "n".repeat(120);
    let long_file = format!("{}.bin", "f".repeat(115));
    let deep_rel = format!("{seg120}/{seg120}/{}", "z".repeat(40));
    assert!(long_file.len() > 100);
    assert!(deep_rel.len() > 260);

    fs::create_dir_all(src.join("empty-a/empty-b")).unwrap();
    fs::create_dir_all(src.join("über")).unwrap();
    fs::create_dir_all(src.join("ro-dir")).unwrap();
    fs::create_dir_all(src.join(&seg120).join(&seg120)).unwrap();

    let big_blob: Vec<u8> = (0usize..(640 * 1024)).map(|i| (i.wrapping_mul(73) & 0xFF) as u8).collect();
    assert!(big_blob.len() as u32 > INITIAL_CREDIT * 2);
    fs::write(src.join("zero.txt"), b"").unwrap();
    fs::write(src.join("big.bin"), &big_blob).unwrap();
    fs::write(src.join("über/naïve.txt"), "grüße".as_bytes()).unwrap();
    fs::write(src.join(&long_file), b"long-single-name").unwrap();
    fs::write(src.join(&deep_rel), b"deep-pax-path").unwrap();
    fs::write(src.join("ro-dir/run.sh"), b"#!/bin/sh\necho hi\n").unwrap();
    fs::set_permissions(src.join("ro-dir/run.sh"), fs::Permissions::from_mode(0o755)).unwrap();
    fs::set_permissions(src.join("ro-dir"), fs::Permissions::from_mode(0o555)).unwrap();

    let expected_bytes =
        (big_blob.len() + "grüße".len() + "long-single-name".len() + "deep-pax-path".len() + 18) as u64;

    // 2. Host -> Real Broker -> Guest disk.
    let guest_dst = scratch.path("guest-dst");
    let put = run_cp_put_dir(&connector, src.to_str().unwrap(), guest_dst.to_str().unwrap(), &opts());
    assert_eq!((put.error, put.files, put.bytes), (None, 6, expected_bytes), "{put:?}");

    // 3. Guest disk -> Real Broker -> Host download.
    let host_back = scratch.path("host-back");
    let get = run_cp_get_dir(&connector, guest_dst.to_str().unwrap(), host_back.to_str().unwrap(), &opts());
    assert_eq!((get.error, get.files, get.bytes), (None, 6, expected_bytes), "{get:?}");

    // Verify full fidelity on the round-tripped host directory.
    assert!(host_back.join("empty-a/empty-b").is_dir());
    assert_eq!(fs::read(host_back.join("zero.txt")).unwrap(), b"");
    assert_eq!(fs::read(host_back.join("big.bin")).unwrap(), big_blob);
    assert_eq!(fs::read(host_back.join("über/naïve.txt")).unwrap(), "grüße".as_bytes());
    assert_eq!(fs::read(host_back.join(&long_file)).unwrap(), b"long-single-name");
    assert_eq!(fs::read(host_back.join(&deep_rel)).unwrap(), b"deep-pax-path");
    assert_eq!(fs::read(host_back.join("ro-dir/run.sh")).unwrap(), b"#!/bin/sh\necho hi\n");
    assert_eq!(fs::metadata(host_back.join("ro-dir/run.sh")).unwrap().permissions().mode() & 0o777, 0o755);
    assert_eq!(fs::metadata(host_back.join("ro-dir")).unwrap().permissions().mode() & 0o777, 0o555);

    // 4. Empty root directory round-trips cleanly with files = 0, bytes = 0.
    let empty_src = scratch.path("empty-src");
    let empty_guest = scratch.path("empty-guest");
    let empty_back = scratch.path("empty-back");
    fs::create_dir_all(&empty_src).unwrap();
    let put_empty =
        run_cp_put_dir(&connector, empty_src.to_str().unwrap(), empty_guest.to_str().unwrap(), &opts());
    assert_eq!((put_empty.error, put_empty.files, put_empty.bytes), (None, 0, 0), "{put_empty:?}");
    let get_empty =
        run_cp_get_dir(&connector, empty_guest.to_str().unwrap(), empty_back.to_str().unwrap(), &opts());
    assert_eq!((get_empty.error, get_empty.files, get_empty.bytes), (None, 0, 0), "{get_empty:?}");
    assert!(empty_back.is_dir() && fs::read_dir(&empty_back).unwrap().count() == 0);

    // 5. Overwriting an existing guest destination is refused cleanly.
    let again =
        run_cp_put_dir(&connector, empty_src.to_str().unwrap(), empty_guest.to_str().unwrap(), &opts());
    assert_eq!(again.error, Some(ExecError::StartFailed), "{again:?}");

    // Restore write permissions before Scratch Drop removes the read-only directories.
    for dir in [&src, &guest_dst, &host_back] {
        let _ = fs::set_permissions(dir.join("ro-dir"), fs::Permissions::from_mode(0o755));
    }
    let (opens, put_credits, get_credits) = guest.shutdown();
    assert!(opens >= 4);
    assert!(
        put_credits > u64::from(INITIAL_CREDIT) * 2,
        "upload must replenish guest receive credit across >2 windows (got {put_credits})"
    );
    assert!(
        get_credits > u64::from(INITIAL_CREDIT),
        "download must receive broker CREDIT grants across >2 windows (got {get_credits})"
    );
}

#[test]
fn real_broker_blocks_dir_cp_on_older_guest_while_single_file_cp_works() {
    let scratch = Scratch::new();
    let socket = scratch.path("agent.sock");
    let guest = RealBrokerGuest::start(&socket, false);
    let connector = AgentSockConnector::for_socket(socket.clone(), GuestPathStyle::Posix);

    let dir_src = scratch.path("dir-src");
    fs::create_dir_all(&dir_src).unwrap();
    fs::write(dir_src.join("a.txt"), b"hi").unwrap();

    let put_dir = run_cp_put_dir(
        &connector,
        dir_src.to_str().unwrap(),
        scratch.path("g-dir").to_str().unwrap(),
        &opts(),
    );
    assert_eq!(put_dir.error, Some(ExecError::StartFailed));
    assert_eq!(put_dir.message.as_deref(), Some(NO_CP_DIR));

    let get_dir = run_cp_get_dir(
        &connector,
        dir_src.to_str().unwrap(),
        scratch.path("h-dir").to_str().unwrap(),
        &opts(),
    );
    assert_eq!(get_dir.error, Some(ExecError::StartFailed));
    assert_eq!(get_dir.message.as_deref(), Some(NO_CP_DIR));
    assert_eq!(guest.opens.load(Ordering::Acquire), 0, "older guest must never receive recursive OPEN");

    // Single-file cp still works cleanly through the same broker and older guest.
    let single_src = scratch.write("single.txt", b"single-file-ok");
    let single_guest = scratch.path("single-guest.txt");
    let single_back = scratch.path("single-back.txt");
    let put_file =
        run_cp_put(&connector, single_src.to_str().unwrap(), single_guest.to_str().unwrap(), &opts());
    assert_eq!((put_file.error, put_file.files, put_file.bytes), (None, 1, 14), "{put_file:?}");
    let get_file =
        run_cp_get(&connector, single_guest.to_str().unwrap(), single_back.to_str().unwrap(), &opts());
    assert_eq!((get_file.error, get_file.files, get_file.bytes), (None, 1, 14), "{get_file:?}");
    assert_eq!(fs::read(&single_back).unwrap(), b"single-file-ok");

    assert_eq!(guest.shutdown().0, 2);
}

/// Cancelling a recursive `cp_in` directory upload in the middle of a `DATA` frame finishes the
/// partial frame once credit opens, sends `CANCEL`, and hears the guest's `RESULT` through the real
/// broker without reporting a lost connection.
#[test]
fn real_broker_recursive_cp_in_mid_frame_cancel_hears_guest_result() {
    use guesthouse_guest_exec::Frame;
    use guesthouse_guest_exec::frame::HEADER_LEN;
    use guesthouse_guest_exec::v2::DEFAULT_INITIAL_WINDOW;

    let scratch = Scratch::new();
    let dir_src = scratch.path("big-dir");
    fs::create_dir_all(&dir_src).unwrap();
    // 40 full DATA frames exceed initial window + Unix socket buffers so write stalls mid-frame.
    fs::write(dir_src.join("blob.bin"), vec![b'd'; 40 * MAX_PAYLOAD_LEN]).unwrap();

    let socket = scratch.path("agent.sock");
    let (host_port, mut guest_port) = UnixStream::pair().unwrap();
    guest_port.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
    guest_port.set_write_timeout(Some(Duration::from_secs(15))).unwrap();

    let mut decoder = V2FrameDecoder::new();
    let mut pending = Vec::new();
    let mut read_buf = vec![0u8; MAX_PAYLOAD_LEN + HEADER_LEN];
    let mut read_frame = |stream: &mut UnixStream| -> Frame {
        loop {
            let mut slice = &pending[..];
            let frame = decoder.next_frame(&mut slice).unwrap();
            let consumed = pending.len() - slice.len();
            pending.drain(..consumed);
            if let Some(frame) = frame {
                return frame;
            }
            let n = stream.read(&mut read_buf).unwrap();
            assert!(n > 0, "unexpected EOF from broker");
            pending.extend_from_slice(&read_buf[..n]);
        }
    };

    let sock_for_broker = socket.clone();
    let broker_start =
        thread::spawn(move || Broker::start_unix(BrokerConfig::new(sock_for_broker), host_port).unwrap());
    let hello = read_frame(&mut guest_port);
    assert_eq!(hello.kind, FrameType::Hello);
    let asked = HelloV2::decode(&hello.payload).unwrap();
    let mut reply = HelloV2::new(asked.max_streams, asked.initial_window);
    reply.session = asked.session;
    reply.features = vec!["exec".into(), "cp_in".into(), "cp_out".into(), FEATURE_CP_DIR.into()];
    guest_port.write_all(&encode_frame(FrameType::Hello, 0, &reply.encode().unwrap()).unwrap()).unwrap();
    let broker = broker_start.join().unwrap();

    let mut options = opts();
    options.put_cancel_wait = Some(Duration::from_secs(10));
    options.put_frame_wait = Some(Duration::from_secs(10));
    let cancel = options.cancel.clone();
    let connector = AgentSockConnector::for_socket(socket, GuestPathStyle::Posix);
    let src_str = dir_src.to_str().unwrap().to_owned();
    let copying = thread::spawn(move || run_cp_put_dir(&connector, &src_str, "/guest/dst-dir", &options));

    let open = read_frame(&mut guest_port);
    assert_eq!(open.kind, FrameType::Open);
    let sid = open.stream_id;
    for _ in 0..(DEFAULT_INITIAL_WINDOW as usize / MAX_PAYLOAD_LEN) {
        let data = read_frame(&mut guest_port);
        assert_eq!((data.kind, data.stream_id), (FrameType::Data, sid));
    }
    thread::sleep(Duration::from_millis(250));
    cancel.store(true, Ordering::Release);
    thread::sleep(Duration::from_millis(250));
    let more = CreditPayload(DEFAULT_INITIAL_WINDOW).encode();
    let _ = guest_port.write_all(&encode_frame(FrameType::Credit, sid, &more).unwrap());
    while read_frame(&mut guest_port).kind != FrameType::Cancel {}
    let cancelled = br#"{"files":0,"bytes":0,"error":"cancelled","message":"The copy was cancelled."}"#;
    guest_port.write_all(&encode_frame(FrameType::Result, sid, cancelled).unwrap()).unwrap();

    let result = copying.join().unwrap();
    broker.shutdown();
    assert_eq!(result.error, Some(ExecError::Cancelled), "{result:?}");
    assert_eq!(result.message.as_deref(), Some("The copy was cancelled."));
}
