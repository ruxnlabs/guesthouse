//! What an agent's door does when the agent is to go.

use super::door::{Door, End};
use super::tests::{Folder, TOKEN, rest};
use super::turn::Way;
use super::*;
use crate::exec::test_host::{Host, exec_open};
use guesthouse_guest_exec::{ExecError, OpenKind};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{sleep, spawn};

/// The door, its address, and the token file's folder, which is to outlive it.
fn open_door() -> (Door, SocketAddr, Folder) {
    let folder = Folder::new();
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let address = listener.local_addr().unwrap();
    let here = Ipv4Addr::LOCALHOST.into();
    let door = Door::open(listener, here, folder.token(), Duration::from_secs(5), || None).unwrap();
    (door, address, folder)
}

/// What came in another way is asked for once nobody is at the door, and that it ended is for good.
#[test]
fn an_agent_waits_for_what_runs_beside_the_door() {
    let (door, address, _folder) = open_door();
    let (is_idle, asked) = (Arc::new(AtomicBool::new(false)), Arc::new(AtomicBool::new(false)));
    let (idle, seen) = (is_idle.clone(), asked.clone());
    let rest = move || {
        seen.store(true, Ordering::Relaxed);
        idle.load(Ordering::Relaxed)
    };
    // Somebody whose line hasn't come yet.
    let waiting = TcpStream::connect(address).unwrap();
    sleep(Duration::from_millis(100));
    let serving = spawn(move || door.serve(|script| Some(script.to_owned()), || Way::WhenIdle, rest));
    sleep(Duration::from_millis(1500));
    assert!(!asked.load(Ordering::Relaxed), "somebody is at the door");
    drop(waiting);
    sleep(Duration::from_millis(500));
    assert!(asked.load(Ordering::Relaxed) && !serving.is_finished());
    is_idle.store(true, Ordering::Relaxed);
    assert_eq!(serving.join().unwrap(), End::Changed);
}

/// An agent that is to go now lets those finish who are there, and takes all again if it stays.
#[test]
fn a_door_that_is_held_lets_nobody_in_until_it_is_not() {
    let (door, address, _folder) = open_door();
    let is_held = Arc::new(AtomicBool::new(false));
    let held = is_held.clone();
    let ways = move || if held.load(Ordering::Relaxed) { Way::Now } else { Way::Stay };
    spawn(move || door.serve(|script| Some(script.to_owned()), ways, || false));
    let ask = |mut stream: TcpStream| {
        // It may be closed before this is written.
        let _ = writeln!(stream, "{TOKEN} YQ==");
        let mut said = String::new();
        let _ = stream.read_to_string(&mut said);
        said
    };
    let there = TcpStream::connect(address).unwrap();
    sleep(Duration::from_millis(100));
    is_held.store(true, Ordering::Relaxed);
    sleep(Duration::from_millis(1200));
    assert_eq!(ask(TcpStream::connect(address).unwrap()), "");
    assert_eq!(ask(there), "a");
    is_held.store(false, Ordering::Relaxed);
    sleep(Duration::from_millis(300));
    assert_eq!(ask(TcpStream::connect(address).unwrap()), "a");
}

/// A script can take longer than a hand-over waits, and what comes in another way has to be refused meanwhile.
#[test]
fn an_agent_hears_of_a_hand_over_while_a_script_runs() {
    let (door, address, _folder) = open_door();
    let (runs, heard) = (Arc::new(AtomicBool::new(false)), Arc::new(AtomicBool::new(false)));
    let (is_running, hears) = (runs.clone(), heard.clone());
    let run = move |script: &str| {
        runs.store(true, Ordering::SeqCst);
        let until = Instant::now() + Duration::from_secs(10);
        while !heard.load(Ordering::SeqCst) {
            if Instant::now() > until {
                return Some("nobody was asked".to_owned());
            }
            sleep(Duration::from_millis(20));
        }
        Some(script.to_owned())
    };
    let ways = move || {
        if !is_running.load(Ordering::SeqCst) {
            return Way::Stay;
        }
        hears.store(true, Ordering::SeqCst);
        Way::Now
    };
    let serving = spawn(move || door.serve(run, ways, || true));
    let mut asking = TcpStream::connect(address).unwrap();
    writeln!(asking, "{TOKEN} YQ==").unwrap();
    assert_eq!(rest(asking), "a", "it has its answer all the same");
    assert_eq!(serving.join().unwrap(), End::Changed);
}

/// The service has asked for the agent's end, which takes a while with something at work. Whatever began now would be
/// cut off with it.
#[test]
fn an_agent_that_ends_begins_nothing_new_for_whoever_comes_over_the_network() {
    let (door, address, _folder) = open_door();
    let latch = door.latch();
    spawn(move || door.serve(|script| Some(script.to_owned()), || Way::Stay, || false));
    let connect = || {
        let stream = TcpStream::connect(address).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
        stream
    };
    let mut known = connect();
    writeln!(known, "{TOKEN} frames1").unwrap();
    let mut answer = [0; 11];
    known.read_exact(&mut answer).unwrap();
    assert_eq!(&answer, b"OK frames1\n");
    let mut host = Host::on(known, std::sync::mpsc::channel().1);
    host.connect();
    // This one was let in, and hasn't said what it wants.
    let early = connect();
    sleep(Duration::from_millis(100));
    latch.close();
    for mut stream in [early, connect()] {
        // It may be closed before this is written.
        let _ = writeln!(stream, "{TOKEN} frames1");
        let mut said = Vec::new();
        let _ = stream.read_to_end(&mut said);
        assert_eq!(said, b"", "it was let in");
    }
    let stream = host.open(&OpenKind::Exec(exec_open("hostname", &[])));
    let (_, result) = host.finish(stream);
    assert_eq!(result.error(), Some(ExecError::AgentUnreachable), "it was begun");
}

#[test]
fn instance_guard_releases_only_when_drain_succeeds() {
    struct Guard<'a>(&'a AtomicBool);

    impl Drop for Guard<'_> {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    let dropped_after_clean_drain = AtomicBool::new(false);
    release_instance_guard_if_drained(Guard(&dropped_after_clean_drain), true);
    assert!(
        dropped_after_clean_drain.load(Ordering::SeqCst),
        "instance guard must be released when Lens drain succeeds"
    );

    let dropped_after_failed_drain = AtomicBool::new(false);
    release_instance_guard_if_drained(Guard(&dropped_after_failed_drain), false);
    assert!(
        !dropped_after_failed_drain.load(Ordering::SeqCst),
        "instance guard must stay retained until process exit when Lens drain fails"
    );
}
