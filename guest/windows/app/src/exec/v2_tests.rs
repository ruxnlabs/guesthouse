//! The session of version 2 and its streams, and the port that outlives its hosts, with pretend commands and
//! copies.

use super::control::Input;
use super::link::Ticket;
use super::listen::{LOOK_AGAIN_AFTER, Served, listen};
use super::test_host::{PATIENCE, exec_open};
use super::test_host_v2::{End, HostV2, PretendPort};
use guesthouse_guest_exec::start::HELLO_WITHIN;
use guesthouse_guest_exec::v2::{
    DEFAULT_MAX_STREAMS, FEATURE_CP_DIR, FEATURE_EXEC_DESKTOP, FEATURE_EXEC_STDIN, FEATURE_EXEC_UNPRIVILEGED,
    FEATURE_LENS_CAPTURE, HelloV2, NO_SESSION,
};
use guesthouse_guest_exec::{
    CpOpen, CpPutOpen, CpResultPayload, CreditPayload, CreditReturn, ExecError, ExecOpen, ExecResultPayload,
    FrameType, MAX_PAYLOAD_LEN, OpenKind, ResultPayload, encode_frame,
};
use std::io::{self, ErrorKind};
use std::net::TcpStream;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const WINDOW: u32 = 256 * 1024;
/// The smallest that there is, which takes just one frame of the biggest size.
const LEAST_WINDOW: u32 = 65_536;

/// Sends that many bytes as the credit for them comes, and says whether it was stopped before the end.
fn send(ticket: &Ticket, kind: FrameType, mut left: usize) -> bool {
    // As a worker keeps it, which was told of the window.
    let mut credit = ticket.window() as usize;
    while left > 0 {
        if ticket.control().stopped().is_some() {
            return true;
        }
        credit += ticket.control().take_credit() as usize;
        let room = credit.min(left).min(MAX_PAYLOAD_LEN);
        if room == 0 {
            ticket.control().wake.wait(Some(Instant::now() + PATIENCE));
            continue;
        }
        ticket.send(kind, &vec![b'x'; room]).unwrap();
        (credit, left) = (credit - room, left - room);
    }
    false
}

/// Sends back what comes for the command's input, until that ends, and says whether it was stopped before.
/// Only what went out again gets new credit.
fn echo(ticket: &Ticket) -> bool {
    let (control, mut waiting, mut is_over) = (ticket.control(), Vec::new(), false);
    let (mut credit, mut back) = (ticket.window() as usize, CreditReturn::with_window(ticket.window()));
    loop {
        credit += control.take_credit() as usize;
        let Input { bytes, is_whole } = control.take_input();
        waiting.extend(bytes);
        is_over |= is_whole;
        assert!(waiting.len() <= ticket.window() as usize);
        let room = credit.min(waiting.len()).min(MAX_PAYLOAD_LEN);
        if room > 0 {
            let piece: Vec<u8> = waiting.drain(..room).collect();
            ticket.send(FrameType::Stdout, &piece).unwrap();
            credit -= room;
            if let Some(bytes) = back.dealt_with(room) {
                ticket.grant(bytes);
            }
        } else if is_over && waiting.is_empty() {
            return false;
        } else if control.stopped().is_some() {
            return true;
        } else {
            control.wake.wait(Some(Instant::now() + PATIENCE));
        }
    }
}

/// `print N` sends that many bytes. `sleep N` goes on until it is told to stop, and then for as many
/// milliseconds. `echo N` sends its input back and ends with that code. A copy out of the guest has as many bytes as its path says, and one into it is counted.
fn pretend(ticket: Ticket, open: OpenKind) {
    let control = ticket.control().clone();
    let result = match open {
        OpenKind::Exec(ExecOpen { command, args, stdin, .. }) => {
            let number: usize = args[0].parse().unwrap();
            let mut code = 0;
            if command == "echo" {
                echo(&ticket);
                code = number as i64;
            } else if command == "print" {
                send(&ticket, FrameType::Stdout, number);
            } else {
                while control.stopped().is_none() {
                    control.wake.wait(Some(Instant::now() + PATIENCE));
                }
                thread::sleep(Duration::from_millis(number as u64));
            }
            let error = control.stopped().map(|stop| stop.error());
            let exit_code = error.is_none().then_some(code);
            // It ends without a RESULT of its own otherwise.
            assert!(stdin || control.take_input() == Input::default(), "nobody asked for an input");
            ResultPayload::Exec(ExecResultPayload { exit_code, error, ..Default::default() })
        }
        OpenKind::CpGet(open) => {
            let length = open.path.parse().unwrap();
            send(&ticket, FrameType::Data, length);
            ResultPayload::Cp(CpResultPayload { files: 1, bytes: length as u64, ..Default::default() })
        }
        OpenKind::CpPut(_) => {
            let mut result = CpResultPayload { files: 1, ..Default::default() };
            let mut back = CreditReturn::with_window(ticket.window());
            loop {
                let Input { bytes, is_whole } = control.take_input();
                assert!(bytes.len() <= ticket.window() as usize);
                result.bytes += bytes.len() as u64;
                for piece in bytes.chunks(MAX_PAYLOAD_LEN) {
                    if let Some(bytes) = back.dealt_with(piece.len()) {
                        ticket.grant(bytes);
                    }
                }
                if is_whole {
                    break;
                }
                if let Some(stop) = control.stopped() {
                    result = CpResultPayload { error: Some(stop.error()), ..Default::default() };
                    break;
                }
                control.wake.wait(Some(Instant::now() + PATIENCE));
            }
            ResultPayload::Cp(result)
        }
    };
    ticket.finish(&result);
}

fn exec(command: &str, number: usize) -> OpenKind {
    OpenKind::Exec(exec_open(command, &[&number.to_string()]))
}

fn exec_with_stdin(command: &str, number: usize) -> OpenKind {
    OpenKind::Exec(ExecOpen { stdin: true, ..exec_open(command, &[&number.to_string()]) })
}

fn get(length: usize) -> OpenKind {
    OpenKind::CpGet(CpOpen { path: length.to_string(), recursive: false })
}

fn put() -> OpenKind {
    OpenKind::CpPut(CpPutOpen {
        path: r"C:\x".to_owned(),
        size_hint: None,
        mode: Some(0o6755),
        recursive: false,
    })
}

fn host_with(max_streams: u32, window: u32) -> HostV2<TcpStream> {
    let mut host = HostV2::with_agent(max_streams, pretend).0;
    host.connect(32, window);
    host
}

fn host(max_streams: u32) -> HostV2<TcpStream> {
    host_with(max_streams, WINDOW)
}

#[test]
fn the_agent_waits_for_the_hosts_hello_and_answers_with_what_both_take() {
    for (theirs, window, agreed) in
        [(32, WINDOW, (5, WINDOW)), (3, LEAST_WINDOW, (3, LEAST_WINDOW)), (9, 16 << 20, (5, WINDOW))]
    {
        let mut host = HostV2::with_agent(5, pretend).0;
        host.assert_silent_for(Duration::from_millis(200));
        let hello = host.connect(theirs, window);
        assert_eq!((hello.max_streams, hello.initial_window), agreed);
        // Every command runs in the desktop session here, so the second takes nothing to keep to.
        assert!(hello.has(FEATURE_EXEC_UNPRIVILEGED) && hello.has(FEATURE_EXEC_DESKTOP));
        assert!(hello.has(FEATURE_EXEC_STDIN));
        assert!(hello.has(FEATURE_CP_DIR));
        assert!(hello.has(FEATURE_LENS_CAPTURE));
        host.open(1, &exec("print", 3));
        assert_eq!(host.finish(1).stdout, b"xxx");
        host.assert_silent_for(Duration::from_millis(50));
    }
}

#[test]
fn a_new_session_is_answered_once_the_old_ones_work_is_over_and_not_before() {
    let mut host = host(2);
    for _ in 0..3 {
        // Output of the old session waits too, and mustn't come after the answer.
        host.open(1, &exec("sleep", 300));
        host.open(2, &exec("print", 100_000_000));
        while host.next().kind != FrameType::Stdout {}
        let begun = Instant::now();
        host.send(FrameType::Hello, 0, &HelloV2::new(32, WINDOW).encode().unwrap());
        while host.next().kind != FrameType::Hello {}
        assert!(begun.elapsed() >= Duration::from_millis(300), "the old work still ran");
        // Both places are free, and the numbers start over.
        host.streams.clear();
        host.open(1, &exec("print", 1));
        assert_eq!(host.finish(1).stdout, b"x");
    }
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
fn a_command_and_copies_both_ways_run_at_once_through_every_window() {
    for window in [LEAST_WINDOW, LEAST_WINDOW + 1, 100_000, WINDOW] {
        let mut host = host_with(3, window);
        // The host's books here call one byte over the window an error, and one that never comes back a
        // silence.
        host.open(3, &get(2_000_003));
        host.open(2, &exec("print", 1_000_007));
        host.open_with_file(1, &put(), vec![b'y'; 3_000_001]);
        let [copied_in, command, copied_out] = [1, 2, 3].map(|stream_id| host.finish(stream_id));
        assert_eq!((copied_in.cp_result().bytes, copied_in.cp_result().error), (3_000_001, None));
        assert_eq!((command.stdout.len(), command.exec_result().exit_code), (1_000_007, Some(0)));
        assert_eq!((copied_out.file.len(), copied_out.is_whole), (2_000_003, true));
        assert_eq!(copied_out.cp_result().files, 1);
    }
}

#[test]
fn a_commands_input_gets_there_whole_through_every_window() {
    let input: Vec<u8> = (0..1_000_003_u32).map(|at| (at % 251) as u8).collect();
    for window in [LEAST_WINDOW, LEAST_WINDOW + 1, 100_000, WINDOW] {
        let mut host = host_with(2, window);
        // The host's books call credit that it didn't use up an error, and wait for what never comes.
        host.open_with_file(1, &exec_with_stdin("echo", 7), input.clone());
        host.open_with_file(2, &exec_with_stdin("echo", 0), Vec::new());
        let (long, empty) = (host.finish(1), host.finish(2));
        assert!(long.stdout == input, "with a window of {window}");
        assert_eq!((long.exec_result().exit_code, long.exec_result().error), (Some(7), None));
        assert_eq!((empty.stdout.len(), empty.exec_result().exit_code), (0, Some(0)));
    }
}

#[test]
fn a_command_whose_input_stands_still_can_be_cancelled() {
    let mut host = host(1);
    // It takes none of it, so the host has no credit left and never gets to the end.
    host.open_with_file(1, &exec_with_stdin("sleep", 0), vec![b'y'; 2 * WINDOW as usize]);
    host.cancel(1);
    assert_eq!(host.finish(1).exec_result().error, Some(ExecError::Cancelled));
    host.open_with_file(2, &exec_with_stdin("echo", 0), b"x".to_vec());
    assert_eq!(host.finish(2).stdout, b"x");
}

#[test]
fn what_comes_for_a_command_without_an_input_never_gets_to_it() {
    let mut host = host(1);
    host.open_with_file(1, &exec("sleep", 0), b"not asked for".to_vec());
    host.assert_silent_for(Duration::from_millis(50));
    host.cancel(1);
    assert_eq!(host.finish(1).exec_result().error, Some(ExecError::Cancelled));
}

#[test]
fn a_result_has_the_shape_and_the_names_of_version_2() {
    let mut host = host(1);
    host.open(1, &exec("sleep", 0));
    host.open(2, &get(1));
    let text = |result: &Option<Vec<u8>>| String::from_utf8(result.clone().unwrap()).unwrap();
    let busy = text(&host.finish(2).result);
    assert!(busy.starts_with(r#"{"bytes":0,"error":"busy","#), "{busy}");
    host.cancel(1);
    let cancelled = host.finish(1);
    let said = text(&cancelled.result);
    // Only the error's own five names are read by every host.
    assert!(said.contains(r#""exit_code":null,"error":"start_failed","reason":"cancelled""#), "{said}");
    assert_eq!(cancelled.exec_result().error, Some(ExecError::Cancelled));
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

type Mistake = dyn Fn(&mut HostV2<TcpStream>);

#[test]
fn a_mistake_of_the_hosts_ends_the_work_and_the_connection() {
    let mistakes: [&Mistake; 5] = [
        // A header that can't be one.
        &|host| End::write(&mut host.end, &[0xFF; 9]),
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

/// The agent's listener on ports that are there one after the other, and how many commands run.
struct Listener {
    served: Arc<Served>,
    ports: Arc<Mutex<Vec<PretendPort>>>,
    opened: Arc<AtomicUsize>,
    running: Arc<AtomicUsize>,
    port: PretendPort,
    listening: thread::JoinHandle<()>,
}

impl Listener {
    fn new() -> Self {
        let port = PretendPort::default();
        let ports = Arc::new(Mutex::new(vec![port.clone()]));
        let [opened, running] = [0; 2].map(|count| Arc::new(AtomicUsize::new(count)));
        let (there, times, counted, stop) =
            (ports.clone(), opened.clone(), running.clone(), port.stop.clone());
        let served = Arc::new(Served::default());
        let serving = served.clone();
        let listening = thread::spawn(move || {
            let open = || {
                let port = there.lock().unwrap().last().cloned();
                times.fetch_add(1, Ordering::SeqCst);
                port.ok_or_else(|| io::Error::from(ErrorKind::NotFound))
            };
            listen(&stop, &serving, open, 4, move |ticket, open| {
                counted.fetch_add(1, Ordering::SeqCst);
                pretend(ticket, open);
                counted.fetch_sub(1, Ordering::SeqCst);
            });
        });
        Self { served, ports, opened, running, port, listening }
    }

    /// It ends soon, with nothing running.
    fn stop(self) {
        self.port.stop.store(true, Ordering::SeqCst);
        let begun = Instant::now();
        self.listening.join().unwrap();
        assert!(begun.elapsed() < Duration::from_secs(2), "{:?}", begun.elapsed());
        wait_until(|| self.running.load(Ordering::SeqCst) == 0);
    }
}

fn wait_until(is_so: impl Fn() -> bool) {
    let until = Instant::now() + PATIENCE;
    while !is_so() {
        assert!(Instant::now() < until, "it never comes to that");
        thread::sleep(Duration::from_millis(1));
    }
}

fn assert_serves(host: &mut HostV2<PretendPort>) {
    host.connect(32, WINDOW);
    host.open(1, &exec("print", 100_000));
    assert_eq!(host.finish(1).stdout.len(), 100_000);
}

#[test]
fn one_host_after_another_is_served_on_a_port_that_stays_open() {
    let listener = Listener::new();
    // Nobody was there for a while.
    (0..2).for_each(|_| listener.port.hang_up());
    let mut host = HostV2::on(listener.port.clone());
    host.assert_silent_for(Duration::from_millis(100));
    for _ in 0..3 {
        host.connect(32, WINDOW);
        host.open(1, &exec("sleep", 100));
        wait_until(|| listener.running.load(Ordering::SeqCst) == 1);
        listener.port.hang_up();
        // At once, and so before the old command is over: nothing of this may be lost.
        let mut next = HostV2::on(listener.port.clone());
        assert_serves(&mut next);
        wait_until(|| listener.running.load(Ordering::SeqCst) == 0);
        listener.port.hang_up();
    }
    assert_eq!(listener.opened.load(Ordering::SeqCst), 1);
    host.connect(32, WINDOW);
    host.open(1, &exec("sleep", 0));
    wait_until(|| listener.running.load(Ordering::SeqCst) == 1);
    listener.stop();
}

#[test]
fn a_port_is_opened_again_after_a_mistake_of_its_hosts() {
    let listener = Listener::new();
    let mut host = HostV2::on(listener.port.clone());
    assert_serves(&mut host);
    host.end.write(&[0xFF; 9]);
    wait_until(|| listener.opened.load(Ordering::SeqCst) == 2);
    assert_serves(&mut host);
    listener.stop();
}

/// Twice, for a broker that takes the first for the answer to a HELLO that was lost.
fn assert_asks_for_a_session(host: &mut HostV2<PretendPort>) {
    for _ in 0..2 {
        let told = host.next();
        assert_eq!((told.kind, told.stream_id), (FrameType::Hello, 0));
        assert_eq!(HelloV2::decode(&told.payload).unwrap().session, Some(NO_SESSION));
    }
}

/// The host's broker isn't told when an agent goes, and whoever waits for a command of its would wait on.
#[test]
fn a_new_agent_has_a_host_that_says_nothing_begin_a_session_anew() {
    let listener = Listener::new();
    let mut host = HostV2::on(listener.port.clone());
    assert_asks_for_a_session(&mut host);
    // The broker closes its connection at that, and connects again.
    listener.port.hang_up();
    assert_serves(&mut host);
    host.assert_silent_for(HELLO_WITHIN * 2);
    listener.stop();
}

/// The first times may be the rest of a frame that an earlier agent left half written.
#[test]
fn a_host_that_says_nothing_is_asked_until_it_does() {
    let listener = Listener::new();
    let mut host = HostV2::on(listener.port.clone());
    for _ in 0..3 {
        assert_asks_for_a_session(&mut host);
    }
    assert_serves(&mut host);
    listener.stop();
}

/// Whatever is left of the last frame for an agent that is gone, this one asks and then takes the next HELLO.
#[test]
fn a_host_that_goes_on_with_an_old_session_is_told_to_begin_a_new_one() {
    let credit = encode_frame(FrameType::Credit, 1, &CreditPayload(4096).encode()).unwrap();
    let data = encode_frame(FrameType::Data, 1, &[b'x'; MAX_PAYLOAD_LEN]).unwrap();
    // It seems to be a HELLO's, and goes on for longer than there will ever be anything.
    let mut endless = encode_frame(FrameType::Hello, 0, &[b'{'; MAX_PAYLOAD_LEN]).unwrap();
    endless.truncate(100);
    let mut left: Vec<Vec<u8>> =
        (0..=credit.len()).map(|left| credit[credit.len() - left..].to_vec()).collect();
    left.extend([4096, 32 * 1024, data.len() - 1, data.len()].map(|left| data[data.len() - left..].to_vec()));
    left.push(endless);
    thread::scope(|scope| {
        for left in left {
            scope.spawn(move || {
                let listener = Listener::new();
                let mut host = HostV2::on(listener.port.clone());
                host.end.write(&left);
                // Its clients still ask for something now and then, which all goes nowhere.
                host.open(9, &exec("print", 1));
                assert_asks_for_a_session(&mut host);
                assert_serves(&mut host);
                listener.stop();
            });
        }
    });
}

#[test]
fn a_session_that_ended_with_an_error_is_not_left_to_the_host() {
    let listener = Listener::new();
    let mut host = HostV2::on(listener.port.clone());
    assert_serves(&mut host);
    host.end.write(&[0xFF; 9]);
    assert_asks_for_a_session(&mut host);
    assert_serves(&mut host);
    listener.stop();
}

/// As for a newer agent: what runs goes on to its RESULT, and nothing is begun after that.
#[test]
fn the_port_is_only_given_up_when_nothing_runs_for_the_host() {
    let listener = Listener::new();
    let mut host = HostV2::on(listener.port.clone());
    assert_serves(&mut host);
    host.open(2, &exec("sleep", 100));
    host.open(3, &exec("print", 300_000));
    wait_until(|| listener.running.load(Ordering::SeqCst) == 2);
    assert!(!listener.served.end_if_idle());
    assert_eq!(host.finish(3).stdout.len(), 300_000);
    assert!(!listener.served.end_if_idle(), "the other still runs");
    // It was refused, so the host is served on.
    host.open(4, &exec("print", 1));
    assert_eq!(host.finish(4).stdout, b"x");
    host.cancel(2);
    assert_eq!(host.finish(2).exec_result().error, Some(ExecError::Cancelled));
    wait_until(|| listener.served.end_if_idle());
    // Its last word, so the host has no session with the next agent.
    while host.next().kind != FrameType::Hello {}
    wait_until(|| listener.listening.is_finished());
    host.open(5, &exec("print", 1));
    host.assert_silent_for(LOOK_AGAIN_AFTER * 3);
    assert_eq!(listener.running.load(Ordering::SeqCst), 0);
    listener.stop();
}

/// For an agent that has no quiet moment. The host may ask the next one at once.
#[test]
fn an_agent_that_is_to_go_starts_nothing_new_and_says_so() {
    let listener = Listener::new();
    let mut host = HostV2::on(listener.port.clone());
    assert_serves(&mut host);
    // What ran for that counts itself out only after its RESULT.
    wait_until(|| listener.running.load(Ordering::SeqCst) == 0);
    host.open(2, &exec("sleep", 0));
    wait_until(|| listener.running.load(Ordering::SeqCst) == 1);
    listener.served.refuse_new(true);
    for (stream_id, open) in [(3, exec("print", 1)), (4, get(1)), (5, put())] {
        host.open(stream_id, &open);
        let refused = host.finish(stream_id);
        let error = if stream_id == 3 { refused.exec_result().error } else { refused.cp_result().error };
        assert_eq!(error, Some(ExecError::AgentUnreachable));
    }
    assert_eq!(listener.running.load(Ordering::SeqCst), 1, "only the one from before");
    // The same goes for the next host, and is over when the agent stays after all.
    listener.port.hang_up();
    host.connect(32, WINDOW);
    host.open(1, &exec("print", 1));
    assert_eq!(host.finish(1).exec_result().error, Some(ExecError::AgentUnreachable));
    listener.served.refuse_new(false);
    host.open(2, &exec("print", 1));
    assert_eq!(host.finish(2).stdout, b"x");
    listener.stop();
}

/// An OPEN can be on its way when the agent goes. Nobody reads it, and so nobody else could say that nothing
/// was started for it.
#[test]
fn the_last_word_refuses_what_is_on_its_way() {
    let listener = Listener::new();
    let mut host = HostV2::on(listener.port.clone());
    assert_serves(&mut host);
    host.open(2, &exec("print", 1));
    assert_eq!(host.finish(2).stdout, b"x");
    wait_until(|| listener.served.end_if_idle());
    host.open(3, &exec("print", 1));
    host.open(4, &get(1));
    assert_eq!(host.finish(3).exec_result().error, Some(ExecError::AgentUnreachable));
    assert_eq!(host.finish(4).cp_result().error, Some(ExecError::AgentUnreachable));
    // More than a broker has on their way, and then the end of the session.
    let mut next = 5;
    loop {
        let told = host.next();
        if told.kind == FrameType::Hello {
            assert_eq!(HelloV2::decode(&told.payload).unwrap().session, Some(NO_SESSION));
            break;
        }
        assert_eq!((told.kind, told.stream_id), (FrameType::Result, next));
        next += 1;
    }
    assert!(next > DEFAULT_MAX_STREAMS, "{next}");
    assert_eq!(listener.running.load(Ordering::SeqCst), 0);
    listener.stop();
}

#[test]
fn a_port_that_isnt_there_is_waited_for() {
    let listener = Listener::new();
    let mut host = HostV2::on(listener.port.clone());
    assert_serves(&mut host);
    let port = listener.ports.lock().unwrap().pop().unwrap();
    // The one that is open already is given up once the host broke its rules.
    host.end.write(&[0xFF; 9]);
    wait_until(|| listener.opened.load(Ordering::SeqCst) >= 2);
    listener.ports.lock().unwrap().push(port);
    assert_asks_for_a_session(&mut host);
    assert_serves(&mut host);
    listener.ports.lock().unwrap().clear();
    listener.stop();
}
