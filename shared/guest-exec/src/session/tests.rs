use super::*;
use crate::credit::{INITIAL_CREDIT, MAX_OUTSTANDING_CREDIT};
use crate::frame::{FrameDecoder, encode_frame, encode_hello};
use crate::messages::{ExecOpen, ExecResultPayload, HELLO_PAYLOAD_LEN, encode_open};
use FrameType::{Cancel, Credit, Data, Open, Stderr, Stdout};

fn frame(kind: FrameType, stream_id: u32, payload: &[u8]) -> Frame {
    Frame { kind, stream_id, payload: payload.to_vec() }
}

fn hello(session_id: u64, max_streams: u32) -> Frame {
    frame(FrameType::Hello, 0, &messages::Hello::new(session_id, max_streams).encode())
}

fn open(stream_id: u32) -> Frame {
    let exec = ExecOpen {
        command: "a.exe".into(),
        args: Vec::new(),
        cwd: None,
        env: Vec::new(),
        admin: false,
        unprivileged: false,
        desktop: false,
        stdin: false,
        timeout_ms: None,
        lens: None,
    };
    frame(Open, stream_id, &encode_open(&OpenKind::Exec(exec)).unwrap())
}

fn exited(code: i64) -> ResultPayload {
    ResultPayload::Exec(ExecResultPayload { exit_code: Some(code), ..Default::default() })
}

fn result(stream_id: u32, code: i64) -> Frame {
    frame(FrameType::Result, stream_id, &exited(code).encode().unwrap())
}

fn credit(stream_id: u32, bytes: u32) -> Frame {
    frame(Credit, stream_id, &CreditPayload(bytes).encode())
}

/// The end that opens streams, which proposed session 1.
fn proposing(max_streams: u32) -> ClientSession {
    ClientSession::new(messages::Hello::new(1, max_streams))
}

/// Connected, with streams 1 to `streams` open and their OPENs sent.
fn client(streams: u32) -> ClientSession {
    let mut session = proposing(32);
    session.receive(hello(1, 32)).unwrap();
    for expected in 1..=streams {
        assert_eq!(session.open(), Ok(expected));
        session.open_sent(expected);
    }
    session
}

fn broker(streams: u32) -> BrokerSession {
    let mut session = BrokerSession::new(4);
    session.receive(hello(1, 32)).unwrap();
    for stream_id in 1..=streams {
        assert!(matches!(session.receive(open(stream_id)), Ok(BrokerEvent::Open { .. })));
    }
    session
}

fn stdout(stream_id: u32, bytes: &[u8]) -> ClientEvent {
    ClientEvent::Stdout { stream_id, bytes: bytes.to_vec() }
}

#[test]
fn both_ends_connect_through_noise() {
    let mut noise: Vec<u8> = (0..5000u32).map(|n| (n.wrapping_mul(2_654_435_761) >> 24) as u8).collect();
    noise.extend_from_slice(&encode_frame(Stdout, 77, b"from an earlier session").unwrap());
    let bytes = [&noise[..], &encode_hello(&messages::Hello::new(1, 3))].concat();
    let (mut client, mut broker) = (proposing(32), BrokerSession::new(32));
    let mut decoder = FrameDecoder::new();
    let mut rest = &bytes[..];
    let frame = decoder.next_frame(&mut rest).unwrap().unwrap();
    assert_eq!(decoder.next_frame(&mut rest), Ok(None));
    let hello = messages::Hello::new(1, 3);
    assert_eq!(client.receive(frame.clone()), Ok(ClientEvent::Connected { hello }));
    assert_eq!(broker.receive(frame), Ok(BrokerEvent::Connected { hello, lost: vec![] }));
    assert_eq!((client.peer(), broker.peer()), (Some(&hello), Some(&hello)));
}

#[test]
fn nothing_counts_before_a_hello() {
    let mut client = proposing(32);
    assert_eq!(client.open(), Err(ExecError::AgentUnreachable));
    assert_eq!(client.receive(frame(Stdout, 1, b"a")), Err(SessionError::NotConnected));
    assert_eq!(BrokerSession::new(1).receive(open(1)), Err(SessionError::NotConnected));
}

#[test]
fn numbers_start_at_one_and_none_comes_twice() {
    let mut session = client(2);
    session.receive(result(1, 0)).unwrap();
    session.receive(result(2, 0)).unwrap();
    assert_eq!(session.open(), Ok(3));
    session.streams.highest = u32::MAX;
    assert_eq!(session.open(), Err(ExecError::AgentUnreachable));

    let mut session = broker(1);
    assert!(session.finish(1));
    assert_eq!(session.receive(open(1)), Err(SessionError::StreamReused { stream_id: 1 }));
    let mut session = broker(1);
    assert_eq!(session.receive(open(1)), Err(SessionError::StreamReused { stream_id: 1 }));
}

#[test]
fn both_limits_on_streams_are_kept_and_a_free_place_is_used() {
    for (own, peers) in [(2, 9), (9, 2)] {
        let mut session = proposing(own);
        session.receive(hello(1, peers)).unwrap();
        session.open().unwrap();
        session.open().unwrap();
        let busy = session.open().unwrap_err();
        assert_eq!((busy, busy.cli_exit_code()), (ExecError::Busy, 125));
        session.receive(result(1, 0)).unwrap();
        assert_eq!(session.open(), Ok(3));
    }
}

#[test]
fn one_stream_too_many_is_refused_and_disturbs_no_other() {
    let mut session = broker(4);
    let Ok(BrokerEvent::Refused { stream_id: 5, result }) = session.receive(open(5)) else { panic!() };
    assert_eq!(result.error(), Some(ExecError::Busy));
    assert_eq!(session.active_streams(), 4);
    // It is over already, so a CANCEL for it is late, and its number is used up.
    assert_eq!(session.receive(frame(Cancel, 5, b"")), Ok(BrokerEvent::Dropped));
    assert!(!session.finish(5) && session.finish(2));
    assert!(matches!(session.receive(open(6)), Ok(BrokerEvent::Open { stream_id: 6, .. })));
}

#[test]
fn an_open_that_cant_be_read_ends_only_itself() {
    let mut session = broker(1);
    let unknown = frame(Open, 2, br#"{"kind":"cp_folder","path":"secret"}"#);
    let Ok(BrokerEvent::Refused { stream_id: 2, result }) = session.receive(unknown) else { panic!() };
    assert_eq!(result.error(), Some(ExecError::StartFailed));
    assert!(!format!("{result:?}").contains("secret"));
    assert_eq!(session.active_streams(), 1);
}

#[test]
fn what_was_on_its_way_at_a_cancel_is_dropped_and_the_others_go_on() {
    let mut session = client(2);
    assert!(session.cancel(1));
    assert!(!session.cancel(1), "it is said once");
    // Output from before the CANCEL got there still counts.
    assert_eq!(session.receive(frame(Stdout, 1, b"early")), Ok(stdout(1, b"early")));
    session.forget(1).unwrap();
    for late in
        [frame(Stdout, 1, b"late"), frame(Stderr, 1, b"late"), credit(1, 1), result(1, 0), result(1, 0)]
    {
        assert_eq!(session.receive(late), Ok(ClientEvent::Dropped));
    }
    assert_eq!(session.receive(frame(Stdout, 2, b"on")), Ok(stdout(2, b"on")));
    assert_eq!(session.receive(result(2, 7)), Ok(ClientEvent::Result { stream_id: 2, result: exited(7) }));

    let mut session = broker(2);
    assert!(session.finish(1), "its RESULT crosses the CANCEL");
    assert_eq!(session.receive(frame(Cancel, 1, b"")), Ok(BrokerEvent::Dropped));
    assert_eq!(session.receive(frame(Cancel, 2, b"")), Ok(BrokerEvent::Cancel { stream_id: 2 }));
    assert_eq!(session.receive(frame(Cancel, 2, b"")), Ok(BrokerEvent::Dropped));
}

#[test]
fn a_stream_that_was_never_opened_ends_the_session() {
    let mut session = client(2);
    let unknown = SessionError::UnknownStream { stream_id: 3 };
    assert_eq!(session.receive(frame(Stdout, 3, b"a")), Err(unknown));
    // Nothing counts any more, and nothing new is begun.
    assert_eq!(session.receive(frame(Stdout, 1, b"a")), Err(SessionError::Broken));
    assert_eq!(session.open(), Err(ExecError::AgentUnreachable));
    assert_eq!(session.disconnect().len(), 2);
    assert!(matches!(session.receive(hello(1, 32)), Ok(ClientEvent::Connected { .. })));
    assert_eq!(session.open(), Ok(1));

    for kind in [Data, Credit, Cancel] {
        let mut session = broker(2);
        assert_eq!(session.receive(frame(kind, 3, &[1, 0, 0, 0])), Err(unknown));
        assert_eq!(session.disconnect(), [1, 2]);
    }
}

#[test]
fn a_result_comes_once_last_and_without_credit() {
    let mut session = broker(1);
    session.send_output(1, INITIAL_CREDIT as usize).unwrap();
    assert!(session.send_output(1, 1).is_err());
    assert_eq!(session.sending_credit(1), Some(0));
    assert!(session.finish(1));
    assert!(!session.finish(1));
    assert_eq!(session.sending_credit(1), None);
    assert!(session.send_output(1, 1).is_err(), "nothing follows a RESULT");

    let mut session = client(1);
    session.receive(frame(Stdout, 1, &vec![0; INITIAL_CREDIT as usize])).unwrap();
    assert!(matches!(session.receive(result(1, 0)), Ok(ClientEvent::Result { .. })));
    assert_eq!(session.receive(result(1, 5)), Ok(ClientEvent::Dropped));
}

#[test]
fn another_session_at_the_other_end_loses_every_stream() {
    let mut session = client(2);
    assert_eq!(session.open(), Ok(3));
    assert_eq!(session.receive(hello(1, 32)), Ok(ClientEvent::Dropped), "the same one said twice");
    let Ok(ClientEvent::Restarted { lost }) = session.receive(hello(2, 32)) else { panic!() };
    let lost: Vec<_> = lost.into_iter().map(|stream| (stream.stream_id, stream.error)).collect();
    // Only the third may be tried again: its OPEN never went out.
    assert_eq!(
        lost,
        [(1, ExecError::ConnectionLost), (2, ExecError::ConnectionLost), (3, ExecError::AgentUnreachable)]
    );
    // It isn't connected again before its next HELLO is answered.
    assert_eq!(session.open(), Err(ExecError::AgentUnreachable));
    assert_eq!(session.propose(messages::Hello::new(3, 32)), []);
    assert!(matches!(session.receive(hello(3, 32)), Ok(ClientEvent::Connected { .. })));
    assert_eq!(session.open(), Ok(1));

    let mut session = broker(3);
    session.finish(2);
    let Ok(BrokerEvent::Connected { lost, .. }) = session.receive(hello(2, 32)) else { panic!() };
    assert_eq!(lost, [1, 3]);
    assert!(matches!(session.receive(open(1)), Ok(BrokerEvent::Open { stream_id: 1, .. })));
}

#[test]
fn only_an_echo_connects_the_end_that_opens_streams() {
    let mut session = proposing(32);
    // The other end's own number, and an answer to somebody before.
    for other in [77, 0] {
        assert_eq!(session.receive(hello(other, 32)), Ok(ClientEvent::NotAnEcho));
        assert_eq!(session.open(), Err(ExecError::AgentUnreachable));
        assert_eq!(session.peer(), None);
    }
    let proposed = *session.hello();
    let echo = proposed.echo(5);
    assert_eq!((echo.session_id, echo.max_streams), (proposed.session_id, 5));
    let answer = frame(FrameType::Hello, 0, &echo.encode());
    assert_eq!(session.receive(answer), Ok(ClientEvent::Connected { hello: echo }));
    assert_eq!(session.open(), Ok(1));
    // An answer to the session before isn't one to the next.
    assert_eq!(session.propose(messages::Hello::new(2, 32)).len(), 1);
    assert_eq!(session.receive(hello(1, 32)), Ok(ClientEvent::NotAnEcho));
    assert!(matches!(session.receive(hello(2, 32)), Ok(ClientEvent::Connected { .. })));
}

/// A cut HELLO that was filled up by the next one has the right number and a wrong `max_streams`.
#[test]
fn the_last_hello_of_a_session_says_how_many_streams() {
    let mut session = client(1);
    assert_eq!(session.receive(hello(1, 1)), Ok(ClientEvent::Dropped));
    assert_eq!(session.open(), Err(ExecError::Busy), "the stream is still there, and one is the most");
    let mut session = broker(1);
    assert_eq!(session.receive(hello(1, 9)), Ok(BrokerEvent::Dropped));
    assert_eq!((session.peer().unwrap().max_streams, session.active_streams()), (9, 1));
}

#[test]
fn an_open_counts_as_sent_until_its_stream_is_over() {
    let mut session = client(0);
    assert_eq!(session.open(), Ok(1));
    assert!(!session.is_open_sent(1) && !session.cancel(1));
    session.open_sent(1);
    assert!(session.cancel(1) && session.is_open_sent(1), "a cancelled stream still has its place");
    session.receive(result(1, 0)).unwrap();
    assert!(!session.is_open_sent(1));
}

#[test]
fn a_lost_connection_says_whether_anything_can_have_run() {
    let mut session = client(1);
    let unsent = session.open().unwrap();
    assert!(!session.cancel(unsent), "there is nothing to cancel yet");
    let errors: Vec<_> = session.disconnect().into_iter().map(|stream| stream.error).collect();
    assert_eq!(errors, [ExecError::ConnectionLost, ExecError::AgentUnreachable]);
    assert_eq!(session.disconnect(), []);
}

#[test]
fn a_frame_from_the_wrong_side_ends_the_session() {
    for kind in [Open, Cancel] {
        let unexpected = SessionError::Unexpected { kind, stream_id: 1 };
        assert_eq!(client(1).receive(frame(kind, 1, b"")), Err(unexpected));
    }
    for kind in [Stdout, Stderr, FrameType::Result] {
        let unexpected = SessionError::Unexpected { kind, stream_id: 1 };
        assert_eq!(broker(1).receive(frame(kind, 1, b"")), Err(unexpected));
    }
    for kind in [Open, Stdout, Stderr, Data, Credit, FrameType::Result, Cancel] {
        let unexpected = SessionError::Unexpected { kind, stream_id: 0 };
        assert_eq!(client(1).receive(frame(kind, 0, b"")), Err(unexpected));
        assert_eq!(broker(1).receive(frame(kind, 0, b"")), Err(unexpected));
    }
    let misplaced = frame(FrameType::Hello, 1, &[0; HELLO_PAYLOAD_LEN]);
    assert!(matches!(client(1).receive(misplaced), Err(SessionError::Unexpected { .. })));
}

#[test]
fn a_sender_without_credit_ends_the_session() {
    let mut session = client(1);
    session.receive(frame(Stdout, 1, &vec![0; INITIAL_CREDIT as usize - 1])).unwrap();
    let mut overrun = session.clone();
    assert!(matches!(overrun.receive(frame(Stderr, 1, b"ab")), Err(SessionError::Credit { .. })));
    assert_eq!(session.grant(1, 1), Ok(true));
    session.receive(frame(Stderr, 1, b"ab")).unwrap();
    assert!(session.grant(1, MAX_OUTSTANDING_CREDIT + 1).is_err());

    let mut session = broker(1);
    session.receive(frame(Data, 1, &vec![0; INITIAL_CREDIT as usize])).unwrap();
    assert!(matches!(session.receive(frame(Data, 1, b"a")), Err(SessionError::Credit { .. })));
}

#[test]
fn credit_goes_to_its_own_stream() {
    let mut session = broker(2);
    session.send_output(1, INITIAL_CREDIT as usize).unwrap();
    session.receive(credit(1, 10)).unwrap();
    assert_eq!((session.sending_credit(1), session.sending_credit(2)), (Some(10), Some(INITIAL_CREDIT)));
    assert_eq!(session.grant(1, 5), Ok(true));
    session.finish(1);
    assert_eq!(session.grant(1, 5), Ok(false), "there is nobody left to give it to");

    let mut session = client(1);
    session.send_data(1, INITIAL_CREDIT as usize).unwrap();
    assert!(session.send_data(1, 1).is_err());
    assert_eq!(session.receive(credit(1, 3)), Ok(ClientEvent::Credit { stream_id: 1, bytes: 3 }));
    assert_eq!(session.sending_credit(1), Some(3));
    for bad in [credit(1, 0), credit(1, u32::MAX), frame(Credit, 1, &[1])] {
        assert!(session.clone().receive(bad).is_err());
    }
}
