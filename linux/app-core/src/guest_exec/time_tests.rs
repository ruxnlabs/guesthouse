//! The time of a command, which counts from when it is asked for: the way to the guest, its agent's word and each
//! wait for the next agent are part of it.

use super::again_tests::promise;
use super::agent_sock::AgentSockConnector;
use super::connect::{ConnectError, GuestConnector, GuestPathStyle, GuestStream, WireMode};
use super::tests::{command, quick};
use super::v2_client_tests::{MockV2BrokerEnd, fail_all_json};
use super::{ExecOptions, Output, run_exec};
use crate::testing::Scratch;
use guesthouse_guest_exec::v2::{FEATURE_EXEC_UNPRIVILEGED, OpenRequestV2};
use guesthouse_guest_exec::{ExecError, ExecOpen, ExecResult, FrameType};
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant};

/// A way to the guest that takes this long, and the other end of it.
struct Slow {
    takes: Duration,
    mode: WireMode,
    far: Mutex<Option<UnixStream>>,
}

impl GuestConnector for Slow {
    fn connect(&self) -> Result<Box<dyn GuestStream>, ConnectError> {
        thread::sleep(self.takes);
        let (near, far) = UnixStream::pair()?;
        *self.far.lock().unwrap() = Some(far);
        Ok(Box::new(near))
    }

    fn connect_unprivileged(&self) -> Result<Box<dyn GuestStream>, ConnectError> {
        self.connect()
    }

    fn wire_mode(&self) -> WireMode {
        self.mode
    }
}

/// Runs a command that has `timeout_ms`, with a client that would wait far longer for the agent's word.
fn run(connector: &dyn GuestConnector, open: ExecOpen, timeout_ms: u64) -> (ExecResult, Duration) {
    let mut options: ExecOptions = quick();
    options.timing.hello = Duration::from_secs(3);
    let begun = Instant::now();
    let open = ExecOpen { timeout_ms: Some(timeout_ms), ..open };
    (run_exec(connector, open, Output::Kept { limit: 1024 }, &options), begun.elapsed())
}

fn assert_time_was_up_before_it_began(result: &ExecResult) {
    assert_eq!(result.error(), Some(ExecError::Timeout), "{result:?}");
    assert!(result.message.as_deref().unwrap().contains("Nothing was started"), "{result:?}");
    assert_eq!((result.exit_code(), result.duration_ms), (None, 0), "{result:?}");
}

#[test]
fn nothing_is_sent_once_the_time_is_up() {
    let unprivileged = || ExecOpen { unprivileged: true, ..command("a", &[]) };
    let at_once = Duration::ZERO;
    let slow = Duration::from_millis(80);
    // The way takes too long, or the other end never says what it can do.
    for (takes, mode, open, timeout_ms) in [
        (slow, WireMode::V2Broker, command("a", &[]), 40),
        (slow, WireMode::V2Broker, unprivileged(), 40),
        (slow, WireMode::V1Direct, command("a", &[]), 40),
        (at_once, WireMode::V2Broker, unprivileged(), 200),
        (at_once, WireMode::V1Direct, command("a", &[]), 200),
    ] {
        let connector = Slow { takes, mode, far: Mutex::default() };
        let (result, took) = run(&connector, open, timeout_ms);
        assert_time_was_up_before_it_began(&result);
        assert!(took < Duration::from_secs(1), "{mode:?}: {took:?}");
        // Whatever came of it, no OPEN did.
        let far = connector.far.lock().unwrap().take().unwrap();
        far.set_read_timeout(Some(Duration::from_millis(50))).unwrap();
        let mut said = Vec::new();
        let _ = std::io::Read::read_to_end(&mut &far, &mut said);
        assert!(said.is_empty() || said[4] == FrameType::Hello as u8, "{mode:?}: {said:?}");
        assert!(!said.windows(7).any(|word| word == b"\"exec\":" || word == b"command"), "{mode:?}");
    }
}

/// An agent on its way out says `refused` times that nothing was started, and the next one is sent the command.
/// Gives the time that each of them was told.
fn agents(listener: &UnixListener, refused: usize, last: impl FnOnce(&mut MockV2BrokerEnd)) -> Vec<u64> {
    let mut told = Vec::new();
    for number in 0..=refused {
        let mut client = MockV2BrokerEnd::from_stream(listener.accept().unwrap().0);
        let OpenRequestV2::Exec { timeout_ms, .. } = client.read_open() else { panic!() };
        told.push(timeout_ms.unwrap());
        if number < refused {
            client.send(FrameType::Result, &fail_all_json());
            client.close_immediately();
        } else {
            last(&mut client);
            break;
        }
    }
    told
}

#[test]
fn a_later_agent_is_told_what_is_left_of_the_time() {
    let scratch = Scratch::new();
    let socket = scratch.path("agent.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let guests = thread::spawn(move || {
        agents(&listener, 2, |client| client.send(FrameType::Result, br#"{"exit_code":0}"#))
    });
    let connector = AgentSockConnector::for_socket(socket, GuestPathStyle::Posix);
    let (result, _) = run(&connector, command("a", &[]), 20_000);
    assert_eq!(result.error(), None, "{result:?}");
    let told = guests.join().unwrap();
    // A quarter of a second lies between two tries.
    assert!(told[0] <= 20_000 && told[0] > 15_000, "{told:?}");
    assert!(told[1] <= told[0] - 250 && told[2] <= told[1] - 250, "{told:?}");
}

#[test]
fn a_guest_that_says_nothing_has_no_more_time_after_a_wait() {
    let scratch = Scratch::new();
    let socket = scratch.path("agent.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    // The wait takes a second of the command's two.
    let guests = thread::spawn(move || agents(&listener, 4, |client| while client.try_next().is_some() {}));
    let connector = AgentSockConnector::for_socket(socket, GuestPathStyle::Posix);
    let (result, took) = run(&connector, command("a", &[]), 2_000);
    assert_eq!(result.error(), Some(ExecError::Timeout), "{result:?}");
    assert!(!result.message.unwrap().contains("Nothing was started"));
    assert!(took >= Duration::from_secs(2) && took < Duration::from_millis(2_800), "{took:?}");
    guests.join().unwrap();
}

#[test]
fn a_command_without_admin_rights_is_told_what_the_question_left() {
    let scratch = Scratch::new();
    let socket = scratch.path("agent.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let guest = thread::spawn(move || {
        thread::sleep(Duration::from_millis(100));
        let (mut client, open) = promise(&listener, &[FEATURE_EXEC_UNPRIVILEGED]);
        client.send(FrameType::Result, br#"{"exit_code":0}"#);
        let OpenRequestV2::Exec { timeout_ms, .. } = serde_json::from_slice(&open.unwrap().payload).unwrap()
        else {
            panic!()
        };
        timeout_ms.unwrap()
    });
    let connector = AgentSockConnector::for_socket(socket, GuestPathStyle::Posix);
    let open = ExecOpen { unprivileged: true, ..command("a", &[]) };
    let (result, _) = run(&connector, open, 20_000);
    assert_eq!(result.error(), None, "{result:?}");
    let told = guest.join().unwrap();
    assert!(told <= 19_900 && told > 15_000, "{told}");
}
