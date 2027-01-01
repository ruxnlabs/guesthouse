//! The session of version 2 and its streams, with pretend commands, so nothing here needs a cgroup.

use super::*;
use crate::link::Stop;
use crate::sys;
use crate::test_host::{PATIENCE, exec_open};
use crate::test_host_v2::HostV2;
use guesthouse_guest_exec::v2::{
    FEATURE_CP_DIR, FEATURE_EXEC_DESKTOP, FEATURE_EXEC_STDIN, FEATURE_EXEC_UNPRIVILEGED, FEATURE_LENS_CAPTURE,
};
use guesthouse_guest_exec::{CpOpen, ExecError, ExecOpen, ExecResultPayload, FrameType, ResultPayload};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

const WINDOW: u32 = 256 * 1024;

/// `print N` sends that many bytes. `sleep N` goes on until it is told to stop, and then for as many
/// milliseconds.
fn pretend(ticket: Ticket, open: OpenKind) {
    let OpenKind::Exec(ExecOpen { command, args, .. }) = open else { return };
    let number: usize = args[0].parse().unwrap();
    let mut result = ExecResultPayload { exit_code: Some(0), ..Default::default() };
    let mut left = if command == "print" { number } else { usize::MAX };
    while left > 0 {
        ticket.control().wake.clear();
        if let Some(stop) = ticket.control().stopped() {
            if command == "sleep" {
                thread::sleep(Duration::from_millis(number as u64));
            }
            result = ExecResultPayload { error: Some(stop.error()), ..Default::default() };
            break;
        }
        let room = if command == "print" { ticket.room().min(left) } else { 0 };
        if room == 0 {
            sys::wait(&[ticket.control().wake.as_fd()], Some(Instant::now() + PATIENCE));
            continue;
        }
        ticket.send(FrameType::Stdout, &vec![b'x'; room]);
        left -= room;
    }
    ticket.finish(&ResultPayload::Exec(result));
}

fn exec(command: &str, number: usize) -> OpenKind {
    OpenKind::Exec(exec_open(command, &[&number.to_string()]))
}

fn host(max_streams: u32) -> HostV2 {
    let mut host = HostV2::with_agent(max_streams, pretend).0;
    host.connect(32, WINDOW);
    host
}

#[test]
fn the_agent_waits_for_the_hosts_hello_and_answers_with_what_both_take() {
    for (theirs, window, agreed) in
        [(32, WINDOW, (5, WINDOW)), (3, 65_536, (3, 65_536)), (9, 16 << 20, (5, WINDOW))]
    {
        let mut host = HostV2::with_agent(5, pretend).0;
        host.assert_silent_for(Duration::from_millis(200));
        let hello = host.connect(theirs, window);
        assert_eq!((hello.max_streams, hello.initial_window), agreed);
        assert!(
            hello.has(FEATURE_EXEC_UNPRIVILEGED)
                && hello.has(FEATURE_EXEC_DESKTOP)
                && hello.has(FEATURE_EXEC_STDIN)
                && hello.has(FEATURE_CP_DIR)
                && hello.has(FEATURE_LENS_CAPTURE)
        );
        host.open(1, &exec("print", 3));
        assert_eq!(host.finish(1).stdout, b"xxx");
        host.assert_silent_for(Duration::from_millis(50));
    }
}

#[test]
fn a_new_session_is_answered_once_the_old_ones_work_is_over_and_not_before() {
    let running = Arc::new(AtomicUsize::new(0));
    let counted = running.clone();
    let mut host = HostV2::with_agent(2, move |ticket, open| {
        counted.fetch_add(1, Ordering::SeqCst);
        assert_ne!(ticket.control().stopped(), Some(Stop::Cancelled));
        pretend(ticket, open);
    })
    .0;
    host.connect(32, WINDOW);
    for round in 1..=3 {
        // Output of the old session waits too, and mustn't come after the answer.
        host.open(1, &exec("sleep", 300));
        host.open(2, &exec("print", 100_000_000));
        while host.next().kind != FrameType::Stdout {}
        let begun = Instant::now();
        host.send(FrameType::Hello, 0, &hello());
        while host.next().kind != FrameType::Hello {}
        assert!(begun.elapsed() >= Duration::from_millis(300), "the old work still ran");
        assert_eq!(running.load(Ordering::SeqCst), round * 3 - 1);
        // Both places are free, and the numbers start over.
        host.streams.clear();
        host.open(1, &exec("print", 1));
        assert_eq!(host.finish(1).stdout, b"x");
    }
}

fn hello() -> Vec<u8> {
    guesthouse_guest_exec::v2::HelloV2::new(32, WINDOW).encode().unwrap()
}

#[test]
fn opens_come_in_any_order_and_a_cancel_can_come_before_its_open() {
    let mut host = host(4);
    host.open(2, &exec("print", 2));
    host.cancel(1);
    host.open(1, &exec("print", 1));
    assert_eq!(host.finish(1).stdout, b"x");
    assert_eq!(host.finish(2).stdout, b"xx");
    // A number may be used again, and one that never had an OPEN is nothing.
    host.cancel(7);
    host.open(2, &exec("print", 3));
    assert_eq!(host.finish(2).stdout, b"xxx");
}

#[test]
fn output_of_any_length_comes_through_the_smallest_window() {
    let mut host = HostV2::with_agent(1, pretend).0;
    host.connect(1, 65_536);
    // The host's books here call one byte over the window an error.
    host.open(1, &exec("print", 1_000_007));
    let said = host.finish(1);
    assert_eq!((said.stdout.len(), said.exec_result().exit_code), (1_000_007, Some(0)));
}

#[test]
fn a_result_has_the_shape_and_the_names_of_version_2() {
    let mut host = host(1);
    host.open(1, &exec("sleep", 0));
    let copy = OpenKind::CpGet(CpOpen { path: "/x".to_owned(), recursive: false });
    host.open(2, &copy);
    let busy = host.finish(2);
    let text = |result: &Option<Vec<u8>>| String::from_utf8(result.clone().unwrap()).unwrap();
    assert!(text(&busy.result).starts_with(r#"{"bytes":0,"error":"busy","#), "{}", text(&busy.result));
    host.cancel(1);
    let cancelled = host.finish(1);
    let said = text(&cancelled.result);
    // Only the error's own five names are read by every host.
    assert!(said.contains(r#""exit_code":null,"error":"start_failed","reason":"cancelled""#), "{said}");
    assert_eq!(cancelled.exec_result().error, Some(ExecError::Cancelled));
    // A copy that nobody serves gets a copy's.
    host.open(3, &copy);
    assert_eq!(host.finish(3).cp_result().error, Some(ExecError::StartFailed));
}

#[test]
fn a_cancelled_commands_result_comes_as_long_as_the_broker_knows_of_the_stream() {
    let mut host = host(1);
    let begun = Instant::now();
    host.open(1, &exec("sleep", 2_500));
    host.cancel(1);
    assert_eq!(host.finish(1).exec_result().error, Some(ExecError::Cancelled));
    assert!(begun.elapsed() >= Duration::from_millis(2_500));
}

#[test]
fn a_cancelled_command_that_ends_too_late_gives_its_place_back_and_says_nothing() {
    let mut host = host(1);
    host.open(1, &exec("sleep", 4_300));
    host.cancel(1);
    host.assert_silent_for(Duration::from_millis(4_600));
    // The connection and its only place are as good as before.
    host.open(2, &exec("print", 2));
    assert_eq!(host.finish(2).stdout, b"xx");
}

#[test]
fn a_mistake_of_the_hosts_ends_the_work_and_the_connection() {
    let mistakes: [&dyn Fn(&mut HostV2); 5] = [
        // A header that can't be one.
        &|host| host.write(&[0xFF; 9]),
        &|host| host.send(FrameType::Stdout, 1, b"not from a host"),
        &|host| host.send(FrameType::Data, 9, b"of a stream that never was"),
        &|host| host.send(FrameType::Hello, 0, br#"{"version":3,"max_streams":1,"initial_window":65536}"#),
        // The number of one that is still open.
        &|host| host.open(1, &exec("print", 1)),
    ];
    for mistake in mistakes {
        let (mut host, ended) = HostV2::with_agent(4, pretend);
        host.connect(4, WINDOW);
        host.open(1, &exec("sleep", 100));
        mistake(&mut host);
        host.assert_closed();
        let why = ended.recv_timeout(PATIENCE).unwrap().unwrap_err();
        assert_eq!(why.kind(), ErrorKind::InvalidData, "{why}");
    }
}

#[test]
fn a_host_that_says_no_hello_first_is_cut_off() {
    let (mut host, ended) = HostV2::with_agent(4, |_, _| panic!("nothing is to be run"));
    host.open(1, &exec("print", 1));
    host.assert_closed();
    assert!(ended.recv_timeout(PATIENCE).unwrap().is_err());
}
