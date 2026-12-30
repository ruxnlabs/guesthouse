//! The start of a session, which a guest may leave unanswered for as long as it likes.

#![cfg(unix)]

mod support;

use guesthouse_agent_broker::{Broker, BrokerConfig};
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};
use support::{End, PATIENCE, QUIET, exec, start_with, temp_socket};

#[test]
fn a_hello_that_nobody_answers_is_over_in_time() {
    let (host, _guest) = UnixStream::pair().unwrap();
    let config = BrokerConfig { hello_wait: QUIET, ..BrokerConfig::new(temp_socket("no-answer")) };
    let socket = config.socket_path.clone();
    let began = Instant::now();
    assert!(Broker::start_unix(config, host).is_err());
    assert!(began.elapsed() >= QUIET && began.elapsed() < PATIENCE);
    assert!(!socket.exists(), "a socket without a guest behind it");
}

#[test]
fn whoever_waits_for_the_answer_can_stop_at_any_time() {
    let (host, _guest) = UnixStream::pair().unwrap();
    let stop = AtomicBool::new(false);
    thread::scope(|scope| {
        let config = BrokerConfig::new(temp_socket("stopped"));
        let waiting = scope.spawn(|| Broker::start_unix_unless(config, host, &stop).is_err());
        thread::sleep(QUIET);
        assert!(!waiting.is_finished());
        let stopped = Instant::now();
        stop.store(true, Ordering::SeqCst);
        assert!(waiting.join().unwrap());
        assert!(stopped.elapsed() < Duration::from_secs(2));
    });
}

#[test]
fn a_session_is_quiet_for_as_long_as_it_likes_once_it_began() {
    let config =
        BrokerConfig { hello_wait: QUIET, frame_wait: QUIET, ..BrokerConfig::new(temp_socket("quiet")) };
    let (broker, mut guest) = start_with(config);
    thread::sleep(3 * QUIET);
    let mut client = End::asking(&broker, &exec());
    let command = guest.next_open();
    guest.finish(command);
    assert_eq!(client.result()["exit_code"], 0);
    broker.shutdown();
}

#[test]
fn a_broker_leaves_the_socket_of_the_one_that_came_after_it() {
    let path = temp_socket("successor");
    let (old, _old_guest) = start_with(BrokerConfig::new(&path));
    let (new, mut guest) = start_with(BrokerConfig::new(&path));
    old.shutdown();
    let mut client = End::asking(&new, &exec());
    let command = guest.next_open();
    guest.finish(command);
    assert_eq!(client.result()["exit_code"], 0);
    new.shutdown();
    assert!(!path.exists());
}
