//! A guest that stops in the middle of a frame, as when its agent dies there, and what comes after that.

#![cfg(unix)]

mod support;

use guesthouse_agent_broker::{Broker, BrokerConfig, BrokerHandle, GuestRuns};
use guesthouse_agent_proto::{ExecResult, Frame, FrameType, HEADER_LEN, MAX_PAYLOAD, write_frame};
use std::io::Write;
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};
use support::{End, OLD_FEATURES, PATIENCE, QUIET, exec, guest_hello, start_with, temp_socket};

fn config(name: &str) -> BrokerConfig {
    BrokerConfig { frame_wait: QUIET, ..BrokerConfig::new(temp_socket(name)) }
}

fn bytes_of(frame: &Frame) -> Vec<u8> {
    let mut bytes = Vec::new();
    write_frame(&mut bytes, frame).unwrap();
    bytes
}

/// The most output there can be in a frame, without its last `missing` bytes.
fn output_without(stream_id: u32, missing: usize) -> Vec<u8> {
    let mut bytes = bytes_of(&Frame::new(FrameType::Stdout, stream_id, vec![b'x'; MAX_PAYLOAD]));
    bytes.truncate(bytes.len() - missing);
    bytes
}

fn wait_for_end(broker: &BrokerHandle, within: Duration) {
    let end = Instant::now() + within;
    while broker.is_alive() {
        assert!(Instant::now() < end, "the session goes on");
        thread::sleep(QUIET / 30);
    }
}

#[test]
fn a_frame_that_stops_halfway_ends_the_session_for_all() {
    let (broker, mut guest) = start_with(config("half"));
    let mut clients = [End::asking(&broker, &exec()), End::asking(&broker, &exec())];
    let command = guest.next_open();
    guest.next_open();
    let died = Instant::now();
    guest.0.write_all(&output_without(command, MAX_PAYLOAD - 4096)).unwrap();
    for client in &mut clients {
        assert_eq!(client.next().decode_json::<ExecResult>().unwrap(), ExecResult::connection_lost());
    }
    assert!(died.elapsed() >= QUIET && died.elapsed() < 10 * QUIET, "it took {:?}", died.elapsed());
    assert!(!broker.is_alive());
    broker.shutdown();
}

#[test]
fn a_new_agent_is_heard_however_much_the_last_one_left_out() {
    let short = (1..=HEADER_LEN + 1).chain([90, 100, 110]);
    let lengths = short.chain([4096, MAX_PAYLOAD - 4096, MAX_PAYLOAD, MAX_PAYLOAD + HEADER_LEN - 1]);
    thread::scope(|scope| lengths.for_each(|missing| drop(scope.spawn(move || a_restart(missing)))));
}

/// An agent dies `missing` bytes before the end of a frame, and the next one asks for a session until it gets
/// one.
fn a_restart(missing: usize) {
    let (broker, mut guest) = start_with(config("restart"));
    let mut client = End::asking(&broker, &exec());
    let command = guest.next_open();
    guest.0.write_all(&output_without(command, missing)).unwrap();
    let asking = bytes_of(&guest_hello(&OLD_FEATURES));
    let asked = thread::spawn(move || {
        while guest.0.write_all(&asking).is_ok() {
            thread::sleep(QUIET / 10);
        }
    });
    wait_for_end(&broker, 10 * QUIET);
    let last = client.frames_until_quiet().pop().unwrap();
    assert_eq!(last.decode_json::<ExecResult>().unwrap(), ExecResult::connection_lost(), "{missing} missing");
    broker.shutdown();
    asked.join().unwrap();

    // What was on its way comes out on the next connection, some of it before the broker says HELLO.
    let (host, mut guest) = UnixStream::pair().unwrap();
    let rest = output_without(command, 0).split_off(MAX_PAYLOAD + HEADER_LEN - missing);
    let guest = thread::spawn(move || {
        guest.write_all(&rest).unwrap();
        let mut answer = End::new(guest.try_clone().unwrap());
        assert_eq!(answer.next().frame_type, FrameType::Hello);
        guest.write_all(&rest).unwrap();
        answer.write(&guest_hello(&OLD_FEATURES));
        End::new(guest)
    });
    let broker = Broker::start_unix(config("restarted"), host).unwrap();
    let mut guest = guest.join().unwrap();
    let mut client = End::asking(&broker, &exec());
    let command = guest.next_open();
    guest.finish(command);
    assert_eq!(client.result()["exit_code"], 0);
    broker.shutdown();
}

/// Its agent died in the middle of a frame, and the VM was paused for a while before the next one came.
#[test]
fn a_half_frame_is_over_in_time_after_a_pause_however_much_comes() {
    let runs = Arc::new(AtomicBool::new(true));
    let asked = runs.clone();
    let guest_runs = GuestRuns::new(move || asked.load(Ordering::SeqCst));
    let (broker, mut guest) = start_with(BrokerConfig { guest_runs, ..config("paused-restart") });
    let mut client = End::asking(&broker, &exec());
    let command = guest.next_open();
    guest.0.write_all(&output_without(command, MAX_PAYLOAD - 4096)).unwrap();
    runs.store(false, Ordering::SeqCst);
    thread::sleep(3 * QUIET);
    assert!(broker.is_alive());
    runs.store(true, Ordering::SeqCst);
    let went_on = Instant::now();
    let asking = bytes_of(&guest_hello(&OLD_FEATURES));
    // Far less than the frame has room for.
    while broker.is_alive() {
        assert!(went_on.elapsed() < 5 * QUIET, "the session goes on");
        let _ = guest.0.write_all(&asking);
        thread::sleep(QUIET / 10);
    }
    assert_eq!(client.result()["reason"], "connection_lost");
    broker.shutdown();
}

#[test]
fn a_guest_that_stands_still_has_as_long_as_that_takes_and_no_longer() {
    let runs = Arc::new(AtomicBool::new(true));
    let asked = runs.clone();
    let guest_runs = GuestRuns::new(move || asked.load(Ordering::SeqCst));
    let (broker, mut guest) = start_with(BrokerConfig { guest_runs, ..config("paused") });
    let mut client = End::asking(&broker, &exec());
    let command = guest.next_open();
    let output = output_without(command, 0);
    let (first, rest) = output.split_at(4096);

    guest.0.write_all(first).unwrap();
    runs.store(false, Ordering::SeqCst);
    thread::sleep(5 * QUIET);
    // It goes on some time after it could.
    runs.store(true, Ordering::SeqCst);
    thread::sleep(QUIET / 3);
    guest.0.write_all(rest).unwrap();
    assert_eq!(client.next().payload.len(), MAX_PAYLOAD);
    assert!(broker.is_alive());

    // This time nothing of it is left to go on.
    guest.0.write_all(first).unwrap();
    runs.store(false, Ordering::SeqCst);
    thread::sleep(3 * QUIET);
    assert!(broker.is_alive());
    runs.store(true, Ordering::SeqCst);
    wait_for_end(&broker, PATIENCE);
    assert_eq!(client.result()["reason"], "connection_lost");
    broker.shutdown();
}
