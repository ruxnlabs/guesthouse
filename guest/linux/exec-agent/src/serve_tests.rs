//! The session and its streams, with pretend commands, so nothing here needs a cgroup.

use crate::link::{Stop, Ticket};
use crate::sys;
use crate::test_host::{Host, PATIENCE};
use guesthouse_guest_exec::frame::encode_hello;
use guesthouse_guest_exec::{
    CpOpen, CpPutOpen, ExecError, ExecOpen, ExecResultPayload, FrameType, Hello, INITIAL_CREDIT,
    MAX_PAYLOAD_LEN, OpenKind, ResultPayload, encode_open,
};
use std::net::Shutdown;
use std::os::fd::AsFd;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

/// `print N` sends that many bytes, `sleep` waits for its end, and `panic` does so.
fn pretend(ticket: Ticket, open: ExecOpen) {
    let mut result = ExecResultPayload { exit_code: Some(0), ..Default::default() };
    let mut left = match open.command.as_str() {
        "print" => open.args[0].parse().unwrap(),
        "sleep" => usize::MAX,
        "panic" => panic!("a test asked for this"),
        command => panic!("there is no pretend command {command}"),
    };
    while left > 0 {
        ticket.control().wake.clear();
        if let Some(stop) = ticket.control().stopped() {
            if stop == Stop::SessionOver {
                // Long enough for an answer that doesn't wait to be seen.
                thread::sleep(Duration::from_millis(50));
            }
            result = ExecResultPayload { error: Some(ExecError::Cancelled), ..Default::default() };
            break;
        }
        let room = if open.command == "print" { ticket.room().min(left) } else { 0 };
        if room == 0 {
            sys::wait(&[ticket.control().wake.as_fd()], Some(Instant::now() + PATIENCE));
            continue;
        }
        ticket.send(FrameType::Stdout, &vec![b'x'; room]);
        left -= room;
    }
    ticket.finish(&ResultPayload::Exec(result));
}

fn host(max_streams: u32) -> Host {
    Host::new(max_streams, pretend)
}

/// A command's thread counts itself out only after its RESULT, so that can be a moment after the agent's end.
fn wait_until(is_so: impl Fn() -> bool) {
    let until = Instant::now() + PATIENCE;
    while !is_so() {
        assert!(Instant::now() < until, "a command is never over");
        thread::sleep(Duration::from_millis(1));
    }
}

fn error_of(host: &mut Host, stream_id: u32) -> Option<ExecError> {
    host.finish(stream_id).1.error()
}

#[test]
fn the_agent_speaks_first_and_with_another_number_each_time() {
    let mut numbers = Vec::new();
    for _ in 0..2 {
        let mut host = Host::without_hello(5, pretend);
        let mut said = [0; 30];
        std::io::Read::read_exact(&mut host.stream, &mut said).unwrap();
        let hello = Hello::decode(&said[9..]).unwrap();
        assert_eq!(said, encode_hello(&hello));
        assert_eq!(hello.max_streams, 5);
        numbers.push(hello.session_id);
    }
    assert_ne!(numbers[0], numbers[1]);
}

#[test]
fn a_session_starts_behind_whatever_is_left_in_the_channel() {
    let mut host = Host::without_hello(3, pretend);
    host.write(b"\x05\x00\x00\x00\x02 the rest of an OPEN");
    assert_eq!(host.connect().max_streams, 3);
    let stream_id = host.exec("print", &["3"]);
    assert_eq!(host.finish(stream_id).0.stdout, b"xxx");
}

#[test]
fn output_of_any_length_comes_through_as_credit_comes_back() {
    let mut host = host(1);
    let length = 5 * INITIAL_CREDIT as usize + 7;
    let stream_id = host.exec("print", &[&length.to_string()]);
    let (said, result) = host.finish(stream_id);
    assert_eq!((said.stdout.len(), result.error()), (length, None));
}

#[test]
fn a_reader_that_stands_still_holds_up_only_its_own_stream() {
    let mut host = host(2);
    let stalled = host.exec("print", &["100000000"]);
    host.use_up_credit(stalled);
    let length = 40 * MAX_PAYLOAD_LEN;
    let other = host.exec("print", &[&length.to_string()]);
    assert_eq!(host.finish(other).0.stdout.len(), length);
    // Neither its CANCEL nor its RESULT needs credit.
    host.cancel(stalled);
    assert_eq!(error_of(&mut host, stalled), Some(ExecError::Cancelled));
}

#[test]
fn one_command_too_many_is_refused_and_the_place_is_free_again_after() {
    let mut host = host(1);
    let running = host.exec("sleep", &[]);
    // By hand, as the host's own books know the limit too.
    let open = OpenKind::Exec(crate::test_host::exec_open("print", &["1"]));
    host.send(FrameType::Open, running + 1, &encode_open(&open).unwrap());
    let mut answer = [0; 9];
    std::io::Read::read_exact(&mut host.stream, &mut answer).unwrap();
    let mut payload = vec![0; u32::from_le_bytes(answer[..4].try_into().unwrap()) as usize];
    std::io::Read::read_exact(&mut host.stream, &mut payload).unwrap();
    assert_eq!((answer[4], answer[5]), (FrameType::Result as u8, 2));
    assert_eq!(ResultPayload::decode(&payload).unwrap().error(), Some(ExecError::Busy));
    host.cancel(running);
    assert_eq!(error_of(&mut host, running), Some(ExecError::Cancelled));
    host.connect();
    let next = host.exec("print", &["1"]);
    assert_eq!(error_of(&mut host, next), None);
}

#[test]
fn a_new_session_is_answered_once_the_old_ones_work_is_over() {
    let running = Arc::new(AtomicUsize::new(0));
    let counted = running.clone();
    let mut host = Host::new(1, move |ticket, open| {
        counted.fetch_add(1, Ordering::SeqCst);
        pretend(ticket, open);
        counted.fetch_sub(1, Ordering::SeqCst);
    });
    for _ in 0..5 {
        host.exec("sleep", &[]);
        host.connect();
        let next = host.exec("print", &["10"]);
        assert_eq!(error_of(&mut host, next), None, "its only place is still taken");
    }
    host.hang_up().unwrap();
    wait_until(|| running.load(Ordering::SeqCst) == 0);
}

#[test]
fn nothing_of_an_old_session_comes_after_the_answer_to_a_new_one() {
    let mut host = host(4);
    for _ in 0..20 {
        for _ in 0..4 {
            host.exec("print", &["100000000"]);
        }
        host.connect();
        // The host's end would call these frames of a stream that never was.
        let next = host.exec("print", &["1"]);
        assert_eq!(host.finish(next).0.stdout, b"x");
    }
}

#[test]
fn a_host_that_breaks_the_rules_loses_its_work_and_can_start_over() {
    let mut host = host(1);
    host.exec("sleep", &[]);
    host.send(FrameType::Stdout, 1, b"not from a host");
    host.connect();
    let next = host.exec("print", &["2"]);
    assert_eq!(host.finish(next).0.stdout, b"xx");
    // A header that can't be one.
    host.write(&[0xFF; 9]);
    host.connect();
    let next = host.exec("print", &["2"]);
    assert_eq!(host.finish(next).0.stdout, b"xx");
}

#[test]
fn a_copy_that_isnt_served_gets_a_copys_result() {
    let mut host = host(1);
    let get = OpenKind::CpGet(CpOpen { path: "/etc/hostname".to_owned(), recursive: false });
    let put = OpenKind::CpPut(CpPutOpen {
        path: "/tmp/x".to_owned(),
        size_hint: None,
        mode: None,
        recursive: false,
    });
    for open in [get, put] {
        let stream_id = host.open(&open);
        let (_, result) = host.finish(stream_id);
        let ResultPayload::Cp(result) = result else { panic!("this is a command's result: {result:?}") };
        assert_eq!(result.error, Some(ExecError::StartFailed));
    }
}

#[test]
fn a_command_whose_thread_fails_still_gets_a_result() {
    let mut host = host(1);
    let stream_id = host.exec("panic", &[]);
    assert_eq!(error_of(&mut host, stream_id), Some(ExecError::ConnectionLost));
    let next = host.exec("print", &["1"]);
    assert_eq!(error_of(&mut host, next), None);
}

#[test]
fn a_host_that_only_asks_and_never_reads_is_cut_off() {
    let mut host = host(1);
    let copy = encode_open(&OpenKind::CpGet(CpOpen { path: "x".to_owned(), recursive: false })).unwrap();
    host.stream.set_write_timeout(Some(PATIENCE)).unwrap();
    // More answers than the socket and the queue hold. The agent goes on reading all the while.
    for stream_id in 1..20_000 {
        host.send(FrameType::Open, stream_id, &copy);
    }
    host.connect();
    let next = host.exec("print", &["1"]);
    assert_eq!(error_of(&mut host, next), None);
}

#[test]
fn a_host_that_goes_ends_all_work_and_the_agent() {
    let mut host = host(3);
    for _ in 0..3 {
        host.exec("sleep", &[]);
    }
    host.hang_up().unwrap();
}

#[test]
fn an_agent_that_can_no_longer_write_ends_too() {
    let mut host = host(1);
    host.stream.shutdown(Shutdown::Read).unwrap();
    host.exec("print", &["100000000"]);
    assert!(host.agent_end().is_err());
}

/// Counts the commands that began and that ended.
fn counting_host(max_streams: u32) -> (Host, Arc<[AtomicUsize; 2]>) {
    let counts = Arc::new([const { AtomicUsize::new(0) }; 2]);
    let counted = counts.clone();
    let host = Host::new(max_streams, move |ticket, open| {
        counted[0].fetch_add(1, Ordering::SeqCst);
        pretend(ticket, open);
        counted[1].fetch_add(1, Ordering::SeqCst);
    });
    host.stream.set_write_timeout(Some(PATIENCE)).unwrap();
    (host, counts)
}

#[test]
fn commands_whose_results_nobody_reads_dont_pile_up() {
    let (mut host, counts) = counting_host(4);
    let print = encode_open(&OpenKind::Exec(crate::test_host::exec_open("print", &["5000"]))).unwrap();
    // By hand, as the host's own books know that no stream is over.
    for stream_id in 1..20_000 {
        host.send(FrameType::Open, stream_id, &print);
    }
    // The socket takes some of them, and then the places stay taken.
    let begun = counts[0].load(Ordering::SeqCst);
    assert!((4..500).contains(&begun), "{begun} commands ran for a host that doesn't read");
    host.hang_up().unwrap();
    wait_until(|| counts[0].load(Ordering::SeqCst) == counts[1].load(Ordering::SeqCst));
}

#[test]
fn a_cancel_gets_through_while_the_host_reads_nothing() {
    let (mut host, counts) = counting_host(3);
    let sleeping = host.exec("sleep", &[]);
    let print = encode_open(&OpenKind::Exec(crate::test_host::exec_open("print", &["100000"]))).unwrap();
    // So much that the socket is full and both other places wait for it.
    for stream_id in sleeping + 1..sleeping + 900 {
        host.send(FrameType::Open, stream_id, &print);
    }
    thread::sleep(Duration::from_millis(200));
    let [begun, ended] = [0, 1].map(|at| counts[at].load(Ordering::SeqCst));
    host.cancel(sleeping);
    let until = Instant::now() + PATIENCE;
    while counts[1].load(Ordering::SeqCst) == ended {
        assert!(Instant::now() < until, "the CANCEL waits for the host to read");
        thread::sleep(Duration::from_millis(5));
    }
    assert!(begun < 100, "{begun} commands ran for a host that doesn't read");
    host.hang_up().unwrap();
}
