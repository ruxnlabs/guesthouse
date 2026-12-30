//! Commands that must not have admin rights, through the real broker to guests that say what they can do.

use super::client::{run_exec, run_exec_with_stdin};
use super::promise::{NO_SOCKET, NO_STDIN, NO_STDIN_SOCKET, OLD_BROKER, OLD_GUEST};
use super::stdin::StdinSource;
use super::tcp_tests::{make_machine, mark_running};
use super::tests::{command, quick};
use super::v2_client_tests::MockV2BrokerEnd;
use super::{
    AgentSockConnector, ConnectError, ExecOptions, GuestConnector, GuestPathStyle, GuestStream, Output,
    TcpExecConnector,
};
use crate::agent::make_token;
use crate::machine::Kind;
use crate::network::GUEST_AGENT_PORT;
use crate::testing::{Scratch, act_as_qemu, scratch_context};
use guesthouse_agent_broker::{Broker, BrokerConfig, BrokerHandle};
use guesthouse_guest_exec::v2::{
    FEATURE_EXEC_STDIN, FEATURE_EXEC_UNPRIVILEGED, FEATURE_LENS_CAPTURE, V2GuestEvent, V2GuestSession,
};
use guesthouse_guest_exec::v2::{HelloV2, V2FrameDecoder, encode_exec_result_v2};
use guesthouse_guest_exec::{
    ExecError, ExecOpen, ExecResult, ExecResultPayload, FrameType, LensMode, LensOpen, OpenKind,
};
use guesthouse_guest_exec::{INITIAL_CREDIT, encode_frame};
use std::io::{ErrorKind, Read, Write};
use std::net::{Ipv4Addr, TcpListener};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

/// Which rights the guest's user has.
#[derive(Clone, Copy, PartialEq)]
enum User {
    /// Nothing but all of them, as on a Windows with UAC off.
    AdminOnly,
    /// Less than those, as on a Windows with UAC on and on Linux.
    Split,
}

/// A guest's agent behind a broker.
struct Guest {
    broker: BrokerHandle,
    agent: JoinHandle<()>,
    opens: Arc<Mutex<Vec<ExecOpen>>>,
}

impl Guest {
    /// One from before `unprivileged` doesn't name it, and runs whatever it is asked for.
    fn start(socket: &Path, is_new: bool, user: User) -> Self {
        let (host, guest) = UnixStream::pair().unwrap();
        let opens = Arc::<Mutex<Vec<_>>>::default();
        let seen = opens.clone();
        let agent = thread::spawn(move || serve(guest, is_new, user, &seen));
        let broker = Broker::start_unix(BrokerConfig::new(socket), host).unwrap();
        Self { broker, agent, opens }
    }

    fn end(self) -> Vec<ExecOpen> {
        self.broker.shutdown();
        self.agent.join().unwrap();
        self.opens.lock().unwrap().clone()
    }
}

fn serve(mut port: UnixStream, is_new: bool, user: User, opens: &Mutex<Vec<ExecOpen>>) {
    let (mut session, mut decoder) = (V2GuestSession::new(32, INITIAL_CREDIT), V2FrameDecoder::new());
    let mut piece = [0; 4096];
    while let Ok(read @ 1..) = port.read(&mut piece) {
        let mut left = &piece[..read];
        while let Some(frame) = decoder.next_frame(&mut left).unwrap() {
            let (kind, stream_id, payload) = match session.receive(frame).unwrap() {
                V2GuestEvent::Connected { reply, .. } => {
                    let mut reply: HelloV2 = reply;
                    reply.features.retain(|feature| is_new || feature != FEATURE_EXEC_UNPRIVILEGED);
                    (FrameType::Hello, 0, reply.encode().unwrap())
                }
                V2GuestEvent::Open { stream_id, open: OpenKind::Exec(open) } => {
                    let is_denied = is_new && open.unprivileged && user == User::AdminOnly;
                    opens.lock().unwrap().push(open);
                    session.finish(stream_id);
                    let result = if is_denied {
                        let error = Some(ExecError::PermissionDenied);
                        ExecResultPayload { error, message: Some("all or none".into()), ..Default::default() }
                    } else {
                        ExecResultPayload { exit_code: Some(0), ..Default::default() }
                    };
                    (FrameType::Result, stream_id, encode_exec_result_v2(&result).unwrap())
                }
                _ => continue,
            };
            let _ = port.write_all(&encode_frame(kind, stream_id, &payload).unwrap());
        }
    }
}

fn unprivileged() -> ExecOpen {
    ExecOpen { unprivileged: true, ..command("whoami", &[]) }
}

fn options() -> ExecOptions {
    let mut options = quick();
    options.timing.hello = Duration::from_secs(5);
    options
}

fn run(socket: &Path, open: ExecOpen) -> ExecResult {
    let connector = AgentSockConnector::for_socket(socket.to_owned(), GuestPathStyle::Windows);
    run_exec(&connector, open, Output::Kept { limit: 1024 }, &options())
}

fn assert_denied(result: &ExecResult, why: &str) {
    assert_eq!((result.error(), result.exit_code()), (Some(ExecError::PermissionDenied), None), "{result:?}");
    assert_eq!(result.message.as_deref(), Some(why));
}

#[test]
fn a_command_runs_without_admin_rights_or_not_at_all_whatever_the_guest_is() {
    let scratch = Scratch::new();
    let socket = scratch.path("agent.sock");
    for (is_new, user, why, asked) in [
        (false, User::AdminOnly, Some(OLD_GUEST), 0),
        (false, User::Split, Some(OLD_GUEST), 0),
        (true, User::AdminOnly, Some("all or none"), 1),
        (true, User::Split, None, 1),
    ] {
        let guest = Guest::start(&socket, is_new, user);
        let result = run(&socket, unprivileged());
        match why {
            Some(why) => assert_denied(&result, why),
            None => assert_eq!((result.exit_code(), result.error()), (Some(0), None), "{result:?}"),
        }
        let opens = guest.end();
        assert_eq!(opens.len(), asked, "what the guest heard of");
        assert!(opens.iter().all(|open| open.unprivileged));
    }
}

#[test]
fn a_persons_own_command_runs_as_before_on_every_guest() {
    let scratch = Scratch::new();
    let socket = scratch.path("agent.sock");
    for is_new in [false, true] {
        let guest = Guest::start(&socket, is_new, User::AdminOnly);
        for admin in [false, true] {
            let result = run(&socket, ExecOpen { admin, ..command("whoami", &[]) });
            assert_eq!((result.exit_code(), result.error()), (Some(0), None), "{result:?}");
        }
        assert!(guest.end().iter().all(|open| !open.unprivileged));
    }
}

#[test]
fn what_the_guest_before_promised_is_never_taken_for_the_next_ones_word() {
    let scratch = Scratch::new();
    let socket = scratch.path("agent.sock");
    let first = Guest::start(&socket, true, User::Split);
    assert_eq!(run(&socket, unprivileged()).exit_code(), Some(0));
    first.end();
    let second = Guest::start(&socket, false, User::AdminOnly);
    assert_denied(&run(&socket, unprivileged()), OLD_GUEST);
    assert!(second.end().is_empty());
}

/// As one does that was started before an update of this PC's programs.
#[test]
fn a_broker_that_hangs_up_on_the_question_is_an_older_one() {
    let (connector, broker) = MockV2BrokerEnd::pair();
    let asked = thread::spawn(move || {
        let mut header = [0; 9];
        (&broker.stream).read_exact(&mut header).unwrap();
        let length = u32::from_le_bytes(header[..4].try_into().unwrap());
        (&broker.stream).read_exact(&mut vec![0; length as usize]).unwrap();
        assert_eq!((header[4], &header[5..]), (FrameType::Hello as u8, &[0; 4][..]));
        broker.close_immediately();
        let mut rest = Vec::new();
        let _ = (&broker.stream).read_to_end(&mut rest);
        rest
    });
    let result = run_exec(&connector, unprivileged(), Output::Kept { limit: 1024 }, &options());
    assert_denied(&result, OLD_BROKER);
    assert!(asked.join().unwrap().is_empty(), "nothing of the command was sent");
}

#[test]
fn a_question_without_an_answer_ends_in_time_and_when_it_is_cancelled() {
    let limit = || Output::Kept { limit: 1024 };
    let (connector, _broker) = MockV2BrokerEnd::pair();
    let mut quickly = quick();
    quickly.timing.hello = Duration::from_millis(100);
    let result = run_exec(&connector, unprivileged(), limit(), &quickly);
    assert_eq!(result.error(), Some(ExecError::AgentUnreachable), "{result:?}");

    let (connector, _broker) = MockV2BrokerEnd::pair();
    let options = options();
    let cancel = options.cancel.clone();
    let canceller = thread::spawn(move || {
        thread::sleep(Duration::from_millis(50));
        cancel.store(true, Ordering::Release);
    });
    let result = run_exec(&connector, unprivileged(), limit(), &options);
    canceller.join().unwrap();
    assert_eq!(result.error(), Some(ExecError::Cancelled), "{result:?}");
}

/// A way that says nothing of it is one that can't promise anything.
#[test]
fn a_way_that_promises_nothing_is_not_taken() {
    struct Unasked;
    impl GuestConnector for Unasked {
        fn connect(&self) -> Result<Box<dyn GuestStream>, ConnectError> {
            panic!("it connected");
        }
    }
    let result = run_exec(&Unasked, unprivileged(), Output::Kept { limit: 1024 }, &quick());
    assert_denied(&result, NO_SOCKET);
}

/// The older way can't say whether the agent keeps to `unprivileged`, so it doesn't even come to a connection.
#[test]
fn a_command_that_must_not_have_admin_rights_never_goes_this_way() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let machine = make_machine(&context, "win", Kind::Windows);
    make_token(&context, &machine).unwrap();
    let connector = TcpExecConnector::new(context.clone(), machine.clone());
    let off = run_exec(&connector, unprivileged(), Output::Kept { limit: 1024 }, &quick());
    assert_eq!(off.error(), Some(ExecError::VmNotRunning), "{off:?}");

    mark_running(&context, &machine, 40, None);
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    listener.set_nonblocking(true).unwrap();
    let host_port = listener.local_addr().unwrap().port();
    let _qemu = act_as_qemu(&context, &machine, None, &[(GUEST_AGENT_PORT, host_port)]);
    let refused = run_exec(&connector, unprivileged(), Output::Kept { limit: 1024 }, &quick());
    assert_denied(&refused, NO_SOCKET);
    assert!([NO_SOCKET, OLD_GUEST].iter().all(|why| why.contains("update Guesthouse Tools")));
    assert_eq!(listener.accept().unwrap_err().kind(), ErrorKind::WouldBlock, "nobody came");
}

#[test]
fn stdin_requires_guest_feature_and_never_consumes_input_on_older_peers_or_v1() {
    struct ProbeReader {
        bytes: Vec<u8>,
        pos: usize,
        touched: Arc<std::sync::atomic::AtomicBool>,
    }
    impl Read for ProbeReader {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            self.touched.store(true, Ordering::SeqCst);
            let n = (self.bytes.len() - self.pos).min(buf.len());
            buf[..n].copy_from_slice(&self.bytes[self.pos..self.pos + n]);
            self.pos += n;
            Ok(n)
        }
    }

    // 1. Real broker with older guest (no exec_stdin): refused with StartFailed, 0 OPENs, 0 bytes read.
    let scratch = Scratch::new();
    let socket = scratch.path("old-guest.sock");
    let (host, mut guest_port) = UnixStream::pair().unwrap();
    let opened = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let opened_flag = opened.clone();
    let agent = thread::spawn(move || {
        let (mut session, mut decoder) = (V2GuestSession::new(32, INITIAL_CREDIT), V2FrameDecoder::new());
        let mut piece = [0u8; 4096];
        while let Ok(read @ 1..) = guest_port.read(&mut piece) {
            let mut left = &piece[..read];
            while let Some(frame) = decoder.next_frame(&mut left).unwrap() {
                match session.receive(frame).unwrap() {
                    V2GuestEvent::Connected { mut reply, .. } => {
                        reply.features.retain(|f| f != FEATURE_EXEC_STDIN);
                        let _ = guest_port
                            .write_all(&encode_frame(FrameType::Hello, 0, &reply.encode().unwrap()).unwrap());
                    }
                    V2GuestEvent::Open { .. } => opened_flag.store(true, Ordering::SeqCst),
                    _ => {}
                }
            }
        }
    });
    let broker = Broker::start_unix(BrokerConfig::new(&socket), host).unwrap();
    let touched = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let connector = AgentSockConnector::for_socket(socket.clone(), GuestPathStyle::Posix);
    let result = run_exec_with_stdin(
        &connector,
        command("cat", &[]),
        StdinSource::Stream(Box::new(ProbeReader {
            bytes: b"never-read".to_vec(),
            pos: 0,
            touched: touched.clone(),
        })),
        Output::Kept { limit: 1024 },
        &options(),
    );
    broker.shutdown();
    agent.join().unwrap();
    assert_eq!((result.error(), result.message.as_deref()), (Some(ExecError::StartFailed), Some(NO_STDIN)));
    assert!(!opened.load(Ordering::SeqCst), "old guest must never receive OPEN");
    assert!(!touched.load(Ordering::SeqCst), "stdin must never be read when refused");

    // 2. Older broker that hangs up on HELLO: refused with StartFailed (NO_STDIN), 0 bytes read.
    let (connector, broker_end) = MockV2BrokerEnd::pair();
    let hung_up = thread::spawn(move || {
        let mut header = [0u8; 9];
        (&broker_end.stream).read_exact(&mut header).unwrap();
        let len = u32::from_le_bytes(header[..4].try_into().unwrap()) as usize;
        (&broker_end.stream).read_exact(&mut vec![0u8; len]).unwrap();
        broker_end.close_immediately();
    });
    let touched = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let result = run_exec_with_stdin(
        &connector,
        command("cat", &[]),
        StdinSource::Stream(Box::new(ProbeReader {
            bytes: b"never-read".to_vec(),
            pos: 0,
            touched: touched.clone(),
        })),
        Output::Kept { limit: 1024 },
        &options(),
    );
    hung_up.join().unwrap();
    assert_eq!((result.error(), result.message.as_deref()), (Some(ExecError::StartFailed), Some(NO_STDIN)));
    assert!(!touched.load(Ordering::SeqCst));

    // 3. unprivileged + stdin on guest missing both: PermissionDenied takes precedence.
    let (connector, mut broker_end) = MockV2BrokerEnd::pair();
    let srv = thread::spawn(move || broker_end.handshake_hello(&["exec"]));
    let result = run_exec_with_stdin(
        &connector,
        unprivileged(),
        StdinSource::Bytes(Arc::from(&b"hi"[..])),
        Output::Kept { limit: 1024 },
        &options(),
    );
    srv.join().unwrap();
    assert_denied(&result, OLD_GUEST);

    // 4. V1Direct transport refuses stdin with StartFailed (NO_STDIN_SOCKET) and never sends OPEN or reads stdin.
    struct V1Stub(Mutex<Option<UnixStream>>);
    impl GuestConnector for V1Stub {
        fn connect(&self) -> Result<Box<dyn GuestStream>, ConnectError> {
            Ok(Box::new(self.0.lock().unwrap().take().unwrap()))
        }
        fn wire_mode(&self) -> super::WireMode {
            super::WireMode::V1Direct
        }
    }
    let (near, mut far) = UnixStream::pair().unwrap();
    let touched = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let v1_res = run_exec_with_stdin(
        &V1Stub(Mutex::new(Some(near))),
        command("cat", &[]),
        StdinSource::Stream(Box::new(ProbeReader {
            bytes: b"never-read".to_vec(),
            pos: 0,
            touched: touched.clone(),
        })),
        Output::Kept { limit: 1024 },
        &quick(),
    );
    assert_eq!(
        (v1_res.error(), v1_res.message.as_deref()),
        (Some(ExecError::StartFailed), Some(NO_STDIN_SOCKET))
    );
    assert!(!touched.load(Ordering::SeqCst));
    let mut leaked = Vec::new();
    let _ = far.read_to_end(&mut leaked);
    assert!(leaked.is_empty(), "v1 peer must receive zero bytes when stdin is refused");

    // 5. Real broker + new guest with exec_stdin: streams binary DATA + CREDIT + 0-byte EOF cleanly.
    let socket2 = scratch.path("new-guest.sock");
    let (host2, mut guest_port2) = UnixStream::pair().unwrap();
    let agent2 = thread::spawn(move || {
        let (mut session, mut decoder) = (V2GuestSession::new(32, INITIAL_CREDIT), V2FrameDecoder::new());
        let mut piece = [0u8; 4096];
        let mut got = Vec::new();
        let mut active_sid = None;
        while let Ok(read @ 1..) = guest_port2.read(&mut piece) {
            let mut left = &piece[..read];
            while let Some(frame) = decoder.next_frame(&mut left).unwrap() {
                match session.receive(frame).unwrap() {
                    V2GuestEvent::Connected { reply, .. } => {
                        assert!(reply.has(FEATURE_EXEC_STDIN));
                        let _ = guest_port2
                            .write_all(&encode_frame(FrameType::Hello, 0, &reply.encode().unwrap()).unwrap());
                    }
                    V2GuestEvent::Open { stream_id, open: OpenKind::Exec(open) } => {
                        assert!(open.stdin);
                        active_sid = Some(stream_id);
                    }
                    V2GuestEvent::Data { stream_id, bytes } => {
                        assert_eq!(Some(stream_id), active_sid);
                        if bytes.is_empty() {
                            let _ = guest_port2
                                .write_all(&encode_frame(FrameType::Stdout, stream_id, &got).unwrap());
                            session.finish(stream_id);
                            let res = ExecResultPayload { exit_code: Some(0), ..Default::default() };
                            let _ = guest_port2.write_all(
                                &encode_frame(
                                    FrameType::Result,
                                    stream_id,
                                    &encode_exec_result_v2(&res).unwrap(),
                                )
                                .unwrap(),
                            );
                        } else {
                            got.extend_from_slice(&bytes);
                            let credit = guesthouse_guest_exec::CreditPayload(bytes.len() as u32).encode();
                            let _ = guest_port2
                                .write_all(&encode_frame(FrameType::Credit, stream_id, &credit).unwrap());
                        }
                    }
                    _ => {}
                }
            }
        }
    });
    let broker2 = Broker::start_unix(BrokerConfig::new(&socket2), host2).unwrap();
    let payload: Vec<u8> = (0..12_345).map(|i| (i % 251) as u8).collect();
    let connector2 = AgentSockConnector::for_socket(socket2, GuestPathStyle::Posix);
    let ok = run_exec_with_stdin(
        &connector2,
        command("cat", &[]),
        StdinSource::Stream(Box::new(std::io::Cursor::new(payload.clone()))),
        Output::Kept { limit: 64 * 1024 },
        &options(),
    );
    broker2.shutdown();
    agent2.join().unwrap();
    assert_eq!((ok.exit_code(), ok.error()), (Some(0), None), "{ok:?}");
    assert_eq!(ok.stdout, String::from_utf8_lossy(&payload));
}

#[test]
fn lens_auto_drops_on_old_guest_while_lens_on_fails_fast_and_both_work_on_lens_guest() {
    let scratch = Scratch::new();

    // 1. Guest without `lens_capture` (Linux guest): Auto drops `lens`, On fails fast, Off omits `lens`.
    let old_sock = scratch.path("no-lens.sock");
    let old_guest = Guest::start(&old_sock, true, User::Split);
    let old_conn = AgentSockConnector::for_socket(old_sock, GuestPathStyle::Posix);

    let auto_cmd = ExecOpen {
        lens: Some(LensOpen {
            mode: LensMode::Auto,
            pdb_paths: vec![r"C:\game\pdb".into()],
            ..LensOpen::default()
        }),
        ..command("id", &[])
    };
    let auto_res = run_exec(&old_conn, auto_cmd, Output::Kept { limit: 4096 }, &quick());
    assert_eq!((auto_res.exit_code(), auto_res.error()), (Some(0), None), "{auto_res:?}");

    let on_cmd =
        ExecOpen { lens: Some(LensOpen { mode: LensMode::On, ..LensOpen::default() }), ..command("id", &[]) };
    let on_res = run_exec(&old_conn, on_cmd, Output::Kept { limit: 4096 }, &quick());
    assert_eq!(on_res.error(), Some(ExecError::StartFailed), "{on_res:?}");
    assert!(on_res.message.as_deref().unwrap_or("").contains("Lens capture"), "{on_res:?}");

    let off_cmd = ExecOpen {
        lens: Some(LensOpen { mode: LensMode::Off, ..LensOpen::default() }),
        ..command("id", &[])
    };
    let off_res = run_exec(&old_conn, off_cmd, Output::Kept { limit: 4096 }, &quick());
    assert_eq!((off_res.exit_code(), off_res.error()), (Some(0), None), "{off_res:?}");

    let old_opens = old_guest.end();
    assert_eq!(old_opens.len(), 2, "On must never reach old guest: {old_opens:?}");
    assert!(old_opens[0].lens.is_none(), "Auto must drop lens for old guest");
    assert!(old_opens[1].lens.is_none(), "Off must omit lens");

    // 2. Guest advertising `lens_capture` (Windows guest): both Auto and On forward `lens` with `host_t0_ns`.
    let win_sock = scratch.path("win-lens.sock");
    let (host, mut guest_port) = UnixStream::pair().unwrap();
    let seen = Arc::new(Mutex::new(Vec::<ExecOpen>::new()));
    let seen_bg = Arc::clone(&seen);
    let agent = thread::spawn(move || {
        let mut session = V2GuestSession::new(32, INITIAL_CREDIT).with_feature(FEATURE_LENS_CAPTURE);
        let mut decoder = V2FrameDecoder::new();
        let mut piece = [0u8; 4096];
        while let Ok(read @ 1..) = guest_port.read(&mut piece) {
            let mut left = &piece[..read];
            while let Some(frame) = decoder.next_frame(&mut left).unwrap() {
                let (kind, sid, payload) = match session.receive(frame).unwrap() {
                    V2GuestEvent::Connected { reply, .. } => (FrameType::Hello, 0, reply.encode().unwrap()),
                    V2GuestEvent::Open { stream_id, open: OpenKind::Exec(open) } => {
                        seen_bg.lock().unwrap().push(open);
                        session.finish(stream_id);
                        let res = ExecResultPayload { exit_code: Some(0), ..Default::default() };
                        (FrameType::Result, stream_id, encode_exec_result_v2(&res).unwrap())
                    }
                    _ => continue,
                };
                let _ = guest_port.write_all(&encode_frame(kind, sid, &payload).unwrap());
            }
        }
    });
    let broker = Broker::start_unix(BrokerConfig::new(&win_sock), host).unwrap();
    let win_conn = AgentSockConnector::for_socket(win_sock, GuestPathStyle::Windows);
    for mode in [LensMode::Auto, LensMode::On] {
        let cmd = ExecOpen {
            lens: Some(LensOpen { mode, pdb_paths: vec![r"C:\game\pdb".into()], ..LensOpen::default() }),
            ..command("app.exe", &[])
        };
        let res = run_exec(&win_conn, cmd, Output::Kept { limit: 4096 }, &quick());
        assert_eq!((res.exit_code(), res.error()), (Some(0), None), "{res:?}");
    }
    broker.shutdown();
    agent.join().unwrap();
    let win_opens = seen.lock().unwrap().clone();
    assert_eq!(win_opens.len(), 2);
    assert_eq!(win_opens[0].lens.as_ref().unwrap().mode, LensMode::Auto);
    assert!(win_opens[0].lens.as_ref().unwrap().host_t0_ns.is_some());
    assert_eq!(win_opens[1].lens.as_ref().unwrap().mode, LensMode::On);
    assert_eq!(win_opens[1].lens.as_ref().unwrap().pdb_paths, vec![r"C:\game\pdb"]);
}

#[test]
fn an_old_broker_that_ends_before_its_second_connection_sends_nothing_to_whoever_took_its_place() {
    /// A broker from before HELLO, and from the second connection on an agent that speaks v1.
    struct Replaced {
        broker: Mutex<Option<UnixStream>>,
        agent: Mutex<Option<UnixStream>>,
    }
    impl GuestConnector for Replaced {
        fn connect(&self) -> Result<Box<dyn GuestStream>, ConnectError> {
            let broker = self.broker.lock().unwrap().take();
            Ok(Box::new(broker.or_else(|| self.agent.lock().unwrap().take()).unwrap()))
        }
        fn wire_mode(&self) -> super::WireMode {
            let agent_left = self.agent.lock().unwrap().is_some();
            if agent_left { super::WireMode::V2Broker } else { super::WireMode::V1Direct }
        }
    }
    let (to_broker, mut broker) = UnixStream::pair().unwrap();
    let (to_agent, mut agent) = UnixStream::pair().unwrap();
    let hung_up = thread::spawn(move || {
        let mut header = [0u8; 9];
        broker.read_exact(&mut header).unwrap();
        let len = u32::from_le_bytes(header[..4].try_into().unwrap()) as usize;
        broker.read_exact(&mut vec![0u8; len]).unwrap();
    });
    let connector = Replaced { broker: Mutex::new(Some(to_broker)), agent: Mutex::new(Some(to_agent)) };
    let lens = Some(LensOpen { mode: LensMode::Auto, ..LensOpen::default() });
    let open = ExecOpen { lens, timeout_ms: Some(2_000), ..command("id", &[]) };
    let result = run_exec(&connector, open, Output::Kept { limit: 1024 }, &quick());
    hung_up.join().unwrap();
    assert_eq!(result.error(), Some(ExecError::AgentUnreachable), "{result:?}");
    let mut heard = Vec::new();
    agent.read_to_end(&mut heard).unwrap();
    assert!(heard.is_empty(), "{heard:?}");
}
