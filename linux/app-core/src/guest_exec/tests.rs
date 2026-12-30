use super::mock::{MockBroker, MockStream, OneStream, new_hello, stream_pair, wait_until};
use super::mock_guest::{MockGuest, PATTERN};
use super::*;
use guesthouse_guest_exec::frame::{HEADER_LEN, encode_hello};
use guesthouse_guest_exec::messages::{HELLO_PAYLOAD_LEN, decode_open};
use guesthouse_guest_exec::{
    ExecError, ExecOpen, ExecResult, ExecResultPayload, Frame, FrameDecoder, FrameType, Hello,
    INITIAL_CREDIT, MAX_PAYLOAD_LEN, OpenKind, ResultPayload, encode_frame, encode_open, map_cli_exit_code,
};
use std::io::{self, ErrorKind, Read, Write};
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

const MIB: u64 = 1024 * 1024;

pub fn command(command: &str, args: &[&str]) -> ExecOpen {
    ExecOpen {
        command: command.into(),
        args: args.iter().map(|arg| arg.to_string()).collect(),
        cwd: None,
        env: Vec::new(),
        admin: false,
        unprivileged: false,
        desktop: false,
        stdin: false,
        timeout_ms: None,
        lens: None,
    }
}

pub fn quick() -> ExecOptions {
    let timing = Timing {
        hello: Duration::from_millis(300),
        late: Duration::from_millis(100),
        after_cancel: Duration::from_millis(300),
        look: Duration::from_millis(5),
        write: Duration::from_secs(5),
    };
    ExecOptions { timing, ..ExecOptions::default() }
}

pub fn run_kept(connector: &dyn GuestConnector, open: ExecOpen, options: &ExecOptions) -> ExecResult {
    run_exec(connector, open, Output::Kept { limit: 1000 }, options)
}

pub fn exited(exit_code: i64) -> ResultPayload {
    ResultPayload::Exec(ExecResultPayload { exit_code: Some(exit_code), ..Default::default() })
}

/// A broker with a guest behind it, connected.
pub fn broker_and_guest(max_streams: u32) -> (Arc<MockBroker>, MockGuest, MockStream) {
    let (port, guest_port) = stream_pair();
    let guest = MockGuest::start(&guest_port, max_streams);
    let broker = MockBroker::start(&port);
    broker.wait_for_guest();
    (Arc::new(broker), guest, port)
}

/// One end of a stream, played by the test itself.
pub struct FarEnd<S = MockStream> {
    pub stream: S,
    decoder: FrameDecoder,
    piece: Vec<u8>,
}

impl FarEnd {
    /// The other end of one client's stream.
    fn new() -> (OneStream, Self) {
        let (near, stream) = stream_pair();
        (OneStream::new(near), Self::of(stream))
    }
}

impl<S: Read + Write> FarEnd<S> {
    pub fn of(stream: S) -> Self {
        Self { stream, decoder: FrameDecoder::new(), piece: Vec::new() }
    }

    pub fn next(&mut self) -> Frame {
        loop {
            let mut left = &self.piece[..];
            let frame = self.decoder.next_frame(&mut left).unwrap();
            self.piece = left.to_vec();
            if let Some(frame) = frame {
                return frame;
            }
            let mut bytes = [0; 4096];
            let read = self.stream.read(&mut bytes).unwrap();
            assert_ne!(read, 0, "the client is gone");
            self.piece = bytes[..read].to_vec();
        }
    }

    pub fn wait_for(&mut self, kind: FrameType) -> Frame {
        loop {
            let frame = self.next();
            if frame.kind == kind {
                return frame;
            }
        }
    }

    pub fn send(&mut self, kind: FrameType, payload: &[u8]) {
        self.stream.write_all(&encode_frame(kind, 1, payload).unwrap()).unwrap();
    }

    /// Waits for the next HELLO, and answers with the echo of it without sending it.
    pub fn next_echo(&mut self) -> Hello {
        Hello::decode(&self.wait_for(FrameType::Hello).payload).unwrap().echo(32)
    }

    pub fn answer_hello(&mut self) {
        let echo = self.next_echo();
        self.stream.write_all(&encode_hello(&echo)).unwrap();
    }

    /// Reads up to the echo of `hello`, over any others.
    pub fn wait_for_echo(&mut self, hello: &Hello) {
        while self.next_echo().session_id != hello.session_id {}
    }

    pub fn finish(&mut self, result: &ResultPayload) {
        self.send(FrameType::Result, &result.encode().unwrap());
    }
}

/// Runs a command whose other end is `script`, and answers with the result.
pub fn with_far_end(
    open: ExecOpen,
    options: &ExecOptions,
    script: impl FnOnce(&mut FarEnd) + Send + 'static,
) -> ExecResult {
    let (connector, mut far) = FarEnd::new();
    let far = thread::spawn(move || {
        script(&mut far);
        far
    });
    let result = run_kept(&connector, open, options);
    far.join().unwrap();
    result
}

#[test]
fn a_command_runs_and_says_how_it_ended() {
    let (broker, guest, _port) = broker_and_guest(32);
    let result = run_kept(&*broker, command("say", &["out", "err"]), &quick());
    assert_eq!((result.exit_code(), result.error()), (Some(0), None));
    assert_eq!((result.stdout.as_str(), result.stderr.as_str()), ("out", "err"));
    assert!(!result.truncated && result.duration_ms > 0);
    for (code, cli) in [("7", 7), ("122", 122), ("123", 123), ("256", 123), ("3221225477", 123)] {
        let result = run_kept(&*broker, command("exit", &[code]), &quick());
        assert_eq!(result.exit_code(), Some(code.parse().unwrap()));
        assert_eq!(map_cli_exit_code(&result).0, cli);
    }
    // Each client's own stream is 1, and in the guest no number comes twice.
    assert_eq!(guest.opened(), [1, 2, 3, 4, 5, 6]);
}

#[test]
fn output_comes_through_byte_for_byte_or_as_text() {
    let (broker, _guest, _port) = broker_and_guest(32);
    let (stdout, stderr) = (Shared::default(), Shared::default());
    let output = Output::Live { stdout: Box::new(stdout.clone()), stderr: Box::new(stderr.clone()) };
    let live = run_exec(&*broker, command("no-text", &[]), output, &quick());
    assert_eq!((live.exit_code(), live.stdout.as_str()), (Some(0), ""));
    assert_eq!((stdout.bytes(), stderr.bytes()), (b"a\xFF\x00\xC3b".to_vec(), Vec::new()));

    let kept = run_kept(&*broker, command("no-text", &[]), &quick());
    assert_eq!(kept.stdout, "a\u{FFFD}\0\u{FFFD}b");
}

/// Output that a test can still look at while another thread writes it.
#[derive(Clone, Default)]
struct Shared(Arc<Mutex<Vec<u8>>>);

impl Shared {
    fn bytes(&self) -> Vec<u8> {
        self.0.lock().unwrap().clone()
    }
}

impl Write for Shared {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Counts what it is given and checks that it is the guest's pattern with nothing missing.
#[derive(Clone, Default)]
struct PatternCheck(Arc<AtomicU64>);

impl PatternCheck {
    fn count(&self) -> u64 {
        self.0.load(Ordering::Relaxed)
    }

    fn output(&self) -> Output {
        Output::Live { stdout: Box::new(self.clone()), stderr: Box::new(io::sink()) }
    }
}

impl Write for PatternCheck {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        static LONG: [[u8; 16]; 4097] = [*PATTERN; 4097];
        let count = self.count();
        let start = (count % PATTERN.len() as u64) as usize;
        assert!(LONG.as_flattened()[start..][..bytes.len()] == *bytes, "after {count} bytes");
        self.0.store(count + bytes.len() as u64, Ordering::Relaxed);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn a_gibibyte_streams_through_with_little_of_it_held() {
    let (broker, _guest, _port) = broker_and_guest(32);
    let stdout = PatternCheck::default();
    let flood = command("flood", &[&(1024 * MIB).to_string()]);
    let result = run_exec(&*broker, flood, stdout.output(), &quick());
    assert_eq!((result.exit_code(), result.error()), (Some(0), None), "{:?}", result.message);
    assert_eq!(stdout.count(), 1024 * MIB);
    assert_little_waited(&broker);
}

/// No more than a stream's credit, with its frames' headers and what else is said, waits for a client.
fn assert_little_waited(broker: &MockBroker) {
    let waited = broker.most_waiting.load(Ordering::Relaxed);
    assert!(waited <= INITIAL_CREDIT as usize + 4096, "{waited} bytes waited for a client");
}

#[test]
fn kept_output_has_its_start_and_its_end() {
    let (broker, _guest, _port) = broker_and_guest(32);
    let length = 20 * MIB;
    let result = run_kept(&*broker, command("flood", &[&length.to_string()]), &quick());
    assert_eq!((result.exit_code(), result.truncated, result.stdout.len()), (Some(0), true, 1000));
    assert!(result.stdout.starts_with("0123456789abcde\n0") && result.stdout.ends_with("e\n"));
}

/// Takes nothing until it is told to.
struct Stalled {
    go_on: Receiver<()>,
    written: Arc<AtomicU64>,
}

impl Write for Stalled {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        // Once the sender is gone, everything is taken.
        let _ = self.go_on.recv();
        self.written.fetch_add(bytes.len() as u64, Ordering::Relaxed);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// A command in the background that prints `length` bytes to a reader that stands still.
fn stalled_flood(
    broker: &Arc<MockBroker>,
    length: u64,
) -> (Sender<()>, Arc<AtomicU64>, JoinHandle<ExecResult>) {
    let (release, go_on) = channel();
    let written = Arc::new(AtomicU64::new(0));
    let stdout = Stalled { go_on, written: written.clone() };
    let broker = broker.clone();
    let running = thread::spawn(move || {
        let output = Output::Live { stdout: Box::new(stdout), stderr: Box::new(io::sink()) };
        run_exec(&*broker, command("flood", &[&length.to_string()]), output, &quick())
    });
    (release, written, running)
}

#[test]
fn a_reader_that_stands_still_holds_up_only_its_own_command() {
    let (broker, guest, _port) = broker_and_guest(32);
    let length = 8 * MIB;
    let (release, written, stalled) = stalled_flood(&broker, length);
    wait_until("the first command has no credit left", || guest.sent(1) == u64::from(INITIAL_CREDIT));

    for _ in 0..2 {
        let stdout = PatternCheck::default();
        let flood = command("flood", &[&length.to_string()]);
        let other = run_exec(&*broker, flood, stdout.output(), &quick());
        assert_eq!((other.exit_code(), stdout.count()), (Some(0), length));
    }
    assert_eq!((guest.sent(1), guest.running()), (u64::from(INITIAL_CREDIT), 1), "the first still waits");
    assert_little_waited(&broker);

    drop(release);
    assert_eq!(stalled.join().unwrap().exit_code(), Some(0));
    assert_eq!(written.load(Ordering::Relaxed), length);
}

#[test]
fn a_cancelled_command_ends_and_the_others_go_on() {
    let (broker, guest, _port) = broker_and_guest(32);
    let options = quick();
    let cancelled = {
        let (broker, options) = (broker.clone(), options.clone());
        thread::spawn(move || run_kept(&*broker, command("flood", &[&u64::MAX.to_string()]), &options))
    };
    let other = {
        let broker = broker.clone();
        thread::spawn(move || {
            let stdout = PatternCheck::default();
            let flood = command("flood", &[&(64 * MIB).to_string()]);
            let result = run_exec(&*broker, flood, stdout.output(), &quick());
            (result.exit_code(), stdout.count())
        })
    };
    wait_until("both run", || guest.opened().len() == 2 || guest.opened().len() == 1 && other.is_finished());
    options.cancel.store(true, Ordering::Relaxed);
    let cancelled = cancelled.join().unwrap();
    assert_eq!((cancelled.error(), cancelled.exit_code()), (Some(ExecError::Cancelled), None));
    assert_eq!(map_cli_exit_code(&cancelled), (130, None));
    assert!(cancelled.killed_children);
    assert_eq!(other.join().unwrap(), (Some(0), 64 * MIB));
    wait_until("nothing runs", || guest.running() == 0);
    assert_eq!(guest.killed(), 1);
}

#[test]
fn what_crosses_a_cancel_is_kept_as_output_and_not_as_success() {
    let options = quick();
    let cancel = options.cancel.clone();
    let result = with_far_end(command("a", &[]), &options, move |far| {
        far.answer_hello();
        far.wait_for(FrameType::Open);
        far.send(FrameType::Stdout, b"before ");
        cancel.store(true, Ordering::Relaxed);
        far.wait_for(FrameType::Cancel);
        // Both were sent before the CANCEL got there. What follows the RESULT is late.
        far.send(FrameType::Stdout, b"on its way");
        far.finish(&exited(0));
        let _ = far.stream.write_all(&encode_frame(FrameType::Stdout, 1, b"late").unwrap());
    });
    assert_eq!((result.error(), result.stdout.as_str()), (Some(ExecError::Cancelled), "before on its way"));
}

#[test]
fn a_guest_that_ignores_a_cancel_is_not_waited_for() {
    let options = quick();
    let cancel = options.cancel.clone();
    let result = with_far_end(command("a", &[]), &options, move |far| {
        far.answer_hello();
        far.wait_for(FrameType::Open);
        far.send(FrameType::Stderr, b"kept");
        cancel.store(true, Ordering::Relaxed);
        far.wait_for(FrameType::Cancel);
    });
    assert_eq!((result.error(), result.stderr.as_str()), (Some(ExecError::Cancelled), "kept"));
    assert!(result.message.unwrap().contains("didn't confirm"));
}

#[test]
fn guest_connection_lost_cleanup_warning_after_cancel_is_preserved() {
    // 1. User cancel: guest reports explicit `connection_lost` cleanup warning.
    {
        let options = quick();
        let cancel = options.cancel.clone();
        let warning = "cgroup cleanup unconfirmed; processes may still be running";
        let result = with_far_end(command("a", &[]), &options, move |far| {
            far.answer_hello();
            far.wait_for(FrameType::Open);
            cancel.store(true, Ordering::Relaxed);
            far.wait_for(FrameType::Cancel);
            far.finish(&ResultPayload::Exec(ExecResultPayload {
                error: Some(ExecError::ConnectionLost),
                message: Some(warning.into()),
                duration_ms: 17,
                killed_children: false,
                ..Default::default()
            }));
        });
        assert_eq!(result.error(), Some(ExecError::ConnectionLost));
        assert_eq!(result.exit_code(), None);
        assert_eq!(result.message.as_deref(), Some(warning));
        assert_eq!(result.duration_ms, 17);
        assert!(!result.killed_children);
        assert_eq!(map_cli_exit_code(&result), (125, None));
    }

    // 2. Client-side timeout cancel: guest reports explicit `connection_lost` cleanup warning.
    {
        let warning = "timeout cleanup unconfirmed; processes may still be running";
        let open = ExecOpen { timeout_ms: Some(300), ..command("a", &[]) };
        let result = with_far_end(open, &quick(), move |far| {
            far.answer_hello();
            far.wait_for(FrameType::Open);
            far.wait_for(FrameType::Cancel);
            far.finish(&ResultPayload::Exec(ExecResultPayload {
                error: Some(ExecError::ConnectionLost),
                message: Some(warning.into()),
                duration_ms: 23,
                killed_children: false,
                ..Default::default()
            }));
        });
        assert_eq!(result.error(), Some(ExecError::ConnectionLost));
        assert_eq!(result.exit_code(), None);
        assert_eq!(result.message.as_deref(), Some(warning));
        assert_eq!(result.duration_ms, 23);
        assert_eq!(map_cli_exit_code(&result), (125, None));
    }
}

#[test]
fn the_guest_ends_a_command_whose_time_is_up_and_the_client_if_it_forgets() {
    let (broker, guest, _port) = broker_and_guest(32);
    for (name, by_guest) in [("sleep", true), ("forget-the-time", false)] {
        let open = ExecOpen { timeout_ms: Some(300), ..command(name, &[]) };
        let result = run_kept(&*broker, open, &quick());
        assert_eq!(map_cli_exit_code(&result), (124, None));
        assert_eq!(result.message.is_none(), by_guest);
        assert!(result.killed_children);
    }
    wait_until("nothing runs", || guest.running() == 0);
    assert_eq!(guest.killed(), 1, "only the second needed a CANCEL");
    // More time than a clock can say is no limit, and no panic.
    let open = ExecOpen { timeout_ms: Some(u64::MAX), ..command("say", &["a"]) };
    assert_eq!(run_kept(&*broker, open, &quick()).exit_code(), Some(0));
}

#[test]
fn a_broker_that_restarts_loses_its_commands_and_the_guest_ends_them() {
    let (broker, guest, port) = broker_and_guest(32);
    let mut broker = Arc::into_inner(broker).unwrap();
    let options = quick();
    thread::scope(|scope| {
        let idle = scope.spawn({
            let client = broker.connect().ok().unwrap();
            let options = &options;
            move || run_kept(&boxed(client), command("sleep", &[]), options)
        });
        let busy = scope.spawn({
            let client = broker.connect().ok().unwrap();
            let options = &options;
            move || run_kept(&boxed(client), command("flood", &[&u64::MAX.to_string()]), options)
        });
        wait_until("both run", || guest.running() == 2);
        broker.crash();
        for lost in [idle.join().unwrap(), busy.join().unwrap()] {
            assert_eq!((lost.error(), lost.exit_code()), (Some(ExecError::ConnectionLost), None));
            assert_eq!(map_cli_exit_code(&lost), (125, None));
        }
    });
    // The port has the rest of the old session in it, cut anywhere.
    let next = MockBroker::start(&port);
    next.wait_for_guest();
    wait_until("the old commands are gone", || guest.running() == 0);
    assert_eq!(guest.killed(), 2);
    let result = run_kept(&next, command("say", &["again"]), &options);
    assert_eq!((result.exit_code(), result.stdout.as_str()), (Some(0), "again"));
    assert_eq!(guest.opened().last(), Some(&1), "a new session counts from the start");
}

/// A client's stream that is there already, for a thread that can't have the broker.
fn boxed(stream: Box<dyn GuestStream>) -> impl GuestConnector {
    struct Ready(Mutex<Option<Box<dyn GuestStream>>>);
    impl GuestConnector for Ready {
        fn connect(&self) -> Result<Box<dyn GuestStream>, ConnectError> {
            Ok(self.0.lock().unwrap().take().unwrap())
        }
    }
    Ready(Mutex::new(Some(stream)))
}

#[test]
fn a_guest_that_restarts_loses_the_command() {
    let result = with_far_end(command("a", &[]), &quick(), |far| {
        far.answer_hello();
        far.wait_for(FrameType::Open);
        far.stream.write_all(&encode_hello(&new_hello(32))).unwrap();
    });
    assert_eq!(result.error(), Some(ExecError::ConnectionLost));
}

#[test]
fn one_command_too_many_is_told_that_the_guest_is_busy() {
    let (broker, guest, _port) = broker_and_guest(1);
    let options = quick();
    thread::scope(|scope| {
        let first = scope.spawn(|| run_kept(&*broker, command("sleep", &[]), &options));
        wait_until("the first runs", || guest.running() == 1);
        let second = run_kept(&*broker, command("say", &["a"]), &quick());
        assert_eq!((second.error(), map_cli_exit_code(&second)), (Some(ExecError::Busy), (125, None)));
        assert_eq!(guest.opened(), [1]);
        options.cancel.store(true, Ordering::Relaxed);
        assert_eq!(first.join().unwrap().error(), Some(ExecError::Cancelled));
    });
    assert_eq!(run_kept(&*broker, command("say", &["a"]), &quick()).exit_code(), Some(0));
}

/// Takes this many more bytes, and then no write works any more. What comes in still does.
struct BreaksAfter {
    stream: MockStream,
    left: usize,
    /// Fails a flush once nothing more is taken, though everything went out.
    fails_to_flush: bool,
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

/// The one difference that says whether a command may be tried again: it may only if not a byte of its
/// OPEN went out.
#[test]
fn a_connection_lost_before_the_open_started_nothing_and_after_its_first_byte_nobody_knows() {
    let open = command("a", &["b"]);
    let hello = HEADER_LEN + HELLO_PAYLOAD_LEN;
    let whole = hello + HEADER_LEN + encode_open(&OpenKind::Exec(open.clone())).unwrap().len();
    for (left, fails_to_flush) in (0..=whole).map(|left| (left, false)).chain([(whole, true)]) {
        let (near, stream) = stream_pair();
        let far = thread::spawn(move || {
            if left >= hello {
                let mut far = FarEnd::of(stream);
                far.answer_hello();
                if left == whole {
                    // The guest has all of it, and may run it. Then the connection ends.
                    far.wait_for(FrameType::Open);
                    far.stream.shutdown_both().unwrap();
                }
            }
        });
        let connector = OneStream::new(BreaksAfter { stream: near, left, fails_to_flush });
        let result = run_kept(&connector, open.clone(), &quick());
        let expected = if left > hello { ExecError::ConnectionLost } else { ExecError::AgentUnreachable };
        assert_eq!((result.error(), result.exit_code()), (Some(expected), None), "{left} bytes went out");
        far.join().unwrap();
    }
}

/// The guest reads nothing, so the port is full with the third OPEN half in it, and the others wait at
/// the broker. Only those didn't start anything.
#[test]
fn an_open_that_only_waits_at_the_broker_may_be_tried_again() {
    let (port, guest_port) = stream_pair();
    let broker = MockBroker::start(&port);
    let mut guest = FarEnd::of(guest_port);
    guest.answer_hello();
    broker.wait_for_guest();
    let long = command("a", &[&"x".repeat(60_000)]);
    let cancelled = quick();
    let (broker, long, cancelled) = (&broker, &long, &cancelled);
    thread::scope(|scope| {
        let start = |number: usize, options: ExecOptions| {
            let running = scope.spawn(move || run_kept(broker, long.clone(), &options));
            wait_until("the broker has its OPEN", || broker.guest_streams() == number);
            running
        };
        let sent = [1, 2, 3].map(|number| start(number, quick()));
        wait_until("the port is full", || guest.stream.is_full());
        let waits = start(4, quick());
        let never_sent = start(5, cancelled.clone());
        cancelled.cancel.store(true, Ordering::Relaxed);
        let never_sent = never_sent.join().unwrap();
        assert_eq!((never_sent.error(), broker.guest_streams()), (Some(ExecError::Cancelled), 4));

        guest.stream.shutdown_both().unwrap();
        for sent in sent {
            assert_eq!(sent.join().unwrap().error(), Some(ExecError::ConnectionLost));
        }
        assert_eq!(waits.join().unwrap().error(), Some(ExecError::AgentUnreachable));
    });
}

/// A client whose connection takes the OPEN of `a` and nothing after it.
fn mute_after_open(options: &ExecOptions, script: impl FnOnce(&mut FarEnd) + Send + 'static) -> ExecResult {
    let (near, stream) = stream_pair();
    let open = command("a", &[]);
    let open_length = encode_open(&OpenKind::Exec(open.clone())).unwrap().len();
    let left = HEADER_LEN + HELLO_PAYLOAD_LEN + HEADER_LEN + open_length;
    let mut far = FarEnd::of(stream);
    let far = thread::spawn(move || {
        far.answer_hello();
        far.wait_for(FrameType::Open);
        script(&mut far);
    });
    let result =
        run_kept(&OneStream::new(BreaksAfter { stream: near, left, fails_to_flush: false }), open, options);
    far.join().unwrap();
    result
}

#[test]
fn a_result_still_counts_when_nothing_more_can_be_sent() {
    let options = quick();
    let cancel = options.cancel.clone();
    let result = mute_after_open(&options, move |far| {
        cancel.store(true, Ordering::Relaxed);
        thread::sleep(Duration::from_millis(50));
        far.finish(&exited(0));
    });
    assert_eq!(
        (result.error(), result.message.as_deref()),
        (Some(ExecError::Cancelled), Some("It was cancelled."))
    );
}

#[test]
fn a_command_whose_credit_cant_be_given_back_isnt_waited_for() {
    let result = mute_after_open(&quick(), |far| {
        for _ in 0..INITIAL_CREDIT as usize / MAX_PAYLOAD_LEN {
            far.send(FrameType::Stdout, &[b'a'; MAX_PAYLOAD_LEN]);
        }
    });
    assert_eq!((result.error(), result.stdout.len()), (Some(ExecError::ConnectionLost), 1000));
}

#[test]
fn an_end_that_doesnt_answer_or_isnt_there_started_nothing() {
    let silent = with_far_end(command("a", &[]), &quick(), |far| {
        far.stream.write_all(b"boot messages, and never a HELLO").unwrap();
    });
    assert_eq!(silent.error(), Some(ExecError::AgentUnreachable));
    let closed = with_far_end(command("a", &[]), &quick(), |far| far.stream.shutdown_both().unwrap());
    assert_eq!(closed.error(), Some(ExecError::AgentUnreachable));
    let off = run_kept(&OneStream::none(), command("a", &[]), &quick());
    assert_eq!((off.error(), off.message.as_deref()), (Some(ExecError::VmNotRunning), Some("It is off.")));

    let options = quick();
    options.cancel.store(true, Ordering::Relaxed);
    let cancelled = with_far_end(command("a", &[]), &options, |_| {});
    assert_eq!(cancelled.error(), Some(ExecError::Cancelled));
}

#[test]
fn a_command_too_long_for_a_frame_never_connects() {
    struct Never;
    impl GuestConnector for Never {
        fn connect(&self) -> Result<Box<dyn GuestStream>, ConnectError> {
            panic!("nothing is to be sent");
        }
    }
    let result = run_kept(&Never, command("a", &[&"x".repeat(MAX_PAYLOAD_LEN)]), &quick());
    assert_eq!(result.error(), Some(ExecError::StartFailed));
}

#[test]
fn a_guest_that_breaks_the_rules_loses_the_connection() {
    let mut too_long = encode_frame(FrameType::Stdout, 1, b"").unwrap();
    too_long[..4].copy_from_slice(&(MAX_PAYLOAD_LEN as u32 + 1).to_le_bytes());
    for bytes in [
        too_long,
        encode_frame(FrameType::Stdout, 2, b"a stream nobody opened").unwrap(),
        encode_frame(FrameType::Result, 1, b"no JSON").unwrap(),
    ] {
        let result = with_far_end(command("a", &[]), &quick(), move |far| {
            far.answer_hello();
            far.wait_for(FrameType::Open);
            far.stream.write_all(&bytes).unwrap();
        });
        assert_eq!(result.error(), Some(ExecError::ConnectionLost), "{:?}", result.message);
    }
}

#[test]
fn output_that_nobody_takes_ends_the_command() {
    struct Gone;
    impl Write for Gone {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            Err(ErrorKind::BrokenPipe.into())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let (broker, guest, _port) = broker_and_guest(32);
    let output = Output::Live { stdout: Box::new(Gone), stderr: Box::new(io::sink()) };
    let result = run_exec(&*broker, command("flood", &[&u64::MAX.to_string()]), output, &quick());
    assert_eq!(result.error(), Some(ExecError::Cancelled));
    assert!(result.message.unwrap().contains("can't be written"));
    wait_until("nothing runs", || guest.running() == 0);
}

#[test]
fn a_socket_is_a_guest_stream() {
    let (near, far) = UnixStream::pair().unwrap();
    let guest = thread::spawn(move || {
        let mut far = FarEnd::of(far);
        far.answer_hello();
        let open = far.wait_for(FrameType::Open);
        far.send(FrameType::Stdout, b"hi");
        far.finish(&exited(5));
        decode_open(&open.payload).unwrap()
    });
    let open = ExecOpen { env: vec![("A".into(), "b".into())], ..command("a.exe", &["c d"]) };
    let result = run_kept(&OneStream::new(near), open.clone(), &quick());
    assert_eq!((result.exit_code(), result.stdout.as_str()), (Some(5), "hi"));
    assert_eq!(guest.join().unwrap(), OpenKind::Exec(open));
}

#[test]
fn nothing_of_a_client_stays_at_the_broker_once_it_is_gone() {
    let (broker, _guest, _port) = broker_and_guest(32);
    let idle = broker.connect().ok().unwrap();
    for _ in 0..5 {
        assert_eq!(run_kept(&*broker, command("say", &["a"]), &quick()).exit_code(), Some(0));
    }
    wait_until("only the idle client is left", || broker.client_writers() == 1);
    idle.shutdown_both().unwrap();
    wait_until("no client is left", || broker.client_writers() == 0);
}

/// Sets `cancel` on the first completed read (`Ok(n)`, either bytes or EOF) so tests can
/// deterministically exercise cancellation arriving during `Client::read_once()`.
struct CancelOnRead {
    stream: MockStream,
    cancel: Arc<AtomicBool>,
    armed: bool,
}

impl Read for CancelOnRead {
    fn read(&mut self, into: &mut [u8]) -> io::Result<usize> {
        let result = self.stream.read(into);
        if self.armed && result.is_ok() {
            self.armed = false;
            self.cancel.store(true, Ordering::Release);
        }
        result
    }
}

impl Write for CancelOnRead {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.stream.write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.stream.flush()
    }
}

impl GuestStream for CancelOnRead {
    fn set_timeouts(&self, read: Duration, write: Duration) -> io::Result<()> {
        self.stream.set_timeouts(read, write)
    }

    fn shutdown_both(&self) -> io::Result<()> {
        self.stream.shutdown_both()
    }
}

#[test]
fn cancel_during_hello_echo_never_sends_open_and_returns_cancelled() {
    let options = quick();
    let (near, far_stream) = stream_pair();
    let far = thread::spawn(move || {
        let mut far = FarEnd::of(far_stream);
        far.answer_hello();
        let mut trailing = Vec::new();
        far.stream.read_to_end(&mut trailing).unwrap();
        assert!(far.piece.is_empty() && trailing.is_empty(), "OPEN must never be sent after cancel");
    });
    let connector =
        OneStream::new(CancelOnRead { stream: near, cancel: options.cancel.clone(), armed: true });
    let result = run_kept(&connector, command("a", &[]), &options);
    far.join().unwrap();
    assert_eq!((result.error(), result.exit_code()), (Some(ExecError::Cancelled), None));
    assert_eq!(result.message.as_deref(), Some("Nothing was started."));
    assert_eq!(map_cli_exit_code(&result), (130, None));
}

#[test]
fn cancel_with_eof_during_hello_returns_cancelled() {
    let options = quick();
    let (near, far_stream) = stream_pair();
    let far = thread::spawn(move || {
        let mut far = FarEnd::of(far_stream);
        far.wait_for(FrameType::Hello);
        far.stream.shutdown_both().unwrap();
    });
    let connector =
        OneStream::new(CancelOnRead { stream: near, cancel: options.cancel.clone(), armed: true });
    let result = run_kept(&connector, command("a", &[]), &options);
    far.join().unwrap();
    assert_eq!((result.error(), result.exit_code()), (Some(ExecError::Cancelled), None));
    assert_eq!(result.message.as_deref(), Some("Nothing was started."));
    assert_eq!(map_cli_exit_code(&result), (130, None));
}
