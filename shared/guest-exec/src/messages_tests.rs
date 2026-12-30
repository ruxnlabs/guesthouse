use super::*;

const SECRET: &str = "hunter2";

fn exec() -> ExecOpen {
    ExecOpen {
        command: "build.exe".into(),
        args: vec!["--fast".into(), "a b".into()],
        cwd: Some(r"C:\work".into()),
        env: vec![("TOKEN".into(), SECRET.into())],
        admin: true,
        unprivileged: false,
        desktop: false,
        stdin: false,
        timeout_ms: Some(5000),
        lens: None,
    }
}

#[test]
fn a_hello_is_read_back_and_only_its_own_kind_is() {
    let hello = Hello::new(u64::MAX - 1, DEFAULT_MAX_STREAMS);
    let bytes = hello.encode();
    assert_eq!(Hello::decode(&bytes), Ok(hello));
    let malformed = Err(MessageError::Malformed { what: FrameType::Hello });
    assert_eq!(Hello::decode(&bytes[1..]), malformed);
    assert_eq!(Hello::decode(&[&bytes[..], &[0]].concat()), malformed);
    for at in 0..=HELLO_MAGIC.len() {
        let mut other = bytes;
        other[at] ^= 0x40;
        assert_eq!(Hello::decode(&other), malformed);
    }
}

#[test]
fn every_open_is_read_back() {
    for open in [
        OpenKind::Exec(exec()),
        OpenKind::Exec(ExecOpen { admin: false, unprivileged: true, ..exec() }),
        OpenKind::Exec(ExecOpen { admin: false, desktop: true, ..exec() }),
        OpenKind::Exec(ExecOpen { admin: false, stdin: true, ..exec() }),
        OpenKind::CpGet(CpOpen { path: r"C:\work\Übung.txt".into(), recursive: false }),
        OpenKind::CpGet(CpOpen { path: "/tmp/dir".into(), recursive: true }),
        OpenKind::CpPut(CpPutOpen {
            path: "/tmp/a".into(),
            size_hint: Some(u64::MAX),
            mode: None,
            recursive: false,
        }),
        OpenKind::CpPut(CpPutOpen {
            path: "/tmp/a".into(),
            size_hint: None,
            mode: Some(0o755),
            recursive: false,
        }),
        OpenKind::CpPut(CpPutOpen { path: "/tmp/dir".into(), size_hint: None, mode: None, recursive: true }),
    ] {
        assert_eq!(decode_open(&encode_open(&open).unwrap()), Ok(open));
    }
    let short = decode_open(br#"{"kind":"exec","command":"whoami"}"#).unwrap();
    let OpenKind::Exec(short) = short else { panic!("{short:?}") };
    assert_eq!((short.command.as_str(), short.admin, short.timeout_ms), ("whoami", false, None));
    // Left out where it isn't asked for, so an agent from before it sees no difference.
    assert!(!short.unprivileged && !short.desktop && !short.stdin);
    let json = String::from_utf8(encode_open(&OpenKind::Exec(short)).unwrap()).unwrap();
    assert!(!json.contains("unpriv") && !json.contains("desktop") && !json.contains("stdin"), "{json}");
}

#[test]
fn a_copy_without_a_mode_reads_and_writes_as_it_did_before_there_was_one() {
    let json = br#"{"kind":"cp_put","path":"/tmp/a","size_hint":7}"#;
    let open = OpenKind::CpPut(CpPutOpen {
        path: "/tmp/a".into(),
        size_hint: Some(7),
        mode: None,
        recursive: false,
    });
    assert_eq!(decode_open(json), Ok(open.clone()));
    assert_eq!(encode_open(&open).unwrap(), json);
}

#[test]
fn an_open_too_long_for_a_frame_is_refused_before_it_is_sent() {
    let open = |length: usize| OpenKind::Exec(ExecOpen { args: vec!["x".repeat(length)], ..exec() });
    let around = encode_open(&open(0)).unwrap().len();
    let fits = MAX_PAYLOAD_LEN - around;
    assert_eq!(encode_open(&open(fits)).unwrap().len(), MAX_PAYLOAD_LEN);
    let error = encode_open(&open(fits + 1)).unwrap_err();
    assert_eq!(error, MessageError::TooLarge { what: FrameType::Open, length: MAX_PAYLOAD_LEN + 1 });
    assert!(error.to_string().contains("65537"), "{error}");
}

#[test]
fn debug_shows_no_text_of_an_open() {
    let secret = || SECRET.to_owned();
    let exec = ExecOpen {
        command: secret(),
        args: vec!["--password".into(), secret()],
        cwd: Some(secret()),
        env: vec![(secret(), "value".into()), ("NAME".into(), secret())],
        ..exec()
    };
    assert_eq!(
        format!("{exec:?}"),
        "ExecOpen { command: <redacted>, args: <2 redacted>, cwd: Some(<redacted>), env: <2 redacted>, \
         admin: true, unprivileged: false, desktop: false, stdin: false, timeout_ms: Some(5000), lens: None }"
    );
    let put = CpPutOpen { path: secret(), size_hint: Some(5), mode: Some(0o600), recursive: false };
    assert_eq!(
        format!("{put:?}"),
        "CpPutOpen { path: <redacted>, size_hint: Some(5), mode: Some(384), recursive: false }"
    );
    for open in [
        OpenKind::Exec(exec),
        OpenKind::CpGet(CpOpen { path: secret(), recursive: false }),
        OpenKind::CpPut(put),
    ] {
        for shown in [format!("{open:?}"), format!("{open:#?}")] {
            assert!(shown.contains("redacted>"), "{shown}");
            for text in [SECRET, "--password", "NAME", "value"] {
                assert!(!shown.contains(text), "{shown}");
            }
        }
    }
}

#[test]
fn an_error_about_an_open_doesnt_quote_it() {
    let broken = format!(r#"{{"kind":"exec","command":"a","admin":"{SECRET}"}}"#);
    let error = decode_open(broken.as_bytes()).unwrap_err();
    assert_eq!(error, MessageError::Malformed { what: FrameType::Open });
    assert!(!format!("{error} {error:?}").contains(SECRET));
}

#[test]
fn a_credit_is_four_bytes() {
    assert_eq!(CreditPayload(0x0102_0304).encode(), [4, 3, 2, 1]);
    assert_eq!(CreditPayload::decode(&[4, 3, 2, 1]), Ok(CreditPayload(0x0102_0304)));
    for payload in [&[][..], &[1, 2, 3], &[1, 2, 3, 4, 5]] {
        assert!(CreditPayload::decode(payload).is_err());
    }
}

#[test]
fn a_result_is_read_back_and_an_error_leaves_no_exit_code() {
    let exec = ResultPayload::Exec(ExecResultPayload {
        exit_code: Some(3_221_225_477),
        duration_ms: 12,
        killed_children: true,
        ..ExecResultPayload::default()
    });
    let cp = ResultPayload::Cp(CpResultPayload { files: 1, bytes: 1 << 40, ..CpResultPayload::default() });
    for result in [exec, cp] {
        assert_eq!(ResultPayload::decode(&result.encode().unwrap()), Ok(result));
    }
    let both = ResultPayload::decode(br#"{"kind":"exec","exit_code":0,"error":"timeout"}"#).unwrap();
    let ResultPayload::Exec(both) = both else { panic!("{both:?}") };
    assert_eq!((both.exit_code, both.error), (None, Some(ExecError::Timeout)));
}

#[test]
fn a_refusal_answers_in_the_kind_that_was_asked_for() {
    let get = OpenKind::CpGet(CpOpen { path: "a".into(), recursive: false });
    for (open, is_exec) in [(OpenKind::Exec(exec()), true), (get, false)] {
        let failed = ResultPayload::failed(&open, ExecError::Busy, "later");
        assert_eq!(failed.error(), Some(ExecError::Busy));
        assert_eq!(matches!(failed, ResultPayload::Exec(_)), is_exec);
    }
}

#[test]
fn an_empty_data_is_the_end_of_the_file() {
    assert!(is_eof_data(b""));
    assert!(!is_eof_data(b"\0"));
}
