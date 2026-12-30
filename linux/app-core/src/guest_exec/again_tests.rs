//! A guest's agent that makes way for another one, as in an update of the guest's tools. Whoever runs a command
//! or copies a file meanwhile waits for the next one, and hears of nothing.

use super::agent_sock::AgentSockConnector;
use super::copy::{run_cp_get, run_cp_put};
use super::copy_mcp::{CopyLimits, LimitedCopy, run_cp_put_opened};
use super::tests::{command, quick};
use super::v2_client_tests::{MockV2BrokerEnd, fail_all_json};
use super::{CpOptions, ExecOptions, GuestPathStyle, OpenedLocalSource, Output, run_exec};
use crate::testing::Scratch;
use guesthouse_guest_exec::v2::{
    DEFAULT_INITIAL_WINDOW, FEATURE_EXEC_UNPRIVILEGED, HelloV2, OpenRequestV2, encode_exec_result_v2,
};
use guesthouse_guest_exec::{ExecError, ExecOpen, ExecResultPayload, Frame, FrameType};
use std::fs::{self, File};
use std::io::{ErrorKind, Read};
use std::os::unix::net::UnixListener;
use std::path::Path;
use std::sync::atomic::Ordering;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const FILE: &[u8] = b"all of the file";

/// A broker that says of its first `refused` requests that nothing was started, and serves the next one. Gives
/// what came of a file.
fn broker(socket: &Path, refused: usize) -> JoinHandle<Vec<u8>> {
    let listener = UnixListener::bind(socket).unwrap();
    thread::spawn(move || {
        for number in 0..=refused {
            let mut client = MockV2BrokerEnd::from_stream(listener.accept().unwrap().0);
            let open = client.read_open();
            let mut file = Vec::new();
            if matches!(open, OpenRequestV2::CpIn { .. }) {
                while let Some(data) = client.try_next().filter(|data| !data.payload.is_empty()) {
                    file.extend(data.payload);
                }
            }
            if number < refused {
                client.send(FrameType::Result, &fail_all_json());
                client.close_immediately();
                continue;
            }
            match open {
                OpenRequestV2::Exec { .. } => {
                    client.send(FrameType::Stdout, b"ran");
                    client.send(FrameType::Result, br#"{"exit_code":0}"#);
                }
                OpenRequestV2::CpOut { .. } => {
                    client.send(FrameType::Data, FILE);
                    client.send(FrameType::Data, b"");
                    client.send(
                        FrameType::Result,
                        format!(r#"{{"files":1,"bytes":{}}}"#, FILE.len()).as_bytes(),
                    );
                }
                OpenRequestV2::CpIn { .. } => {
                    client.send(
                        FrameType::Result,
                        format!(r#"{{"files":1,"bytes":{}}}"#, file.len()).as_bytes(),
                    );
                }
            }
            return file;
        }
        unreachable!("the last one is served")
    })
}

fn connector(socket: &Path) -> AgentSockConnector {
    AgentSockConnector::for_socket(socket.to_owned(), GuestPathStyle::Windows)
}

fn copying() -> CpOptions {
    CpOptions { timing: quick().timing, ..CpOptions::default() }
}

#[test]
fn a_request_goes_to_the_next_agent_when_nothing_was_started() {
    let scratch = Scratch::new();
    let socket = scratch.path("agent.sock");
    let next = |refused| {
        let _ = fs::remove_file(&socket);
        broker(&socket, refused)
    };
    let there = next(2);
    let ran = run_exec(&connector(&socket), command("a", &[]), Output::Kept { limit: 1024 }, &quick());
    assert_eq!((ran.error(), ran.exit_code(), ran.stdout.as_str()), (None, Some(0), "ran"), "{ran:?}");
    there.join().unwrap();

    let there = next(1);
    let out = scratch.path("out");
    let copied = run_cp_get(&connector(&socket), "a", out.to_str().unwrap(), &copying());
    assert_eq!(copied.error, None, "{copied:?}");
    assert_eq!(fs::read(&out).unwrap(), FILE);
    there.join().unwrap();

    // Each try sends the whole file.
    let there = next(1);
    let source = scratch.write("in", FILE);
    let copied = run_cp_put(&connector(&socket), source.to_str().unwrap(), "C:\\in", &copying());
    assert_eq!(copied.error, None, "{copied:?}");
    assert_eq!(there.join().unwrap(), FILE);

    let there = next(1);
    let opened = OpenedLocalSource {
        file: File::open(&source).unwrap(),
        size: FILE.len() as u64,
        basename: "in".into(),
    };
    let limits = CopyLimits { max_bytes: 1024, timeout: Duration::from_secs(20) };
    let copied = run_cp_put_opened(&connector(&socket), opened, "C:\\in", limits, &copying());
    assert!(matches!(&copied, LimitedCopy::Ended(result) if result.error.is_none()), "{copied:?}");
    assert_eq!(there.join().unwrap(), FILE);
}

/// Answers the next client's question with what this guest promises, and gives what the client says to that.
pub(super) fn promise(listener: &UnixListener, features: &[&str]) -> (MockV2BrokerEnd, Option<Frame>) {
    let mut stream = listener.accept().unwrap().0;
    let mut header = [0; 9];
    stream.read_exact(&mut header).unwrap();
    let length = u32::from_le_bytes(header[..4].try_into().unwrap());
    stream.read_exact(&mut vec![0; length as usize]).unwrap();
    assert_eq!((header[4], &header[5..]), (FrameType::Hello as u8, &[0; 4][..]), "it has to ask first");
    let mut client = MockV2BrokerEnd::from_stream(stream);
    let mut hello = HelloV2::new(1, DEFAULT_INITIAL_WINDOW);
    hello.features = features.iter().map(|&feature| feature.into()).collect();
    client.send_on(FrameType::Hello, 0, &hello.encode().unwrap());
    let said = client.try_next();
    (client, said)
}

#[test]
fn each_agent_is_asked_anew_for_its_promise_and_a_refusal_is_final() {
    let scratch = Scratch::new();
    let socket = scratch.path("agent.sock");
    for next_promises in [true, false] {
        let _ = fs::remove_file(&socket);
        let listener = UnixListener::bind(&socket).unwrap();
        let guests = thread::spawn(move || {
            let (mut client, open) = promise(&listener, &[FEATURE_EXEC_UNPRIVILEGED]);
            assert_eq!(open.unwrap().kind, FrameType::Open);
            client.send(FrameType::Result, &fail_all_json());
            client.close_immediately();
            let features: &[&str] = if next_promises { &[FEATURE_EXEC_UNPRIVILEGED] } else { &[] };
            let (mut client, open) = promise(&listener, features);
            assert_eq!(open.map(|open| open.kind), next_promises.then_some(FrameType::Open));
            if next_promises {
                client.send(FrameType::Result, br#"{"exit_code":0}"#);
            }
            assert_nobody_comes(&listener);
        });
        let open = ExecOpen { unprivileged: true, ..command("a", &[]) };
        let ran = run_exec(&connector(&socket), open, Output::Kept { limit: 1024 }, &quick());
        guests.join().unwrap();
        let wanted = (!next_promises).then_some(ExecError::PermissionDenied);
        assert_eq!(ran.error(), wanted, "{ran:?}");
    }
}

#[test]
fn what_a_guest_that_is_there_refuses_is_not_asked_again() {
    let scratch = Scratch::new();
    let socket = scratch.path("agent.sock");
    for why in [ExecError::StartFailed, ExecError::NoDesktopSession, ExecError::PermissionDenied] {
        let _ = fs::remove_file(&socket);
        let listener = UnixListener::bind(&socket).unwrap();
        let guest = thread::spawn(move || {
            let mut client = MockV2BrokerEnd::from_stream(listener.accept().unwrap().0);
            client.read_open();
            let said = ExecResultPayload { error: Some(why), ..ExecResultPayload::default() };
            client.send(FrameType::Result, &encode_exec_result_v2(&said).unwrap());
            assert_nobody_comes(&listener);
        });
        let ran = run_exec(&connector(&socket), command("a", &[]), Output::Kept { limit: 1024 }, &quick());
        guest.join().unwrap();
        assert_eq!(ran.error(), Some(why), "{ran:?}");
    }
}

/// For longer than the client would wait before its next try.
fn assert_nobody_comes(listener: &UnixListener) {
    thread::sleep(Duration::from_millis(500));
    listener.set_nonblocking(true).unwrap();
    assert_eq!(listener.accept().unwrap_err().kind(), ErrorKind::WouldBlock, "it was asked again");
}

/// A broker that ends doesn't take those who connected a moment before, and the kernel resets them.
#[test]
fn a_request_that_the_broker_never_read_was_not_begun() {
    let scratch = Scratch::new();
    let socket = scratch.path("agent.sock");
    let source = scratch.write("in", FILE);
    for (is_copy, unprivileged) in [(false, false), (false, true), (true, false)] {
        let _ = fs::remove_file(&socket);
        let gone = UnixListener::bind(&socket).unwrap();
        let ends = thread::spawn(move || {
            thread::sleep(Duration::from_millis(300));
            drop(gone);
        });
        // It would be asked again until then, and says of the last try that it was over before it began. After a
        // reset that said less it would have come back at once, with that.
        let options = copying();
        let stop = options.cancel.clone();
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(600));
            stop.store(true, Ordering::Release);
        });
        let connector = connector(&socket).with_cancel(options.cancel.clone());
        let (error, message) = if is_copy {
            let copied = run_cp_put(&connector, source.to_str().unwrap(), "C:\\in", &options);
            (copied.error, copied.message)
        } else {
            let options =
                ExecOptions { cancel: options.cancel, timing: options.timing, ..ExecOptions::default() };
            let open = ExecOpen { unprivileged, ..command("a", &[]) };
            let ran = run_exec(&connector, open, Output::Kept { limit: 1024 }, &options);
            (ran.error(), ran.message)
        };
        ends.join().unwrap();
        assert_eq!((error, message.as_deref()), (Some(ExecError::Cancelled), Some("Nothing was started.")));
    }
}

#[test]
fn one_that_never_had_a_broker_is_not_waited_for() {
    let scratch = Scratch::new();
    let begun = Instant::now();
    let nowhere = connector(&scratch.path("agent.sock"));
    let ran = run_exec(&nowhere, command("a", &[]), Output::Kept { limit: 1024 }, &quick());
    assert_eq!(ran.error(), Some(ExecError::AgentUnreachable));
    assert!(begun.elapsed() < Duration::from_millis(200), "{:?}", begun.elapsed());
}
