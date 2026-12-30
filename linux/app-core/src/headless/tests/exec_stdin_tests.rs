use super::USAGE;
use super::exec_tests::{SharedBuffer, exec_usage, fast_options, parse_exec, strings};
use crate::guest_exec::StdinSource;
use crate::guest_exec::connect::{ConnectError, GuestConnector, GuestStream, WireMode};
use crate::headless::exec::{ExecMode, execute_with_stdin};
use guesthouse_guest_exec::frame::CONNECTION_STREAM;
use guesthouse_guest_exec::v2::{
    CLIENT_STREAM_ID, DEFAULT_INITIAL_WINDOW, FEATURE_EXEC_STDIN, HelloV2, OpenRequestV2, V2FrameDecoder,
    encode_exec_result_v2,
};
use guesthouse_guest_exec::{ExecResultPayload, FrameType, encode_frame};
use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::thread;

#[test]
fn exec_parser_handles_stdin_flag_and_rejects_value() {
    let default_args = strings(&["exec", "ubuntu", "--", "cat"]);
    assert!(!parse_exec(&default_args).stdin);
    assert!(!parse_exec(&default_args).to_open().unwrap().stdin);

    let stdin_args = strings(&["exec", "ubuntu", "--stdin", "--json", "--", "cat"]);
    let parsed = parse_exec(&stdin_args);
    assert!(parsed.stdin);
    assert!(parsed.json);
    assert!(parsed.to_open().unwrap().stdin);

    let eq = exec_usage(&["exec", "ubuntu", "--stdin=supersecret_stdin_val", "--", "cat"]);
    assert!(eq.contains("--stdin takes no value."), "{eq}");
    assert!(!eq.contains("supersecret_stdin_val"), "value leaked: {eq}");
    assert!(USAGE.contains("[--stdin]"), "USAGE must document --stdin");
}

#[test]
fn exec_stdin_streams_in_live_and_json_modes() {
    struct V2EchoConnector;
    impl GuestConnector for V2EchoConnector {
        fn connect(&self) -> std::result::Result<Box<dyn GuestStream>, ConnectError> {
            let (client_end, mut broker_end) = UnixStream::pair()?;
            thread::spawn(move || {
                let mut decoder = V2FrameDecoder::new();
                let mut pending = Vec::new();
                let mut next = |broker_end: &mut UnixStream| loop {
                    let mut left = &pending[..];
                    let frame = decoder.next_frame(&mut left).unwrap();
                    pending = left.to_vec();
                    if let Some(frame) = frame {
                        return frame;
                    }
                    let mut buf = [0u8; 4096];
                    let n = broker_end.read(&mut buf).unwrap();
                    assert!(n > 0, "unexpected EOF");
                    pending.extend_from_slice(&buf[..n]);
                };
                let hello = next(&mut broker_end);
                assert_eq!((hello.kind, hello.stream_id), (FrameType::Hello, CONNECTION_STREAM));
                let mut reply = HelloV2::new(1, DEFAULT_INITIAL_WINDOW);
                reply.features = vec!["exec".into(), FEATURE_EXEC_STDIN.into()];
                broker_end
                    .write_all(
                        &encode_frame(FrameType::Hello, CONNECTION_STREAM, &reply.encode().unwrap()).unwrap(),
                    )
                    .unwrap();
                let open = next(&mut broker_end);
                assert_eq!(open.kind, FrameType::Open);
                let decoded: OpenRequestV2 = serde_json::from_slice(&open.payload).unwrap();
                assert!(matches!(decoded, OpenRequestV2::Exec { stdin: true, .. }));
                let mut received = Vec::new();
                loop {
                    let frame = next(&mut broker_end);
                    assert_eq!(frame.kind, FrameType::Data);
                    if frame.payload.is_empty() {
                        break;
                    }
                    received.extend_from_slice(&frame.payload);
                }
                broker_end
                    .write_all(&encode_frame(FrameType::Stdout, CLIENT_STREAM_ID, &received).unwrap())
                    .unwrap();
                let payload = encode_exec_result_v2(&ExecResultPayload {
                    exit_code: Some(0),
                    duration_ms: 3,
                    ..Default::default()
                })
                .unwrap();
                broker_end
                    .write_all(&encode_frame(FrameType::Result, CLIENT_STREAM_ID, &payload).unwrap())
                    .unwrap();
            });
            Ok(Box::new(client_end))
        }

        fn wire_mode(&self) -> WireMode {
            WireMode::V2Broker
        }
    }

    let raw = b"bin\x00\xFFpayload\n".to_vec();
    let live_args = strings(&["exec", "ubuntu", "--stdin", "--", "cat"]);
    let live_req = parse_exec(&live_args);
    let out_buf = SharedBuffer::default();
    let mut diag = Vec::new();
    let code = execute_with_stdin(
        &V2EchoConnector,
        &live_req,
        StdinSource::Stream(Box::new(io::Cursor::new(raw.clone()))),
        ExecMode::Live {
            stdout: Box::new(out_buf.clone()),
            stderr: Box::new(io::sink()),
            diagnostics: &mut diag,
        },
        &fast_options(),
    )
    .unwrap();
    assert_eq!(code, 0);
    assert_eq!(out_buf.bytes(), raw);
    assert!(diag.is_empty());

    let json_args = strings(&["exec", "ubuntu", "--stdin", "--json", "--", "cat"]);
    let json_req = parse_exec(&json_args);
    let mut json_out = Vec::new();
    let code = execute_with_stdin(
        &V2EchoConnector,
        &json_req,
        StdinSource::Bytes(Arc::from(&b"hello\n"[..])),
        ExecMode::Json { out: &mut json_out, limit: 1024 },
        &fast_options(),
    )
    .unwrap();
    assert_eq!(code, 0);
    let parsed: serde_json::Value = serde_json::from_slice(&json_out).unwrap();
    assert_eq!(parsed["exit_code"], 0);
    assert_eq!(parsed["stdout"], "hello\n");
}
