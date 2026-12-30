//! Which of the guest's HELLOs is the answer to the broker's, on a port where those of earlier agents may still
//! be on their way.

#![cfg(unix)]

mod support;

use guesthouse_agent_broker::{Broker, BrokerConfig, BrokerHandle};
use guesthouse_agent_proto::{Frame, FrameType, Hello, OpenRequest, STREAM_CONTROL, write_frame};
use guesthouse_guest_exec::start::HELLO_WITHIN;
use guesthouse_guest_exec::v2::NO_SESSION;
use std::io::{self, Write};
use std::os::unix::net::UnixStream;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use support::{
    End, NEW_FEATURES, OLD_FEATURES, PATIENCE, QUIET, exec, exec_unprivileged, guest_hello, hello_of,
    next_hello, temp_socket,
};

/// A broker that waits for the answer to its HELLO, and the guest's end.
fn waiting() -> (JoinHandle<io::Result<BrokerHandle>>, End) {
    let (host, guest) = UnixStream::pair().unwrap();
    let config = BrokerConfig { frame_wait: QUIET, ..BrokerConfig::new(temp_socket("start")) };
    (thread::spawn(move || Broker::start_unix(config, host)), End::new(guest))
}

/// Has a client ask for that, which has to run.
fn assert_runs(broker: &BrokerHandle, guest: &mut End, request: &OpenRequest) {
    let mut client = End::asking(broker, request);
    let command = guest.next_open();
    guest.finish(command);
    assert_eq!(client.result()["exit_code"], 0);
}

#[test]
fn an_answer_to_another_hello_starts_nothing_however_late_it_comes() {
    let (starting, mut guest) = waiting();
    let session = next_hello(&mut guest.0);
    // An earlier agent could do the same, or more, and said so to an earlier broker.
    for other in [session - 1, session ^ 1, u64::MAX, 1] {
        guest.write(&hello_of(&NEW_FEATURES, Some(other)));
    }
    thread::sleep(QUIET);
    assert!(!starting.is_finished(), "nobody has answered yet");
    guest.write(&hello_of(&NEW_FEATURES, Some(session)));
    let broker = starting.join().unwrap().unwrap();
    assert_runs(&broker, &mut guest, &exec_unprivileged());
    assert!(broker.is_alive());
    broker.shutdown();
}

/// An agent from before the number may have said it and be gone, with one of today in its place.
#[test]
fn an_answer_without_a_number_waits_a_moment_for_one_with_it() {
    let (starting, mut guest) = waiting();
    let session = next_hello(&mut guest.0);
    guest.write(&guest_hello(&NEW_FEATURES));
    thread::sleep(QUIET);
    assert!(!starting.is_finished(), "the agent that is there may still answer");
    guest.write(&hello_of(&NEW_FEATURES, Some(session)));
    let broker = starting.join().unwrap().unwrap();
    // The promise is the one of the agent that is there, and the session goes on.
    assert_runs(&broker, &mut guest, &exec_unprivileged());
    assert!(broker.is_alive());
    broker.shutdown();
}

/// One of today that never got the HELLO, as the agent before it did, asks for another.
#[test]
fn an_answer_without_a_number_is_nothing_once_an_agent_asks_for_a_session() {
    let (starting, mut guest) = waiting();
    next_hello(&mut guest.0);
    guest.write(&guest_hello(&NEW_FEATURES));
    thread::sleep(HELLO_WITHIN);
    guest.write(&hello_of(&NEW_FEATURES, Some(NO_SESSION)));
    let session = next_hello(&mut guest.0);
    thread::sleep(2 * HELLO_WITHIN);
    assert!(!starting.is_finished(), "it has the time that a HELLO has");
    guest.write(&hello_of(&NEW_FEATURES, Some(session)));
    let broker = starting.join().unwrap().unwrap();
    assert_runs(&broker, &mut guest, &exec_unprivileged());
    broker.shutdown();
}

#[test]
fn a_guest_that_says_more_before_it_is_asked_has_no_session_without_a_number() {
    let (starting, mut guest) = waiting();
    next_hello(&mut guest.0);
    guest.write(&guest_hello(&OLD_FEATURES));
    guest.0.write_all(&[4, 0, 0]).unwrap();
    assert!(starting.join().unwrap().is_err());
}

/// Such an answer may be a dead agent's, and nothing tells.
#[test]
fn an_answer_without_a_number_never_promises_a_command_without_admin_rights() {
    let (starting, mut guest) = waiting();
    next_hello(&mut guest.0);
    guest.write(&guest_hello(&NEW_FEATURES));
    let broker = starting.join().unwrap().unwrap();
    assert_eq!(End::asking(&broker, &exec_unprivileged()).result()["reason"], "permission_denied");
    // Nothing of that got to the guest, and all else is as with any older one.
    assert_runs(&broker, &mut guest, &exec());
    broker.shutdown();
}

#[test]
fn a_guest_that_asks_is_told_again_and_only_the_last_hello_counts() {
    let (starting, mut guest) = waiting();
    let first = next_hello(&mut guest.0);
    // It asks twice each time, and may have got the first HELLO after all.
    let asking = hello_of(&NEW_FEATURES, Some(NO_SESSION));
    (0..2).for_each(|_| guest.write(&asking));
    guest.write(&hello_of(&NEW_FEATURES, Some(first)));
    let [second, third] = [(); 2].map(|()| next_hello(&mut guest.0));
    assert!(first != second && second != third && third != NO_SESSION);
    guest.write(&hello_of(&NEW_FEATURES, Some(second)));
    thread::sleep(QUIET);
    assert!(!starting.is_finished(), "the guest is to answer once more, which would end the session");
    guest.write(&hello_of(&NEW_FEATURES, Some(third)));
    let broker = starting.join().unwrap().unwrap();
    assert_runs(&broker, &mut guest, &exec());
    broker.shutdown();
}

#[test]
fn a_guest_that_only_ever_asks_is_given_up() {
    let (starting, mut guest) = waiting();
    next_hello(&mut guest.0);
    let asking = hello_of(&NEW_FEATURES, Some(NO_SESSION));
    let asked = Instant::now();
    // It doesn't read what it is told either.
    while !starting.is_finished() {
        let _ = write_frame(&mut guest.0, &asking);
        assert!(asked.elapsed() < PATIENCE);
    }
    assert!(starting.join().unwrap().is_err());
}

#[test]
fn a_frame_that_was_cut_off_hides_no_answer() {
    let mut endless = Vec::new();
    write_frame(&mut endless, &Frame::new(FrameType::Hello, STREAM_CONTROL, vec![b'{'; 60_000])).unwrap();
    let mut cut = Vec::new();
    write_frame(&mut cut, &guest_hello(&NEW_FEATURES)).unwrap();
    for (before, length) in [(&endless, 10), (&endless, 40_000), (&cut, 9), (&cut, cut.len() - 1)] {
        let (starting, mut guest) = waiting();
        let session = next_hello(&mut guest.0);
        guest.0.write_all(&before[..length]).unwrap();
        guest.write(&hello_of(&NEW_FEATURES, Some(session)));
        let answered = Instant::now();
        let broker = starting.join().unwrap().unwrap();
        assert!(answered.elapsed() < Duration::from_secs(1), "it took {:?}", answered.elapsed());
        assert_runs(&broker, &mut guest, &exec());
        broker.shutdown();
    }
}

#[test]
fn what_comes_right_behind_the_answer_belongs_to_the_session() {
    // Another HELLO is the end of it, in one piece with the answer or not.
    let (starting, mut guest) = waiting();
    let session = next_hello(&mut guest.0);
    let mut words = Vec::new();
    write_frame(&mut words, &hello_of(&NEW_FEATURES, Some(session))).unwrap();
    write_frame(&mut words, &hello_of(&NEW_FEATURES, Some(NO_SESSION))).unwrap();
    guest.0.write_all(&words).unwrap();
    let broker = starting.join().unwrap().unwrap();
    let until = Instant::now() + PATIENCE;
    while broker.is_alive() {
        assert!(Instant::now() < until, "the session goes on");
        thread::sleep(QUIET / 30);
    }
    broker.shutdown();

    // So is a frame that never gets whole.
    let (starting, mut guest) = waiting();
    let session = next_hello(&mut guest.0);
    let length = words.len();
    words.clear();
    write_frame(&mut words, &hello_of(&NEW_FEATURES, Some(session))).unwrap();
    words.extend([4, 0, 0]);
    assert!(words.len() < length);
    guest.0.write_all(&words).unwrap();
    let broker = starting.join().unwrap().unwrap();
    let began = Instant::now();
    while broker.is_alive() {
        assert!(began.elapsed() < PATIENCE, "the session goes on");
        thread::sleep(QUIET / 30);
    }
    broker.shutdown();
}

#[test]
fn a_client_never_hears_the_number() {
    let (starting, mut guest) = waiting();
    let session = next_hello(&mut guest.0);
    guest.write(&hello_of(&NEW_FEATURES, Some(session)));
    let broker = starting.join().unwrap().unwrap();
    let mut client = End::client(&broker);
    client.write(&guest_hello(&[]));
    let answer = client.next();
    assert_eq!(answer.decode_json::<Hello>().unwrap().session, None);
    assert!(!String::from_utf8(answer.payload).unwrap().contains("session"));
    broker.shutdown();
}

#[test]
fn a_broker_never_replaces_a_symlink_or_regular_file_at_socket_path() {
    use std::fs;
    use std::os::unix::fs::symlink;
    use std::os::unix::net::UnixListener;

    let dir = temp_socket("socket-type").parent().unwrap().join(format!(
        "socket-type-check-{}",
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
    ));
    fs::create_dir_all(&dir).unwrap();

    let start_at = |path: &std::path::Path| {
        let (host, guest) = UnixStream::pair().unwrap();
        let config = BrokerConfig { frame_wait: QUIET, ..BrokerConfig::new(path) };
        let starting = thread::spawn(move || Broker::start_unix(config, host));
        let mut guest = End::new(guest);
        let session = next_hello(&mut guest.0);
        guest.write(&hello_of(&NEW_FEATURES, Some(session)));
        (starting.join().unwrap(), guest)
    };

    // 1. Symlink pointing to a regular file: must refuse with AlreadyExists and leave both intact.
    let victim = dir.join("victim.txt");
    fs::write(&victim, b"keep-me").unwrap();
    let sym_to_file = dir.join("sym-file.sock");
    symlink(&victim, &sym_to_file).unwrap();
    let (res, _guest) = start_at(&sym_to_file);
    assert_eq!(res.err().unwrap().kind(), io::ErrorKind::AlreadyExists);
    assert!(fs::symlink_metadata(&sym_to_file).unwrap().file_type().is_symlink());
    assert_eq!(fs::read(&victim).unwrap(), b"keep-me");

    // 2. Symlink pointing to a real socket: still a symlink, must refuse and leave symlink intact.
    let real_sock = dir.join("real.sock");
    let _listener = UnixListener::bind(&real_sock).unwrap();
    let sym_to_sock = dir.join("sym-sock.sock");
    symlink(&real_sock, &sym_to_sock).unwrap();
    let (res, _guest) = start_at(&sym_to_sock);
    assert_eq!(res.err().unwrap().kind(), io::ErrorKind::AlreadyExists);
    assert!(fs::symlink_metadata(&sym_to_sock).unwrap().file_type().is_symlink());

    // 3. Dangling symlink: must also refuse with AlreadyExists and leave the link intact.
    let sym_dangling = dir.join("sym-dangling.sock");
    symlink(dir.join("does-not-exist"), &sym_dangling).unwrap();
    let (res, _guest) = start_at(&sym_dangling);
    assert_eq!(res.err().unwrap().kind(), io::ErrorKind::AlreadyExists);
    assert!(fs::symlink_metadata(&sym_dangling).unwrap().file_type().is_symlink());

    // 4. Regular file at socket_path: must refuse with AlreadyExists and keep its contents.
    let regular = dir.join("regular.sock");
    fs::write(&regular, b"do-not-delete").unwrap();
    let (res, _guest) = start_at(&regular);
    assert_eq!(res.err().unwrap().kind(), io::ErrorKind::AlreadyExists);
    assert_eq!(fs::read(&regular).unwrap(), b"do-not-delete");

    // 5. Stale Unix socket at socket_path: removed and replaced normally.
    let stale = dir.join("stale.sock");
    drop(UnixListener::bind(&stale).unwrap());
    let (res, _guest) = start_at(&stale);
    let broker = res.expect("stale Unix socket should be replaced");
    broker.shutdown();

    let _ = fs::remove_dir_all(&dir);
}
