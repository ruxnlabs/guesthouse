//! What a guest says that it can do, which holds for its own session and no other.

#![cfg(unix)]

mod support;

use guesthouse_agent_broker::{Broker, BrokerConfig, BrokerHandle};
use guesthouse_agent_proto::{
    CLIENT_STREAM_ID, FEATURE_LENS_CAPTURE, Frame, FrameType, HEADER_LEN, Hello, LensMode, OpenRequest,
    PROTOCOL_VERSION, STREAM_CONTROL, write_frame,
};
use std::io::Write;
use std::os::unix::net::UnixStream;
use std::thread;
use std::time::{Duration, Instant};
use support::{
    End, LENS_FEATURES, NEW_FEATURES, NO_CP_DIR, NO_DESKTOP, NO_STDIN, OLD_FEATURES, QUIET, WINDOW,
    answer_hello, cp_in, cp_in_dir, cp_out_dir, exec, exec_desktop, exec_lens, exec_stdin, exec_unprivileged,
    guest_hello, start, start_with, start_with_guest, temp_socket,
};

fn known_new_features() -> &'static [&'static str] {
    &NEW_FEATURES[..NEW_FEATURES.len() - 1]
}

fn say_hello(client: &mut End) {
    let hello = Hello {
        version: PROTOCOL_VERSION,
        features: vec![],
        max_streams: 1,
        initial_window: 65_536,
        session: None,
    };
    client.write(&Frame::json(FrameType::Hello, STREAM_CONTROL, &hello).unwrap());
}

/// The features that the broker answers with to a client's HELLO.
fn asked(client: &mut End) -> Vec<String> {
    say_hello(client);
    let answer = client.next();
    assert_eq!((answer.frame_type, answer.stream_id), (FrameType::Hello, STREAM_CONTROL));
    answer.decode_json::<Hello>().unwrap().features
}

fn open_of(request: &OpenRequest) -> Frame {
    Frame::json(FrameType::Open, CLIENT_STREAM_ID, request).unwrap()
}

fn refused(client: &mut End) {
    let result = client.result();
    assert_eq!((&result["error"], &result["reason"]), (&"start_failed".into(), &"permission_denied".into()));
    assert!(client.is_over());
}

/// Has the command run, and says what its OPEN was.
fn run(client: &mut End, guest: &mut End) -> serde_json::Value {
    let open = guest.next();
    assert_eq!(open.frame_type, FrameType::Open);
    guest.finish(open.stream_id);
    assert_eq!(client.result()["exit_code"], 0);
    open.decode_json().unwrap()
}

#[test]
fn a_guest_that_doesnt_know_unprivileged_never_hears_of_such_a_command() {
    let (broker, mut guest) = start("old-guest");
    refused(&mut End::asking(&broker, &exec_unprivileged()));
    // One that anybody may send goes on as before, and is the first thing the guest hears.
    let open = run(&mut End::asking(&broker, &exec()), &mut guest);
    assert!(open.get("unprivileged").is_none(), "{open}");
    assert!(guest.until_quiet().is_empty());
    broker.shutdown();
}

#[test]
fn a_guest_that_knows_unprivileged_is_asked_for_it() {
    let (broker, mut guest) = start_with_guest(BrokerConfig::new(temp_socket("new-guest")), &NEW_FEATURES);
    let open = run(&mut End::asking(&broker, &exec_unprivileged()), &mut guest);
    assert_eq!(open["unprivileged"], true);
    broker.shutdown();
}

#[test]
fn a_guest_that_doesnt_know_desktop_never_hears_of_such_a_command() {
    let (broker, mut guest) = start_with_guest(BrokerConfig::new(temp_socket("no-desktop")), &NO_DESKTOP);
    let mut client = End::asking(&broker, &exec_desktop());
    let result = client.result();
    assert_eq!(result["error"], "start_failed");
    assert!(result["message"].as_str().unwrap().contains("update Guesthouse Tools"), "{result}");
    assert!(client.is_over());
    let open = run(&mut End::asking(&broker, &exec_unprivileged()), &mut guest);
    assert!(open.get("desktop").is_none(), "{open}");
    assert!(guest.until_quiet().is_empty());
    broker.shutdown();

    let (broker, mut guest) = start_with_guest(BrokerConfig::new(temp_socket("desktop")), &NEW_FEATURES);
    let open = run(&mut End::asking(&broker, &exec_desktop()), &mut guest);
    assert_eq!(open["desktop"], true);
    broker.shutdown();
}

#[test]
fn a_client_hears_what_both_the_guest_and_the_broker_know_and_goes_on_to_its_open() {
    let (broker, mut guest) = start_with_guest(BrokerConfig::new(temp_socket("hello")), &NEW_FEATURES);
    let mut client = End::client(&broker);
    assert_eq!(asked(&mut client), known_new_features());
    client.open(&exec_unprivileged());
    run(&mut client, &mut guest);
    broker.shutdown();

    let (broker, mut guest) = start("hello-old");
    let mut client = End::client(&broker);
    assert_eq!(asked(&mut client), OLD_FEATURES);
    client.open(&exec_unprivileged());
    refused(&mut client);
    assert!(guest.until_quiet().is_empty(), "a client's HELLO is nothing to the guest");
    broker.shutdown();
}

#[test]
fn a_client_says_hello_once_and_on_no_stream() {
    let (broker, mut guest) = start("hello-twice");
    let mut client = End::client(&broker);
    asked(&mut client);
    say_hello(&mut client);
    assert!(client.is_over());
    let mut client = End::client(&broker);
    client.send(FrameType::Hello, CLIENT_STREAM_ID, b"{}");
    assert!(client.is_over());
    assert!(guest.until_quiet().is_empty());
    broker.shutdown();
}

#[test]
fn a_client_that_waits_with_its_open_hears_at_once_that_the_session_is_over() {
    let whole = |kind| Frame::new(kind, STREAM_CONTROL, vec![0; 64]);
    let mut half = Vec::new();
    write_frame(&mut half, &whole(FrameType::Stdout)).unwrap();
    half.truncate(HEADER_LEN + 1);
    let mut new_agent = Vec::new();
    write_frame(&mut new_agent, &whole(FrameType::Hello)).unwrap();
    for (said, over_after) in [(half, QUIET), (new_agent, Duration::ZERO)] {
        let config = BrokerConfig { frame_wait: QUIET, ..BrokerConfig::new(temp_socket("waiting")) };
        let (broker, mut guest) = start_with_guest(config, &NEW_FEATURES);
        let mut client = End::client(&broker);
        asked(&mut client);
        let ended = Instant::now();
        guest.0.write_all(&said).unwrap();
        assert_eq!(client.result()["error"], "agent_unreachable");
        assert!(ended.elapsed() < over_after + Duration::from_secs(1), "it took {:?}", ended.elapsed());
        // It may have sent it a moment before.
        let _ = write_frame(&mut client.0, &open_of(&exec_unprivileged()));
        assert!(client.is_over());
        assert_eq!(guest.until_quiet(), []);
        broker.shutdown();
    }
}

#[test]
fn an_answer_from_before_the_question_promises_nothing() {
    let (host, guest) = UnixStream::pair().unwrap();
    let mut guest = End::new(guest);
    // An agent said this that is another one's predecessor by now.
    guest.write(&guest_hello(&NEW_FEATURES));
    let answered = thread::spawn(move || {
        answer_hello(&mut guest.0, &OLD_FEATURES);
        guest
    });
    let broker = Broker::start_unix(BrokerConfig::new(temp_socket("old-answer")), host).unwrap();
    let mut guest = answered.join().unwrap();
    let mut client = End::client(&broker);
    assert_eq!(asked(&mut client), OLD_FEATURES);
    client.open(&exec_unprivileged());
    refused(&mut client);
    assert_eq!(guest.until_quiet(), []);
    assert!(broker.is_alive());
    broker.shutdown();
}

/// Ends the session as a guest does that goes away, and waits until the broker knows.
fn end(broker: BrokerHandle, guest: End) {
    drop(guest);
    broker.shutdown();
}

#[test]
fn a_guest_that_doesnt_know_cp_dir_never_hears_of_a_recursive_copy() {
    let (broker, mut guest) = start_with_guest(BrokerConfig::new(temp_socket("no-cp-dir")), &NO_CP_DIR);
    for req in [cp_in_dir(), cp_out_dir()] {
        let mut client = End::asking(&broker, &req);
        let result = client.result();
        assert_eq!(result["error"], "start_failed");
        assert!(result["message"].as_str().unwrap().contains("update Guesthouse Tools"), "{result}");
        assert!(client.is_over());
    }
    // Single-file cp still goes through cleanly without a recursive field.
    let open = run(&mut End::asking(&broker, &cp_in()), &mut guest);
    assert!(open.get("recursive").is_none(), "{open}");
    assert!(guest.until_quiet().is_empty());
    broker.shutdown();

    let (broker, mut guest) = start_with_guest(BrokerConfig::new(temp_socket("cp-dir")), &NEW_FEATURES);
    for req in [cp_in_dir(), cp_out_dir()] {
        let open = run(&mut End::asking(&broker, &req), &mut guest);
        assert_eq!(open["recursive"], true);
    }
    broker.shutdown();
}

#[test]
fn what_an_earlier_guest_promised_doesnt_count_for_the_next() {
    let path = temp_socket("next-guest");
    let (first, guest) = start_with_guest(BrokerConfig::new(&path), &NEW_FEATURES);
    let mut waiting = End::client(&first);
    assert_eq!(asked(&mut waiting), known_new_features());
    end(first, guest);

    let (second, mut guest) = start_with(BrokerConfig::new(&path));
    // The one that asked the first guest is still connected to its broker, which has nobody to pass this on to.
    let _ = write_frame(&mut waiting.0, &open_of(&exec_unprivileged()));
    assert_eq!(waiting.result()["error"], "agent_unreachable");
    assert!(waiting.is_over());

    let mut client = End::client(&second);
    assert_eq!(asked(&mut client), OLD_FEATURES);
    client.open(&exec_unprivileged());
    refused(&mut client);
    assert!(guest.until_quiet().is_empty());
    second.shutdown();
}

#[test]
fn a_guest_that_doesnt_know_stdin_never_hears_of_such_a_command() {
    let (broker, mut guest) = start_with_guest(BrokerConfig::new(temp_socket("no-stdin")), &NO_STDIN);
    let mut client = End::asking(&broker, &exec_stdin());
    let result = client.result();
    assert_eq!(result["error"], "start_failed");
    assert!(result["message"].as_str().unwrap().contains("update Guesthouse Tools"), "{result}");
    assert!(client.is_over());
    let open = run(&mut End::asking(&broker, &exec_desktop()), &mut guest);
    assert!(open.get("stdin").is_none(), "{open}");
    assert!(guest.until_quiet().is_empty());
    broker.shutdown();

    let (broker, mut guest) = start_with_guest(BrokerConfig::new(temp_socket("stdin")), &NEW_FEATURES);
    let open = run(&mut End::asking(&broker, &exec_stdin()), &mut guest);
    assert_eq!(open["stdin"], true);
    broker.shutdown();
}

#[test]
fn exec_stdin_streams_data_with_credit_alongside_stdout_and_stderr() {
    let (broker, mut guest) = start_with_guest(BrokerConfig::new(temp_socket("stdin-duplex")), &NEW_FEATURES);
    let mut client = End::asking(&broker, &exec_stdin());
    let mut client_reader = End::new(client.0.try_clone().unwrap());

    let sid = guest.next_open();
    let total = WINDOW + 3 * 65_536;
    let payload: Vec<u8> = (0..total).map(|i| ((i * 31) % 251) as u8).collect();
    let expected = payload.clone();

    let writer = thread::spawn(move || {
        for chunk in payload.chunks(65_536) {
            client.send(FrameType::Data, CLIENT_STREAM_ID, chunk);
        }
        client.write(&Frame::data_eof(CLIENT_STREAM_ID));
        client
    });

    let mut received = Vec::new();
    let mut saw_eof = false;
    let mut stdout_sent = Vec::new();
    let mut stderr_sent = Vec::new();
    let mut credited = 0usize;

    let reader = thread::spawn(move || {
        let (mut out, mut err) = (Vec::new(), Vec::new());
        loop {
            let frame = client_reader.next();
            match frame.frame_type {
                FrameType::Stdout => out.extend_from_slice(&frame.payload),
                FrameType::Stderr => err.extend_from_slice(&frame.payload),
                FrameType::Result => {
                    let result: serde_json::Value = frame.decode_json().unwrap();
                    return (out, err, result);
                }
                other => panic!("unexpected frame {other:?}"),
            }
        }
    });

    while !saw_eof {
        let frame = guest.next();
        assert_eq!(frame.stream_id, sid);
        match frame.frame_type {
            FrameType::Data if frame.is_eof() => saw_eof = true,
            FrameType::Data => {
                let len = frame.payload.len();
                received.extend_from_slice(&frame.payload);
                // Echo chunks back on stdout and stderr concurrently with incoming stdin.
                let tag = format!("chunk:{len}\n").into_bytes();
                guest.send(FrameType::Stdout, sid, &tag);
                stdout_sent.extend_from_slice(&tag);
                let etag = b"e";
                guest.send(FrameType::Stderr, sid, etag);
                stderr_sent.extend_from_slice(etag);
                credited += len;
                if credited >= 128 * 1024 {
                    guest.write(&Frame::credit(sid, credited as u32));
                    credited = 0;
                }
            }
            FrameType::Credit => {}
            other => panic!("unexpected guest frame {other:?}"),
        }
    }
    guest.finish(sid);

    let _client = writer.join().unwrap();
    let (out, err, result) = reader.join().unwrap();
    assert_eq!(received, expected);
    assert_eq!(out, stdout_sent);
    assert_eq!(err, stderr_sent);
    assert_eq!(result["exit_code"], 0);
    broker.shutdown();
}

#[test]
fn malformed_exec_stdin_field_is_refused_by_broker_for_old_guest() {
    let (broker, mut guest) =
        start_with_guest(BrokerConfig::new(temp_socket("malformed-exec-stdin")), &OLD_FEATURES);
    let mut client = End::client(&broker);
    let bad_open = br#"{"op":"exec","argv":["id"],"unprivileged":true,"stdin":"yes"}"#;
    write_frame(&mut client.0, &Frame::new(FrameType::Open, CLIENT_STREAM_ID, bad_open.to_vec())).unwrap();
    let result = client.result();
    assert_eq!(result["error"], "start_failed", "{result}");
    assert!(client.is_over());
    assert!(guest.until_quiet().is_empty());
    broker.shutdown();
}

#[test]
fn malformed_cp_recursive_field_is_refused_by_broker_for_old_guest() {
    let (broker, mut guest) =
        start_with_guest(BrokerConfig::new(temp_socket("malformed-cp-recursive")), &OLD_FEATURES);
    for bad_open in [
        br#"{"op":"cp_in","path":"/tmp/dir","recursive":"yes"}"#.as_slice(),
        br#"{"op":"cp_out","path":"/tmp/dir","recursive":"yes"}"#.as_slice(),
    ] {
        let mut client = End::client(&broker);
        write_frame(&mut client.0, &Frame::new(FrameType::Open, CLIENT_STREAM_ID, bad_open.to_vec()))
            .unwrap();
        let result = client.result();
        assert_eq!(result["error"], "start_failed", "{result}");
        assert!(client.is_over());
    }
    assert!(guest.until_quiet().is_empty());
    broker.shutdown();
}

#[test]
fn exec_stdin_early_result_without_credit() {
    let (broker, mut guest) = start_with_guest(BrokerConfig::new(temp_socket("stdin-early")), &NEW_FEATURES);

    let mut client = End::asking(&broker, &exec_stdin());
    let mut client_reader = End::new(client.0.try_clone().unwrap());
    let sid = guest.next_open();
    let writer = thread::spawn(move || {
        for _ in 0..16 {
            let frame = Frame::new(FrameType::Data, CLIENT_STREAM_ID, vec![b'A'; 65_536]);
            if write_frame(&mut client.0, &frame).is_err() {
                break;
            }
        }
    });
    // Read one DATA frame, emit stdout, and finish immediately without granting credit.
    let first = guest.next();
    assert_eq!((first.frame_type, first.stream_id), (FrameType::Data, sid));
    guest.send(FrameType::Stdout, sid, b"done");
    guest.finish(sid);
    let out = client_reader.next();
    assert_eq!((out.frame_type, out.payload.as_slice()), (FrameType::Stdout, b"done".as_slice()));
    assert_eq!(client_reader.result()["exit_code"], 0);
    writer.join().unwrap();
    broker.shutdown();
}

#[test]
fn exec_stdin_cancel_while_backpressured() {
    let (broker, mut guest) =
        start_with_guest(BrokerConfig::new(temp_socket("stdin-cancel-bp")), &NEW_FEATURES);

    let mut client = End::asking(&broker, &exec_stdin());
    let sid = guest.next_open();
    let (window_drained_tx, window_drained_rx) = std::sync::mpsc::channel::<()>();
    let sender = thread::spawn(move || {
        // Fill past the initial window so upstream blocks on zero credit, then wait for the
        // guest to confirm it has drained the entire window before sending CANCEL.
        for _ in 0..6 {
            let frame = Frame::new(FrameType::Data, CLIENT_STREAM_ID, vec![b'B'; 65_536]);
            if write_frame(&mut client.0, &frame).is_err() {
                return;
            }
        }
        window_drained_rx.recv().unwrap();
        let _ = write_frame(&mut client.0, &Frame::cancel(CLIENT_STREAM_ID));
        let _ = client.is_over();
    });
    let mut got = 0usize;
    while got < WINDOW {
        let frame = guest.next();
        assert_eq!((frame.frame_type, frame.stream_id), (FrameType::Data, sid));
        got += frame.payload.len();
    }
    window_drained_tx.send(()).unwrap();
    let cancel = guest.next();
    assert_eq!((cancel.frame_type, cancel.stream_id), (FrameType::Cancel, sid));
    guest.finish(sid);
    sender.join().unwrap();
    broker.shutdown();
}

#[test]
fn lens_capture_promise_enforced_for_mode_on_and_advertised_when_guest_supports_it() {
    // Guest without `lens_capture` (e.g. Linux guest): `mode: on` is refused, `mode: off` omits `lens`.
    let (broker, mut guest) = start_with_guest(BrokerConfig::new(temp_socket("no-lens")), &NEW_FEATURES);
    let mut client = End::client(&broker);
    assert!(!asked(&mut client).contains(&FEATURE_LENS_CAPTURE.to_owned()));
    client.open(&exec_lens(LensMode::On));
    let result = client.result();
    assert_eq!(result["error"], "start_failed", "{result}");
    assert!(result["message"].as_str().unwrap().contains("update Guesthouse Tools"), "{result}");
    assert!(client.is_over());
    let open = run(&mut End::asking(&broker, &exec_lens(LensMode::Off)), &mut guest);
    assert!(open.get("lens").is_none(), "{open}");
    assert!(guest.until_quiet().is_empty());
    broker.shutdown();

    // Malformed `lens` field is rejected before reaching an old guest.
    let (broker, mut guest) =
        start_with_guest(BrokerConfig::new(temp_socket("malformed-lens")), &OLD_FEATURES);
    let mut client = End::client(&broker);
    let bad_open = br#"{"op":"exec","argv":["id"],"lens":{"mode":"on","slow_frame_ms":-1}}"#;
    write_frame(&mut client.0, &Frame::new(FrameType::Open, CLIENT_STREAM_ID, bad_open.to_vec())).unwrap();
    let result = client.result();
    assert_eq!(result["error"], "start_failed", "{result}");
    assert!(client.is_over());
    assert!(guest.until_quiet().is_empty());
    broker.shutdown();

    // Windows guest advertising `lens_capture`: broker agrees on it and forwards `mode: on`.
    let (broker, mut guest) = start_with_guest(BrokerConfig::new(temp_socket("with-lens")), &LENS_FEATURES);
    let mut client = End::client(&broker);
    assert!(asked(&mut client).contains(&FEATURE_LENS_CAPTURE.to_owned()));
    client.open(&exec_lens(LensMode::On));
    let open = run(&mut client, &mut guest);
    assert_eq!(open["lens"]["mode"], "on");
    broker.shutdown();
}
