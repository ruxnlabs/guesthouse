use super::*;
use guesthouse_guest_exec::v2::{DEFAULT_INITIAL_WINDOW, HelloV2, encode_open_v2};
use guesthouse_guest_exec::{CpOpen, CpPutOpen, ExecOpen, ExecResultPayload, Hello, encode_open};

const PLACES: u32 = 4;
/// How long after its CANCEL a stream's frames are still sent in version 2.
const HEARD: Duration = Duration::from_secs(4);
/// Of a short RESULT or HELLO.
const MOST_ANSWER_BYTES: usize = 512;

/// A link with a session, whose frames nobody writes.
fn link() -> Arc<Link> {
    link_of(Protocol::V1)
}

fn link_of(protocol: Protocol) -> Arc<Link> {
    let link = Link::new(protocol, PLACES).unwrap();
    let hello = match protocol {
        Protocol::V1 => Hello::new(7, PLACES).encode().to_vec(),
        Protocol::V2 => HelloV2::new(PLACES, DEFAULT_INITIAL_WINDOW).encode().unwrap(),
    };
    assert!(link.receive(Frame { kind: FrameType::Hello, stream_id: 0, payload: hello }).unwrap().is_none());
    link
}

fn open(link: &Arc<Link>, stream_id: u32) -> Result<Option<Ticket>, Broken> {
    let open = OpenKind::Exec(crate::test_host::exec_open("x", &[]));
    let payload = match link.protocol() {
        Protocol::V1 => encode_open(&open),
        Protocol::V2 => encode_open_v2(&open),
    };
    let frame = Frame { kind: FrameType::Open, stream_id, payload: payload.unwrap() };
    Ok(link.receive(frame)?.map(|(ticket, _)| ticket))
}

fn done() -> ResultPayload {
    ResultPayload::Exec(ExecResultPayload { exit_code: Some(0), ..Default::default() })
}

/// The frames that wait, and the bytes in them.
fn waiting(link: &Link) -> (usize, usize) {
    let state = link.state();
    (state.queue.len(), state.queue.iter().map(|queued| queued.bytes.len()).sum())
}

#[test]
fn what_waits_for_a_host_that_doesnt_read_is_bounded_however_many_commands_end() {
    let link = link();
    let (mut served, mut most) = (0, (0, 0));
    let broken = (1..100_000).find_map(|stream_id| {
        match open(&link, stream_id) {
            Ok(Some(ticket)) => {
                served += 1;
                while ticket.room() > 0 {
                    ticket.send(FrameType::Stdout, &vec![b'x'; ticket.room()]);
                }
                ticket.finish(&done());
            }
            Ok(None) => {}
            Err(broken) => return Some(broken),
        }
        let now = waiting(&link);
        most = (most.0.max(now.0), most.1.max(now.1));
        None
    });
    assert!(matches!(broken, Some(Broken::HostDoesNotRead)));
    // Each place was taken once, and is until its RESULT is read.
    assert_eq!(served, PLACES);
    let most_bytes = PLACES as usize * MOST_QUEUED + (MOST_ANSWERS_QUEUED + 8) * MOST_ANSWER_BYTES;
    assert!(most.0 <= MOST_ANSWERS_QUEUED + 8 * PLACES as usize && most.1 <= most_bytes, "{most:?}");
    // What waited is gone with the session, but for the HELLO of the next.
    link.start_over();
    assert_eq!(waiting(&link).0, 1);
    assert!(link.state().work.is_empty());
}

/// As Linux takes a write to a port, whole or not at all.
#[test]
fn no_frame_with_output_is_longer_than_what_a_port_takes_at_once() {
    const TAKEN_AT_ONCE: usize = 32 * 1024;
    for protocol in [Protocol::V1, Protocol::V2] {
        let link = link_of(protocol);
        let ticket = open(&link, 1).unwrap().unwrap();
        while ticket.room() > 0 {
            ticket.send(FrameType::Stdout, &vec![b'x'; ticket.room()]);
        }
        let longest = link.state().queue.iter().map(|queued| queued.bytes.len()).max().unwrap();
        assert_eq!(longest, TAKEN_AT_ONCE);
    }
}

#[test]
fn a_place_is_free_once_its_result_is_on_its_way() {
    let link = link();
    for stream_id in 1..=1000 {
        let ticket = open(&link, stream_id).unwrap().expect("the last one's place is still taken");
        ticket.send(FrameType::Stdout, b"x");
        ticket.finish(&done());
        while waiting(&link).0 > 0 {
            link.next_to_write().unwrap();
        }
    }
}

#[test]
fn a_command_that_cant_be_ended_keeps_its_place_and_ends_the_connection() {
    let link = link();
    let ticket = open(&link, 1).unwrap().unwrap();
    while waiting(&link).0 > 0 {
        link.next_to_write().unwrap();
    }
    ticket.give_up(&done());
    assert!(link.next_to_write().is_some());
    assert_keeps_its_place(&link, ticket);
}

#[test]
fn a_copy_that_cant_be_ended_does_the_same_and_gets_no_result() {
    let link = link();
    let ticket = open(&link, 1).unwrap().unwrap();
    while waiting(&link).0 > 0 {
        link.next_to_write().unwrap();
    }
    ticket.abandon_stuck();
    assert_eq!(waiting(&link).0, 0);
    assert_keeps_its_place(&link, ticket);
}

/// Until its ticket is given back, which nobody hears of.
fn assert_keeps_its_place(link: &Arc<Link>, ticket: Ticket) {
    assert_eq!(link.state().work.len(), 1);
    // No answer to a new session, and nothing more is done for the host.
    let hello = Hello::new(8, PLACES).encode().to_vec();
    assert!(link.receive(Frame { kind: FrameType::Hello, stream_id: 0, payload: hello }).unwrap().is_none());
    assert!(open(link, 2).unwrap().is_none());
    assert_eq!((waiting(link).0, link.state().work.len()), (0, 1));
    let over = link.state().over.as_ref().map(|over| over.as_ref().unwrap_err().to_string());
    assert_eq!(over, Some(cannot_end().to_string()));
    ticket.finish(&done());
    assert!(link.state().work.is_empty());
    assert_eq!(waiting(link).0, 0);
    assert!(link.close().is_err());
}

/// Reads the queue empty, and says what is in it.
fn written(link: &Link) -> Vec<u8> {
    let mut kinds = Vec::new();
    loop {
        let mut state = link.state();
        let Some(frame) = state.take_next() else { return kinds };
        kinds.push(frame[4]);
    }
}

#[test]
fn only_version_2_keeps_quiet_about_a_stream_that_was_cancelled_long_ago() {
    const STDOUT: u8 = FrameType::Stdout as u8;
    const ALL: [u8; 4] = [STDOUT, FrameType::Credit as u8, FrameType::Result as u8, STDOUT];
    let seconds = Duration::from_secs;
    for (protocol, since, is_heard) in [
        (Protocol::V1, seconds(60), true),
        (Protocol::V2, seconds(3), true),
        (Protocol::V2, seconds(5), false),
    ] {
        let link = link_of(protocol);
        let other = open(&link, 1).unwrap().unwrap();
        let ticket = open(&link, 2).unwrap().unwrap();
        written(&link);
        // Output and credit that wait since then are as late as the RESULT.
        ticket.send(FrameType::Stdout, b"late");
        ticket.grant(1);
        let cancel = Frame { kind: FrameType::Cancel, stream_id: 2, payload: Vec::new() };
        assert!(link.receive(cancel).unwrap().is_none());
        assert_eq!(ticket.control().stopped(), Some(Stop::Cancelled));
        link.state().work.get_mut(&2).unwrap().cancelled_at = Instant::now().checked_sub(since);
        ticket.finish(&done());
        other.send(FrameType::Stdout, b"in time");
        let expected = if is_heard { &ALL[..] } else { &[STDOUT] };
        assert_eq!(written(&link), expected, "{protocol:?} after {since:?}");
        // Its place is free in any case, and its number too.
        assert_eq!(link.state().work.keys().copied().collect::<Vec<_>>(), [1]);
        let next = if protocol == Protocol::V1 { 3 } else { 2 };
        assert!(open(&link, next).unwrap().is_some());
        other.finish(&done());
    }
}

/// The RESULTs that go out until the queue is empty, by their streams.
fn results(link: &Link) -> Vec<u32> {
    let mut state = link.state();
    let frames = std::iter::from_fn(|| state.take_next());
    let results = frames.filter(|frame| frame[4] == FrameType::Result as u8);
    results.map(|frame| u32::from_le_bytes(frame[5..9].try_into().unwrap())).collect()
}

fn cancel(link: &Arc<Link>, stream_id: u32) {
    let cancel = Frame { kind: FrameType::Cancel, stream_id, payload: Vec::new() };
    assert!(link.receive(cancel).unwrap().is_none());
}

/// Makes the CANCEL of each refusal that waits so much older.
fn age_refusals(link: &Link, by: Duration) {
    for queued in &mut link.state().queue {
        if let Sort::Refused { cancelled_at: Some(at), .. } = &mut queued.sort {
            *at = at.checked_sub(by).unwrap();
        }
    }
}

/// A link whose places are all taken, and that has nothing to write.
fn full_link(protocol: Protocol) -> (Arc<Link>, Vec<Ticket>) {
    let link = link_of(protocol);
    let tickets = (1..=PLACES).map(|stream_id| open(&link, stream_id).unwrap().unwrap()).collect();
    results(&link);
    assert_eq!(link.state().answers, 0);
    (link, tickets)
}

#[test]
fn only_version_2_keeps_quiet_about_a_refused_stream_that_was_cancelled_long_ago() {
    let seconds = Duration::from_secs;
    for (protocol, since, is_heard) in [
        (Protocol::V1, seconds(60), true),
        (Protocol::V2, seconds(3), true),
        (Protocol::V2, seconds(4), false),
    ] {
        let (link, _tickets) = full_link(protocol);
        // Nobody cancels the first and the last one, so they are heard however long they wait.
        for stream_id in 11..=13 {
            assert!(open(&link, stream_id).unwrap().is_none());
        }
        cancel(&link, 12);
        age_refusals(&link, since);
        // Another CANCEL is not a later one.
        cancel(&link, 12);
        assert_eq!(link.state().answers, 3);
        let expected = if is_heard { &[11, 12, 13][..] } else { &[11, 13] };
        assert_eq!(results(&link), expected, "{protocol:?} after {since:?}");
        assert_eq!(link.state().answers, 0);
    }
}

#[test]
fn what_is_too_late_to_be_refused_makes_way_for_what_comes_after_it() {
    let (link, mut tickets) = full_link(Protocol::V2);
    // An OPEN that can't be read is refused like one without a place, over and over without a loss.
    for _ in 0..3 {
        for stream_id in 10..10 + MOST_ANSWERS_QUEUED as u32 {
            let unread = Frame { kind: FrameType::Open, stream_id, payload: b"{}".to_vec() };
            assert!(link.receive(unread).unwrap().is_none());
            cancel(&link, stream_id);
        }
        assert_eq!(link.state().answers, MOST_ANSWERS_QUEUED);
        assert!(matches!(open(&link, 9), Err(Broken::HostDoesNotRead)));
        age_refusals(&link, HEARD);
        assert_eq!(results(&link), [0; 0]);
        assert_eq!(link.state().answers, 0);
    }
    assert!(open(&link, 10).unwrap().is_none());
    cancel(&link, 10);
    age_refusals(&link, HEARD);
    tickets.remove(0).finish(&done());
    let next = link.next_to_write().unwrap();
    assert_eq!((next[4], next[5]), (FrameType::Result as u8, 1));
    // With nothing but such a refusal left, the thread that writes finds the end and not a frame.
    let _last = open(&link, 11).unwrap().expect("the first one's place is free");
    assert!(open(&link, 12).unwrap().is_none());
    cancel(&link, 12);
    age_refusals(&link, HEARD);
    let writer = std::thread::spawn({
        let link = link.clone();
        move || link.next_to_write()
    });
    let until = Instant::now() + Duration::from_secs(10);
    while !link.state().queue.is_empty() {
        assert!(Instant::now() < until, "it is never dropped");
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(link.state().answers, 0);
    link.end(Err(io::ErrorKind::UnexpectedEof.into()));
    assert!(writer.join().unwrap().is_none());
}

#[test]
fn credit_for_a_stream_that_is_long_over_is_nothing_and_no_mistake() {
    let link = link_of(Protocol::V2);
    let late = open(&link, 1).unwrap().unwrap();
    // As if its RESULT had gone out, and so many others' since that the session forgot it.
    link.state().session.finish(1);
    for stream_id in 2..=300 {
        open(&link, stream_id).unwrap().unwrap().finish(&done());
        written(&link);
    }
    late.grant(1);
    assert_eq!(waiting(&link).0, 0);
    assert!(open(&link, 301).unwrap().is_some());
}

#[test]
fn nothing_is_left_to_be_written_once_the_host_of_a_port_is_gone() {
    let link = link_of(Protocol::V2);
    let ticket = open(&link, 1).unwrap().unwrap();
    ticket.send(FrameType::Stdout, b"for the last host");
    link.end(Err(io::ErrorKind::UnexpectedEof.into()));
    // Its work still runs, and there may be another host already.
    assert!(link.next_to_write().is_none());
    ticket.finish(&done());
    assert!(link.next_to_write().is_none());
    assert_eq!(link.close().unwrap_err().kind(), io::ErrorKind::UnexpectedEof);
    assert!(link.is_idle());
}

/// Whatever is refused in an agent's last word is asked for again, so none of it may be a stream that is here.
#[test]
fn an_agent_that_ends_refuses_no_number_that_it_may_have() {
    const ROOM: usize = 4096;
    let last_word = |opened: &[u32]| {
        let link = link_of(Protocol::V2);
        for stream_id in opened {
            assert!(open(&link, *stream_id).unwrap().is_some());
        }
        let words = link.parting_refusals(ROOM);
        let mut left = &words[..];
        let mut refused = Vec::new();
        let mut decoder = guesthouse_guest_exec::v2::V2FrameDecoder::new();
        while let Some(frame) = decoder.next_frame(&mut left).unwrap() {
            assert_eq!(frame.kind, FrameType::Result);
            refused.push(frame.stream_id);
        }
        refused
    };
    // In any order, as the protocol leaves that to the host.
    assert_eq!(last_word(&[2, 1])[..2], [3, 4]);
    // There is no number after the last one, and an older host begins at the first again.
    assert_eq!(last_word(&[1, u32::MAX - 2]), [u32::MAX - 1, u32::MAX]);
    assert!(last_word(&[1, u32::MAX]).is_empty());
    assert!(last_word(&[u32::MAX, 1]).is_empty());
}

fn open_kind(link: &Arc<Link>, stream_id: u32, open: &OpenKind) -> Ticket {
    let payload = match link.protocol() {
        Protocol::V1 => encode_open(open),
        Protocol::V2 => encode_open_v2(open),
    };
    let frame = Frame { kind: FrameType::Open, stream_id, payload: payload.unwrap() };
    link.receive(frame).unwrap().unwrap().0
}

#[test]
fn data_reaches_copies_in_and_commands_with_stdin_only() {
    for protocol in [Protocol::V1, Protocol::V2] {
        let link = link_of(protocol);
        let cases = [
            (1, OpenKind::Exec(ExecOpen { stdin: true, ..crate::test_host::exec_open("cat", &[]) }), true),
            (2, OpenKind::Exec(crate::test_host::exec_open("cat", &[])), false),
            (
                3,
                OpenKind::CpPut(CpPutOpen {
                    path: "/tmp/in".to_owned(),
                    size_hint: None,
                    mode: None,
                    recursive: false,
                }),
                true,
            ),
            (4, OpenKind::CpGet(CpOpen { path: "/tmp/out".to_owned(), recursive: false }), false),
        ];
        for (stream_id, kind, expects_input) in cases {
            let ticket = open_kind(&link, stream_id, &kind);
            for payload in [b"abc\0def".to_vec(), Vec::new()] {
                let frame = Frame { kind: FrameType::Data, stream_id, payload };
                assert!(link.receive(frame).unwrap().is_none());
            }
            let input = ticket.control().take_input();
            if expects_input {
                assert_eq!((input.bytes.as_slice(), input.is_whole), (&b"abc\0def"[..], true));
            } else {
                assert_eq!((input.bytes.as_slice(), input.is_whole), (&b""[..], false));
            }
            ticket.finish(&done());
        }
    }
}
