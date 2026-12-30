use super::*;
use crate::credit::CreditError;
use crate::frame::encode_frame;
use FrameType::{Cancel, Credit, Data, Open, Stderr, Stdout};
use serde_json::{Value, json};

const SECRET: &str = "hunter2";
const KIB_64: u32 = MAX_PAYLOAD_LEN as u32;

fn exec() -> ExecOpen {
    ExecOpen {
        command: "build.exe".into(),
        args: vec!["--fast".into(), "a b".into()],
        cwd: Some(r"C:\work".into()),
        env: vec![("FOO".into(), "bar".into())],
        admin: true,
        unprivileged: false,
        desktop: false,
        stdin: false,
        timeout_ms: Some(10_000),
        lens: None,
    }
}

fn put() -> OpenKind {
    OpenKind::CpPut(CpPutOpen {
        path: "/tmp/a".into(),
        size_hint: Some(4096),
        mode: Some(0o644),
        recursive: false,
    })
}

fn get() -> OpenKind {
    OpenKind::CpGet(CpOpen { path: r"C:\work\Übung.txt".into(), recursive: false })
}

fn text(payload: Vec<u8>) -> String {
    String::from_utf8(payload).unwrap()
}

fn malformed<T>(what: FrameType) -> Result<T, MessageError> {
    Err(MessageError::Malformed { what })
}

#[test]
fn the_numbers_and_names_are_the_ones_the_host_has() {
    assert_eq!((PROTOCOL_VERSION, CLIENT_STREAM_ID, DEFAULT_MAX_STREAMS), (2, 1, 32));
    assert_eq!((DEFAULT_INITIAL_WINDOW, HEADER_LEN, MAX_PAYLOAD_LEN), (262_144, 9, 65_536));
    assert_eq!((AGENT_V2_PORT_NAME, AGENT_SOCKET_NAME), ("com.ruxn.guesthouse.agent.v2", "agent.sock"));
}

#[test]
fn a_hello_is_the_json_the_host_reads_and_is_read_back() {
    let hello = HelloV2::new(32, DEFAULT_INITIAL_WINDOW);
    let payload = hello.encode().unwrap();
    assert_eq!(HelloV2::decode(&payload), Ok(hello));
    assert_eq!(
        text(payload),
        r#"{"version":2,"features":["exec","cp_in","cp_out","exec_unprivileged","exec_desktop","exec_stdin","cp_dir"],"max_streams":32,"initial_window":262144}"#
    );
    // The features may be left out, and a newer end may say more than this one knows.
    let short = HelloV2::decode(br#" {"version":2,"max_streams":1,"initial_window":65536,"new":[1]}"#);
    let expected =
        HelloV2 { version: 2, features: vec![], max_streams: 1, initial_window: KIB_64, session: None };
    assert_eq!(short, Ok(expected.clone()));
    for (feature, name) in [
        (FEATURE_EXEC_UNPRIVILEGED, "exec_unprivileged"),
        (FEATURE_EXEC_DESKTOP, "exec_desktop"),
        (FEATURE_EXEC_STDIN, "exec_stdin"),
        (FEATURE_CP_DIR, "cp_dir"),
    ] {
        assert!(!expected.has(feature) && HelloV2::new(1, KIB_64).has(name));
    }
}

#[test]
fn a_hello_that_no_session_could_work_with_is_refused() {
    for refused in [
        r#"{"version":1,"max_streams":32,"initial_window":262144}"#,
        r#"{"version":3,"max_streams":32,"initial_window":262144}"#,
        r#"{"version":2,"max_streams":0,"initial_window":262144}"#,
        r#"{"version":2,"max_streams":32,"initial_window":65535}"#,
        r#"{"version":2,"max_streams":-1,"initial_window":262144}"#,
        r#"{"version":2,"max_streams":32}"#,
        r#"[2,["exec"],32,262144]"#,
        r#"{"version":2,"max_streams":32,"initial_window":262144} x"#,
        "hunter2",
        "",
    ] {
        assert_eq!(HelloV2::decode(refused.as_bytes()), malformed(FrameType::Hello), "{refused}");
    }
    let too_long = HelloV2 { features: vec!["x".repeat(MAX_PAYLOAD_LEN)], ..HelloV2::new(1, KIB_64) };
    assert!(matches!(too_long.encode(), Err(MessageError::TooLarge { what: FrameType::Hello, .. })));
}

#[test]
fn nothing_longer_than_a_frame_is_read() {
    let mut payload = br#"{"version":2,"max_streams":1,"initial_window":65536}"#.to_vec();
    payload.resize(MAX_PAYLOAD_LEN, b' ');
    assert!(HelloV2::decode(&payload).is_ok());
    payload.push(b' ');
    let length = payload.len();
    let too_large = |what| MessageError::TooLarge { what, length };
    assert_eq!(HelloV2::decode(&payload), Err(too_large(FrameType::Hello)));
    assert_eq!(decode_open_v2(&payload), Err(too_large(Open)));
    assert_eq!(decode_exec_result_v2(&payload), Err(too_large(FrameType::Result)));
    assert_eq!(decode_cp_result_v2(&payload), Err(too_large(FrameType::Result)));
}

#[test]
fn an_open_is_the_json_the_host_writes() {
    let bare = ExecOpen { args: vec![], cwd: None, env: vec![], admin: false, timeout_ms: None, ..exec() };
    let bare_put = CpPutOpen { path: "a".into(), size_hint: None, mode: None, recursive: false };
    let dir_put = CpPutOpen { path: "/tmp/dir".into(), size_hint: None, mode: None, recursive: true };
    let dir_get = CpOpen { path: "/tmp/dir".into(), recursive: true };
    for (open, json) in [
        (
            OpenKind::Exec(exec()),
            r#"{"op":"exec","argv":["build.exe","--fast","a b"],"cwd":"C:\\work","env":{"FOO":"bar"},"admin":true,"timeout_ms":10000}"#,
        ),
        (OpenKind::Exec(bare.clone()), r#"{"op":"exec","argv":["build.exe"],"admin":false}"#),
        (
            OpenKind::Exec(ExecOpen { unprivileged: true, ..bare.clone() }),
            r#"{"op":"exec","argv":["build.exe"],"admin":false,"unprivileged":true}"#,
        ),
        (
            OpenKind::Exec(ExecOpen { desktop: true, ..bare.clone() }),
            r#"{"op":"exec","argv":["build.exe"],"admin":false,"desktop":true}"#,
        ),
        (
            OpenKind::Exec(ExecOpen { stdin: true, ..bare }),
            r#"{"op":"exec","argv":["build.exe"],"admin":false,"stdin":true}"#,
        ),
        (put(), r#"{"op":"cp_in","path":"/tmp/a","mode":420,"size":4096}"#),
        (OpenKind::CpPut(bare_put), r#"{"op":"cp_in","path":"a"}"#),
        (OpenKind::CpPut(dir_put), r#"{"op":"cp_in","path":"/tmp/dir","recursive":true}"#),
        (get(), r#"{"op":"cp_out","path":"C:\\work\\Übung.txt"}"#),
        (OpenKind::CpGet(dir_get), r#"{"op":"cp_out","path":"/tmp/dir","recursive":true}"#),
    ] {
        assert_eq!(text(encode_open_v2(&open).unwrap()), json);
        assert_eq!(decode_open_v2(json.as_bytes()), Ok(open));
    }
    let short = decode_open_v2(br#"{"op":"exec","argv":["whoami"]}"#).unwrap();
    let OpenKind::Exec(short) = short else { panic!("{short:?}") };
    assert_eq!((short.command.as_str(), short.admin, short.timeout_ms), ("whoami", false, None));
}

#[test]
fn an_open_without_a_command_is_refused_and_an_empty_argument_is_not() {
    for refused in [
        r#"{"op":"exec","argv":[]}"#,
        r#"{"op":"exec","argv":["","hunter2"]}"#,
        r#"{"op":"exec"}"#,
        r#"{"op":"hunter2","path":"a"}"#,
        r#"{"op":"exec","argv":["a"],"admin":"hunter2"}"#,
        r#"["exec",["a"]]"#,
        "hunter2",
    ] {
        let error = decode_open_v2(refused.as_bytes()).unwrap_err();
        assert_eq!(error, MessageError::Malformed { what: Open }, "{refused}");
        assert!(!format!("{error} {error:?}").contains(SECRET));
    }
    let open = decode_open_v2(br#"{"op":"exec","argv":["a",""]}"#).unwrap();
    assert!(matches!(open, OpenKind::Exec(ExecOpen { args, .. }) if args == [""]));
}

#[test]
fn a_variable_set_twice_keeps_its_last_value() {
    let pair = |name: &str, value: &str| (name.to_owned(), value.to_owned());
    let env = vec![pair("B", "1"), pair("A", "2"), pair("B", "3")];
    let open = OpenKind::Exec(ExecOpen { env, ..exec() });
    let OpenKind::Exec(read) = decode_open_v2(&encode_open_v2(&open).unwrap()).unwrap() else { panic!() };
    assert_eq!(read.env, [pair("A", "2"), pair("B", "3")]);
}

#[test]
fn an_open_too_long_for_a_frame_is_refused_before_it_is_sent() {
    let open = |length: usize| OpenKind::Exec(ExecOpen { args: vec!["x".repeat(length)], ..exec() });
    let fits = MAX_PAYLOAD_LEN - encode_open_v2(&open(0)).unwrap().len();
    assert_eq!(encode_open_v2(&open(fits)).unwrap().len(), MAX_PAYLOAD_LEN);
    let too_large = MessageError::TooLarge { what: Open, length: MAX_PAYLOAD_LEN + 1 };
    assert_eq!(encode_open_v2(&open(fits + 1)), Err(too_large));
}

#[test]
fn debug_shows_no_text_of_an_open() {
    let secret = || SECRET.to_owned();
    let exec = OpenRequestV2::Exec {
        argv: vec![secret(), "--password".into(), secret()],
        cwd: Some(secret()),
        env: BTreeMap::from([(secret(), "value".into()), ("NAME".into(), secret())]),
        admin: true,
        unprivileged: false,
        desktop: false,
        stdin: false,
        timeout_ms: Some(5000),
        lens: None,
    };
    assert_eq!(
        format!("{exec:?}"),
        "Exec { argv: <3 redacted>, cwd: Some(<redacted>), env: <2 redacted>, admin: true, \
         unprivileged: false, desktop: false, stdin: false, timeout_ms: Some(5000), lens: None }"
    );
    let cp_in = OpenRequestV2::CpIn { path: secret(), mode: Some(8), size: Some(5), recursive: false };
    assert_eq!(
        format!("{cp_in:?}"),
        "CpIn { path: <redacted>, mode: Some(8), size: Some(5), recursive: false }"
    );
    for request in [exec, cp_in, OpenRequestV2::CpOut { path: secret(), recursive: true }] {
        for shown in [format!("{request:?}"), format!("{request:#?}")] {
            assert!(shown.contains("redacted>"), "{shown}");
            for text in [SECRET, "--password", "NAME", "value"] {
                assert!(!shown.contains(text), "{shown}");
            }
        }
    }
}

#[test]
fn a_commands_result_is_the_json_the_host_reads() {
    let exited = ExecResultPayload { exit_code: Some(3_221_225_477), duration_ms: 12, ..Default::default() };
    let payload = encode_exec_result_v2(&exited).unwrap();
    assert_eq!(decode_exec_result_v2(&payload).unwrap().payload, exited);
    assert_eq!(
        text(payload),
        r#"{"exit_code":3221225477,"error":null,"duration_ms":12,"stdout":"","stderr":"","truncated":false}"#
    );
    let failed = ExecResultPayload {
        exit_code: Some(1),
        error: Some(ExecError::Timeout),
        message: Some("too slow".into()),
        duration_ms: 5,
        killed_children: true,
        ..Default::default()
    };
    let payload = encode_exec_result_v2(&failed).unwrap();
    let without_code = ExecResultPayload { exit_code: None, ..failed };
    assert_eq!(decode_exec_result_v2(&payload).unwrap().payload, without_code);
    let expected = json!({
        "exit_code": null, "error": "timeout", "duration_ms": 5, "stdout": "", "stderr": "",
        "truncated": false, "message": "too slow", "killed_children": true,
    });
    assert_eq!(serde_json::from_slice::<Value>(&payload).unwrap(), expected);
}

#[test]
fn a_commands_result_is_read_with_its_output_and_with_any_error() {
    let read = |json: &str| decode_exec_result_v2(json.as_bytes());
    let output = read(
        r#"{"exit_code":-1,"error":null,"duration_ms":7,"stdout":"out","stderr":"err","truncated":true}"#,
    );
    let payload = ExecResultPayload { exit_code: Some(-1), duration_ms: 7, ..Default::default() };
    let expected =
        DecodedExecResultV2 { payload, stdout: "out".into(), stderr: "err".into(), truncated: true };
    assert_eq!(output, Ok(expected));

    let known = read(r#"{"exit_code":0,"error":"no_desktop_session","duration_ms":1}"#).unwrap().payload;
    assert_eq!((known.exit_code, known.error), (None, Some(ExecError::NoDesktopSession)));
    for (json, message) in [
        (r#"{"exit_code":0,"error":"disk full","duration_ms":1}"#, Some("disk full")),
        (r#"{"error":"disk full","message":""}"#, Some("disk full")),
        (r#"{"error":"disk full","message":"on C:"}"#, Some("disk full: on C:")),
        (r#"{"error":"","message":"on C:"}"#, Some("on C:")),
        (r#"{"error":""}"#, None),
    ] {
        let said = read(json).unwrap().payload;
        assert_eq!((said.exit_code, said.error), (None, Some(ExecError::StartFailed)), "{json}");
        assert_eq!(said.message.as_deref(), message, "{json}");
    }
    for refused in ["[]", "null", "\"hunter2\"", "{", "", r#"{"error":5}"#, r#"{"exit_code":"hunter2"}"#] {
        assert_eq!(read(refused), malformed(FrameType::Result), "{refused}");
    }
}

const EVERY_ERROR: [ExecError; 9] = [
    ExecError::Timeout,
    ExecError::VmNotRunning,
    ExecError::AgentUnreachable,
    ExecError::NoDesktopSession,
    ExecError::StartFailed,
    ExecError::ConnectionLost,
    ExecError::Cancelled,
    ExecError::Busy,
    ExecError::PermissionDenied,
];

#[test]
fn every_error_is_read_back_from_both_results() {
    for error in EVERY_ERROR {
        for message in [None, Some("why".to_owned())] {
            let exec =
                ExecResultPayload { error: Some(error), message: message.clone(), ..Default::default() };
            let read = decode_exec_result_v2(&encode_exec_result_v2(&exec).unwrap()).unwrap();
            assert_eq!(read, DecodedExecResultV2 { payload: exec, ..Default::default() });
            let cp = CpResultPayload { error: Some(error), message, ..Default::default() };
            assert_eq!(decode_cp_result_v2(&encode_cp_result_v2(&cp).unwrap()), Ok(cp));
        }
    }
}

/// A command's RESULT as a host reads it that knows five errors and nothing of a `reason`.
#[derive(Debug, PartialEq, Deserialize)]
struct StrictExecResult {
    exit_code: Option<i64>,
    error: Option<StrictExecError>,
    duration_ms: u64,
    #[serde(default)]
    stdout: String,
    #[serde(default)]
    stderr: String,
    #[serde(default)]
    truncated: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum StrictExecError {
    Timeout,
    VmNotRunning,
    AgentUnreachable,
    StartFailed,
    NoDesktopSession,
}

#[test]
fn a_host_that_knows_five_errors_reads_every_commands_result() {
    for sent in EVERY_ERROR {
        let (error, reason) = match sent {
            ExecError::Timeout => (StrictExecError::Timeout, None),
            ExecError::VmNotRunning => (StrictExecError::VmNotRunning, None),
            ExecError::AgentUnreachable => (StrictExecError::AgentUnreachable, None),
            ExecError::NoDesktopSession => (StrictExecError::NoDesktopSession, None),
            ExecError::StartFailed => (StrictExecError::StartFailed, None),
            ExecError::ConnectionLost => (StrictExecError::StartFailed, Some("connection_lost")),
            ExecError::Cancelled => (StrictExecError::StartFailed, Some("cancelled")),
            ExecError::Busy => (StrictExecError::StartFailed, Some("busy")),
            ExecError::PermissionDenied => (StrictExecError::StartFailed, Some("permission_denied")),
        };
        let result = ExecResultPayload {
            exit_code: Some(1),
            error: Some(sent),
            message: Some("why".into()),
            duration_ms: 5,
            killed_children: true,
            ..Default::default()
        };
        let payload = encode_exec_result_v2(&result).unwrap();
        let expected = StrictExecResult {
            exit_code: None,
            error: Some(error),
            duration_ms: 5,
            stdout: String::new(),
            stderr: String::new(),
            truncated: false,
        };
        assert_eq!(serde_json::from_slice::<StrictExecResult>(&payload).unwrap(), expected);
        let json: Value = serde_json::from_slice(&payload).unwrap();
        assert_eq!(json.get("reason"), reason.map(|reason| json!(reason)).as_ref(), "{sent:?}");
    }
    let exited = encode_exec_result_v2(&ExecResultPayload::default()).unwrap();
    assert_eq!(serde_json::from_slice::<StrictExecResult>(&exited).unwrap().error, None);
    assert!(!text(exited).contains("reason"));
}

#[test]
fn a_reason_is_read_beside_an_error_and_in_its_place() {
    let read = |json: &str| {
        let payload = decode_exec_result_v2(json.as_bytes()).unwrap().payload;
        // A copy's client reads a command's RESULT too, if that is all the other end has to say.
        if payload.error.is_some() {
            let copy = decode_cp_result_v2(json.as_bytes()).unwrap();
            assert_eq!((copy.error, &copy.message), (payload.error, &payload.message), "{json}");
        }
        (payload.exit_code, payload.error, payload.message)
    };
    for (name, error) in [
        ("busy", ExecError::Busy),
        ("cancelled", ExecError::Cancelled),
        ("connection_lost", ExecError::ConnectionLost),
        ("permission_denied", ExecError::PermissionDenied),
    ] {
        let beside = format!(r#"{{"exit_code":0,"error":"start_failed","reason":"{name}"}}"#);
        assert_eq!(read(&beside), (None, Some(error), None));
        let instead = format!(r#"{{"exit_code":0,"error":"{name}"}}"#);
        assert_eq!(read(&instead), (None, Some(error), None));
        let own_words = format!(r#"{{"error":"disk full","reason":"{name}","message":"on C:"}}"#);
        assert_eq!(read(&own_words), (None, Some(error), Some("disk full: on C:".into())));
        let no_error = format!(r#"{{"exit_code":0,"error":null,"reason":"{name}"}}"#);
        assert_eq!(read(&no_error), (Some(0), None, None));
    }
    for reason in [r#""hunter2""#, r#""timeout""#, "\"\"", "null"] {
        let json = format!(r#"{{"error":"start_failed","reason":{reason}}}"#);
        assert_eq!(read(&json), (None, Some(ExecError::StartFailed), None), "{reason}");
    }
}

#[test]
fn a_copys_result_is_read_in_every_shape_it_comes_in() {
    let read = |json: &str| decode_cp_result_v2(json.as_bytes());
    let done = CpResultPayload { files: 1, bytes: 1024, ..Default::default() };
    assert_eq!(read(r#"{"bytes":1024,"error":null}"#), Ok(done.clone()));
    assert_eq!(read(r#"{"bytes":1024}"#), Ok(done));

    let failed = |error, message: Option<&str>| CpResultPayload {
        error: Some(error),
        message: message.map(str::to_owned),
        ..Default::default()
    };
    let denied = failed(ExecError::StartFailed, Some("permission denied"));
    assert_eq!(read(r#"{"bytes":0,"error":"permission denied"}"#), Ok(denied));
    let from_the_broker = r#"{"exit_code":null,"error":"agent_unreachable","duration_ms":0,"stdout":"","stderr":"","truncated":false}"#;
    assert_eq!(read(from_the_broker), Ok(failed(ExecError::AgentUnreachable, None)));

    let cancelled = r#"{"bytes":5,"error":"cancelled","message":"by you","files":3,"skipped":["a"]}"#;
    let expected = CpResultPayload {
        files: 3,
        bytes: 5,
        skipped: vec!["a".into()],
        ..failed(ExecError::Cancelled, Some("by you"))
    };
    assert_eq!(read(cancelled), Ok(expected));
    let none = CpResultPayload { bytes: 0, files: 0, ..Default::default() };
    assert_eq!(read(r#"{"bytes":0,"error":null,"files":0}"#), Ok(none));
}

#[test]
fn a_copys_result_that_says_nothing_of_a_copy_is_no_success() {
    let of_a_command = encode_exec_result_v2(&ExecResultPayload::default()).unwrap();
    assert_eq!(decode_cp_result_v2(&of_a_command), malformed(FrameType::Result));
    for refused in ["{}", "[]", "[1024,null]", "null", "", r#"{"bytes":-1}"#, r#"{"bytes":0,"error":7}"#] {
        assert_eq!(decode_cp_result_v2(refused.as_bytes()), malformed(FrameType::Result), "{refused}");
    }
}

#[test]
fn a_copys_result_is_read_back_and_has_the_fields_the_host_reads() {
    let none = CpResultPayload::default();
    let done = CpResultPayload { files: 1, bytes: 1 << 40, ..Default::default() };
    let skipped = CpResultPayload { files: 2, bytes: 9, skipped: vec!["b".into()], ..Default::default() };
    assert_eq!(
        text(encode_cp_result_v2(&done).unwrap()),
        r#"{"bytes":1099511627776,"error":null,"files":1}"#
    );
    for result in [none, done, skipped] {
        assert_eq!(decode_cp_result_v2(&encode_cp_result_v2(&result).unwrap()), Ok(result));
    }
    let too_long = CpResultPayload { skipped: vec!["x".repeat(MAX_PAYLOAD_LEN)], ..Default::default() };
    let error = encode_cp_result_v2(&too_long).unwrap_err();
    assert!(matches!(error, MessageError::TooLarge { what: FrameType::Result, .. }));
}

fn frame(kind: FrameType, stream_id: u32, payload: &[u8]) -> Frame {
    Frame { kind, stream_id, payload: payload.to_vec() }
}

fn bytes_of(frames: &[Frame]) -> Vec<u8> {
    let encoded = frames.iter().map(|frame| encode_frame(frame.kind, frame.stream_id, &frame.payload));
    encoded.collect::<Result<Vec<_>, _>>().unwrap().concat()
}

#[test]
fn frames_come_out_whole_however_their_bytes_are_cut() {
    let frames = [
        frame(FrameType::Hello, 0, &HelloV2::new(32, KIB_64).encode().unwrap()),
        frame(FrameType::Hello, 0, b""),
        frame(Data, 7, b""),
        frame(Stdout, u32::MAX, &[0xF5; 700]),
        frame(Cancel, 0, b""),
        frame(FrameType::Result, 1, b"{}"),
    ];
    let bytes = bytes_of(&frames);
    for size in [1, 2, 3, 8, 9, 10, 64, bytes.len()] {
        let (mut decoder, mut read) = (V2FrameDecoder::new(), Vec::new());
        for mut piece in bytes.chunks(size) {
            while let Some(frame) = decoder.next_frame(&mut piece).unwrap() {
                read.push(frame);
            }
            assert!(piece.is_empty());
        }
        assert_eq!(read, frames, "in pieces of {size}");
        assert_eq!(decoder.held_len(), 0);
    }
}

#[test]
fn a_payload_may_be_as_long_as_the_most_and_not_a_byte_longer() {
    for kind in [FrameType::Hello, Data] {
        let bytes = bytes_of(&[frame(kind, 0, &vec![7; MAX_PAYLOAD_LEN])]);
        let mut decoder = V2FrameDecoder::new();
        let (mut all_but_one, mut last) = bytes.split_at(bytes.len() - 1);
        assert_eq!(decoder.next_frame(&mut all_but_one), Ok(None));
        assert_eq!(decoder.held_len(), MAX_PAYLOAD_LEN - 1);
        let read = decoder.next_frame(&mut last).unwrap().unwrap();
        assert_eq!((read.kind, read.payload.len()), (kind, MAX_PAYLOAD_LEN));
    }
    for length in [KIB_64 + 1, u32::MAX] {
        let mut decoder = V2FrameDecoder::new();
        let header = [&length.to_le_bytes()[..], &[Data as u8, 1, 0, 0, 0]].concat();
        assert_eq!(decoder.next_frame(&mut &header[..]), Err(DecodeError::FrameTooLarge { length }));
        assert_eq!((decoder.held_len(), decoder.held.capacity() <= 64), (0, true), "no room was made");
    }
}

#[test]
fn a_bad_header_is_an_error_until_the_reset() {
    let hello_on_a_stream = [0, 0, 0, 0, 1, 1, 0, 0, 0];
    let unknown = [0, 0, 0, 0, 9, 1, 0, 0, 0];
    for (header, error) in
        [(hello_on_a_stream, DecodeError::NotAHello), (unknown, DecodeError::UnknownType { byte: 9 })]
    {
        let good = bytes_of(&[frame(Cancel, 3, b"")]);
        let mut decoder = V2FrameDecoder::new();
        assert_eq!(decoder.next_frame(&mut &header[..]), Err(error));
        assert_eq!(decoder.next_frame(&mut &good[..]), Err(error));
        decoder.reset();
        assert_eq!(decoder.next_frame(&mut &good[..]), Ok(Some(frame(Cancel, 3, b""))));
    }
}

#[test]
fn a_reset_drops_what_was_held_and_debug_shows_none_of_it() {
    let bytes = bytes_of(&[frame(Open, 1, SECRET.as_bytes())]);
    let mut decoder = V2FrameDecoder::new();
    assert_eq!(decoder.next_frame(&mut &bytes[..5]), Ok(None));
    assert_eq!(decoder.held_len(), 5);
    decoder.reset();
    assert_eq!(decoder.held_len(), 0);
    assert_eq!(decoder.next_frame(&mut &bytes[..bytes.len() - 1]), Ok(None));
    assert_eq!(decoder.held_len(), SECRET.len() - 1);
    assert_eq!(
        format!("{decoder:?}"),
        "V2FrameDecoder { reading: Payload { kind: Open, stream_id: 1, length: 7 }, held_len: 6 }"
    );
}

fn hello(max_streams: u32, initial_window: u32) -> Frame {
    frame(FrameType::Hello, 0, &HelloV2::new(max_streams, initial_window).encode().unwrap())
}

fn open(stream_id: u32) -> Frame {
    frame(Open, stream_id, &encode_open_v2(&OpenKind::Exec(exec())).unwrap())
}

fn credit(stream_id: u32, bytes: u32) -> Frame {
    frame(Credit, stream_id, &CreditPayload(bytes).encode())
}

/// Connected with a window of 64 KiB and room for four, with streams 1 to `streams` open.
fn guest(streams: u32) -> V2GuestSession {
    let mut session = V2GuestSession::new(4, KIB_64);
    session.receive(hello(32, DEFAULT_INITIAL_WINDOW)).unwrap();
    for stream_id in 1..=streams {
        let open = OpenKind::Exec(exec());
        assert_eq!(session.receive(self::open(stream_id)), Ok(V2GuestEvent::Open { stream_id, open }));
    }
    session
}

#[test]
fn nothing_counts_before_the_hosts_hello() {
    for early in [open(1), credit(1, 5), frame(Cancel, 1, b""), frame(Stdout, 1, b"")] {
        let mut session = V2GuestSession::new(4, KIB_64);
        assert_eq!((session.peer(), session.active_streams()), (None, 0));
        assert_eq!(session.receive(early), Err(SessionError::NotConnected));
        assert_eq!(session.receive(hello(4, KIB_64)), Err(SessionError::Broken));
        assert!(session.disconnect().is_empty());
        assert!(session.receive(hello(4, KIB_64)).is_ok());
    }
}

#[test]
fn the_smaller_of_both_ends_numbers_hold_and_the_answer_says_them() {
    let most = MAX_OUTSTANDING_CREDIT;
    for (own, host, agreed) in [
        ((4, KIB_64), (32, DEFAULT_INITIAL_WINDOW), (4, KIB_64)),
        ((32, DEFAULT_INITIAL_WINDOW), (2, 100_000), (2, 100_000)),
        ((0, 0), (32, u32::MAX), (1, KIB_64)),
        ((u32::MAX, u32::MAX), (u32::MAX, u32::MAX), (u32::MAX, most)),
    ] {
        let mut session = V2GuestSession::new(own.0, own.1);
        let reply = HelloV2::new(agreed.0, agreed.1);
        let connected = V2GuestEvent::Connected { reply: reply.clone(), lost: vec![] };
        assert_eq!(session.receive(hello(host.0, host.1)), Ok(connected));
        assert_eq!((session.negotiated_max_streams(), session.negotiated_window()), agreed);
        assert_eq!(session.peer(), Some(&HelloV2::new(host.0, host.1)));
        assert_eq!(HelloV2::decode(&reply.encode().unwrap()), Ok(reply));
        session.receive(open(1)).unwrap();
        assert_eq!(session.sending_credit(1), Some(agreed.1));
    }
}

#[test]
fn a_sessions_number_comes_back_and_an_older_host_hears_of_none() {
    for number in [Some(1), Some(u64::MAX), None] {
        let hello = HelloV2::new(4, KIB_64).of_session(number).encode().unwrap();
        assert_eq!(text(hello.clone()).contains("session"), number.is_some());
        let mut session = V2GuestSession::new(4, KIB_64);
        let connected = session.receive(Frame { kind: FrameType::Hello, stream_id: 0, payload: hello });
        let Ok(V2GuestEvent::Connected { reply, .. }) = connected else { panic!("{connected:?}") };
        assert_eq!(HelloV2::decode(&reply.encode().unwrap()).unwrap().session, number);
    }
}

#[test]
fn a_second_hello_starts_over_and_names_what_was_lost() {
    let mut session = guest(3);
    assert!(session.finish(2));
    let reply = HelloV2::new(1, KIB_64);
    let connected = V2GuestEvent::Connected { reply, lost: vec![1, 3] };
    assert_eq!(session.receive(hello(1, KIB_64)), Ok(connected));
    assert_eq!((session.active_streams(), session.sending_credit(1)), (0, None));
    // The numbers of the streams start over, and what holds is of the new HELLO alone.
    assert!(matches!(session.receive(open(1)), Ok(V2GuestEvent::Open { stream_id: 1, .. })));
    session.receive(hello(9, KIB_64)).unwrap();
    assert_eq!(session.negotiated_max_streams(), 4);
}

#[test]
fn a_hello_that_cant_be_read_ends_the_session() {
    let mut session = guest(1);
    let malformed = SessionError::Message(MessageError::Malformed { what: FrameType::Hello });
    assert_eq!(session.receive(frame(FrameType::Hello, 0, b"{}")), Err(malformed));
    assert_eq!(session.disconnect(), [1]);
}

fn assert_opens(session: &mut V2GuestSession, stream_id: u32) {
    let opened = V2GuestEvent::Open { stream_id, open: OpenKind::Exec(exec()) };
    assert_eq!(session.receive(open(stream_id)), Ok(opened));
}

/// What may still be on its way to a stream when it ends.
fn trailing(stream_id: u32) -> [Frame; 4] {
    let data = |payload| frame(Data, stream_id, payload);
    [data(b"abc"), data(b""), credit(stream_id, 5), frame(Cancel, stream_id, b"")]
}

#[test]
fn streams_open_in_any_order_and_only_an_open_ones_number_is_taken() {
    let mut session = guest(0);
    for stream_id in [2, 1, 9, 8] {
        assert_opens(&mut session, stream_id);
    }
    assert_eq!(session.active_streams(), 4);
    for stream_id in [1, 9] {
        let reused = Err(SessionError::StreamReused { stream_id });
        assert_eq!(session.clone().receive(open(stream_id)), reused);
    }
    assert!(session.finish(9));
    assert_opens(&mut session, 9);
    // It is open again, whatever is remembered of the one before it.
    let data = V2GuestEvent::Data { stream_id: 9, bytes: b"a".to_vec() };
    assert_eq!(session.receive(frame(Data, 9, b"a")), Ok(data));
    assert_eq!(session.receive(frame(Cancel, 9, b"")), Ok(V2GuestEvent::Cancel { stream_id: 9 }));
}

#[test]
fn a_cancel_before_any_open_is_dropped_and_the_session_goes_on() {
    let mut session = guest(0);
    for stream_id in [1, 1, 7, u32::MAX] {
        assert_eq!(session.receive(frame(Cancel, stream_id, b"")), Ok(V2GuestEvent::Dropped));
    }
    assert_eq!((session.active_streams(), session.recently_closed.len()), (0, 0));
    assert_opens(&mut session, 2);
    assert_opens(&mut session, 1);
}

#[test]
fn the_numbers_start_over_after_the_last_one() {
    let mut session = guest(1);
    for stream_id in [u32::MAX - 1, u32::MAX] {
        assert_opens(&mut session, stream_id);
        assert!(session.finish(stream_id));
    }
    let reused = Err(SessionError::StreamReused { stream_id: 1 });
    assert_eq!(session.clone().receive(open(1)), reused, "the first is still open");
    assert!(session.finish(1));
    for stream_id in [1, 2] {
        assert_opens(&mut session, stream_id);
    }
    assert_eq!(session.receive(frame(Data, u32::MAX, b"late")), Ok(V2GuestEvent::Dropped));
}

#[test]
fn only_so_many_streams_that_are_over_are_remembered() {
    let most = MOST_RECENTLY_CLOSED as u32;
    let mut session = guest(0);
    // Every third is refused, which ends a stream as well.
    for stream_id in 1..=most + 1 {
        if stream_id % 3 == 0 {
            let refused = session.receive(frame(Open, stream_id, b"{}"));
            assert!(matches!(refused, Ok(V2GuestEvent::Refused { .. })));
        } else {
            assert_opens(&mut session, stream_id);
            assert!(session.finish(stream_id));
        }
        assert_eq!(session.recently_closed.len(), stream_id.min(most) as usize);
    }
    for stream_id in [2, 3, most + 1] {
        for late in trailing(stream_id) {
            assert_eq!(session.receive(late), Ok(V2GuestEvent::Dropped));
        }
    }
    let unknown = Err(SessionError::UnknownStream { stream_id: 1 });
    assert_eq!(session.clone().receive(frame(Data, 1, b"late")), unknown);
    assert_eq!(session.receive(frame(Cancel, 1, b"")), Ok(V2GuestEvent::Dropped));

    // One that is over again takes no second place, and counts as the latest.
    assert_opens(&mut session, 2);
    assert!(session.finish(2));
    assert_eq!((session.recently_closed.len(), session.recently_closed.back()), (256, Some(&2)));
    assert_eq!(session.recently_closed.iter().filter(|closed| **closed == 2).count(), 1);
}

/// The broker keeps a CREDIT back for a client that is slow to read, while others come and go.
#[test]
fn a_credit_for_a_stream_long_over_leaves_the_others_alone() {
    const SINCE: u32 = 300;
    const OPEN: u32 = SINCE + 2;
    let mut session = guest(0);
    for stream_id in 1..=SINCE + 1 {
        assert_opens(&mut session, stream_id);
        assert!(session.finish(stream_id));
    }
    assert_opens(&mut session, OPEN);
    assert!(!session.recently_closed.contains(&1));

    // Of the first stream, and of one that never was.
    for stream_id in [1, OPEN + 1] {
        assert_eq!(session.receive(credit(stream_id, 4096)), Ok(V2GuestEvent::Dropped));
        assert_eq!(session.sending_credit(stream_id), None);
    }
    assert_eq!(session.sending_credit(OPEN), Some(KIB_64), "it was for another stream");

    // Neither of these gets by with it, be the stream long over or only just.
    for stream_id in [1, SINCE + 1] {
        let short = session.clone().receive(frame(Credit, stream_id, b"ab"));
        let malformed = MessageError::Malformed { what: Credit };
        assert_eq!(short, Err(SessionError::Message(malformed)));
    }
    let unknown = Err(SessionError::UnknownStream { stream_id: 1 });
    assert_eq!(session.clone().receive(frame(Data, 1, b"late")), unknown);

    let data = V2GuestEvent::Data { stream_id: OPEN, bytes: b"a".to_vec() };
    assert_eq!(session.receive(frame(Data, OPEN, b"a")), Ok(data));
    session.send_output(OPEN, MAX_PAYLOAD_LEN).unwrap();
    assert_eq!(session.receive(credit(OPEN, 7)), Ok(V2GuestEvent::Credit { stream_id: OPEN, bytes: 7 }));
    session.send_output(OPEN, 7).unwrap();
    assert!(session.finish(OPEN));
    assert_opens(&mut session, OPEN + 1);
}

#[test]
fn a_new_session_knows_no_stream_of_the_last() {
    let over = || {
        let mut session = guest(1);
        assert!(session.finish(1));
        session
    };
    let mut again = over();
    again.receive(hello(4, KIB_64)).unwrap();
    let mut anew = over();
    assert!(anew.disconnect().is_empty());
    anew.receive(hello(4, KIB_64)).unwrap();
    for mut session in [again, anew] {
        let unknown = Err(SessionError::UnknownStream { stream_id: 1 });
        assert_eq!(session.receive(frame(Data, 1, b"late")), unknown);
    }
}

#[test]
fn an_open_that_cant_be_read_ends_only_its_stream() {
    let mut session = guest(1);
    let refused = session.receive(frame(Open, 2, br#"{"op":"hunter2"}"#)).unwrap();
    let V2GuestEvent::Refused { stream_id: 2, payload } = refused else { panic!("{refused:?}") };
    let said = decode_exec_result_v2(&payload).unwrap().payload;
    assert_eq!(said.error, Some(ExecError::StartFailed));
    assert_eq!(said.message.as_deref(), Some("a Open message can't be read"));
    // A copy's client reads it too.
    assert_eq!(decode_cp_result_v2(&payload).unwrap().error, Some(ExecError::StartFailed));
    for late in trailing(2) {
        assert_eq!(session.receive(late), Ok(V2GuestEvent::Dropped));
    }
    assert!(!session.finish(2));
    assert_eq!(session.active_streams(), 1);
    assert!(session.receive(open(3)).is_ok());
}

#[test]
fn one_stream_too_many_is_refused_in_its_own_kind_and_a_free_place_is_used() {
    let mut session = guest(4);
    let refused = session.receive(open(5)).unwrap();
    let V2GuestEvent::Refused { stream_id: 5, payload } = refused else { panic!("{refused:?}") };
    let said = decode_exec_result_v2(&payload).unwrap().payload;
    assert_eq!(said.error, Some(ExecError::Busy));
    assert_eq!(said.message.as_deref(), Some("4 commands or copies are already running"));
    for (stream_id, open) in [(6, put()), (7, get())] {
        let refused = session.receive(frame(Open, stream_id, &encode_open_v2(&open).unwrap())).unwrap();
        let V2GuestEvent::Refused { payload, .. } = refused else { panic!("{refused:?}") };
        let json: Value = serde_json::from_slice(&payload).unwrap();
        assert_eq!((&json["bytes"], &json["error"]), (&json!(0), &json!("busy")));
        assert_eq!(decode_cp_result_v2(&payload).unwrap().files, 0);
    }
    for late in [5, 6, 7].into_iter().flat_map(trailing) {
        assert_eq!(session.receive(late), Ok(V2GuestEvent::Dropped));
    }
    assert!(session.finish(2));
    assert!(matches!(session.receive(open(8)), Ok(V2GuestEvent::Open { .. })));
}

#[test]
fn the_host_sends_no_more_than_it_has_credit_for() {
    let mut session = guest(1);
    let whole = vec![1; MAX_PAYLOAD_LEN];
    let data = V2GuestEvent::Data { stream_id: 1, bytes: whole.clone() };
    assert_eq!(session.receive(frame(Data, 1, &whole)), Ok(data));
    // The end of the file takes no credit, so it comes through without any.
    let end = V2GuestEvent::Data { stream_id: 1, bytes: vec![] };
    assert_eq!(session.receive(frame(Data, 1, b"")), Ok(end));
    assert_eq!(session.grant(1, 2), Ok(true));
    assert!(session.receive(frame(Data, 1, b"ab")).is_ok());
    let error = CreditError::Exhausted { wanted: 1, left: 0 };
    assert_eq!(session.receive(frame(Data, 1, b"c")), Err(SessionError::Credit { stream_id: 1, error }));
}

#[test]
fn output_waits_for_credit_and_goes_on_with_it() {
    let mut session = guest(2);
    session.send_output(1, MAX_PAYLOAD_LEN).unwrap();
    session.send_output(1, 0).unwrap();
    let error = CreditError::Exhausted { wanted: 1, left: 0 };
    assert_eq!(session.send_output(1, 1), Err(SessionError::Credit { stream_id: 1, error }));
    assert_eq!((session.sending_credit(1), session.sending_credit(2)), (Some(0), Some(KIB_64)));
    assert_eq!(session.receive(credit(1, 7)), Ok(V2GuestEvent::Credit { stream_id: 1, bytes: 7 }));
    assert_eq!(session.sending_credit(1), Some(7));
    session.send_output(1, 7).unwrap();

    assert!(session.finish(1));
    let unknown = |stream_id| SessionError::UnknownStream { stream_id };
    assert_eq!(session.send_output(1, 0), Err(unknown(1)));
    assert_eq!((session.grant(1, 5), session.grant(3, 5)), (Ok(false), Err(unknown(3))));
    assert_eq!(session.sending_credit(1), None);
}

#[test]
fn a_credit_that_makes_no_sense_ends_the_session() {
    let too_much = CreditError::TooMuch { granted: u32::MAX, left: KIB_64 };
    for (sent, error) in [
        (credit(1, 0), SessionError::Credit { stream_id: 1, error: CreditError::EmptyGrant }),
        (credit(1, u32::MAX), SessionError::Credit { stream_id: 1, error: too_much }),
        (frame(Credit, 1, b"abc"), MessageError::Malformed { what: Credit }.into()),
    ] {
        assert_eq!(guest(1).receive(sent), Err(error));
    }
}

#[test]
fn a_cancel_counts_once_and_the_stream_ends_with_its_result() {
    let mut session = guest(1);
    let cancel = || frame(Cancel, 1, b"");
    assert_eq!(session.receive(cancel()), Ok(V2GuestEvent::Cancel { stream_id: 1 }));
    assert_eq!(session.receive(cancel()), Ok(V2GuestEvent::Dropped));
    assert_eq!(session.active_streams(), 1);
    assert!(session.finish(1));
    assert!(!session.finish(1));
    for late in trailing(1) {
        assert_eq!(session.receive(late), Ok(V2GuestEvent::Dropped));
    }
}

#[test]
fn a_frame_with_no_place_ends_the_session_until_it_is_reset() {
    let unexpected = |kind, stream_id| SessionError::Unexpected { kind, stream_id };
    let unknown = SessionError::UnknownStream { stream_id: 2 };
    for (sent, error) in [
        (frame(Stdout, 1, b"a"), unexpected(Stdout, 1)),
        (frame(Stderr, 1, b"a"), unexpected(Stderr, 1)),
        (frame(FrameType::Result, 1, b"{}"), unexpected(FrameType::Result, 1)),
        (frame(Data, 0, b""), unexpected(Data, 0)),
        (frame(Open, 0, b""), unexpected(Open, 0)),
        (frame(FrameType::Hello, 1, b""), unexpected(FrameType::Hello, 1)),
        (frame(Data, 2, b""), unknown),
        (frame(Cancel, 0, b""), unexpected(Cancel, 0)),
    ] {
        let mut session = guest(1);
        assert_eq!(session.receive(sent), Err(error));
        assert_eq!(session.receive(hello(4, KIB_64)), Err(SessionError::Broken));
        assert_eq!(session.receive(open(3)), Err(SessionError::Broken));
        assert_eq!(session.disconnect(), [1]);
        assert_eq!((session.peer(), session.active_streams()), (None, 0));
        assert!(matches!(session.receive(hello(4, KIB_64)), Ok(V2GuestEvent::Connected { .. })));
        assert!(session.receive(open(1)).is_ok());
    }
}

#[test]
fn a_disconnect_goes_back_to_this_ends_own_numbers() {
    let mut session = V2GuestSession::new(8, 200_000);
    session.receive(hello(2, KIB_64)).unwrap();
    session.receive(open(1)).unwrap();
    session.receive(open(2)).unwrap();
    assert_eq!((session.negotiated_max_streams(), session.negotiated_window()), (2, KIB_64));
    assert_eq!(session.disconnect(), [1, 2]);
    assert_eq!((session.negotiated_max_streams(), session.negotiated_window()), (8, 200_000));
    assert_eq!(session.receive(open(3)), Err(SessionError::NotConnected));
}

#[test]
fn cp_result_failure_kind_round_trips_and_tolerates_unknown_values() {
    use crate::CpFailureKind;
    for kind in [CpFailureKind::ByteLimit, CpFailureKind::EntryLimit, CpFailureKind::PolicyDenied] {
        let payload = CpResultPayload {
            error: Some(ExecError::StartFailed),
            message: Some("refused".into()),
            failure_kind: Some(kind),
            ..Default::default()
        };
        let encoded = encode_cp_result_v2(&payload).unwrap();
        assert_eq!(decode_cp_result_v2(&encoded).unwrap(), payload);
    }
    // Omitted when None and ignored when error is None.
    let ok = CpResultPayload { files: 1, bytes: 4, ..Default::default() };
    let encoded_ok = encode_cp_result_v2(&ok).unwrap();
    assert!(!std::str::from_utf8(&encoded_ok).unwrap().contains("failure_kind"));
    assert_eq!(decode_cp_result_v2(&encoded_ok).unwrap().failure_kind, None);
    // Future unknown failure_kind values decode safely as None.
    let future =
        br#"{"bytes":0,"files":0,"error":"start_failed","message":"x","failure_kind":"future_code"}"#;
    let decoded = decode_cp_result_v2(future).unwrap();
    assert_eq!(decoded.error, Some(ExecError::StartFailed));
    assert_eq!(decoded.failure_kind, None);
}
