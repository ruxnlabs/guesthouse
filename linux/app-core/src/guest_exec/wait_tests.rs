//! Commands for the desktop session, and waiting for a guest that isn't there yet.

use super::client::run_exec_with_stdin;
use super::connect::{ConnectError, is_worth_the_wait};
use super::copy::{run_cp_get, run_cp_put};
use super::copy_fs::{AnchoredDir, OpenedLocalSource};
use super::copy_mcp::{CopyLimits, LimitedCopy, run_cp_get_anchored, run_cp_put_opened};
use super::mock::{MockBroker, stream_pair};
use super::mock_guest::MockGuest;
use super::promise::{NO_DESKTOP, NO_STDIN_SOCKET, OLD_GUEST};
use super::stdin::StdinSource;
use super::tests::{command, quick, run_kept};
use super::v2_client_tests::{MockV2BrokerEnd, V2Connector, quick_cp};
use super::{
    AgentSockConnector, CpOptions, ExecOptions, GuestConnector, GuestPathStyle, GuestStream, Output, WireMode,
};
use crate::testing::Scratch;
use guesthouse_guest_exec::v2::{
    DEFAULT_INITIAL_WINDOW, FEATURE_EXEC_DESKTOP, FEATURE_EXEC_STDIN, FEATURE_EXEC_UNPRIVILEGED, HelloV2,
    OpenRequestV2, encode_exec_result_v2,
};
use guesthouse_guest_exec::{ExecError, ExecOpen, ExecResultPayload, FrameType};
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::fs::{self, File};
use std::io::Read;
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const NEW: &[&str] = &["exec", FEATURE_EXEC_UNPRIVILEGED, FEATURE_EXEC_DESKTOP];
const NO_DESKTOP_YET: &[&str] = &["exec", FEATURE_EXEC_UNPRIVILEGED];

/// The broker of a guest that can do `features`, or an older broker that knows no question. Gives the OPEN, if one
/// came.
fn broker(
    mut stream: UnixStream,
    features: Option<&'static [&'static str]>,
) -> JoinHandle<Option<OpenRequestV2>> {
    thread::spawn(move || {
        let mut header = [0; 9];
        stream.read_exact(&mut header).unwrap();
        assert_eq!((header[4], &header[5..]), (FrameType::Hello as u8, &[0; 4][..]), "it has to ask first");
        let length = u32::from_le_bytes(header[..4].try_into().unwrap());
        stream.read_exact(&mut vec![0; length as usize]).unwrap();
        let mut client = MockV2BrokerEnd::from_stream(stream);
        let Some(features) = features else {
            client.close_immediately();
            return None;
        };
        let mut hello = HelloV2::new(1, DEFAULT_INITIAL_WINDOW);
        hello.features = features.iter().map(|&feature| feature.into()).collect();
        client.send_on(FrameType::Hello, 0, &hello.encode().unwrap());
        let open = client.try_next()?;
        client.send(FrameType::Result, br#"{"exit_code":0}"#);
        Some(serde_json::from_slice(&open.payload).unwrap())
    })
}

fn patient_quick() -> ExecOptions {
    let mut options = quick();
    options.timing.hello = Duration::from_secs(5);
    options
}

fn for_desktop() -> ExecOpen {
    ExecOpen { desktop: true, ..command("konsole", &[]) }
}

#[test]
fn a_command_runs_in_the_desktop_session_or_not_at_all() {
    for (features, unprivileged, why) in [
        (Some(NEW), false, None),
        (Some(NEW), true, None),
        (Some(NO_DESKTOP_YET), false, Some((ExecError::StartFailed, NO_DESKTOP))),
        (Some(NO_DESKTOP_YET), true, Some((ExecError::StartFailed, NO_DESKTOP))),
        (Some(&["exec"][..]), true, Some((ExecError::PermissionDenied, OLD_GUEST))),
        (None, false, Some((ExecError::StartFailed, NO_DESKTOP))),
    ] {
        let (ours, theirs) = UnixStream::pair().unwrap();
        let broker = broker(theirs, features);
        let open = ExecOpen { unprivileged, ..for_desktop() };
        let result = run_kept(&V2Connector::new(ours), open, &patient_quick());
        let heard = broker.join().unwrap();
        match why {
            None => {
                assert_eq!((result.exit_code(), result.error()), (Some(0), None), "{result:?}");
                let Some(OpenRequestV2::Exec { desktop, unprivileged: asked, .. }) = heard else { panic!() };
                assert_eq!((desktop, asked), (true, unprivileged));
            }
            Some((error, why)) => {
                assert_eq!((result.error(), result.message.as_deref()), (Some(error), Some(why)));
                assert!(heard.is_none(), "nothing of it was sent");
            }
        }
    }
    assert!(NO_DESKTOP.contains("update"));
}

/// Its commands always run there, so an agent of any age will do, and hears nothing of it.
#[test]
fn windows_isnt_asked_for_the_desktop() {
    let scratch = Scratch::new();
    let socket = scratch.path("agent.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let guest = thread::spawn(move || {
        let mut client = MockV2BrokerEnd::from_stream(listener.accept().unwrap().0);
        let open = client.read_open();
        client.send(FrameType::Result, br#"{"exit_code":0}"#);
        open
    });
    let connector = AgentSockConnector::for_socket(socket, GuestPathStyle::Windows);
    assert_eq!(run_kept(&connector, for_desktop(), &quick()).exit_code(), Some(0));
    assert!(matches!(guest.join().unwrap(), OpenRequestV2::Exec { desktop: false, .. }));
}

/// What a machine on its way up answers to one try after another, and after the last of these a guest that runs
/// what it is asked for.
struct Rising {
    tries: RefCell<VecDeque<Try>>,
    looks: Cell<usize>,
    opens: RefCell<Vec<JoinHandle<OpenRequestV2>>>,
}

#[derive(Clone, Copy)]
enum Try {
    /// There is no way to it.
    NoWay(ExecError),
    /// Its agent answers so, and nothing was started unless that says otherwise.
    Says(ExecError),
}

impl Rising {
    fn new(tries: impl IntoIterator<Item = Try>) -> Self {
        Self {
            tries: RefCell::new(tries.into_iter().collect()),
            looks: Cell::new(0),
            opens: RefCell::default(),
        }
    }

    fn opens(self) -> Vec<OpenRequestV2> {
        self.opens.into_inner().into_iter().map(|open| open.join().unwrap()).collect()
    }
}

impl GuestConnector for Rising {
    fn connect(&self) -> Result<Box<dyn GuestStream>, ConnectError> {
        let next = self.tries.borrow_mut().pop_front();
        if let Some(Try::NoWay(error)) = next {
            return Err(ConnectError { error, message: "not yet".into() });
        }
        let (ours, theirs) = UnixStream::pair()?;
        self.opens.borrow_mut().push(thread::spawn(move || {
            let mut client = MockV2BrokerEnd::from_stream(theirs);
            let open = client.read_open();
            let is_copy = matches!(open, OpenRequestV2::CpIn { .. });
            while is_copy && client.try_next().is_some_and(|data| !data.payload.is_empty()) {}
            let error = if let Some(Try::Says(error)) = next { Some(error) } else { None };
            let exit_code = error.is_none().then_some(0);
            let duration_ms = if error == Some(ExecError::NoDesktopSession) { 15 } else { 0 };
            let said = ExecResultPayload { exit_code, error, duration_ms, ..Default::default() };
            let said = if is_copy && error.is_none() {
                br#"{"files":1,"bytes":3}"#.to_vec()
            } else {
                encode_exec_result_v2(&said).unwrap()
            };
            client.send(FrameType::Result, &said);
            open
        }));
        Ok(Box::new(ours))
    }

    fn path_style(&self) -> GuestPathStyle {
        GuestPathStyle::Windows
    }

    fn wire_mode(&self) -> WireMode {
        WireMode::V2Broker
    }

    fn before_try(&self) {
        self.looks.set(self.looks.get() + 1);
    }

    fn may_come(&self, error: ExecError) -> bool {
        is_worth_the_wait(error) || error == ExecError::VmNotRunning
    }
}

fn waiting(wait: Duration) -> ExecOptions {
    ExecOptions { wait: Some(wait), ..quick() }
}

#[test]
fn a_machine_that_starts_is_waited_for_and_none_of_that_is_the_commands_time() {
    let rising = Rising::new([
        Try::NoWay(ExecError::VmNotRunning),
        Try::NoWay(ExecError::AgentUnreachable),
        Try::Says(ExecError::NoDesktopSession),
    ]);
    // Less than the wait takes.
    let open = ExecOpen { timeout_ms: Some(700), ..command("a", &[]) };
    let begun = Instant::now();
    let result = run_kept(&rising, open, &waiting(Duration::from_secs(30)));
    assert_eq!((result.exit_code(), result.error()), (Some(0), None), "{result:?}");
    assert!(begun.elapsed() > Duration::from_millis(700), "{:?}", begun.elapsed());
    assert_eq!(rising.looks.get(), 4, "the way is found anew each time");
    let opens = rising.opens();
    assert_eq!(opens.len(), 2);
    for open in opens {
        assert!(matches!(open, OpenRequestV2::Exec { timeout_ms: Some(700), .. }), "{open:?}");
    }
}

#[test]
fn a_copy_waits_as_a_command_does() {
    let scratch = Scratch::new();
    let source = scratch.write("in", "abc");
    let rising =
        Rising::new([Try::NoWay(ExecError::AgentUnreachable), Try::Says(ExecError::NoDesktopSession)]);
    let options = CpOptions { wait: Some(Duration::from_secs(30)), ..quick_cp() };
    let result = run_cp_put(&rising, source.to_str().unwrap(), "C:\\in", &options);
    assert_eq!((result.error, result.bytes), (None, 3), "{result:?}");
    assert_eq!(rising.opens().len(), 2);
}

/// Whatever may have run isn't asked for again, however long there would be time for that.
#[test]
fn only_what_was_not_started_is_asked_again() {
    for error in
        [ExecError::StartFailed, ExecError::PermissionDenied, ExecError::ConnectionLost, ExecError::Timeout]
    {
        let rising = Rising::new([Try::Says(error)]);
        let result = run_kept(&rising, command("a", &[]), &waiting(Duration::from_secs(30)));
        assert_eq!((result.error(), rising.looks.get()), (Some(error), 1), "{result:?}");
    }
}

#[test]
fn a_wait_ends_with_its_time_or_when_it_is_cancelled_and_says_what_was_missing() {
    let never = || Rising::new([Try::NoWay(ExecError::AgentUnreachable); 100]);
    let begun = Instant::now();
    let result = run_kept(&never(), command("a", &[]), &waiting(Duration::from_millis(600)));
    assert_eq!(
        (result.error(), result.message.as_deref()),
        (Some(ExecError::AgentUnreachable), Some("not yet"))
    );
    let took = begun.elapsed();
    assert!((Duration::from_millis(600)..Duration::from_secs(3)).contains(&took), "{took:?}");

    let options = waiting(Duration::from_secs(60));
    let stop = options.cancel.clone();
    thread::spawn(move || {
        thread::sleep(Duration::from_millis(100));
        stop.store(true, Ordering::Release);
    });
    let result = run_kept(&never(), command("a", &[]), &options);
    assert_eq!(
        (result.error(), result.message.as_deref()),
        (Some(ExecError::Cancelled), Some("Nothing was started."))
    );
    assert!(begun.elapsed() < Duration::from_secs(20));
}

/// A way that leads nowhere for as long as one lets it, as to a Windows whose network isn't up.
struct Slow(Arc<AtomicBool>);

impl GuestConnector for Slow {
    fn connect(&self) -> Result<Box<dyn GuestStream>, ConnectError> {
        while !self.0.load(Ordering::Acquire) {
            thread::sleep(Duration::from_millis(5));
        }
        Err(ConnectError { error: ExecError::Cancelled, message: "Nothing was started.".into() })
    }

    fn path_style(&self) -> GuestPathStyle {
        GuestPathStyle::Windows
    }
}

/// It may be the try that comes through, so it has a moment more, but not as long as it likes.
#[test]
fn a_try_that_is_under_way_when_the_wait_is_over_ends_soon_after() {
    let options = waiting(Duration::from_millis(300));
    let begun = Instant::now();
    let open = ExecOpen { timeout_ms: Some(1), ..command("a", &[]) };
    let result = run_kept(&Slow(options.cancel.clone()), open, &options);
    let message = result.message.as_deref().unwrap();
    assert_eq!(result.error(), Some(ExecError::AgentUnreachable), "{result:?}");
    assert!(message.contains("while it was waited for"), "{message}");
    assert!(message.contains("Nothing was started"), "{message}");
    let took = begun.elapsed();
    assert!((Duration::from_millis(300)..Duration::from_secs(8)).contains(&took), "{took:?}");
}

/// The next agent has as many places as the last one, and everybody who waited for it comes at once.
#[test]
fn whoever_waits_also_waits_for_a_place_in_the_guest() {
    let busy = || Rising::new([Try::Says(ExecError::Busy), Try::Says(ExecError::Busy)]);
    let rising = busy();
    let result = run_kept(&rising, command("a", &[]), &waiting(Duration::from_secs(30)));
    assert_eq!((result.exit_code(), result.error(), rising.looks.get()), (Some(0), None, 3), "{result:?}");
    let rising = busy();
    let result = run_kept(&rising, command("a", &[]), &quick());
    assert_eq!((result.error(), rising.looks.get()), (Some(ExecError::Busy), 1), "{result:?}");
}

/// Without a wait there is only the one for the next agent, and a desktop that isn't there is said at once.
#[test]
fn nobody_waits_who_didnt_ask_to() {
    for first in [Try::NoWay(ExecError::VmNotRunning), Try::Says(ExecError::NoDesktopSession)] {
        let rising = Rising::new([first]);
        let result = run_kept(&rising, command("a", &[]), &quick());
        assert!(result.error().is_some());
        assert_eq!(rising.looks.get(), 1);
    }
}

#[test]
fn no_new_try_begins_once_the_wait_is_over() {
    let wait = Duration::from_millis(100);
    // Try 1 fails immediately; the second try would succeed if started after the 100 ms wait.
    let rising = Rising::new([Try::NoWay(ExecError::AgentUnreachable)]);
    let result = run_kept(&rising, command("a", &[]), &waiting(wait));
    assert_eq!(
        (result.error(), result.message.as_deref()),
        (Some(ExecError::AgentUnreachable), Some("not yet")),
        "{result:?}"
    );
    assert_eq!(rising.looks.get(), 1, "no second try after wait expired");
    assert!(rising.opens().is_empty(), "no fresh OPEN after wait expired");

    let rising = Rising::new([Try::Says(ExecError::NoDesktopSession)]);
    let result = run_kept(&rising, command("a", &[]), &waiting(wait));
    assert_eq!(result.error(), Some(ExecError::NoDesktopSession), "{result:?}");
    assert_eq!(rising.looks.get(), 1);
    assert_eq!(rising.opens().len(), 1, "only the first try sent OPEN");

    let scratch = Scratch::new();
    let target = scratch.write("out", "old");
    let rising = Rising::new([Try::NoWay(ExecError::AgentUnreachable)]);
    let options = CpOptions { wait: Some(wait), ..quick_cp() };
    let copied = run_cp_get(&rising, "/f", target.to_str().unwrap(), &options);
    assert_eq!(
        (copied.error, copied.message.as_deref()),
        (Some(ExecError::AgentUnreachable), Some("not yet")),
        "{copied:?}"
    );
    assert_eq!(rising.looks.get(), 1);
    assert!(rising.opens().is_empty());
    assert_eq!(fs::read(&target).unwrap(), b"old");

    let source = scratch.write("in", "abc");
    let rising = Rising::new([Try::NoWay(ExecError::AgentUnreachable)]);
    let copied = run_cp_put(&rising, source.to_str().unwrap(), "C:\\in", &options);
    assert_eq!(
        (copied.error, copied.message.as_deref()),
        (Some(ExecError::AgentUnreachable), Some("not yet")),
        "{copied:?}"
    );
    assert_eq!(rising.looks.get(), 1);
    assert!(rising.opens().is_empty());
}

/// Connects after a delay (optionally ignoring cancellation) to a live v2 guest that serves or takes a file.
struct LateV2 {
    cancel: Arc<AtomicBool>,
    /// When true, ignores `cancel` once it fires (or after `delay`) and still returns a live stream.
    ignore_cancel: bool,
    delay: Duration,
    guest_delay: Duration,
    opens: Arc<AtomicUsize>,
    peers: RefCell<Vec<JoinHandle<()>>>,
}

impl LateV2 {
    fn new(cancel: Arc<AtomicBool>, ignore_cancel: bool, delay: Duration, guest_delay: Duration) -> Self {
        Self {
            cancel,
            ignore_cancel,
            delay,
            guest_delay,
            opens: Arc::new(AtomicUsize::new(0)),
            peers: RefCell::default(),
        }
    }

    fn join(self) -> usize {
        for peer in self.peers.into_inner() {
            peer.join().unwrap();
        }
        self.opens.load(Ordering::Acquire)
    }
}

impl GuestConnector for LateV2 {
    fn connect(&self) -> Result<Box<dyn GuestStream>, ConnectError> {
        let deadline = Instant::now() + self.delay;
        while Instant::now() < deadline {
            if self.cancel.load(Ordering::Acquire) {
                if !self.ignore_cancel {
                    return Err(ConnectError {
                        error: ExecError::Cancelled,
                        message: "Nothing was started.".into(),
                    });
                }
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        let (ours, theirs) = UnixStream::pair()?;
        let opens = self.opens.clone();
        let guest_delay = self.guest_delay;
        self.peers.borrow_mut().push(thread::spawn(move || {
            let mut client = MockV2BrokerEnd::from_stream(theirs);
            let Some(frame) = client.try_next() else { return };
            opens.fetch_add(1, Ordering::AcqRel);
            let open: OpenRequestV2 = serde_json::from_slice(&frame.payload).unwrap();
            let is_put = matches!(open, OpenRequestV2::CpIn { .. });
            while is_put
                && client.try_next().is_some_and(|f| f.kind == FrameType::Data && !f.payload.is_empty())
            {
            }
            if !guest_delay.is_zero() {
                thread::sleep(guest_delay);
            }
            if !is_put {
                client.send(FrameType::Data, b"new");
                client.send(FrameType::Data, b"");
            }
            client.send(FrameType::Result, br#"{"files":1,"bytes":3}"#);
        }));
        Ok(Box::new(ours))
    }

    fn wire_mode(&self) -> WireMode {
        WireMode::V2Broker
    }
}

/// Connects after a delay to a live v1 `MockBroker`/`MockGuest`.
struct LateV1 {
    broker: MockBroker,
    cancel: Arc<AtomicBool>,
    ignore_cancel: bool,
    delay: Duration,
}

impl GuestConnector for LateV1 {
    fn connect(&self) -> Result<Box<dyn GuestStream>, ConnectError> {
        let deadline = Instant::now() + self.delay;
        while Instant::now() < deadline {
            if self.cancel.load(Ordering::Acquire) {
                if !self.ignore_cancel {
                    return Err(ConnectError {
                        error: ExecError::Cancelled,
                        message: "Nothing was started.".into(),
                    });
                }
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        self.broker.connect()
    }

    fn wire_mode(&self) -> WireMode {
        WireMode::V1Direct
    }
}

#[test]
fn a_slow_connection_of_a_copy_ends_with_the_wait_and_writes_nothing() {
    let scratch = Scratch::new();
    let folder = scratch.path("out");
    fs::create_dir(&folder).unwrap();
    let target = folder.join("file.txt");
    fs::write(&target, b"old").unwrap();
    let dir = AnchoredDir::open(&folder).unwrap();
    let limits = CopyLimits { max_bytes: 1024, timeout: Duration::from_millis(500) };

    // 1. Slow connector ignoring cancel on cp_out with wait=10ms, timeout=500ms: must not overwrite target.
    let options = CpOptions { wait: Some(Duration::from_millis(10)), ..quick_cp() };
    let late = LateV2::new(options.cancel.clone(), true, Duration::from_millis(2500), Duration::ZERO);
    let LimitedCopy::Ended(copied) =
        run_cp_get_anchored(&late, "/f", dir.clone(), "file.txt", limits, &options)
    else {
        panic!("unexpected too large");
    };
    assert_eq!(copied.error, Some(ExecError::AgentUnreachable), "{copied:?}");
    let message = copied.message.as_deref().unwrap();
    assert!(message.contains("while it was waited for"), "{message}");
    assert!(message.contains("Nothing was started"), "{message}");
    assert_eq!(late.join(), 0, "no OPEN sent once the wait clock fired");
    assert_eq!(fs::read(&target).unwrap(), b"old", "target file must stay untouched");

    // 2. Slow cancelling connector on cp_in with wait=10ms, timeout=500ms (v1): ends at wait + LAST_TRY.
    let (host, guest_end) = stream_pair();
    let guest = MockGuest::start(&guest_end, 4);
    let broker = MockBroker::start(&host);
    broker.wait_for_guest();
    let src_path = scratch.write("in.txt", "abc");
    let source =
        OpenedLocalSource { file: File::open(&src_path).unwrap(), size: 3, basename: "in.txt".into() };
    let options = CpOptions { wait: Some(Duration::from_millis(10)), ..quick_cp() };
    let late_v1 = LateV1 {
        broker,
        cancel: options.cancel.clone(),
        ignore_cancel: false,
        delay: Duration::from_secs(6),
    };
    let begun = Instant::now();
    let LimitedCopy::Ended(copied) = run_cp_put_opened(&late_v1, source, "/up", limits, &options) else {
        panic!("unexpected too large");
    };
    let took = begun.elapsed();
    assert_eq!(copied.error, Some(ExecError::AgentUnreachable), "{copied:?}");
    let message = copied.message.as_deref().unwrap();
    assert!(message.contains("while it was waited for"), "{message}");
    assert!(message.contains("Nothing was started"), "{message}");
    assert!(took < Duration::from_secs(5), "{took:?}");
    assert_eq!(guest.read_file("/up"), None, "nothing written to guest");

    // 3. CLI cp_get with --wait (no each_try): slow connector is also bounded by the wait clock.
    let options = CpOptions { wait: Some(Duration::from_millis(10)), ..quick_cp() };
    let late = LateV2::new(options.cancel.clone(), false, Duration::from_secs(6), Duration::ZERO);
    let begun = Instant::now();
    let copied = run_cp_get(&late, "/f", target.to_str().unwrap(), &options);
    let took = begun.elapsed();
    assert_eq!(copied.error, Some(ExecError::AgentUnreachable), "{copied:?}");
    assert!(copied.message.as_deref().unwrap().contains("Nothing was started"), "{copied:?}");
    assert!(took < Duration::from_secs(5), "{took:?}");
    assert_eq!(late.join(), 0);
    assert_eq!(fs::read(&target).unwrap(), b"old");

    // 4. V1Direct silent peer during HELLO: wait clock ends handshake instead of waiting full timing.hello.
    struct SilentV1(RefCell<Option<UnixStream>>);
    impl GuestConnector for SilentV1 {
        fn connect(&self) -> Result<Box<dyn GuestStream>, ConnectError> {
            let (ours, theirs) = UnixStream::pair()?;
            *self.0.borrow_mut() = Some(theirs);
            Ok(Box::new(ours))
        }
    }
    let mut options = CpOptions { wait: Some(Duration::from_millis(10)), ..quick_cp() };
    options.timing.hello = Duration::from_secs(10);
    let silent = SilentV1(RefCell::default());
    let begun = Instant::now();
    let LimitedCopy::Ended(copied) = run_cp_get_anchored(&silent, "/f", dir, "file.txt", limits, &options)
    else {
        panic!("unexpected too large");
    };
    let took = begun.elapsed();
    assert_eq!(copied.error, Some(ExecError::AgentUnreachable), "{copied:?}");
    assert!(copied.message.as_deref().unwrap().contains("Nothing was started"), "{copied:?}");
    assert!(took < Duration::from_secs(5), "{took:?}");
    assert_eq!(fs::read(&target).unwrap(), b"old");
}

#[test]
fn a_copy_begun_in_time_gets_its_whole_timeout() {
    let scratch = Scratch::new();
    let folder = scratch.path("out");
    fs::create_dir(&folder).unwrap();
    let target = folder.join("file.txt");
    fs::write(&target, b"old").unwrap();
    let dir = AnchoredDir::open(&folder).unwrap();
    // Connection finishes at 900ms (within wait + LAST_TRY, but longer than timeout 700ms).
    // Transfer then takes 250ms (< 700ms): must succeed because timeout starts once connected.
    let limits = CopyLimits { max_bytes: 1024, timeout: Duration::from_millis(700) };
    let options = CpOptions { wait: Some(Duration::from_millis(10)), ..quick_cp() };
    let late =
        LateV2::new(options.cancel.clone(), false, Duration::from_millis(900), Duration::from_millis(250));
    let LimitedCopy::Ended(copied) =
        run_cp_get_anchored(&late, "/f", dir.clone(), "file.txt", limits, &options)
    else {
        panic!("unexpected too large");
    };
    assert_eq!((copied.error, copied.bytes), (None, 3), "{copied:?}");
    assert_eq!(late.join(), 1);
    assert_eq!(fs::read(&target).unwrap(), b"new");

    // Once begun in time, exceeding --timeout still aborts without overwriting the target.
    fs::write(&target, b"keep").unwrap();
    let limits = CopyLimits { max_bytes: 1024, timeout: Duration::from_millis(300) };
    let options = CpOptions { wait: Some(Duration::from_millis(10)), ..quick_cp() };
    let late =
        LateV2::new(options.cancel.clone(), false, Duration::from_millis(50), Duration::from_millis(900));
    let LimitedCopy::Ended(copied) = run_cp_get_anchored(&late, "/f", dir, "file.txt", limits, &options)
    else {
        panic!("unexpected too large");
    };
    assert_eq!(copied.error, Some(ExecError::Timeout), "{copied:?}");
    let message = copied.message.as_deref().unwrap();
    assert!(!message.contains("Nothing was started"), "{message}");
    assert_eq!(late.join(), 1);
    assert_eq!(fs::read(&target).unwrap(), b"keep");
}

#[test]
fn stdin_replays_cleanly_on_wait_no_desktop_session_without_dropping_bytes() {
    struct DesktopStdinRising {
        attempt: Cell<usize>,
        received: Arc<std::sync::Mutex<Vec<u8>>>,
        peers: RefCell<Vec<JoinHandle<()>>>,
    }
    impl GuestConnector for DesktopStdinRising {
        fn connect(&self) -> Result<Box<dyn GuestStream>, ConnectError> {
            let n = self.attempt.get();
            self.attempt.set(n + 1);
            let (ours, theirs) = UnixStream::pair()?;
            let received = self.received.clone();
            self.peers.borrow_mut().push(thread::spawn(move || {
                let mut client = MockV2BrokerEnd::from_stream(theirs);
                client.handshake_hello(&["exec", FEATURE_EXEC_DESKTOP, FEATURE_EXEC_STDIN]);
                let open = client.read_open();
                assert!(matches!(open, OpenRequestV2::Exec { desktop: true, stdin: true, .. }));
                if n == 0 {
                    // Drain one DATA frame if client already started pumping, then reply NoDesktopSession.
                    let _ = client.stream.set_read_timeout(Some(Duration::from_millis(20)));
                    let mut buf = [0u8; 4096];
                    let _ = client.stream.read(&mut buf);
                    let res = ExecResultPayload {
                        error: Some(ExecError::NoDesktopSession),
                        duration_ms: 25,
                        ..Default::default()
                    };
                    client.send(FrameType::Result, &encode_exec_result_v2(&res).unwrap());
                } else {
                    let mut got = Vec::new();
                    loop {
                        let frame = client.next();
                        assert_eq!(frame.kind, FrameType::Data);
                        if frame.payload.is_empty() {
                            break;
                        }
                        got.extend_from_slice(&frame.payload);
                    }
                    *received.lock().unwrap() = got;
                    let res = ExecResultPayload { exit_code: Some(0), ..Default::default() };
                    client.send(FrameType::Result, &encode_exec_result_v2(&res).unwrap());
                }
            }));
            Ok(Box::new(ours))
        }
        fn wire_mode(&self) -> WireMode {
            WireMode::V2Broker
        }
    }

    let payload = b"replay-prefix-\x00-complete-payload".to_vec();
    let received = Arc::new(std::sync::Mutex::new(Vec::new()));
    let rising =
        DesktopStdinRising { attempt: Cell::new(0), received: received.clone(), peers: RefCell::default() };
    let open = ExecOpen { desktop: true, stdin: true, ..command("cat", &[]) };
    let res = run_exec_with_stdin(
        &rising,
        open,
        StdinSource::Stream(Box::new(std::io::Cursor::new(payload.clone()))),
        Output::Kept { limit: 1024 },
        &waiting(Duration::from_secs(10)),
    );
    for peer in rising.peers.into_inner() {
        peer.join().unwrap();
    }
    assert_eq!((res.exit_code(), res.error()), (Some(0), None), "{res:?}");
    assert_eq!(rising.attempt.get(), 2);
    assert_eq!(*received.lock().unwrap(), payload);
}

#[test]
fn wait_with_stdin_retries_past_early_v1_transport_until_v2_appears_and_refuses_when_wait_ends() {
    struct CountingReader {
        bytes: Vec<u8>,
        pos: usize,
        reads: Arc<AtomicUsize>,
    }
    impl Read for CountingReader {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            self.reads.fetch_add(1, Ordering::SeqCst);
            let n = (self.bytes.len() - self.pos).min(buf.len());
            buf[..n].copy_from_slice(&self.bytes[self.pos..self.pos + n]);
            self.pos += n;
            Ok(n)
        }
    }

    struct V1ThenV2 {
        attempt: Cell<usize>,
        switch_at: usize,
        v1_bytes: Arc<std::sync::Mutex<Vec<u8>>>,
        v2_opens: Arc<AtomicUsize>,
        v2_stdin: Arc<std::sync::Mutex<Vec<u8>>>,
        stdin_reads_during_v1: Arc<AtomicUsize>,
        reads_ref: Arc<AtomicUsize>,
        peers: RefCell<Vec<JoinHandle<()>>>,
    }
    impl GuestConnector for V1ThenV2 {
        fn wire_mode(&self) -> WireMode {
            if self.attempt.get() < self.switch_at { WireMode::V1Direct } else { WireMode::V2Broker }
        }
        fn before_try(&self) {
            self.attempt.set(self.attempt.get() + 1);
        }
        fn connect_v2(&self, refusal: &'static str) -> Result<Box<dyn GuestStream>, ConnectError> {
            if self.wire_mode() != WireMode::V2Broker {
                self.stdin_reads_during_v1.store(self.reads_ref.load(Ordering::SeqCst), Ordering::SeqCst);
                return Err(ConnectError { error: ExecError::AgentUnreachable, message: refusal.into() });
            }
            self.connect()
        }
        fn connect(&self) -> Result<Box<dyn GuestStream>, ConnectError> {
            let (ours, mut theirs) = UnixStream::pair()?;
            if self.wire_mode() == WireMode::V1Direct {
                self.stdin_reads_during_v1.store(self.reads_ref.load(Ordering::SeqCst), Ordering::SeqCst);
                let v1_bytes = self.v1_bytes.clone();
                self.peers.borrow_mut().push(thread::spawn(move || {
                    let mut got = Vec::new();
                    let _ = theirs.read_to_end(&mut got);
                    v1_bytes.lock().unwrap().extend_from_slice(&got);
                }));
            } else {
                let v2_opens = self.v2_opens.clone();
                let v2_stdin = self.v2_stdin.clone();
                self.peers.borrow_mut().push(thread::spawn(move || {
                    let mut client = MockV2BrokerEnd::from_stream(theirs);
                    client.handshake_hello(&["exec", FEATURE_EXEC_STDIN]);
                    let open = client.read_open();
                    assert!(matches!(open, OpenRequestV2::Exec { stdin: true, .. }));
                    v2_opens.fetch_add(1, Ordering::SeqCst);
                    let mut got = Vec::new();
                    loop {
                        let frame = client.next();
                        assert_eq!(frame.kind, FrameType::Data);
                        if frame.payload.is_empty() {
                            break;
                        }
                        got.extend_from_slice(&frame.payload);
                    }
                    *v2_stdin.lock().unwrap() = got;
                    let res = ExecResultPayload { exit_code: Some(0), ..Default::default() };
                    client.send(FrameType::Result, &encode_exec_result_v2(&res).unwrap());
                }));
            }
            Ok(Box::new(ours))
        }
    }

    // 1. Try 1 connects on V1Direct (TCP/SSH reachable before agent.sock), try 2 switches to V2Broker.
    let reads = Arc::new(AtomicUsize::new(0));
    let connector = V1ThenV2 {
        attempt: Cell::new(0),
        switch_at: 2,
        v1_bytes: Arc::default(),
        v2_opens: Arc::default(),
        v2_stdin: Arc::default(),
        stdin_reads_during_v1: Arc::default(),
        reads_ref: reads.clone(),
        peers: RefCell::default(),
    };
    let payload = b"from-v1-wait-to-v2".to_vec();
    let res = run_exec_with_stdin(
        &connector,
        command("cat", &[]),
        StdinSource::Stream(Box::new(CountingReader {
            bytes: payload.clone(),
            pos: 0,
            reads: reads.clone(),
        })),
        Output::Kept { limit: 1024 },
        &waiting(Duration::from_secs(10)),
    );
    for peer in connector.peers.into_inner() {
        peer.join().unwrap();
    }
    assert_eq!((res.exit_code(), res.error()), (Some(0), None), "{res:?}");
    assert!(connector.v1_bytes.lock().unwrap().is_empty(), "v1 stream must receive zero bytes");
    assert_eq!(connector.stdin_reads_during_v1.load(Ordering::SeqCst), 0, "no stdin read during v1 try");
    assert_eq!(connector.v2_opens.load(Ordering::SeqCst), 1, "exactly one OPEN sent on v2");
    assert_eq!(*connector.v2_stdin.lock().unwrap(), payload);

    // 2. If wait expires while only V1Direct is ever present, returns documented StartFailed(NO_STDIN_SOCKET).
    let reads2 = Arc::new(AtomicUsize::new(0));
    let stay_v1 = V1ThenV2 {
        attempt: Cell::new(0),
        switch_at: 999,
        v1_bytes: Arc::default(),
        v2_opens: Arc::default(),
        v2_stdin: Arc::default(),
        stdin_reads_during_v1: Arc::default(),
        reads_ref: reads2.clone(),
        peers: RefCell::default(),
    };
    let res = run_exec_with_stdin(
        &stay_v1,
        command("cat", &[]),
        StdinSource::Stream(Box::new(CountingReader {
            bytes: b"never-read".to_vec(),
            pos: 0,
            reads: reads2.clone(),
        })),
        Output::Kept { limit: 1024 },
        &waiting(Duration::from_millis(200)),
    );
    for peer in stay_v1.peers.into_inner() {
        peer.join().unwrap();
    }
    assert_eq!((res.error(), res.message.as_deref()), (Some(ExecError::StartFailed), Some(NO_STDIN_SOCKET)));
    assert_eq!(reads2.load(Ordering::SeqCst), 0);
}

#[test]
fn wait_never_retries_after_output_even_on_contradictory_retryable_result_errors() {
    for contradictory in
        [ExecError::NoDesktopSession, ExecError::VmNotRunning, ExecError::AgentUnreachable, ExecError::Busy]
    {
        struct ContradictoryGuest {
            error: ExecError,
            opens: Arc<AtomicUsize>,
            peers: RefCell<Vec<JoinHandle<()>>>,
        }
        impl GuestConnector for ContradictoryGuest {
            fn connect(&self) -> Result<Box<dyn GuestStream>, ConnectError> {
                let (ours, theirs) = UnixStream::pair()?;
                let opens = self.opens.clone();
                let err = self.error;
                self.peers.borrow_mut().push(thread::spawn(move || {
                    let mut client = MockV2BrokerEnd::from_stream(theirs);
                    client.handshake_hello(&["exec", FEATURE_EXEC_STDIN]);
                    let _open = client.read_open();
                    opens.fetch_add(1, Ordering::SeqCst);
                    client.send(FrameType::Stdout, b"already-ran");
                    let res = ExecResultPayload { error: Some(err), ..Default::default() };
                    client.send(FrameType::Result, &encode_exec_result_v2(&res).unwrap());
                }));
                Ok(Box::new(ours))
            }
            fn wire_mode(&self) -> WireMode {
                WireMode::V2Broker
            }
            fn may_come(&self, error: ExecError) -> bool {
                is_worth_the_wait(error) || error == ExecError::VmNotRunning
            }
        }
        let guest =
            ContradictoryGuest { error: contradictory, opens: Arc::default(), peers: RefCell::default() };
        let res = run_exec_with_stdin(
            &guest,
            command("echo", &[]),
            StdinSource::Bytes(Arc::from(&b"hi"[..])),
            Output::Kept { limit: 1024 },
            &waiting(Duration::from_secs(5)),
        );
        for peer in guest.peers.into_inner() {
            peer.join().unwrap();
        }
        assert_eq!(res.error(), Some(ExecError::ConnectionLost), "{contradictory:?}: {res:?}");
        assert_eq!(res.stdout, "already-ran");
        assert_eq!(guest.opens.load(Ordering::SeqCst), 1, "must never re-execute after output");
    }
}

/// `--wait` retries on `busy` without losing any bytes from a live stdin stream.
#[test]
fn wait_retries_busy_with_live_stdin_without_losing_input() {
    struct BusyThenOk {
        attempts: AtomicUsize,
        received: Arc<std::sync::Mutex<Vec<u8>>>,
        peers: RefCell<Vec<JoinHandle<()>>>,
    }
    impl GuestConnector for BusyThenOk {
        fn connect(&self) -> Result<Box<dyn GuestStream>, ConnectError> {
            let n = self.attempts.fetch_add(1, Ordering::AcqRel);
            let (ours, theirs) = UnixStream::pair()?;
            let received = self.received.clone();
            self.peers.borrow_mut().push(thread::spawn(move || {
                let mut client = MockV2BrokerEnd::from_stream(theirs);
                client.handshake_hello(&["exec", FEATURE_EXEC_STDIN]);
                let open = client.read_open();
                assert!(matches!(open, OpenRequestV2::Exec { stdin: true, .. }));
                if n < 2 {
                    // Simulate both an immediate busy refusal (try 0) and a slightly delayed one (try 1)
                    // where the client may have already pulled initial chunks into the replay buffer.
                    if n == 1 {
                        thread::sleep(Duration::from_millis(20));
                    }
                    let busy = ExecResultPayload { error: Some(ExecError::Busy), ..Default::default() };
                    client.send(FrameType::Result, &encode_exec_result_v2(&busy).unwrap());
                    return;
                }
                let mut got = Vec::new();
                loop {
                    let frame = client.next();
                    assert_eq!(frame.kind, FrameType::Data);
                    if frame.payload.is_empty() {
                        break;
                    }
                    got.extend_from_slice(&frame.payload);
                }
                *received.lock().unwrap() = got;
                let ok = ExecResultPayload { exit_code: Some(0), ..Default::default() };
                client.send(FrameType::Result, &encode_exec_result_v2(&ok).unwrap());
            }));
            Ok(Box::new(ours))
        }
        fn wire_mode(&self) -> WireMode {
            WireMode::V2Broker
        }
        fn may_come(&self, error: ExecError) -> bool {
            is_worth_the_wait(error)
        }
    }

    let payload: Vec<u8> = (0..(150 * 1024)).map(|i| (i % 251) as u8).collect();
    let connector =
        BusyThenOk { attempts: AtomicUsize::new(0), received: Arc::default(), peers: RefCell::default() };
    let res = run_exec_with_stdin(
        &connector,
        command("cat", &[]),
        StdinSource::Stream(Box::new(std::io::Cursor::new(payload.clone()))),
        Output::Kept { limit: 1024 },
        &waiting(Duration::from_secs(10)),
    );
    for peer in connector.peers.into_inner() {
        peer.join().unwrap();
    }
    assert_eq!((res.exit_code(), res.error()), (Some(0), None), "{res:?}");
    assert_eq!(connector.attempts.load(Ordering::Acquire), 3);
    assert_eq!(*connector.received.lock().unwrap(), payload);
}
