//! How a session starts, and starts over, on a channel that may have anything in it.

use super::mock::{MockBroker, new_hello, stream_pair, wait_until};
use super::mock_guest::MockGuest;
use super::tests::{FarEnd, broker_and_guest, command, exited, quick, run_kept, with_far_end};
use super::*;
use guesthouse_guest_exec::frame::encode_hello;
use guesthouse_guest_exec::{FrameType, Hello, OpenKind, ResultPayload, encode_frame, encode_open};
use std::io::{Read, Write};
use std::thread;
use std::time::Duration;

/// Each way a HELLO can be cut off and followed by `hello`: by the program before, whose number was
/// another, and by one that said the same. Whole and in single bytes.
fn after_cut_hellos(hello: &Hello) -> Vec<Vec<Vec<u8>>> {
    let whole = encode_hello(hello);
    let stale = encode_hello(&new_hello(32));
    let mut all = Vec::new();
    for (cut, first) in (0..whole.len()).flat_map(|cut| [(cut, &stale), (cut, &whole)]) {
        let bytes = [&first[..cut], &whole].concat();
        all.push(bytes.chunks(1).map(<[u8]>::to_vec).collect());
        // The first piece ends where the cut HELLO looks whole.
        all.push(bytes.chunks(whole.len()).map(<[u8]>::to_vec).collect());
        all.push(vec![bytes]);
    }
    all
}

fn write_pieces(stream: &mut impl Write, pieces: &[Vec<u8>]) {
    pieces.iter().for_each(|piece| stream.write_all(piece).unwrap());
}

/// Longer than a busy PC takes, where an answer is expected.
fn patient() -> ExecOptions {
    let mut options = quick();
    options.timing.hello = Duration::from_secs(20);
    options
}

#[test]
fn a_client_finds_the_answer_behind_one_that_was_cut_off() {
    for case in 0..after_cut_hellos(&new_hello(32)).len() {
        let result = with_far_end(command("a", &[]), &patient(), move |far| {
            let echo = far.next_echo();
            write_pieces(&mut far.stream, &after_cut_hellos(&echo)[case]);
            far.wait_for(FrameType::Open);
            far.send(FrameType::Stdout, b"hi");
            far.finish(&exited(0));
        });
        assert_eq!((result.exit_code(), result.stdout.as_str()), (Some(0), "hi"), "{case}: {result:?}");
    }
}

/// An answer to somebody else, with what followed it, is no answer to this client.
#[test]
fn a_client_goes_on_only_after_the_echo_of_its_own_hello() {
    let result = with_far_end(command("a", &[]), &patient(), |far| {
        let echo = far.next_echo();
        far.stream.write_all(&encode_hello(&new_hello(32))).unwrap();
        far.send(FrameType::Stdout, b"stale");
        far.finish(&exited(9));
        // Said again, as this end may have come after the first.
        assert_eq!(far.next_echo(), echo);
        far.stream.write_all(&encode_hello(&echo)).unwrap();
        far.wait_for(FrameType::Open);
        far.finish(&exited(0));
    });
    assert_eq!((result.exit_code(), result.stdout.as_str()), (Some(0), ""));
}

/// Says `hello` in `pieces`, and runs a command as soon as the echo is there.
fn connects_and_runs<S: Read + Write>(far: &mut FarEnd<S>, hello: &Hello, pieces: &[Vec<u8>]) {
    write_pieces(&mut far.stream, pieces);
    far.wait_for_echo(hello);
    far.send(FrameType::Open, &open("say", "hi"));
    says(far, "hi");
}

/// The next frames are a command's that prints `text` and ends well, and nothing else is before them.
fn says<S: Read + Write>(far: &mut FarEnd<S>, text: &str) {
    let output = far.next();
    assert_eq!((output.kind, output.stream_id, &output.payload[..]), (FrameType::Stdout, 1, text.as_bytes()));
    let end = far.next();
    assert_eq!((end.kind, end.stream_id), (FrameType::Result, 1));
    let result = ResultPayload::decode(&end.payload).unwrap();
    assert_eq!(result.error(), None);
}

fn open(name: &str, arg: &str) -> Vec<u8> {
    encode_open(&OpenKind::Exec(command(name, &[arg]))).unwrap()
}

/// Each round ends all of its threads, or a few hundred of them would be there at once.
#[test]
fn the_guest_and_the_broker_find_a_hello_behind_one_that_was_cut_off() {
    let (broker, _guest, _port) = broker_and_guest(32);
    let hello = new_hello(32);
    for pieces in after_cut_hellos(&hello) {
        let (port, guest_port) = stream_pair();
        let guest = MockGuest::start(&guest_port, 32);
        connects_and_runs(&mut FarEnd::of(port), &hello, &pieces);
        drop(guest);

        let mut client = FarEnd::of(broker.connect().ok().unwrap());
        connects_and_runs(&mut client, &hello, &pieces);
        client.stream.shutdown_both().unwrap();
        wait_until("no client is left", || broker.client_writers() == 0);
    }
}

/// The same behind a session that is there already, with a command in the one place the guest has. The
/// program at the other end died and a new one goes on over the same connection, again and again.
fn starts_over_behind_cut_hellos<S: Read + Write>(mut far: FarEnd<S>, guest: &MockGuest) {
    let rounds = after_cut_hellos(&new_hello(32)).len();
    for round in 0..rounds {
        let (first, second) = (new_hello(32), new_hello(32));
        far.stream.write_all(&encode_hello(&first)).unwrap();
        far.wait_for_echo(&first);
        far.send(FrameType::Open, &open("sleep", ""));
        wait_until("the first command runs", || guest.running() == 1);

        write_pieces(&mut far.stream, &after_cut_hellos(&second)[round]);
        far.wait_for_echo(&second);
        assert_eq!((guest.running(), guest.killed()), (0, round + 1), "round {round}");
        far.send(FrameType::Open, &open("say", "hi"));
        says(&mut far, "hi");
    }
}

#[test]
fn the_guest_finds_a_hello_behind_one_that_was_cut_off_in_a_session() {
    let (port, guest_port) = stream_pair();
    let guest = MockGuest::start(&guest_port, 1);
    starts_over_behind_cut_hellos(FarEnd::of(port), &guest);
}

#[test]
fn the_broker_finds_a_hello_behind_one_that_was_cut_off_in_a_session() {
    let (broker, guest, _port) = broker_and_guest(1);
    starts_over_behind_cut_hellos(FarEnd::of(broker.connect().ok().unwrap()), &guest);
    assert_eq!(broker.guest_streams(), 0);
}

/// A client that breaks the rules hears that its session is over, and its command ends. Another
/// client's goes on, and so can this one.
#[test]
fn a_client_that_breaks_the_rules_loses_its_session_and_nobody_elses() {
    let (broker, guest, _port) = broker_and_guest(2);
    let mut other = FarEnd::of(broker.connect().ok().unwrap());
    let mut far = FarEnd::of(broker.connect().ok().unwrap());
    for far in [&mut other, &mut far] {
        let hello = new_hello(32);
        far.stream.write_all(&encode_hello(&hello)).unwrap();
        far.wait_for_echo(&hello);
        far.send(FrameType::Open, &open("sleep", ""));
    }
    wait_until("both run", || guest.running() == 2);
    // Only the other end sends these.
    far.send(FrameType::Stdout, b"");
    let said = far.next();
    assert_eq!((said.kind, guest.running(), guest.killed()), (FrameType::Hello, 1, 1));
    let hello = new_hello(32);
    connects_and_runs(&mut far, &hello, &[encode_hello(&hello).to_vec()]);
    assert_eq!((guest.running(), guest.killed()), (1, 1));
}

/// The guest has one place, and the echo says that it is free: the old command is gone by then. An
/// OPEN right behind the HELLO finds it free too.
#[test]
fn a_client_that_starts_over_finds_the_only_place_free() {
    let (broker, guest, _port) = broker_and_guest(1);
    let mut far = FarEnd::of(broker.connect().ok().unwrap());
    for round in 0..300 {
        let (first, second) = (new_hello(32), new_hello(32));
        far.stream.write_all(&encode_hello(&first)).unwrap();
        far.wait_for_echo(&first);
        // One that waits for its end, and one that is in the middle of its output.
        let blocks = if round % 2 == 0 { open("sleep", "") } else { open("flood", &u64::MAX.to_string()) };
        far.send(FrameType::Open, &blocks);
        wait_until("the first command runs", || guest.running() == 1);
        // A CANCEL that is on its way already changes nothing.
        if round % 3 == 0 {
            far.send(FrameType::Cancel, &[]);
        }

        far.stream.write_all(&encode_hello(&second)).unwrap();
        let waits_for_echo = round % 4 < 2;
        if waits_for_echo {
            far.wait_for_echo(&second);
            assert_eq!((guest.running(), guest.killed()), (0, round + 1), "round {round}");
        }
        far.send(FrameType::Open, &open("say", "hi"));
        if !waits_for_echo {
            far.wait_for_echo(&second);
        }
        says(&mut far, "hi");
        assert_eq!((guest.killed(), broker.guest_streams()), (round + 1, 0));
    }
}

/// A broker that ends doesn't wait for a guest that never says that the old command is over.
#[test]
fn a_broker_can_end_while_a_client_waits_for_its_old_command() {
    let (port, guest_port) = stream_pair();
    let broker = MockBroker::start(&port);
    let mut guest = FarEnd::of(guest_port);
    guest.answer_hello();
    broker.wait_for_guest();
    let mut far = FarEnd::of(broker.connect().ok().unwrap());
    let hello = new_hello(32);
    far.stream.write_all(&encode_hello(&hello)).unwrap();
    far.wait_for_echo(&hello);
    far.send(FrameType::Open, &open("sleep", ""));
    guest.wait_for(FrameType::Open);
    far.stream.write_all(&encode_hello(&new_hello(32))).unwrap();
    guest.wait_for(FrameType::Cancel);
    assert_eq!(broker.guest_streams(), 1, "it still has its place");
    drop(broker);
}

#[test]
fn the_broker_finds_a_guests_answer_behind_one_that_was_cut_off() {
    for case in 0..after_cut_hellos(&new_hello(32)).len() {
        let (port, guest_port) = stream_pair();
        let broker = MockBroker::start(&port);
        let guest = thread::spawn(move || {
            let mut guest = FarEnd::of(guest_port);
            // The guest's own HELLO, as it just started.
            guest.stream.write_all(&encode_hello(&new_hello(32))).unwrap();
            let echo = guest.next_echo();
            write_pieces(&mut guest.stream, &after_cut_hellos(&echo)[case]);
            guest.wait_for(FrameType::Open);
            guest.finish(&exited(0));
        });
        broker.wait_for_guest();
        assert_eq!(run_kept(&broker, command("a", &[]), &patient()).exit_code(), Some(0), "{case}");
        guest.join().unwrap();
    }
}

/// The program behind a client's connection starts over on the same one, and its streams count from 1
/// again.
#[test]
fn a_client_that_starts_over_hears_nothing_of_the_session_before() {
    let (broker, guest, _port) = broker_and_guest(32);
    let mut far = FarEnd::of(broker.connect().ok().unwrap());
    for round in 0..20 {
        let (first, second) = (new_hello(32), new_hello(32));
        far.stream.write_all(&encode_hello(&first)).unwrap();
        far.wait_for_echo(&first);
        far.send(FrameType::Open, &open("flood", &u64::MAX.to_string()));
        let sleep = encode_frame(FrameType::Open, 2, &open("sleep", "")).unwrap();
        far.stream.write_all(&sleep).unwrap();
        far.wait_for(FrameType::Stdout);
        wait_until("both run", || guest.running() == 2);

        far.stream.write_all(&encode_hello(&second)).unwrap();
        far.send(FrameType::Open, &open("say", "clean"));
        far.wait_for_echo(&second);
        says(&mut far, "clean");
        wait_until("nothing runs", || guest.running() == 0);
        assert_eq!((guest.killed(), broker.guest_streams()), (2 * (round + 1), 0));
    }
}
