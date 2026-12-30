//! That no thread stays behind for a client once its session is over. This is a program of its own, as it counts
//! the threads of all of it.

#![cfg(target_os = "linux")]

mod support;

use guesthouse_agent_broker::BrokerHandle;
use guesthouse_agent_proto::{FrameType, MAX_PAYLOAD};
use std::io::Read;
use std::thread;
use std::time::{Duration, Instant};
use support::{End, QUIET, WINDOW, exec, start};

/// Longer than a client has to read what is left for it.
const SOON: Duration = Duration::from_secs(3);

fn threads() -> usize {
    std::fs::read_dir("/proc/self/task").unwrap().count()
}

fn wait_for_threads(most: usize) {
    let until = Instant::now() + SOON;
    while threads() > most {
        assert!(Instant::now() < until, "{} threads, and {most} before", threads());
        thread::sleep(QUIET / 30);
    }
}

/// A client whose output is more than its socket holds, so that some is still in the broker.
fn with_much_to_read(broker: &BrokerHandle, guest: &mut End) -> (End, u32) {
    let client = End::asking(broker, &exec());
    let command = guest.next_open();
    for _ in 0..WINDOW / MAX_PAYLOAD {
        guest.send(FrameType::Stdout, command, &vec![b'x'; MAX_PAYLOAD]);
    }
    (client, command)
}

#[test]
fn nobody_waits_for_a_client_that_doesnt_read_once_the_session_is_over() {
    let before = threads();
    let mut silent = Vec::new();
    for round in 0..4 {
        let (broker, mut guest) = start("silent-reader");
        let (client, command) = with_much_to_read(&broker, &mut guest);
        // One that was over before, too, and one whose guest goes first.
        if round % 2 == 0 {
            guest.finish(command);
        }
        thread::sleep(QUIET);
        if round > 1 {
            drop(guest);
        }
        let ended = Instant::now();
        broker.shutdown();
        assert!(ended.elapsed() < Duration::from_secs(1), "the broker's end took {:?}", ended.elapsed());
        silent.push(client);
    }
    // This one takes a little now and then, which would go on for minutes.
    let (broker, mut guest) = start("trickle");
    let (mut client, _) = with_much_to_read(&broker, &mut guest);
    broker.shutdown();
    let trickle = thread::spawn(move || {
        let until = Instant::now() + SOON;
        while Instant::now() < until && client.0.read(&mut [0; 512]).is_ok_and(|read| read > 0) {
            thread::sleep(QUIET / 10);
        }
    });
    wait_for_threads(before + 1);
    trickle.join().unwrap();

    // One that is only slow has all that was here, and hears how it ended.
    let (broker, mut guest) = start("slow-reader");
    let (mut client, _) = with_much_to_read(&broker, &mut guest);
    thread::sleep(QUIET);
    broker.shutdown();
    thread::sleep(QUIET);
    let mut read = 0;
    let last = loop {
        let frame = client.next();
        if frame.frame_type != FrameType::Stdout {
            break frame;
        }
        read += frame.payload.len();
    };
    assert_eq!((read, last.frame_type), (WINDOW, FrameType::Result));
    assert_eq!(last.decode_json::<serde_json::Value>().unwrap()["reason"], "connection_lost");

    // As long as the session goes on, a client may take any time.
    let (broker, mut guest) = start("slow-in-session");
    let (mut client, command) = with_much_to_read(&broker, &mut guest);
    guest.finish(command);
    thread::sleep(SOON / 2);
    let said = client.frames_until_quiet();
    assert_eq!(said.last().unwrap().frame_type, FrameType::Result);
    assert_eq!(
        said.iter().map(|frame| frame.payload.len()).sum::<usize>() / MAX_PAYLOAD,
        WINDOW / MAX_PAYLOAD
    );
    broker.shutdown();
    wait_for_threads(before);
}
