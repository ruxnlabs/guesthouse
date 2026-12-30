//! The session and its streams, with pretend commands, so nothing here needs a cgroup.

use super::control::{Input, Stop};
use super::link::{OverCredit, Ticket};
use super::test_host::{Host, PATIENCE, connection, exec_open};
use guesthouse_guest_exec::frame::encode_hello;
use guesthouse_guest_exec::{
    ClientEvent, CpOpen, CpPutOpen, CpResultPayload, ExecError, ExecOpen, ExecResultPayload, FrameType,
    Hello, INITIAL_CREDIT, MAX_PAYLOAD_LEN, OpenKind, ResultPayload, encode_open,
};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant};

/// `print N` sends that many bytes as the credit for them comes, `cheat` sends more than there is credit
/// for, `sleep` waits for its end, and `panic` does so.
fn pretend(ticket: Ticket, open: ExecOpen) {
    let mut result = ExecResultPayload { exit_code: Some(0), ..Default::default() };
    let mut left = match open.command.as_str() {
        "print" => open.args[0].parse().unwrap(),
        "cheat" => {
            let piece = [b'x'; MAX_PAYLOAD_LEN];
            while ticket.send(FrameType::Stdout, &piece) != Err(OverCredit) {}
            0
        }
        "sleep" => usize::MAX,
        "panic" => panic!("a test asked for this"),
        command => panic!("there is no pretend command {command}"),
    };
    // As the worker keeps it, which is told of all that comes.
    let mut credit = INITIAL_CREDIT as usize;
    while left > 0 {
        if let Some(stop) = ticket.control().stopped() {
            if stop == Stop::SessionOver {
                // Long enough for an answer that doesn't wait to be seen.
                thread::sleep(Duration::from_millis(50));
            }
            result = ExecResultPayload { error: Some(ExecError::Cancelled), ..Default::default() };
            break;
        }
        credit += ticket.control().take_credit() as usize;
        let room = if open.command == "print" { credit.min(left).min(MAX_PAYLOAD_LEN) } else { 0 };
        if room == 0 {
            ticket.control().wake.wait(Some(Instant::now() + PATIENCE));
            continue;
        }
        ticket.send(FrameType::Stdout, &vec![b'x'; room]).unwrap();
        credit -= room;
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
fn a_worker_that_sends_more_than_it_may_is_caught_here() {
    let mut host = host(1);
    let stream_id = host.exec("cheat", &[]);
    // The host's own books would call one byte more an error.
    host.use_up_credit(stream_id);
    assert_eq!(error_of(&mut host, stream_id), None);
}

#[test]
fn one_command_too_many_is_refused_and_the_place_is_free_again_after() {
    let mut host = host(1);
    let running = host.exec("sleep", &[]);
    // By hand, as the host's own books know the limit too.
    let open = OpenKind::Exec(exec_open("print", &["1"]));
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

fn get(path: &str) -> OpenKind {
    OpenKind::CpGet(CpOpen { path: path.to_owned(), recursive: false })
}

fn put(path: &str) -> OpenKind {
    OpenKind::CpPut(CpPutOpen { path: path.to_owned(), size_hint: None, mode: None, recursive: false })
}

#[test]
fn a_copy_that_isnt_served_gets_a_copys_result() {
    let mut host = host(1);
    for open in [get(r"C:\x"), put(r"C:\x")] {
        let stream_id = host.open(&open);
        let (_, result) = host.finish(stream_id);
        let ResultPayload::Cp(result) = result else { panic!("this is a command's result: {result:?}") };
        assert_eq!(result.error, Some(ExecError::StartFailed));
    }
}

/// A copy into the guest is taken whole and its length said, and one out of it has as many bytes as its
/// path says, or fails after them if that is an odd number.
fn pretend_copy(ticket: Ticket, open: OpenKind) {
    let wait = || ticket.control().wake.wait(Some(Instant::now() + PATIENCE));
    let mut result = CpResultPayload { files: 1, ..Default::default() };
    match open {
        OpenKind::Exec(open) => return pretend(ticket, open),
        OpenKind::CpPut(_) => loop {
            let Input { bytes, is_whole } = ticket.control().take_input();
            assert!(bytes.len() <= INITIAL_CREDIT as usize);
            if !bytes.is_empty() {
                result.bytes += bytes.len() as u64;
                ticket.grant(bytes.len() as u32);
            }
            if ticket.control().stopped().is_some() {
                result = CpResultPayload { error: Some(ExecError::Cancelled), ..Default::default() };
                break;
            }
            if is_whole {
                break;
            }
            wait();
        },
        OpenKind::CpGet(open) => {
            result.bytes = open.path.parse().unwrap();
            let (mut left, mut credit) = (result.bytes as usize, INITIAL_CREDIT as usize);
            while left > 0 {
                credit += ticket.control().take_credit() as usize;
                let room = credit.min(left).min(MAX_PAYLOAD_LEN);
                if room == 0 {
                    wait();
                    continue;
                }
                ticket.send(FrameType::Data, &vec![b'x'; room]).unwrap();
                (credit, left) = (credit - room, left - room);
            }
            if result.bytes % 2 == 1 {
                result = CpResultPayload { error: Some(ExecError::ConnectionLost), ..Default::default() };
            }
        }
    }
    ticket.finish(&ResultPayload::Cp(result));
}

/// How many bytes came, whether the file's end was said, and the RESULT right after.
fn receive(host: &mut Host, stream_id: u32) -> (usize, bool, CpResultPayload) {
    let (mut length, mut is_whole) = (0, false);
    loop {
        match host.next_event() {
            ClientEvent::Data { stream_id: from, bytes } if from == stream_id && !is_whole => {
                is_whole = bytes.is_empty();
                length += bytes.len();
                host.grant(stream_id, bytes.len());
            }
            ClientEvent::Credit { stream_id: from, .. } if from == stream_id => {}
            ClientEvent::Result { stream_id: from, result: ResultPayload::Cp(result) }
                if from == stream_id =>
            {
                return (length, is_whole, result);
            }
            event => panic!("this is not of stream {stream_id}: {event:?}"),
        }
    }
}

#[test]
fn a_file_of_any_length_goes_in_as_credit_comes_back() {
    let mut host = Host::for_all(1, pretend_copy);
    for length in [0, 1, INITIAL_CREDIT as usize, 5 * INITIAL_CREDIT as usize + 7] {
        let stream_id = host.open(&put("any"));
        host.send_data(stream_id, &vec![b'x'; length]);
        host.send(FrameType::Data, stream_id, &[]);
        let (_, _, result) = receive(&mut host, stream_id);
        assert_eq!((result.error, result.bytes), (None, length as u64));
    }
    let stream_id = host.open(&put("any"));
    host.send_data(stream_id, b"some of it");
    host.cancel(stream_id);
    assert_eq!(receive(&mut host, stream_id).2.error, Some(ExecError::Cancelled));
}

#[test]
fn a_files_end_is_said_before_its_result_and_only_if_all_went_well() {
    let mut host = Host::for_all(1, pretend_copy);
    for length in [0, 2, 5 * INITIAL_CREDIT as usize, 7, INITIAL_CREDIT as usize + 1] {
        let stream_id = host.open(&get(&length.to_string()));
        let (came, is_whole, result) = receive(&mut host, stream_id);
        assert_eq!((came, is_whole), (length, length % 2 == 0));
        assert_eq!(result.error.is_none(), is_whole);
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
    let copy = encode_open(&get("x")).unwrap();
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
fn a_host_that_goes_in_the_middle_of_output_ends_the_agent_too() {
    let mut host = host(1);
    host.exec("print", &["100000000"]);
    thread::sleep(Duration::from_millis(100));
    let (other, _) = connection();
    drop(std::mem::replace(&mut host.stream, other));
    // With an error or without, by which of its two directions saw it first.
    let _ = host.agent_end();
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
    let print = encode_open(&OpenKind::Exec(exec_open("print", &["5000"]))).unwrap();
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

/// What the agent does for a command whose worker had to be ended from outside.
#[test]
fn output_that_waits_for_the_host_to_read_can_be_given_up() {
    let (say, blocked) = mpsc::channel();
    let mut host = Host::new(1, move |ticket, _| {
        let (sent, given_up) = (AtomicUsize::new(0), AtomicBool::new(false));
        thread::scope(|scope| {
            // Empty pieces need no credit, so only the socket and the queue hold them up.
            let sending = scope.spawn(|| {
                while !given_up.load(Ordering::SeqCst) {
                    ticket.send(FrameType::Stdout, b"").unwrap();
                    sent.fetch_add(1, Ordering::SeqCst);
                }
            });
            let mut before = 0;
            loop {
                thread::sleep(Duration::from_millis(200));
                let now = sent.load(Ordering::SeqCst);
                if now == before {
                    break;
                }
                before = now;
            }
            given_up.store(true, Ordering::SeqCst);
            assert!(!sending.is_finished());
            ticket.stop_listening();
            sending.join().unwrap();
        });
        ticket.finish(&ResultPayload::Exec(ExecResultPayload::default()));
        say.send(()).unwrap();
    });
    let stream_id = host.exec("any", &[]);
    blocked.recv_timeout(PATIENCE).unwrap();
    assert_eq!(error_of(&mut host, stream_id), None);
}

#[test]
fn a_cancel_gets_through_while_the_host_reads_nothing() {
    let (mut host, counts) = counting_host(3);
    let sleeping = host.exec("sleep", &[]);
    let print = encode_open(&OpenKind::Exec(exec_open("print", &["100000"]))).unwrap();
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
