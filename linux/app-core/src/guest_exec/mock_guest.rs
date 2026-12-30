//! A pretend guest at the other end of a port: it takes OPENs and runs a few pretend programs and
//! single-file `cp` handlers, each by the rules a real guest's agent goes by. It says a HELLO of its
//! own number when it starts, and answers the broker's with an echo.

use crate::guest_exec::connect::GuestStream;
use crate::guest_exec::mock::{MockStream, new_hello};
use guesthouse_guest_exec::frame::encode_hello;
use guesthouse_guest_exec::{
    BrokerEvent, BrokerSession, CpOpen, CpPutOpen, CpResultPayload, CreditPayload, CreditReturn, ExecError,
    ExecOpen, ExecResultPayload, FrameDecoder, FrameType, Hello, MAX_PAYLOAD_LEN, OpenKind, ResultPayload,
    encode_frame,
};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// What every program prints that prints a lot, over and over.
pub const PATTERN: &[u8; 16] = b"0123456789abcde\n";

struct Process {
    killed: Arc<AtomicBool>,
    sent: u64,
}

enum PutMode {
    Buffer(Vec<u8>),
    Sink,
    RejectAfter(u64),
    DropAfter(u64),
    StallCredit,
}

struct PutStream {
    path: String,
    mode: PutMode,
    hasher: Sha256,
    received: u64,
    to_give_back: CreditReturn,
}

struct State {
    session: BrokerSession,
    port: MockStream,
    /// Active exec and cp_get worker threads by stream id in this session.
    processes: BTreeMap<u32, Process>,
    /// Active cp_put streams by stream id in this session.
    puts: BTreeMap<u32, PutStream>,
    /// Virtual files readable by `cp_get` and written by buffered `cp_put`.
    files: BTreeMap<String, Vec<u8>>,
    /// Recorded `(bytes, sha256_hex)` for completed `cp_get` transfers by path.
    get_digests: BTreeMap<String, (u64, String)>,
    /// Recorded `(bytes, sha256_hex)` for completed `cp_put` transfers by path.
    put_digests: BTreeMap<String, (u64, String)>,
    /// The number of each stream there was, in every session.
    opened: Vec<u32>,
    killed: usize,
}

impl State {
    /// Written with the lock held, so nothing of an earlier session comes after a new one's HELLO.
    fn send(&mut self, kind: FrameType, stream_id: u32, payload: &[u8]) {
        self.write(&encode_frame(kind, stream_id, payload).unwrap());
    }

    fn send_cp_result(&mut self, stream_id: u32, result: CpResultPayload) {
        if self.session.finish(stream_id) {
            let encoded = ResultPayload::Cp(result).encode().unwrap();
            self.send(FrameType::Result, stream_id, &encoded);
        }
    }

    fn say(&mut self, hello: &Hello) {
        self.write(&encode_hello(hello));
    }

    /// A port that is gone takes nothing, and the next read says so.
    fn write(&mut self, bytes: &[u8]) {
        let _ = self.port.write_all(bytes);
    }

    fn kill(&mut self, stream_id: u32) {
        if let Some(process) = self.processes.get(&stream_id) {
            self.killed += usize::from(!process.killed.swap(true, Ordering::Relaxed));
        } else if self.puts.remove(&stream_id).is_some() {
            self.killed += 1;
            self.send_cp_result(
                stream_id,
                CpResultPayload {
                    error: Some(ExecError::Cancelled),
                    message: Some("cancelled".into()),
                    ..Default::default()
                },
            );
        }
    }

    fn start_put(&mut self, stream_id: u32, open: CpPutOpen) {
        self.opened.push(stream_id);
        let path = open.path;
        if path == "reject-early" || path.starts_with("dir:") {
            let message = if path.starts_with("dir:") {
                "folder copy is not supported yet until the entry format is confirmed"
            } else {
                "permission denied on guest destination"
            };
            self.send_cp_result(
                stream_id,
                CpResultPayload {
                    error: Some(ExecError::StartFailed),
                    message: Some(message.into()),
                    ..Default::default()
                },
            );
            return;
        }
        if path == "premature-ok" {
            self.send_cp_result(
                stream_id,
                CpResultPayload {
                    error: None,
                    message: None,
                    files: 1,
                    bytes: 0,
                    skipped: Vec::new(),
                    failure_kind: None,
                },
            );
            return;
        }
        let mode = if let Some(limit) = path.strip_prefix("reject-after:") {
            PutMode::RejectAfter(limit.parse().unwrap())
        } else if let Some(limit) = path.strip_prefix("drop-put-after:") {
            PutMode::DropAfter(limit.parse().unwrap())
        } else if path == "stall-credit" {
            PutMode::StallCredit
        } else if path.starts_with("sink:") {
            PutMode::Sink
        } else {
            PutMode::Buffer(Vec::new())
        };
        self.puts.insert(
            stream_id,
            PutStream {
                path,
                mode,
                hasher: Sha256::new(),
                received: 0,
                to_give_back: CreditReturn::default(),
            },
        );
    }

    fn handle_put_data(&mut self, stream_id: u32, bytes: &[u8]) {
        if bytes.is_empty() {
            let Some(put) = self.puts.remove(&stream_id) else { return };
            let digest = hex_digest(put.hasher.finalize());
            self.put_digests.insert(put.path.clone(), (put.received, digest));
            if let PutMode::Buffer(data) = put.mode {
                self.files.insert(put.path, data);
            }
            self.send_cp_result(
                stream_id,
                CpResultPayload {
                    error: None,
                    message: None,
                    files: 1,
                    bytes: put.received,
                    skipped: Vec::new(),
                    failure_kind: None,
                },
            );
            return;
        }
        let Some(put) = self.puts.get_mut(&stream_id) else { return };
        put.hasher.update(bytes);
        put.received += bytes.len() as u64;
        enum Action {
            Continue(Option<u32>),
            Reject,
            DropPort,
            HoldCredit,
        }
        let action = match &mut put.mode {
            PutMode::Buffer(buf) => {
                buf.extend_from_slice(bytes);
                Action::Continue(put.to_give_back.dealt_with(bytes.len()))
            }
            PutMode::Sink => Action::Continue(put.to_give_back.dealt_with(bytes.len())),
            PutMode::RejectAfter(limit) => {
                if put.received >= *limit {
                    Action::Reject
                } else {
                    Action::Continue(put.to_give_back.dealt_with(bytes.len()))
                }
            }
            PutMode::DropAfter(limit) => {
                if put.received >= *limit {
                    Action::DropPort
                } else {
                    Action::Continue(put.to_give_back.dealt_with(bytes.len()))
                }
            }
            PutMode::StallCredit => Action::HoldCredit,
        };
        match action {
            Action::Continue(Some(back)) => {
                if self.session.grant(stream_id, back).is_ok_and(|open| open) {
                    self.send(FrameType::Credit, stream_id, &CreditPayload(back).encode());
                }
            }
            Action::Continue(None) | Action::HoldCredit => {}
            Action::Reject => {
                self.puts.remove(&stream_id);
                self.send_cp_result(
                    stream_id,
                    CpResultPayload {
                        error: Some(ExecError::StartFailed),
                        message: Some("no space left on guest device".into()),
                        ..Default::default()
                    },
                );
            }
            Action::DropPort => {
                self.puts.remove(&stream_id);
                let _ = self.port.shutdown_both();
            }
        }
    }
}

/// The VM. It is off once this is dropped, with its port closed and none of its threads left at work.
pub struct MockGuest {
    agent: Agent,
    port: MockStream,
    serving: Option<JoinHandle<()>>,
}

impl MockGuest {
    pub fn start(port: &MockStream, max_streams: u32) -> Self {
        let session = BrokerSession::new(max_streams);
        let state = State {
            session,
            port: port.clone(),
            processes: BTreeMap::new(),
            puts: BTreeMap::new(),
            files: BTreeMap::new(),
            get_digests: BTreeMap::new(),
            put_digests: BTreeMap::new(),
            opened: Vec::new(),
            killed: 0,
        };
        let agent = Agent { state: Arc::new(Mutex::new(state)), changed: Arc::default() };
        let serving = {
            let (agent, port) = (agent.clone(), port.clone());
            thread::spawn(move || agent.serve(port, max_streams))
        };
        Self { agent, port: port.clone(), serving: Some(serving) }
    }

    pub fn add_file(&self, path: impl Into<String>, bytes: Vec<u8>) {
        self.agent.state().files.insert(path.into(), bytes);
    }

    pub fn read_file(&self, path: &str) -> Option<Vec<u8>> {
        self.agent.state().files.get(path).cloned()
    }

    pub fn get_digest(&self, path: &str) -> Option<(u64, String)> {
        self.agent.state().get_digests.get(path).cloned()
    }

    pub fn put_digest(&self, path: &str) -> Option<(u64, String)> {
        self.agent.state().put_digests.get(path).cloned()
    }

    pub fn put_received(&self, stream_id: u32) -> u64 {
        self.agent.state().puts.get(&stream_id).map_or(0, |put| put.received)
    }

    pub fn running(&self) -> usize {
        let state = self.agent.state();
        state.processes.len() + state.puts.len()
    }

    pub fn killed(&self) -> usize {
        self.agent.state().killed
    }

    pub fn opened(&self) -> Vec<u32> {
        self.agent.state().opened.clone()
    }

    /// How much of its output a running program or `cp_get` could send so far.
    pub fn sent(&self, stream_id: u32) -> u64 {
        self.agent.state().processes.get(&stream_id).map_or(0, |process| process.sent)
    }
}

impl Drop for MockGuest {
    fn drop(&mut self) {
        // Not through the state, whose lock a write to a full port can hold.
        self.port.shutdown_both().unwrap();
        let ended = self.serving.take().unwrap().join();
        // A second panic would hide what the first one says.
        if !thread::panicking() {
            ended.unwrap();
        }
    }
}

#[derive(Clone)]
struct Agent {
    state: Arc<Mutex<State>>,
    changed: Arc<Condvar>,
}

impl Agent {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap()
    }

    fn serve(self, mut port: MockStream, max_streams: u32) {
        self.state().say(&new_hello(max_streams));
        let (mut decoder, mut piece) = (FrameDecoder::new(), vec![0; MAX_PAYLOAD_LEN]);
        while let Ok(read @ 1..) = port.read(&mut piece) {
            let mut left = &piece[..read];
            loop {
                let frame = match decoder.next_frame(&mut left) {
                    Ok(None) => break,
                    Ok(Some(frame)) => Some(frame),
                    Err(_) => None,
                };
                let mut state = self.state();
                match frame.and_then(|frame| state.session.receive(frame).ok()) {
                    // The session is over with all that ran in it, and the broker is to start another.
                    None => {
                        let lost = state.session.disconnect();
                        state = self.end_all(state, lost);
                        decoder.reset();
                        state.say(&new_hello(max_streams));
                    }
                    Some(BrokerEvent::Connected { hello, lost }) => {
                        state = self.end_all(state, lost);
                        state.say(&hello.echo(max_streams));
                    }
                    Some(BrokerEvent::Open { stream_id, open: OpenKind::Exec(open) }) => {
                        state.opened.push(stream_id);
                        let killed = Arc::new(AtomicBool::new(false));
                        state.processes.insert(stream_id, Process { killed: killed.clone(), sent: 0 });
                        let program = Program { agent: self.clone(), stream_id, killed };
                        thread::spawn(move || program.run(&open));
                    }
                    Some(BrokerEvent::Open { stream_id, open: OpenKind::CpGet(open) }) => {
                        state.opened.push(stream_id);
                        let killed = Arc::new(AtomicBool::new(false));
                        state.processes.insert(stream_id, Process { killed: killed.clone(), sent: 0 });
                        let worker = CpGetWorker { agent: self.clone(), stream_id, killed };
                        thread::spawn(move || worker.run(open));
                    }
                    Some(BrokerEvent::Open { stream_id, open: OpenKind::CpPut(open) }) => {
                        state.start_put(stream_id, open);
                    }
                    Some(BrokerEvent::Data { stream_id, bytes }) => {
                        state.handle_put_data(stream_id, &bytes);
                    }
                    Some(BrokerEvent::Refused { stream_id, result }) => {
                        state.send(FrameType::Result, stream_id, &result.encode().unwrap());
                    }
                    Some(BrokerEvent::Cancel { stream_id }) => state.kill(stream_id),
                    Some(BrokerEvent::Credit { .. } | BrokerEvent::Dropped) => {}
                }
                drop(state);
                self.changed.notify_all();
            }
        }
        // The port is gone, and no program outlives it.
        let mut state = self.state();
        let lost = state.session.disconnect();
        drop(self.end_all(state, lost));
    }

    /// Kills the workers of a session that is over and waits until they are gone, as a thread of
    /// theirs must not find a new stream by its number.
    fn end_all<'a>(&'a self, mut state: MutexGuard<'a, State>, lost: Vec<u32>) -> MutexGuard<'a, State> {
        for stream_id in lost {
            if state.puts.remove(&stream_id).is_some() {
                state.killed += 1;
            } else {
                state.kill(stream_id);
            }
        }
        self.changed.notify_all();
        let some_run = |state: &mut State| !state.processes.is_empty();
        let (state, waited) =
            self.changed.wait_timeout_while(state, Duration::from_secs(20), some_run).unwrap();
        assert!(!waited.timed_out(), "a killed program goes on");
        state
    }
}

struct Program {
    agent: Agent,
    stream_id: u32,
    killed: Arc<AtomicBool>,
}

impl Program {
    fn run(self, open: &ExecOpen) {
        let started = Instant::now();
        let mut result = self.end_of(open);
        result.duration_ms = started.elapsed().as_millis() as u64 + 1;
        let mut state = self.agent.state();
        state.processes.remove(&self.stream_id);
        if state.session.finish(self.stream_id) {
            let result = ResultPayload::Exec(result).encode().unwrap();
            state.send(FrameType::Result, self.stream_id, &result);
        }
        drop(state);
        self.agent.changed.notify_all();
    }

    fn end_of(&self, open: &ExecOpen) -> ExecResultPayload {
        let first = open.args.first().map_or("", String::as_str);
        let exited = |code| ExecResultPayload { exit_code: Some(code), ..Default::default() };
        let failed = |error, killed_children| ExecResultPayload {
            error: Some(error),
            killed_children,
            ..Default::default()
        };
        let finished = match open.command.as_str() {
            "say" => {
                self.print(FrameType::Stdout, first.as_bytes());
                self.print(FrameType::Stderr, open.args.get(1).map_or(b"", |text| text.as_bytes()));
                true
            }
            "no-text" => self.print(FrameType::Stdout, b"a\xFF\x00\xC3b"),
            "exit" => return exited(first.parse().unwrap()),
            "flood" => {
                let piece = PATTERN.repeat(MAX_PAYLOAD_LEN / PATTERN.len());
                let mut left: u64 = first.parse().unwrap();
                while left > 0 {
                    let length = left.min(piece.len() as u64);
                    if !self.print(FrameType::Stdout, &piece[..length as usize]) {
                        break;
                    }
                    left -= length;
                }
                left == 0
            }
            // Runs until it is ended, by its own time too.
            "sleep" => {
                let limit = open.timeout_ms.map(Duration::from_millis);
                if self.wait_for_kill(limit) {
                    return failed(ExecError::Timeout, true);
                }
                false
            }
            "forget-the-time" => {
                self.wait_for_kill(None);
                false
            }
            command => panic!("there is no pretend program {command}"),
        };
        if finished && !self.killed.load(Ordering::Relaxed) {
            exited(0)
        } else {
            failed(ExecError::Cancelled, true)
        }
    }

    /// Whether the time was up first.
    fn wait_for_kill(&self, limit: Option<Duration>) -> bool {
        let alive = |_: &mut State| !self.killed.load(Ordering::Relaxed);
        let limit = limit.unwrap_or(Duration::from_secs(600));
        self.agent.changed.wait_timeout_while(self.agent.state(), limit, alive).unwrap().1.timed_out()
    }

    /// Sends as the stream's credit allows, and says whether all of it went out.
    fn print(&self, kind: FrameType, bytes: &[u8]) -> bool {
        send_credited(&self.agent, self.stream_id, &self.killed, kind, bytes)
    }
}

struct CpGetWorker {
    agent: Agent,
    stream_id: u32,
    killed: Arc<AtomicBool>,
}

impl CpGetWorker {
    fn run(self, open: CpOpen) {
        let maybe_result = self.transfer(&open.path);
        let mut state = self.agent.state();
        state.processes.remove(&self.stream_id);
        if let Some(result) = maybe_result {
            state.send_cp_result(self.stream_id, result);
        }
        drop(state);
        self.agent.changed.notify_all();
    }

    fn transfer(&self, path: &str) -> Option<CpResultPayload> {
        let failed = |error: ExecError, message: &str| CpResultPayload {
            error: Some(error),
            message: Some(message.into()),
            ..Default::default()
        };
        if let Some(target) = path.strip_prefix("symlink:") {
            return Some(CpResultPayload {
                error: Some(ExecError::StartFailed),
                message: Some("refusing to copy symbolic link".into()),
                files: 0,
                bytes: 0,
                skipped: vec![target.to_owned()],
                failure_kind: None,
            });
        }
        if path.starts_with("dir:") {
            return Some(failed(
                ExecError::StartFailed,
                "folder copy is not supported yet until the entry format is confirmed",
            ));
        }
        if path == "ansi-error" {
            return Some(CpResultPayload {
                error: Some(ExecError::StartFailed),
                message: Some("bad \x1b]52;c;QUJD\x07\x1b[31mmsg".into()),
                files: 0,
                bytes: 0,
                skipped: vec!["\x1b[2Jlink".into()],
                failure_kind: None,
            });
        }
        if let Some(total) = path.strip_prefix("synthetic:") {
            return Some(self.stream_synthetic(path, total.parse().unwrap(), SyntheticBehavior::Normal));
        }
        if let Some(total) = path.strip_prefix("drop-after:") {
            self.stream_synthetic(path, total.parse().unwrap(), SyntheticBehavior::DropPort);
            return None;
        }
        if let Some(total) = path.strip_prefix("missing-eof:") {
            return Some(self.stream_synthetic(path, total.parse().unwrap(), SyntheticBehavior::MissingEof));
        }
        if let Some(total) = path.strip_prefix("data-after-eof:") {
            return Some(self.stream_synthetic(
                path,
                total.parse().unwrap(),
                SyntheticBehavior::DataAfterEof,
            ));
        }
        if let Some(total) = path.strip_prefix("fail-after:") {
            return Some(self.stream_synthetic(path, total.parse().unwrap(), SyntheticBehavior::FailAfter));
        }
        let stored = self.agent.state().files.get(path).cloned();
        if let Some(bytes) = stored {
            let total = bytes.len() as u64;
            let mut hasher = Sha256::new();
            hasher.update(&bytes);
            if !send_credited(&self.agent, self.stream_id, &self.killed, FrameType::Data, &bytes) {
                return Some(failed(ExecError::Cancelled, "cancelled"));
            }
            self.send_eof();
            self.agent.state().get_digests.insert(path.to_owned(), (total, hex_digest(hasher.finalize())));
            return Some(CpResultPayload {
                error: None,
                message: None,
                files: 1,
                bytes: total,
                skipped: Vec::new(),
                failure_kind: None,
            });
        }
        Some(failed(ExecError::StartFailed, "file not found"))
    }

    fn stream_synthetic(&self, path: &str, total: u64, behavior: SyntheticBehavior) -> CpResultPayload {
        let mut piece = PATTERN.repeat(MAX_PAYLOAD_LEN / PATTERN.len());
        let mut hasher = Sha256::new();
        let mut left = total;
        let mut chunk_idx: u64 = 0;
        while left > 0 {
            piece[..8].copy_from_slice(&chunk_idx.to_le_bytes());
            let len = left.min(piece.len() as u64) as usize;
            let chunk = &piece[..len];
            if !send_credited(&self.agent, self.stream_id, &self.killed, FrameType::Data, chunk) {
                return CpResultPayload {
                    error: Some(ExecError::Cancelled),
                    message: Some("cancelled".into()),
                    ..Default::default()
                };
            }
            if matches!(behavior, SyntheticBehavior::Normal) {
                hasher.update(chunk);
            }
            left -= len as u64;
            chunk_idx += 1;
        }
        match behavior {
            SyntheticBehavior::Normal => {
                self.send_eof();
                let digest = hex_digest(hasher.finalize());
                self.agent.state().get_digests.insert(path.to_owned(), (total, digest));
                CpResultPayload {
                    error: None,
                    message: None,
                    files: 1,
                    bytes: total,
                    skipped: Vec::new(),
                    failure_kind: None,
                }
            }
            SyntheticBehavior::DropPort => {
                let _ = self.agent.state().port.shutdown_both();
                CpResultPayload::default()
            }
            SyntheticBehavior::MissingEof => CpResultPayload {
                error: None,
                message: None,
                files: 1,
                bytes: total,
                skipped: Vec::new(),
                failure_kind: None,
            },
            SyntheticBehavior::DataAfterEof => {
                self.send_eof();
                let _ = send_credited(&self.agent, self.stream_id, &self.killed, FrameType::Data, b"extra");
                CpResultPayload {
                    error: None,
                    message: None,
                    files: 1,
                    bytes: total + 5,
                    skipped: Vec::new(),
                    failure_kind: None,
                }
            }
            SyntheticBehavior::FailAfter => CpResultPayload {
                error: Some(ExecError::ConnectionLost),
                message: Some("guest read failed mid-file".into()),
                files: 0,
                bytes: 0,
                skipped: Vec::new(),
                failure_kind: None,
            },
        }
    }

    fn send_eof(&self) {
        let mut state = self.agent.state();
        if state.session.send_output(self.stream_id, 0).is_ok() {
            state.send(FrameType::Data, self.stream_id, &[]);
        }
    }
}

enum SyntheticBehavior {
    Normal,
    DropPort,
    MissingEof,
    DataAfterEof,
    FailAfter,
}

fn send_credited(agent: &Agent, stream_id: u32, killed: &AtomicBool, kind: FrameType, bytes: &[u8]) -> bool {
    let mut left = bytes;
    while !left.is_empty() {
        let blocked = |state: &mut State| {
            state.session.sending_credit(stream_id) == Some(0) && !killed.load(Ordering::Relaxed)
        };
        let mut state = agent.changed.wait_while(agent.state(), blocked).unwrap();
        if killed.load(Ordering::Relaxed) {
            return false;
        }
        let Some(credit) = state.session.sending_credit(stream_id) else {
            return false;
        };
        let (now, later) = left.split_at(left.len().min(credit as usize).min(MAX_PAYLOAD_LEN));
        state.session.send_output(stream_id, now.len()).unwrap();
        state.send(kind, stream_id, now);
        if let Some(process) = state.processes.get_mut(&stream_id) {
            process.sent += now.len() as u64;
        }
        left = later;
    }
    true
}

pub fn hex_digest(bytes: impl AsRef<[u8]>) -> String {
    bytes.as_ref().iter().map(|byte| format!("{byte:02x}")).collect()
}
