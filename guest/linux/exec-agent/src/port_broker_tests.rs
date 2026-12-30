//! The host's own broker and the agent as a program, at the two ends of a port that outlives either of them,
//! as a VM's does.

use super::tests::{A_WHILE, GAVE_WAY, Scratch, exec, send, start_program};
use crate::cgroup::tests::{Pretend, can_make_groups};
use crate::exec::Runner;
use crate::sys::{self, Asked, tests::Device};
use crate::test_host::{PATIENCE, exec_open};
use crate::test_host_v2::HostV2;
use crate::wire::Protocol;
use guesthouse_agent_broker::{Broker, BrokerConfig};
use guesthouse_guest_exec::start::HELLO_WITHIN;
use guesthouse_guest_exec::v2::{
    CLIENT_STREAM_ID, DEFAULT_INITIAL_WINDOW, FEATURE_EXEC_STDIN, HelloV2, V2FrameDecoder,
    decode_exec_result_v2, encode_open_v2,
};
use guesthouse_guest_exec::{
    CreditPayload, ExecError, ExecOpen, ExecResultPayload, Frame, FrameType, MAX_PAYLOAD_LEN, OpenKind,
    encode_frame,
};
use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::AsFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::Child;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const LOOK: Duration = Duration::from_millis(20);
/// From a new agent's start to a session with it, on a PC that is busy with other tests.
const SOON: Duration = Duration::from_millis(1500);

/// Passes on what the port and its one client at the host say, and drops what is for nobody.
fn play_vm(mut port: File, listener: &UnixListener, is_deaf: &AtomicBool, stop: &AtomicBool) {
    let (mut client, mut piece): (Option<UnixStream>, _) = (None, vec![0; 4096]);
    while !stop.load(Ordering::SeqCst) {
        let host = client.as_ref().map_or(listener.as_fd(), AsFd::as_fd);
        let ready = sys::wait(&[port.as_fd(), host], Some(Instant::now() + LOOK));
        if ready[0] {
            let read = port.read(&mut piece).unwrap();
            let _ = client.as_mut().map(|client| client.write_all(&piece[..read]));
        }
        if ready[1] {
            let Some(there) = &mut client else {
                client = Some(listener.accept().unwrap().0);
                continue;
            };
            match there.read(&mut piece) {
                Ok(read @ 1..) if !is_deaf.load(Ordering::SeqCst) => port.write_all(&piece[..read]).unwrap(),
                Ok(1..) => {}
                _ => client = None,
            }
        }
    }
}

/// A broker for each connection to the VM, one after the other, as the host's bridge has them.
fn bridge(vm: &Path, clients: &Path, sessions: &AtomicUsize, stop: &AtomicBool) {
    while !stop.load(Ordering::SeqCst) {
        let vm = UnixStream::connect(vm).unwrap();
        if let Ok(broker) = Broker::start_unix_unless(BrokerConfig::new(clients), vm, stop) {
            sessions.fetch_add(1, Ordering::SeqCst);
            while broker.is_alive() && !stop.load(Ordering::SeqCst) {
                thread::sleep(LOOK);
            }
            broker.shutdown();
        }
    }
}

struct Thread(Arc<AtomicBool>, Option<JoinHandle<()>>);

impl Thread {
    fn start(run: impl FnOnce(&AtomicBool) + Send + 'static) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        Self(stop, Some(thread::spawn(move || run(&stopped))))
    }
}

impl Drop for Thread {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
        let ended = self.1.take().unwrap().join();
        assert!(ended.is_ok() || thread::panicking());
    }
}

/// Killed with the test at the latest, with no time for a last word.
struct Program(Child);

impl Drop for Program {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// A client of the broker's, which only reads once it has asked.
struct Client {
    end: HostV2,
    stdout: Vec<u8>,
}

impl Client {
    /// Until the command has said that much.
    fn hear(mut self, stdout: &[u8]) -> Self {
        while self.stdout != stdout {
            assert!(self.result().is_none(), "it is over");
        }
        self
    }

    /// Takes one frame, and says how the command ended if that was the RESULT.
    fn result(&mut self) -> Option<ExecResultPayload> {
        let Frame { kind, payload, .. } = self.end.next();
        match kind {
            FrameType::Stdout => self.stdout.extend(payload),
            FrameType::Result => return Some(decode_exec_result_v2(&payload).unwrap().payload),
            _ => panic!("this has no place here: {kind:?}"),
        }
        None
    }

    fn finish(mut self) -> (Vec<u8>, Option<ExecError>) {
        loop {
            if let Some(result) = self.result() {
                return (self.stdout, result.error);
            }
        }
    }
}

struct Pc {
    // They end in this order.
    bridge: Option<Thread>,
    _vm: Thread,
    /// The VM drops what the host says, as one does with what was said before a program had the port open.
    is_deaf: Arc<AtomicBool>,
    sessions: Arc<AtomicUsize>,
    port: PathBuf,
    /// The host's end of that.
    host: File,
    scratch: Scratch,
}

impl Pc {
    fn new() -> Self {
        Self::start(false)
    }

    fn start(is_deaf: bool) -> Self {
        let (scratch, device) = (Scratch::new(), Device::new());
        let (port, listener) =
            (scratch.lead_to(&device.path), UnixListener::bind(scratch.0.join("vm")).unwrap());
        let is_deaf = Arc::new(AtomicBool::new(is_deaf));
        let (deaf, host) = (is_deaf.clone(), device.host.try_clone().unwrap());
        let vm = Thread::start(move |stop| {
            let Device { host, path: _path, .. } = &device;
            play_vm(host.try_clone().unwrap(), &listener, &deaf, stop);
        });
        let mut pc = Self { bridge: None, _vm: vm, is_deaf, sessions: Arc::default(), port, host, scratch };
        pc.start_bridge();
        pc
    }

    fn start_bridge(&mut self) {
        // The last one is gone before the next one comes.
        self.bridge = None;
        let (vm, clients, sessions) = (self.scratch.0.join("vm"), self.clients(), self.sessions.clone());
        self.bridge = Some(Thread::start(move |stop| bridge(&vm, &clients, &sessions, stop)));
    }

    fn clients(&self) -> PathBuf {
        self.scratch.0.join("agent.sock")
    }

    fn start_agent(&self) -> Program {
        Program(start_program(&self.port))
    }

    /// Asks the broker for a command, which has to be there.
    fn ask(&self, command: &str) -> Client {
        let mut end = HostV2::on(UnixStream::connect(self.clients()).unwrap());
        end.open(1, &exec(command));
        Client { end, stdout: Vec::new() }
    }

    fn sessions(&self) -> usize {
        self.sessions.load(Ordering::SeqCst)
    }

    fn wait_for_session(&self, number: usize) {
        let until = Instant::now() + PATIENCE;
        while self.sessions() < number {
            assert!(Instant::now() < until, "no session");
            thread::sleep(LOOK);
        }
    }

    fn assert_works(&self) {
        assert_eq!(self.ask("hello").finish(), (b"hello".to_vec(), None));
    }

    /// Some session goes on, and with it commands work.
    fn assert_settles(&self) {
        let until = Instant::now() + PATIENCE;
        loop {
            let sessions = self.sessions();
            thread::sleep(HELLO_WITHIN * 2);
            if sessions > 0 && sessions == self.sessions() {
                break;
            }
            assert!(Instant::now() < until, "they go on beginning anew");
        }
        self.assert_works();
    }
}

#[test]
fn whoever_waits_for_a_command_of_an_agent_that_died_hears_so_from_the_next_one() {
    let pc = Pc::new();
    let agent = pc.start_agent();
    pc.wait_for_session(1);
    let clients = [pc.ask("stay").hear(b"stay"), pc.ask("stay").hear(b"stay")];
    // The credit for what they read is on its way, and there is nothing to say after that.
    thread::sleep(LOOK * 5);
    drop(agent);
    let _agent = pc.start_agent();
    let started = Instant::now();
    for client in clients {
        assert_eq!(client.finish().1, Some(ExecError::ConnectionLost));
    }
    pc.wait_for_session(2);
    pc.assert_works();
    assert!(started.elapsed() < SOON, "after {:?}", started.elapsed());
    pc.assert_settles();
    assert_eq!(pc.sessions(), 2);
}

#[test]
fn a_session_begins_anew_while_nothing_runs() {
    let pc = Pc::new();
    let agent = pc.start_agent();
    pc.wait_for_session(1);
    pc.assert_works();
    drop(agent);
    let _agent = pc.start_agent();
    let started = Instant::now();
    pc.wait_for_session(2);
    assert!(started.elapsed() < SOON, "after {:?}", started.elapsed());
    pc.assert_works();
}

/// The next agent takes them for the start of a frame, if it takes them for anything.
#[test]
fn what_the_last_agent_left_of_a_frame_keeps_no_session_from_beginning() {
    let credit = encode_frame(FrameType::Credit, 1, &CreditPayload(4096).encode()).unwrap();
    for left in [4, credit.len() - 1] {
        let pc = Pc::new();
        let agent = pc.start_agent();
        pc.wait_for_session(1);
        drop(agent);
        (&pc.host).write_all(&credit[credit.len() - left..]).unwrap();
        let _agent = pc.start_agent();
        let started = Instant::now();
        pc.wait_for_session(2);
        assert!(started.elapsed() < SOON, "after {:?}", started.elapsed());
        pc.assert_settles();
        assert_eq!(pc.sessions(), 2);
    }
}

/// It says HELLO again to an agent that asks, and doesn't have to connect anew for that.
#[test]
fn a_broker_whose_hello_was_lost_begins_a_session_that_the_agent_knows_of() {
    let pc = Pc::start(true);
    thread::sleep(LOOK * 10);
    pc.is_deaf.store(false, Ordering::SeqCst);
    let _agent = pc.start_agent();
    let started = Instant::now();
    pc.wait_for_session(1);
    assert!(started.elapsed() < SOON, "after {:?}", started.elapsed());
    pc.assert_settles();
    assert_eq!(pc.sessions(), 1);
}

#[test]
fn an_agent_and_a_broker_that_begin_anew_at_once_come_to_a_session() {
    let mut pc = Pc::new();
    let mut agent = pc.start_agent();
    for pause in [Duration::ZERO, HELLO_WITHIN / 2, HELLO_WITHIN] {
        pc.assert_settles();
        drop(agent);
        agent = pc.start_agent();
        thread::sleep(pause);
        pc.start_bridge();
    }
    pc.assert_settles();
    drop(agent);
}

#[test]
fn an_agent_gives_way_to_a_newer_one_once_nothing_runs() {
    let pc = Pc::new();
    let mut agent = pc.start_agent();
    pc.wait_for_session(1);
    let runs = pc.ask("a while").hear(b"a while");
    send("-USR1", &agent.0);
    // It serves on until then.
    thread::sleep(A_WHILE / 4);
    pc.assert_works();
    assert_eq!(runs.finish(), (b"a while".to_vec(), None));
    let ended = Instant::now();
    assert_eq!(agent.0.wait().unwrap().code(), Some(GAVE_WAY));
    let _agent = pc.start_agent();
    pc.wait_for_session(2);
    assert!(ended.elapsed() < SOON, "after {:?}", ended.elapsed());
    pc.assert_settles();
    assert_eq!(pc.sessions(), 2);
}

#[test]
fn an_agent_with_nothing_to_do_gives_way_at_once_with_a_host_or_without() {
    for has_host in [true, false] {
        let mut pc = Pc::new();
        let mut agent = pc.start_agent();
        pc.wait_for_session(1);
        if !has_host {
            pc.bridge = None;
        }
        send("-USR1", &agent.0);
        let asked = Instant::now();
        assert_eq!(agent.0.wait().unwrap().code(), Some(GAVE_WAY));
        assert!(asked.elapsed() < SOON, "after {:?}", asked.elapsed());
    }
}

/// Without waiting for the next agent, which may never come.
#[test]
fn whoever_waits_hears_from_an_agent_that_is_stopped_that_its_command_is_lost() {
    let pc = Pc::new();
    let agent = pc.start_agent();
    pc.wait_for_session(1);
    let runs = pc.ask("stay").hear(b"stay");
    send("-TERM", &agent.0);
    let stopped = Instant::now();
    assert_eq!(runs.finish().1, Some(ExecError::ConnectionLost));
    assert!(stopped.elapsed() < SOON, "after {:?}", stopped.elapsed());
}

/// As when the guest restarts. What is on its way to an agent as it is asked to end is read by nobody any more.
#[test]
fn what_an_agent_that_ends_never_read_was_not_started_and_is_safe_to_ask_again() {
    let pc = Pc::new();
    let agent = pc.start_agent();
    pc.wait_for_session(1);
    pc.assert_works();
    let running = pc.ask("stay").hear(b"stay");
    pc.is_deaf.store(true, Ordering::SeqCst);
    let waiting: Vec<_> = (0..3).map(|_| pc.ask("hello")).collect();
    // Those that are still with the broker by then would be safe in any case.
    thread::sleep(LOOK * 10);
    send("-TERM", &agent.0);
    // No other agent is there to say anything.
    for client in waiting {
        assert_eq!(client.finish(), (Vec::new(), Some(ExecError::AgentUnreachable)));
    }
    assert_eq!(running.finish().1, Some(ExecError::ConnectionLost));
}

/// Real `Broker` + real `guesthouse-exec-agent` (`port::serve` + `Runner`) streaming binary stdin
/// larger than the initial window alongside concurrent stdout/stderr output.
#[test]
fn broker_and_real_agent_stream_binary_stdin_over_window_with_parallel_output() {
    let pc = Pc::new();
    let asked = Asked::new().unwrap();
    let agent_asked = asked.clone();
    let port = pc.port.clone();
    let pretend = (!can_make_groups()).then(|| Pretend::new(false));
    let group = pretend.as_ref().map(Pretend::opener);
    let runner = Runner::new(None, (sys::effective_uid() == 0).then(|| "daemon".to_owned()));
    let agent = thread::spawn(move || {
        super::serve(&port, Protocol::V2, 4, &agent_asked, move |ticket, open| match (&group, &open) {
            (None, open) => runner.serve_any(ticket, open),
            (Some(group), OpenKind::Exec(open)) => {
                runner.serve_in(Ok(group()), ticket, open, Instant::now());
            }
            (Some(group), open) => crate::copy::serve(&runner, Ok(group()), ticket, open),
        })
    });
    pc.wait_for_session(1);

    // Connect a real client to the broker's socket and negotiate HELLO first to check `exec_stdin`.
    let mut client = UnixStream::connect(pc.clients()).unwrap();
    client.set_read_timeout(Some(PATIENCE)).unwrap();
    client.set_write_timeout(Some(PATIENCE)).unwrap();
    let client_hello = HelloV2::new(1, DEFAULT_INITIAL_WINDOW).encode().unwrap();
    client.write_all(&encode_frame(FrameType::Hello, 0, &client_hello).unwrap()).unwrap();

    let mut decoder = V2FrameDecoder::new();
    let mut buf = vec![0u8; MAX_PAYLOAD_LEN];
    let mut pending = Vec::new();
    let mut next_frame = |stream: &mut UnixStream| -> Frame {
        loop {
            let mut slice = &pending[..];
            let frame = decoder.next_frame(&mut slice).unwrap();
            let consumed = pending.len() - slice.len();
            pending.drain(..consumed);
            if let Some(frame) = frame {
                return frame;
            }
            let read = stream.read(&mut buf).unwrap();
            assert!(read > 0, "broker closed client socket early");
            pending.extend_from_slice(&buf[..read]);
        }
    };

    let reply = next_frame(&mut client);
    assert_eq!((reply.kind, reply.stream_id), (FrameType::Hello, 0));
    let negotiated = HelloV2::decode(&reply.payload).unwrap();
    assert!(negotiated.has(FEATURE_EXEC_STDIN), "broker did not advertise {FEATURE_EXEC_STDIN}");

    // Payload > DEFAULT_INITIAL_WINDOW (256 KiB) containing NULs and every byte 0x00..=0xFF.
    let total_len = DEFAULT_INITIAL_WINDOW as usize * 2 + 37;
    let mut payload = Vec::with_capacity(total_len);
    payload.extend_from_slice(&[0u8, 0, 0x03, 0x04, 0xFF, 0]);
    payload.extend(0u8..=255);
    let mut state = 0xD1B5_4A32_D192_ED03_u64;
    while payload.len() < total_len {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        payload.push(state as u8);
    }
    payload.truncate(total_len);

    let open = OpenKind::Exec(ExecOpen {
        stdin: true,
        ..exec_open("sh", &["-c", "head -c 300000 /dev/zero </dev/null >&2 & cat; wait"])
    });
    let open_frame =
        encode_frame(FrameType::Open, CLIENT_STREAM_ID, &encode_open_v2(&open).unwrap()).unwrap();
    client.write_all(&open_frame).unwrap();

    let mut writer = client.try_clone().unwrap();
    let (stdout, stderr, result) = thread::scope(|scope| {
        let send_payload = &payload;
        let sender = scope.spawn(move || {
            // Mix full MAX_PAYLOAD_LEN chunks and small odd chunks, then send 0-byte DATA EOF.
            let mut offset = 0;
            let mut toggle = false;
            while offset < send_payload.len() {
                let want = if toggle { MAX_PAYLOAD_LEN } else { 7_919 };
                toggle = !toggle;
                let end = (offset + want).min(send_payload.len());
                let frame =
                    encode_frame(FrameType::Data, CLIENT_STREAM_ID, &send_payload[offset..end]).unwrap();
                writer.write_all(&frame).unwrap();
                offset = end;
            }
            let eof = encode_frame(FrameType::Data, CLIENT_STREAM_ID, &[]).unwrap();
            writer.write_all(&eof).unwrap();
        });

        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let result = loop {
            let frame = next_frame(&mut client);
            assert_eq!(frame.stream_id, CLIENT_STREAM_ID);
            match frame.kind {
                FrameType::Stdout => stdout.extend_from_slice(&frame.payload),
                FrameType::Stderr => stderr.extend_from_slice(&frame.payload),
                FrameType::Result => break decode_exec_result_v2(&frame.payload).unwrap().payload,
                other => panic!("unexpected frame from broker: {other:?}"),
            }
        };
        sender.join().unwrap();
        (stdout, stderr, result)
    });

    assert_eq!((result.exit_code, result.error), (Some(0), None));
    assert!(stdout == payload, "binary stdin/stdout mismatch over broker");
    assert_eq!(stderr.len(), 300_000);
    assert!(stderr.iter().all(|byte| *byte == 0));

    // A running stdin stream ends with ConnectionLost when the agent leaves, so it is never retried.
    let mut active = UnixStream::connect(pc.clients()).unwrap();
    active.set_read_timeout(Some(PATIENCE)).unwrap();
    active.set_write_timeout(Some(PATIENCE)).unwrap();
    let stay_open =
        OpenKind::Exec(ExecOpen { stdin: true, ..exec_open("sh", &["-c", "printf ready; exec cat"]) });
    active
        .write_all(
            &encode_frame(FrameType::Open, CLIENT_STREAM_ID, &encode_open_v2(&stay_open).unwrap()).unwrap(),
        )
        .unwrap();
    active.write_all(&encode_frame(FrameType::Data, CLIENT_STREAM_ID, b"partial").unwrap()).unwrap();
    let mut active_dec = V2FrameDecoder::new();
    let mut active_pending = Vec::new();
    let mut active_out = Vec::new();
    while !active_out.starts_with(b"ready") {
        let read = active.read(&mut buf).unwrap();
        assert!(read > 0);
        active_pending.extend_from_slice(&buf[..read]);
        let mut slice = &active_pending[..];
        while let Some(frame) = active_dec.next_frame(&mut slice).unwrap() {
            if frame.kind == FrameType::Stdout {
                active_out.extend_from_slice(&frame.payload);
            }
        }
        let consumed = active_pending.len() - slice.len();
        active_pending.drain(..consumed);
    }
    asked.stop.raise();
    let active_res = loop {
        let mut slice = &active_pending[..];
        if let Some(frame) = active_dec.next_frame(&mut slice).unwrap() {
            let consumed = active_pending.len() - slice.len();
            active_pending.drain(..consumed);
            if frame.kind == FrameType::Result {
                break decode_exec_result_v2(&frame.payload).unwrap().payload;
            }
            continue;
        }
        let read = active.read(&mut buf).unwrap();
        assert!(read > 0, "expected ConnectionLost RESULT on agent farewell");
        active_pending.extend_from_slice(&buf[..read]);
    };
    assert_eq!(active_res.error, Some(ExecError::ConnectionLost), "{active_res:?}");

    agent.join().unwrap().unwrap();
}
