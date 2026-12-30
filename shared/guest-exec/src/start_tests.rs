use super::*;
use crate::frame::MAX_PAYLOAD_LEN;
use crate::v2::{DEFAULT_INITIAL_WINDOW, DEFAULT_MAX_STREAMS};
use std::thread;

const WHOLE: usize = HEADER_LEN + MAX_PAYLOAD_LEN;

fn hello() -> HelloV2 {
    HelloV2::new(DEFAULT_MAX_STREAMS, DEFAULT_INITIAL_WINDOW)
}

fn hello_frame() -> Vec<u8> {
    encode_frame(FrameType::Hello, 0, &hello().encode().unwrap()).unwrap()
}

/// A header of a HELLO that promises that much, and the first bytes of a payload.
fn header(length: u32, payload: &[u8]) -> Vec<u8> {
    let mut bytes = length.to_le_bytes().to_vec();
    bytes.extend([FrameType::Hello as u8, 0, 0, 0, 0]);
    bytes.extend(payload);
    bytes
}

/// What an agent does that finds `before`, and then the HELLO of a broker that waits for the answer.
fn begins_behind(before: &[u8]) -> bool {
    let now = Instant::now();
    let mut start = SessionStart::new(now);
    start.take(before, now);
    start.take(&hello_frame(), now);
    start.step(now) == Step::WaitUntil(now + QUIET) && start.step(now + QUIET) == Step::Begin(hello_frame())
}

#[test]
fn a_hello_is_found_behind_the_rest_of_a_frame_of_any_length() {
    // The biggest frame there can be, of text, zeros and what a HELLO's header is made of.
    let payloads: [&[u8]; 3] = [b"some text\n", &[0], &[1, 0, 0, 0, 0, b'{']];
    let frames = payloads.map(|piece| {
        let payload: Vec<u8> = piece.iter().copied().cycle().take(MAX_PAYLOAD_LEN).collect();
        encode_frame(FrameType::Data, 7, &payload).unwrap()
    });
    let threads = thread::available_parallelism().map_or(4, usize::from);
    thread::scope(|scope| {
        for first in 0..threads {
            let frames = &frames;
            scope.spawn(move || {
                // Each length with one of them, and those that end near a header with all.
                for left in (first..=WHOLE).step_by(threads) {
                    let is_near_an_end = left <= 256 || WHOLE - left <= 256;
                    let these = if is_near_an_end { 0..3 } else { left % 3..left % 3 + 1 };
                    for frame in &frames[these] {
                        assert!(begins_behind(&frame[WHOLE - left..]), "{left} bytes were left");
                    }
                }
            });
        }
    });
}

#[test]
fn a_header_that_promises_more_than_there_is_hides_no_hello() {
    let whole = hello_frame();
    let most = MAX_PAYLOAD_LEN as u32;
    let mut before: Vec<Vec<u8>> = (0..whole.len()).map(|length| whole[..length].to_vec()).collect();
    for length in [0, 1, 255, 256, 257, whole.len() as u32, most - 1, most, most + 1, u32::MAX] {
        for payload in [&b""[..], b"{", b"{\"version\":", b"{\"version\":2,\"max_streams\":", b"x", b"\0"] {
            before.push(header(length, payload));
            before.push(header(length, payload).repeat(3));
        }
    }
    // The four bytes that a client's last CREDIT left, and other frames without a part of their header.
    before.push(4096u32.to_le_bytes().to_vec());
    for kind in 1..=8 {
        for length in [0, 4, most] {
            let mut frame = header(length, b"");
            frame[4] = kind;
            before.extend((0..HEADER_LEN).map(|at| frame[at..].to_vec()));
        }
    }
    for before in before {
        assert!(begins_behind(&before), "behind {before:?}");
    }
}

#[test]
fn a_hello_is_found_in_pieces_of_any_size_and_nothing_behind_it_is_taken() {
    let bytes = [&header(60_000, b"{\"a\"")[..], b"{}\0", &hello_frame(), b"next"].concat();
    for size in 1..=bytes.len() {
        let mut search = HelloSearch::default();
        let mut pieces = bytes.chunks(size);
        let mut left = pieces.next().unwrap();
        let found = loop {
            if let Some(found) = search.next::<HelloV2>(&mut left) {
                break found;
            }
            assert!(left.is_empty());
            left = pieces.next().expect("it isn't found");
        };
        assert_eq!(found, hello());
        let rest: Vec<u8> = left.iter().chain(pieces.flatten()).copied().collect();
        assert_eq!(rest, b"next", "in pieces of {size}");
    }
}

#[test]
fn without_a_whole_hello_the_host_is_asked_in_time_and_again() {
    let whole = hello_frame();
    for piece in [&b""[..], &[0; 4], &whole[..whole.len() - 1], &header(65_536, b"{")] {
        let began = Instant::now();
        let mut start = SessionStart::new(began);
        start.take(piece, began);
        for time in 1..4 {
            let ask_at = began + HELLO_WITHIN * time;
            assert_eq!(start.step(ask_at - QUIET), Step::WaitUntil(ask_at));
            assert_eq!(start.step(ask_at), Step::Ask);
        }
        // What was unfinished is gone, so the rest of it is no HELLO.
        start.take(&whole[whole.len() - 1..], began);
        assert!(matches!(start.step(began + QUIET), Step::WaitUntil(until) if until > began + HELLO_WITHIN));
        start.take(&whole, began);
        assert_eq!(start.step(began + QUIET), Step::Begin(whole.clone()));
    }
}

/// An old session's broker may go on with a file that has a HELLO in it, and behind it what would be a command.
#[test]
fn a_hello_with_something_behind_it_starts_nothing() {
    let began = Instant::now();
    let mut start = SessionStart::new(began);
    let mut now = began;
    while now < began + HELLO_WITHIN {
        start.take(&[&hello_frame()[..], b"\x02"].concat(), now);
        assert_eq!(start.step(now), Step::WaitUntil(began + HELLO_WITHIN));
        now += QUIET / 2;
    }
    assert_eq!(start.step(now), Step::Ask);
    // One whose broker gave up, and the next one's.
    let last = HelloV2::new(3, DEFAULT_INITIAL_WINDOW);
    start.take(&hello_frame(), now);
    start.take(&encode_frame(FrameType::Hello, 0, &last.encode().unwrap()).unwrap(), now + QUIET / 2);
    assert_eq!(start.step(now + QUIET), Step::WaitUntil(now + QUIET * 3 / 2));
    let Step::Begin(frame) = start.step(now + QUIET * 2) else { panic!("it doesn't begin") };
    assert_eq!(HelloV2::decode(&frame[HEADER_LEN..]).unwrap(), last);
}

#[test]
fn one_frame_at_most_is_held() {
    let mut search = HelloSearch::default();
    for piece in [header(65_536, &[b'{'; 1000]), vec![b'x'; 4096], vec![b'{'; 60_000], vec![b'y'; 200_000]] {
        assert_eq!(search.next::<HelloV2>(&mut &piece[..]), None);
        assert!(search.held.len() <= WHOLE);
    }
    assert!(search.held.len() < LEAST);
}
