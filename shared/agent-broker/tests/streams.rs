//! What the broker does with a stream from its client's first frame to its end.

#![cfg(unix)]

mod support;

use guesthouse_agent_broker::BrokerConfig;
use guesthouse_agent_proto::{
    CLIENT_STREAM_ID, DEFAULT_MAX_STREAMS, ExecError, ExecResult, FailureReason, Frame, FrameType,
    MAX_PAYLOAD, OpenRequest, STREAM_CONTROL, write_frame,
};
use std::io::ErrorKind;
use std::io::Write;
use std::os::unix::net::UnixStream;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use support::{End, PATIENCE, QUIET, WINDOW, cp_in, exec, start, start_with, temp_socket};

/// Sends DATA until nobody takes any for a while, and says how many bytes went out.
fn send_until_stuck(client: &mut End, most: usize) -> usize {
    client.0.set_write_timeout(Some(QUIET)).unwrap();
    let mut frame = Vec::new();
    write_frame(&mut frame, &Frame::new(FrameType::Data, CLIENT_STREAM_ID, vec![7; MAX_PAYLOAD])).unwrap();
    let (mut sent, mut left) = (0, &frame[..]);
    while sent < most {
        match client.0.write(left) {
            Ok(written) => {
                sent += written;
                left = &left[written..];
                if left.is_empty() {
                    left = &frame;
                }
            }
            Err(error) if error.kind() == ErrorKind::WouldBlock => break,
            Err(error) => panic!("after {sent} bytes: {error}"),
        }
    }
    sent
}

#[test]
fn a_client_is_read_no_faster_than_the_guest_takes_its_file() {
    let (broker, mut guest) = start("slow-guest");
    let mut client = End::asking(&broker, &cp_in());
    let copy = guest.next_open();
    // All the credit the guest has given is its window.
    let most = 64 * 1024 * 1024;
    let sent = send_until_stuck(&mut client, most);
    assert!(sent < 8 * WINDOW, "the broker took {sent} bytes that the guest has no room for");

    // The others don't notice.
    let mut other = End::asking(&broker, &exec());
    let command = loop {
        let frame = guest.next();
        if frame.frame_type == FrameType::Open {
            break frame.stream_id;
        }
        assert_eq!((frame.frame_type, frame.stream_id), (FrameType::Data, copy));
    };
    guest.finish(command);
    assert_eq!(other.result()["exit_code"], 0);

    // And it goes on with the guest's credit.
    guest.write(&Frame::credit(copy, WINDOW as u32));
    assert!(send_until_stuck(&mut client, most) > 0);
    broker.shutdown();
}

#[test]
fn a_client_that_leaves_while_the_guest_is_slow_is_cancelled_at_once() {
    let (broker, mut guest) = start("slow-leaver");
    let mut client = End::asking(&broker, &cp_in());
    let copy = guest.next_open();
    send_until_stuck(&mut client, 16 * WINDOW);
    assert_eq!(guest.until_quiet().len(), WINDOW / MAX_PAYLOAD);
    let left = Instant::now();
    drop(client);
    let cancel = guest.next();
    assert_eq!((cancel.frame_type, cancel.stream_id), (FrameType::Cancel, copy));
    assert!(left.elapsed() < Duration::from_secs(2), "it took {:?}", left.elapsed());
    broker.shutdown();
}

/// The biggest frames there can be, of a file with a block of each number, and its end.
fn file(blocks: u8) -> Vec<Frame> {
    let block = |number| Frame::new(FrameType::Data, CLIENT_STREAM_ID, vec![number; MAX_PAYLOAD]);
    (0..blocks).map(block).chain([Frame::data_eof(CLIENT_STREAM_ID)]).collect()
}

/// Sends all of it while the guest reads. How much fits in between is not for a test to say.
fn send_all(client: &End, frames: Vec<Frame>) -> JoinHandle<()> {
    let mut client = End::new(client.0.try_clone().unwrap());
    thread::spawn(move || frames.iter().for_each(|frame| client.write(frame)))
}

#[test]
fn a_cancel_waits_for_none_of_its_own_streams_data() {
    let (broker, mut guest) = start("cancel-first");
    // Four go to the guest, three wait in the broker and the last ones where nobody has read them yet.
    for blocks in [5, 7, 9] {
        let mut client = End::asking(&broker, &cp_in());
        let copy = guest.next_open();
        let sending = send_all(&client, file(blocks));
        assert_eq!(guest.until_quiet().len(), WINDOW / MAX_PAYLOAD);
        sending.join().unwrap();
        let asked = Instant::now();
        client.write(&Frame::cancel(CLIENT_STREAM_ID));
        let cancel = guest.next();
        assert_eq!((cancel.frame_type, cancel.stream_id), (FrameType::Cancel, copy));
        assert!(asked.elapsed() < Duration::from_secs(1), "with {blocks} it took {:?}", asked.elapsed());
        assert!(client.is_over());
        assert_eq!(guest.until_quiet(), []);
    }
    broker.shutdown();
}

#[test]
fn a_file_that_waits_for_a_slow_guest_comes_whole_and_in_order() {
    const BLOCKS: u8 = 9;
    let (broker, mut guest) = start("slow-file");
    let client = End::asking(&broker, &cp_in());
    let copy = guest.next_open();
    let sending = send_all(&client, file(BLOCKS));
    let mut blocks = guest.frames_until_quiet();
    while !blocks.last().unwrap().is_eof() {
        // Long enough for the broker to have looked at what comes next.
        thread::sleep(QUIET);
        guest.write(&Frame::credit(copy, MAX_PAYLOAD as u32));
        blocks.push(guest.next());
        if blocks.len() == usize::from(BLOCKS) {
            blocks.push(guest.next());
        }
    }
    sending.join().unwrap();
    assert!(blocks.into_iter().map(|frame| frame.with_stream_id(CLIENT_STREAM_ID)).eq(file(BLOCKS)));
    broker.shutdown();
}

#[test]
fn a_waiting_client_that_leaves_is_noticed_while_another_is_busy() {
    let (broker, mut guest) = start("busy");
    let mut client = End::asking(&broker, &cp_in());
    let copy = guest.next_open();
    send_until_stuck(&mut client, 16 * WINDOW);
    guest.until_quiet();
    let mut busy = End::asking(&broker, &cp_in());
    let other = guest.next_open();
    let sender = thread::spawn(move || {
        let data = Frame::new(FrameType::Data, CLIENT_STREAM_ID, vec![7; 1024]);
        while write_frame(&mut busy.0, &data).is_ok() {}
    });
    drop(client);
    let left = Instant::now();
    loop {
        let frame = guest.next();
        if frame.frame_type == FrameType::Cancel {
            assert_eq!(frame.stream_id, copy);
            break;
        }
        assert_eq!((frame.frame_type, frame.stream_id), (FrameType::Data, other));
        guest.write(&Frame::credit(other, 1024));
        assert!(left.elapsed() < Duration::from_secs(2), "nobody noticed");
    }
    broker.shutdown();
    sender.join().unwrap();
}

#[test]
fn nothing_of_a_client_goes_to_the_guest_after_its_result() {
    let (broker, mut guest) = start("early-result");
    let mut client = End::asking(&broker, &cp_in());
    let copy = guest.next_open();
    guest.finish(copy);
    assert_eq!(client.result()["exit_code"], 0);
    // It has nothing more to say to this client, so there is no use in going on.
    if let Err(err) = client.0.set_write_timeout(Some(PATIENCE))
        && !(cfg!(target_os = "macos") && err.kind() == ErrorKind::InvalidInput)
    {
        panic!("set_write_timeout: {err}");
    }
    let data = Frame::new(FrameType::Data, CLIENT_STREAM_ID, vec![7; MAX_PAYLOAD]);
    let refused = (0..64).any(|_| write_frame(&mut client.0, &data).is_err());
    assert_eq!(guest.until_quiet(), [], "the guest gets more of a stream that is over");
    assert!(refused, "the client can go on sending");
    assert!(client.is_over());
    broker.shutdown();
}

#[test]
fn a_client_that_reads_its_output_late_makes_no_credit_for_a_stream_that_is_over() {
    let (broker, mut guest) = start("late-credit");
    let mut client = End::asking(&broker, &exec());
    let command = guest.next_open();
    // More than the client's socket holds, so some of it is still in the broker.
    for _ in 0..WINDOW / 1024 {
        guest.send(FrameType::Stdout, command, &[b'x'; 1024]);
    }
    let early: u32 = guest.frames_until_quiet().iter().map(|frame| frame.credit_bytes().unwrap()).sum();
    assert!((early as usize) < WINDOW, "the client's socket has room for all of it");
    guest.finish(command);
    thread::sleep(QUIET);
    let said = client.until_quiet();
    assert_eq!(said.iter().filter(|(kind, _)| *kind == FrameType::Stdout).count(), WINDOW / 1024);
    assert_eq!(said.last().unwrap().0, FrameType::Result);
    assert_eq!(guest.until_quiet(), []);
    broker.shutdown();
}

#[test]
fn streams_open_at_the_guest_in_the_order_of_their_numbers() {
    let (broker, mut guest) = start("order");
    let mut clients: Vec<_> = (0..8).map(|_| End::client(&broker)).collect();
    thread::sleep(QUIET);
    // The last to connect asks first.
    let mut numbers = Vec::new();
    for client in clients.iter_mut().rev() {
        client.open(&exec());
        numbers.push(guest.next_open());
    }
    assert!(numbers.is_sorted(), "{numbers:?}");
    broker.shutdown();
}

#[test]
fn the_guest_never_hears_of_a_client_that_left_before_it_asked() {
    let (broker, mut guest) = start("no-open");
    drop(End::client(&broker));
    let mut hasty = End::client(&broker);
    hasty.write(&Frame::cancel(CLIENT_STREAM_ID));
    assert!(hasty.is_over());
    assert_eq!(guest.until_quiet(), []);
    broker.shutdown();
}

#[test]
fn a_second_open_ends_its_own_stream_and_no_other() {
    let (broker, mut guest) = start("two-opens");
    let mut other = End::asking(&broker, &exec());
    let kept = guest.next_open();
    let mut client = End::asking(&broker, &exec());
    let twice = guest.next_open();
    client.open(&exec());
    let cancel = guest.next();
    assert_eq!((cancel.frame_type, cancel.stream_id), (FrameType::Cancel, twice));
    assert!(client.is_over());
    guest.finish(kept);
    assert_eq!(other.result()["exit_code"], 0);
    broker.shutdown();
}

#[test]
fn only_what_the_guest_never_heard_of_is_safe_to_try_again() {
    let (broker, mut guest) = start("lost");
    // This one's file fills the guest's socket, so nothing further gets out.
    let mut copy = End::asking(&broker, &cp_in());
    let stream = guest.next_open();
    guest.write(&Frame::credit(stream, 64 * 1024 * 1024));
    send_until_stuck(&mut copy, 64 * 1024 * 1024);
    let mut waiting = End::asking(&broker, &exec());
    let mut silent = End::client(&broker);
    thread::sleep(QUIET);
    drop(guest);

    let lost = copy.result();
    assert_eq!((&lost["error"], &lost["reason"]), (&"start_failed".into(), &"connection_lost".into()));
    for never_started in [&mut waiting, &mut silent] {
        let result = never_started.result();
        assert_eq!(result["error"], "agent_unreachable");
        assert_eq!(result.get("reason"), None);
    }
    broker.shutdown();
}

/// A command whose OPEN is nearly as long as one can be.
fn long_command(number: usize) -> OpenRequest {
    let OpenRequest::Exec { mut argv, cwd, env, admin, unprivileged, desktop, stdin, timeout_ms, lens } =
        exec()
    else {
        unreachable!()
    };
    argv.extend([number.to_string(), "x".repeat(MAX_PAYLOAD - 256)]);
    OpenRequest::Exec { argv, cwd, env, admin, unprivileged, desktop, stdin, timeout_ms, lens }
}

#[test]
fn a_command_that_is_safe_to_try_again_never_gets_to_the_guest() {
    const COMMANDS: usize = 12;
    let (broker, mut guest) = start("run-once");
    // This guest reads nothing for now, so one OPEN is halfway to it and the last ones are still in the broker.
    let mut clients: Vec<_> =
        (0..COMMANDS).map(|number| End::asking(&broker, &long_command(number))).collect();
    thread::sleep(QUIET);
    // Its agent is a new one.
    guest.send(FrameType::Hello, STREAM_CONTROL, b"{}");
    let results: Vec<_> = clients.iter_mut().map(End::result).collect();
    let is_safe = |number: &usize| results[*number]["error"] == "agent_unreachable";
    let safe: Vec<_> = (0..COMMANDS).filter(is_safe).collect();
    assert!(!safe.is_empty() && safe.len() < COMMANDS, "{safe:?}");
    for lost in (0..COMMANDS).filter(|number| !is_safe(number)) {
        assert_eq!(results[lost]["reason"], "connection_lost");
    }

    let mut got = Vec::new();
    for open in guest.frames_until_quiet() {
        let OpenRequest::Exec { argv, .. } = open.decode_json().unwrap() else { panic!("no command") };
        got.push(argv[1].parse::<usize>().unwrap());
    }
    assert!(safe.iter().all(|number| !got.contains(number)), "safe are {safe:?}, and the guest got {got:?}");
    assert_eq!(safe.len() + got.len(), COMMANDS);
    broker.shutdown();
}

#[test]
fn whoever_comes_as_the_session_ends_can_tell_that_nothing_was_started() {
    // Clients are only looked for now and then, so with some of these the second one isn't let in yet.
    for _ in 0..8 {
        let (broker, mut guest) = start("as-it-ends");
        let mut lost = End::asking(&broker, &exec());
        let known = guest.next_open();
        let mut queued = End::asking(&broker, &exec());
        guest.send(FrameType::Hello, STREAM_CONTROL, b"{}");
        assert_eq!(lost.result()["reason"], "connection_lost");
        // Nobody is let in any more by the time that anybody hears of the end.
        let late = UnixStream::connect(broker.socket_path());
        assert_eq!(late.unwrap_err().kind(), ErrorKind::ConnectionRefused);

        let result = queued.result();
        let opened: Vec<_> = guest.until_quiet();
        if result["error"] == "agent_unreachable" {
            assert_eq!(opened, [], "beside {known}");
        } else {
            assert_eq!((&result["reason"], opened.len()), (&"connection_lost".into(), 1));
        }
        broker.shutdown();
    }
}

#[test]
fn clients_that_never_ask_for_anything_keep_no_one_out() {
    let (broker, mut guest) = start("silent");
    let _silent: Vec<_> = (0..40).map(|_| End::client(&broker)).collect();
    let mut client = End::asking(&broker, &exec());
    let command = guest.next_open();
    guest.finish(command);
    assert_eq!(client.result()["exit_code"], 0);
    broker.shutdown();
}

#[test]
fn what_a_guest_said_before_it_left_is_heard() {
    const LINES: usize = 2000;
    for _ in 0..20 {
        let (broker, mut guest) = start("leaver");
        let mut client = End::asking(&broker, &exec());
        let command = guest.next_open();
        // The first credit for this finds nobody there any more, while the RESULT is still to be read.
        let mut words = Vec::new();
        for _ in 0..LINES {
            write_frame(&mut words, &Frame::new(FrameType::Stdout, command, b"line\n".to_vec())).unwrap();
        }
        let done = ExecResult { exit_code: Some(0), ..ExecResult::default() };
        write_frame(&mut words, &Frame::json(FrameType::Result, command, &done).unwrap()).unwrap();
        guest.0.write_all(&words).unwrap();
        drop(guest);
        for _ in 0..LINES {
            assert_eq!(client.next().frame_type, FrameType::Stdout);
        }
        assert_eq!(client.result()["exit_code"], 0);
        broker.shutdown();
    }
}

#[test]
fn a_cancelled_stream_forwards_the_guests_result_and_drops_trailing_output() {
    let (broker, mut guest) = start("cancel-result");
    let mut client = End::asking(&broker, &exec());
    let command = guest.next_open();
    client.write(&Frame::cancel(CLIENT_STREAM_ID));
    let cancel = guest.next();
    assert_eq!((cancel.frame_type, cancel.stream_id), (FrameType::Cancel, command));
    guest.send(FrameType::Stdout, command, b"after-cancel");
    guest.send(FrameType::Stderr, command, b"after-cancel-err");
    let cancelled = ExecResult {
        reason: Some(FailureReason::Cancelled),
        message: Some("stopped".into()),
        duration_ms: 7,
        ..ExecResult::failed(ExecError::StartFailed, 7)
    };
    guest.write(&Frame::json(FrameType::Result, command, &cancelled).unwrap());
    let result = client.result();
    assert_eq!(result["reason"], "cancelled");
    assert_eq!(result["message"], "stopped");
    assert_eq!(result["duration_ms"], 7);
    assert!(client.is_over());
    broker.shutdown();
}

#[test]
fn a_cancel_behind_queued_data_still_forwards_the_guests_result() {
    let (broker, mut guest) = start("cancel-data-result");
    let mut client = End::asking(&broker, &cp_in());
    let copy = guest.next_open();
    let sending = send_all(&client, file(9));
    assert_eq!(guest.until_quiet().len(), WINDOW / MAX_PAYLOAD);
    sending.join().unwrap();
    client.write(&Frame::cancel(CLIENT_STREAM_ID));
    let cancel = guest.next();
    assert_eq!((cancel.frame_type, cancel.stream_id), (FrameType::Cancel, copy));
    guest.send(
        FrameType::Result,
        copy,
        br#"{"bytes":0,"error":"cancelled","message":"The copy was cancelled."}"#,
    );
    let result = client.result();
    assert_eq!(result["error"], "cancelled");
    assert_eq!(result["message"], "The copy was cancelled.");
    assert!(client.is_over());
    broker.shutdown();
}

#[test]
fn a_cancelled_stream_whose_open_never_left_reports_nothing_started() {
    let (broker, mut guest) = start("cancel-before-open");
    // Fill the guest socket so the next OPEN remains queued inside the broker.
    let mut copy = End::asking(&broker, &cp_in());
    let stream = guest.next_open();
    guest.write(&Frame::credit(stream, 64 * 1024 * 1024));
    send_until_stuck(&mut copy, 64 * 1024 * 1024);
    let mut waiting = End::asking(&broker, &exec());
    thread::sleep(QUIET);
    waiting.write(&Frame::cancel(CLIENT_STREAM_ID));
    let result = waiting.result();
    assert_eq!(result["error"], "start_failed");
    assert_eq!(result["reason"], "cancelled");
    assert_eq!(result["message"], "Nothing was started.");
    assert!(waiting.is_over());
    drop(guest);
    broker.shutdown();
}

/// An agent that ends refuses the numbers after the last one that it knows, and has room for a few more than there may be
/// streams. So none may be left out for a command that was cancelled before it went out.
#[test]
fn an_agent_that_ends_refuses_all_that_is_on_its_way_whatever_was_cancelled_before_it_went_out() {
    const REFUSED: u32 = DEFAULT_MAX_STREAMS + 2;
    let (broker, mut guest) = start("gaps");
    let mut copy = End::asking(&broker, &cp_in());
    let known = guest.next_open();
    guest.write(&Frame::credit(known, 64 * 1024 * 1024));
    send_until_stuck(&mut copy, 64 * 1024 * 1024);
    for _ in 0..4 {
        let mut hasty = End::asking(&broker, &exec());
        hasty.write(&Frame::cancel(CLIENT_STREAM_ID));
        assert_eq!(hasty.result()["message"], "Nothing was started.");
    }
    let mut waiting: Vec<_> = (1..DEFAULT_MAX_STREAMS).map(|_| End::asking(&broker, &exec())).collect();
    let on_their_way: Vec<_> = waiting
        .iter()
        .map(|_| {
            loop {
                let frame = guest.next();
                if frame.frame_type == FrameType::Open {
                    break frame.stream_id;
                }
            }
        })
        .collect();
    assert!(on_their_way.iter().copied().eq(known + 1..known + DEFAULT_MAX_STREAMS), "{on_their_way:?}");
    let refused = ExecResult::failed(ExecError::AgentUnreachable, 0);
    for stream in known + 1..=known + REFUSED {
        guest.write(&Frame::json(FrameType::Result, stream, &refused).unwrap());
    }
    for client in &mut waiting {
        let result = client.result();
        assert_eq!((&result["error"], result.get("reason")), (&"agent_unreachable".into(), None));
    }
    // The first number that nobody was given ends the session.
    assert_eq!(copy.result()["reason"], "connection_lost");
    broker.shutdown();
}

/// There is no such number, whatever is said of it.
#[test]
fn whatever_is_said_of_a_command_that_was_cancelled_before_it_went_out_ends_the_session() {
    let refused = serde_json::to_vec(&ExecResult::failed(ExecError::AgentUnreachable, 0)).unwrap();
    let said = [
        (FrameType::Stdout, &b"x"[..]),
        (FrameType::Result, b"{}"),
        (FrameType::Result, br#"{"exit_code":0}"#),
        (FrameType::Result, &refused),
    ];
    for (kind, payload) in said {
        let (broker, mut guest) = start("no-number");
        let mut copy = End::asking(&broker, &cp_in());
        let known = guest.next_open();
        guest.write(&Frame::credit(known, 64 * 1024 * 1024));
        send_until_stuck(&mut copy, 64 * 1024 * 1024);
        let mut hasty = End::asking(&broker, &exec());
        hasty.write(&Frame::cancel(CLIENT_STREAM_ID));
        assert_eq!(hasty.result()["message"], "Nothing was started.");
        guest.send(kind, known + 1, payload);
        assert_eq!(copy.result()["reason"], "connection_lost");
        broker.shutdown();
    }
}

#[test]
fn a_cancelled_stream_does_not_hang_on_silent_guest_or_second_cancel() {
    let config = BrokerConfig { cancel_wait: QUIET, ..BrokerConfig::new(temp_socket("cancel-silent")) };
    let (broker, mut guest) = start_with(config);
    let mut client = End::asking(&broker, &exec());
    let command = guest.next_open();
    client.write(&Frame::cancel(CLIENT_STREAM_ID));
    assert_eq!(guest.next(), Frame::cancel(command));
    client.write(&Frame::cancel(CLIENT_STREAM_ID));
    assert!(client.is_over());
    assert_eq!(guest.until_quiet(), []);
    broker.shutdown();
}

#[test]
fn a_cancelled_stream_closes_without_connection_lost_when_guest_dies() {
    let (broker, mut guest) = start("cancel-guest-lost");
    let mut client = End::asking(&broker, &exec());
    let command = guest.next_open();
    client.write(&Frame::cancel(CLIENT_STREAM_ID));
    assert_eq!(guest.next(), Frame::cancel(command));
    drop(guest);
    assert!(client.is_over());
    broker.shutdown();
}
