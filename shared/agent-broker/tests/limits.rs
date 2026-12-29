//! How much of the broker its clients and its guest can take up.

#![cfg(unix)]

mod support;

use guesthouse_agent_broker::{BrokerConfig, BrokerHandle};
use guesthouse_agent_proto::{CLIENT_STREAM_ID, Frame, FrameType, MAX_PAYLOAD, write_frame};
use std::io::Write;
use std::thread;
use std::time::Instant;
use support::{End, PATIENCE, QUIET, WINDOW, cp_in, exec, start_with, temp_socket};

#[test]
fn a_client_has_to_ask_for_something_in_time() {
    let config = BrokerConfig { open_wait: 2 * QUIET, ..BrokerConfig::new(temp_socket("open-wait")) };
    let (broker, mut guest) = start_with(config);
    let began = Instant::now();
    let mut silent = End::client(&broker);
    // This one always has a little more to say, but never a whole OPEN.
    let mut slow = End::client(&broker);
    let mut trickle = slow.0.try_clone().unwrap();
    thread::spawn(move || {
        while trickle.write_all(&[2]).is_ok() {
            thread::sleep(QUIET / 3);
        }
    });
    assert!(silent.is_over() && slow.is_over());
    assert!(began.elapsed() >= 2 * QUIET && began.elapsed() < PATIENCE);
    assert_eq!(guest.until_quiet(), []);
    broker.shutdown();
}

#[test]
fn a_client_too_many_hears_that_and_a_place_is_free_once_one_leaves() {
    let config = BrokerConfig { most_clients: 2, ..BrokerConfig::new(temp_socket("clients")) };
    let (broker, mut guest) = start_with(config);
    let first = End::client(&broker);
    let _second = End::client(&broker);
    let refused = End::client(&broker).result();
    assert_eq!((&refused["error"], &refused["reason"]), (&"start_failed".into(), &"busy".into()));
    drop(first);
    thread::sleep(QUIET);
    let mut client = End::asking(&broker, &exec());
    let command = guest.next_open();
    guest.finish(command);
    assert_eq!(client.result()["exit_code"], 0);
    broker.shutdown();
}

/// As one whose process stands still. The guest has confirmed the end, so nothing is waited for but the client.
#[test]
fn a_client_that_cancels_and_reads_nothing_gives_its_place_back() {
    let socket = temp_socket("cancel-unread");
    let config = BrokerConfig { most_clients: 1, cancel_wait: QUIET, ..BrokerConfig::new(socket) };
    let (broker, mut guest) = start_with(config);
    let mut stuck = End::asking(&broker, &exec());
    let command = guest.next_open();
    // Until no credit comes back for it, as the client's socket is full.
    let block = vec![b'x'; MAX_PAYLOAD / 2];
    let mut window = WINDOW;
    loop {
        while window >= block.len() {
            guest.send(FrameType::Stdout, command, &block);
            window -= block.len();
        }
        let credit: usize =
            guest.frames_until_quiet().iter().map(|frame| frame.credit_bytes().unwrap() as usize).sum();
        if credit == 0 {
            break;
        }
        window += credit;
    }
    stuck.write(&Frame::cancel(CLIENT_STREAM_ID));
    assert_eq!(guest.next(), Frame::cancel(command));
    guest.finish(command);
    let until = Instant::now() + PATIENCE;
    loop {
        let mut next = End::asking(&broker, &exec());
        // Whoever has no place hears so at once.
        if next.until_quiet().is_empty() {
            break;
        }
        assert!(Instant::now() < until, "it keeps its place");
    }
    drop(stuck);
    broker.shutdown();
}

#[test]
fn the_one_stream_there_is_can_be_had_again_as_soon_as_its_result_is_here() {
    let config = BrokerConfig { max_streams: 1, ..BrokerConfig::new(temp_socket("one-stream")) };
    let (broker, mut guest) = start_with(config);
    for _ in 0..20 {
        let mut client = End::asking(&broker, &exec());
        let command = guest.next_open();
        let refused = End::asking(&broker, &exec()).result();
        assert_eq!((&refused["error"], &refused["reason"]), (&"start_failed".into(), &"busy".into()));
        guest.finish(command);
        assert_eq!(client.result()["exit_code"], 0);
    }
    broker.shutdown();
}

#[test]
fn a_cancelled_stream_is_known_until_a_while_after_the_guest_could_hear_of_it() {
    let config = BrokerConfig { tombstone_ttl: QUIET, ..BrokerConfig::new(temp_socket("late-cancel")) };
    let (broker, mut guest) = start_with(config);
    let command = End::asking(&broker, &exec());
    let cancelled = guest.next_open();
    // This guest takes a while to read on, and the CANCEL is behind all of a file that is on its way.
    let mut copy = End::asking(&broker, &cp_in());
    let stream = guest.next_open();
    guest.write(&Frame::credit(stream, 64 * 1024 * 1024));
    copy.0.set_write_timeout(Some(QUIET)).unwrap();
    let data = Frame::new(FrameType::Data, CLIENT_STREAM_ID, vec![7; MAX_PAYLOAD]);
    while write_frame(&mut copy.0, &data).is_ok() {}
    drop(command);
    thread::sleep(3 * QUIET);

    while guest.next().frame_type != FrameType::Cancel {}
    guest.finish(cancelled);
    let mut other = End::asking(&broker, &exec());
    let next = loop {
        let frame = guest.next();
        if frame.frame_type == FrameType::Open {
            break frame.stream_id;
        }
    };
    guest.finish(next);
    assert_eq!(other.result()["exit_code"], 0);
    broker.shutdown();
}

/// A cancelled command, and one beside it that goes on.
fn cancelled_beside_another(name: &str) -> (BrokerHandle, End, End, u32, u32) {
    let config = BrokerConfig { tombstone_ttl: QUIET, ..BrokerConfig::new(temp_socket(name)) };
    let (broker, mut guest) = start_with(config);
    let client = End::asking(&broker, &exec());
    let cancelled = guest.next_open();
    let other = End::asking(&broker, &exec());
    let running = guest.next_open();
    drop(client);
    assert_eq!(guest.next(), Frame::cancel(cancelled));
    (broker, guest, other, cancelled, running)
}

#[test]
fn a_pause_of_the_vm_takes_nothing_of_the_time_for_a_cancelled_stream() {
    let (broker, mut guest, mut other, cancelled, running) = cancelled_beside_another("pause");
    for _ in 0..3 {
        guest.send(FrameType::Stdout, running, b"on");
        guest.send(FrameType::Stdout, cancelled, b"late");
        assert_eq!(other.next().payload, b"on");
        // Nothing is said meanwhile, which is all that a pause is from here.
        thread::sleep(2 * QUIET);
    }
    guest.finish(cancelled);
    guest.finish(running);
    assert_eq!(other.result()["exit_code"], 0);
    assert!(broker.is_alive());
    broker.shutdown();
}

#[test]
fn a_guest_that_runs_on_has_no_more_time_than_that_for_a_cancelled_stream() {
    let (broker, mut guest, mut other, cancelled, running) = cancelled_beside_another("late-result");
    // Each round is some of its time, which together is twice what it has.
    for _ in 0..200 {
        guest.send(FrameType::Stdout, running, b"on");
        assert_eq!(other.next().payload, b"on");
        thread::sleep(QUIET / 100);
    }
    guest.finish(cancelled);
    assert_eq!(other.result()["reason"], "connection_lost");
    broker.shutdown();
}

#[test]
fn a_guest_that_sends_more_than_it_has_credit_for_loses_the_connection() {
    let (broker, mut guest) = start_with(BrokerConfig::new(temp_socket("past-window")));
    let mut client = End::asking(&broker, &exec());
    let command = guest.next_open();
    let full = vec![b'x'; MAX_PAYLOAD];
    // All of the window, and what it gets back for that, is its own to send.
    for _ in 0..3 {
        for _ in 0..WINDOW / MAX_PAYLOAD {
            guest.send(FrameType::Stdout, command, &full);
        }
        let read: usize = (0..WINDOW / MAX_PAYLOAD).map(|_| client.next().payload.len()).sum();
        assert_eq!(read, WINDOW);
        let mut back = 0;
        while back < WINDOW {
            back += guest.next().credit_bytes().unwrap() as usize;
        }
        assert_eq!(back, WINDOW);
    }
    assert!(broker.is_alive());
    // The client's socket takes less than one window of this, so that is the most that comes back.
    let mut words = Vec::new();
    for _ in 0..3 * WINDOW / MAX_PAYLOAD {
        write_frame(&mut words, &Frame::new(FrameType::Stdout, command, full.clone())).unwrap();
    }
    // Nobody reads the rest of it.
    guest.0.set_write_timeout(Some(QUIET)).unwrap();
    let _ = guest.0.write_all(&words);
    let end = Instant::now() + PATIENCE;
    while broker.is_alive() && Instant::now() < end {
        thread::sleep(QUIET / 10);
    }
    assert!(!broker.is_alive());
    let last = client.frames_until_quiet().pop().unwrap();
    assert_eq!(last.decode_json::<serde_json::Value>().unwrap()["reason"], "connection_lost");
    broker.shutdown();
}
