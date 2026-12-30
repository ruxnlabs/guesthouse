use super::*;
use crate::agent::make_token;
use crate::guest_exec::connect::{ConnectError, GuestConnector, GuestStream};
use crate::guest_exec::{CpOptions, Timing};
use crate::headless::args::{Command, parse};
use crate::headless::cp::{CpDirection, CpMode, CpRequest, execute, is_cp, wants_json};
use crate::headless::exec::BoundedFdWriter;
use crate::headless::run_cli_with_out;
use crate::network::GUEST_AGENT_PORT;
use crate::testing::act_as_qemu;
use guesthouse_guest_exec::frame::encode_hello;
use guesthouse_guest_exec::messages::decode_open;
use guesthouse_guest_exec::{
    BrokerEvent, BrokerSession, CpResultPayload, CreditPayload, CreditReturn, ExecError, Frame, FrameDecoder,
    FrameType, Hello, MAX_PAYLOAD_LEN, OpenKind, ResultPayload, encode_frame,
};
use rustix::fs::{OFlags, fcntl_getfl, fcntl_setfl};
use rustix::io::fcntl_dupfd_cloexec;
use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, TcpListener};
use std::os::unix::net::UnixStream;
use std::process::{Command as ProcessCommand, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

fn strings(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| (*s).to_owned()).collect()
}

pub(super) fn parse_cp(args: &[String]) -> CpRequest {
    match parse(args).expect("expected valid cp command").command {
        Command::Cp(request) => request,
        other => panic!("expected Command::Cp, got {other:?}"),
    }
}

fn cp_usage(args: &[&str]) -> String {
    match parse(&strings(args)) {
        Err(Problem::Usage(text)) => text,
        other => panic!("{args:?} gave {other:?}"),
    }
}

fn fast_cp_options() -> CpOptions {
    CpOptions {
        timing: Timing {
            hello: Duration::from_secs(30),
            late: Duration::from_millis(100),
            after_cancel: Duration::from_secs(30),
            look: Duration::from_millis(5),
            write: Duration::from_secs(5),
        },
        ..CpOptions::default()
    }
}

fn read_frame(stream: &mut impl Read, decoder: &mut FrameDecoder, pending: &mut Vec<u8>) -> Option<Frame> {
    loop {
        let mut left = &pending[..];
        if let Some(frame) = decoder.next_frame(&mut left).ok()? {
            *pending = left.to_vec();
            return Some(frame);
        }
        *pending = left.to_vec();
        let mut chunk = [0u8; 4096];
        match stream.read(&mut chunk) {
            Ok(0) => return None,
            Ok(n) => pending.extend_from_slice(&chunk[..n]),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => return None,
        }
    }
}

struct ScriptedCpConnector {
    get_bytes: Vec<u8>,
    result: CpResultPayload,
    /// Set once the guest has the OPEN, so that there is something to cancel. It answers only after the CANCEL then.
    cancels: Option<Arc<AtomicBool>>,
}

impl GuestConnector for ScriptedCpConnector {
    fn connect(&self) -> std::result::Result<Box<dyn GuestStream>, ConnectError> {
        let (client_end, mut guest_end) = UnixStream::pair()?;
        let get_bytes = self.get_bytes.clone();
        let result = self.result.clone();
        let cancels = self.cancels.clone();
        thread::spawn(move || {
            let mut decoder = FrameDecoder::new();
            let mut pending = Vec::new();
            let Some(hello_frame) = read_frame(&mut guest_end, &mut decoder, &mut pending) else { return };
            let hello = Hello::decode(&hello_frame.payload).unwrap();
            let _ = guest_end.write_all(&encode_hello(&hello.echo(32)));
            let Some(open_frame) = read_frame(&mut guest_end, &mut decoder, &mut pending) else { return };
            let sid = open_frame.stream_id;
            let open = decode_open(&open_frame.payload).unwrap();
            let wait_for_cancel = cancels.is_some();
            if let Some(cancel) = cancels {
                cancel.store(true, Ordering::Release);
            }
            match open {
                OpenKind::CpGet(_) => {
                    if wait_for_cancel {
                        let Some(cancel) = read_frame(&mut guest_end, &mut decoder, &mut pending) else {
                            return;
                        };
                        assert_eq!(cancel.kind, FrameType::Cancel);
                    } else if result.error.is_none() {
                        for chunk in get_bytes.chunks(MAX_PAYLOAD_LEN) {
                            let _ = guest_end.write_all(&encode_frame(FrameType::Data, sid, chunk).unwrap());
                        }
                        let _ = guest_end.write_all(&encode_frame(FrameType::Data, sid, &[]).unwrap());
                    }
                    let payload = ResultPayload::Cp(result).encode().unwrap();
                    let _ = guest_end.write_all(&encode_frame(FrameType::Result, sid, &payload).unwrap());
                }
                OpenKind::CpPut(_) => {
                    if wait_for_cancel {
                        while let Some(frame) = read_frame(&mut guest_end, &mut decoder, &mut pending) {
                            if frame.kind == FrameType::Cancel {
                                break;
                            }
                        }
                    } else {
                        while let Some(frame) = read_frame(&mut guest_end, &mut decoder, &mut pending) {
                            if frame.kind == FrameType::Data && frame.payload.is_empty() {
                                break;
                            }
                        }
                    }
                    let payload = ResultPayload::Cp(result).encode().unwrap();
                    let _ = guest_end.write_all(&encode_frame(FrameType::Result, sid, &payload).unwrap());
                }
                OpenKind::Exec(_) => panic!("unexpected exec open"),
            }
        });
        Ok(Box::new(client_end))
    }
}

#[test]
fn cp_parser_handles_windows_and_linux_paths_and_rejects_invalid_sides_and_flags() {
    assert!(USAGE.contains("cp [-r|-R|--recursive] SRC DST [--wait [DUR]] [--json]"));

    // Windows forward-slash and backslash remote paths (both Get and Put).
    assert_eq!(
        parse_cp(&strings(&["cp", "game-test:C:/work/a.txt", "./a.txt"])),
        CpRequest {
            direction: CpDirection::Get {
                vm: "game-test".into(),
                remote_src: "C:/work/a.txt".into(),
                local_dst: "./a.txt".into(),
            },
            recursive: false,
            json: false,
            wait: None,
        }
    );
    assert_eq!(
        parse_cp(&strings(&["cp", "--json", "./a.txt", r"game-test:C:\work\a.txt"])),
        CpRequest {
            direction: CpDirection::Put {
                vm: "game-test".into(),
                local_src: "./a.txt".into(),
                remote_dst: r"C:\work\a.txt".into(),
            },
            recursive: false,
            json: true,
            wait: None,
        }
    );
    assert_eq!(
        parse_cp(&strings(&["cp", "ubuntu:/etc/hosts", "/tmp/", "--json"])),
        CpRequest {
            direction: CpDirection::Get {
                vm: "ubuntu".into(),
                remote_src: "/etc/hosts".into(),
                local_dst: "/tmp/".into(),
            },
            recursive: false,
            json: true,
            wait: None,
        }
    );
    // `--` lets a local filename start with `-`.
    assert_eq!(
        parse_cp(&strings(&["cp", "--json", "--", "-weird.txt", "ubuntu:/tmp/weird.txt"])),
        CpRequest {
            direction: CpDirection::Put {
                vm: "ubuntu".into(),
                local_src: "-weird.txt".into(),
                remote_dst: "/tmp/weird.txt".into(),
            },
            recursive: false,
            json: true,
            wait: None,
        }
    );
    // Explicit recursive options (-r, -R, --recursive) in any position before `--`.
    for flag in ["-r", "-R", "--recursive"] {
        assert_eq!(
            parse_cp(&strings(&["cp", flag, "vm:/dir", "./dir"])),
            CpRequest {
                direction: CpDirection::Get {
                    vm: "vm".into(),
                    remote_src: "/dir".into(),
                    local_dst: "./dir".into(),
                },
                recursive: true,
                json: false,
                wait: None,
            }
        );
        assert_eq!(
            parse_cp(&strings(&["cp", "./dir", "vm:/dir", flag, "--json"])),
            CpRequest {
                direction: CpDirection::Put {
                    vm: "vm".into(),
                    local_src: "./dir".into(),
                    remote_dst: "/dir".into(),
                },
                recursive: true,
                json: true,
                wait: None,
            }
        );
        assert!(cp_usage(&["cp", &format!("{flag}=1"), "vm:/dir", "./dir"]).contains("takes no value"));
    }

    // Invalid 0 or 2 remote sides, bare Windows drive without VM, empty parts.
    assert!(cp_usage(&["cp", "./a.txt", "./b.txt"]).contains("One side has to be in a machine"));
    assert!(cp_usage(&["cp", "vm1:/a", "vm2:/b"]).contains("Only one side can be in a machine"));
    assert!(cp_usage(&["cp", "C:/foo", "./bar"]).contains("MACHINE:C:/foo"));
    assert!(cp_usage(&["cp", "./bar", r"C:\foo"]).contains(r"MACHINE:C:\foo"));
    assert!(cp_usage(&["cp", r"c:\foo", "./bar"]).contains(r"MACHINE:c:\foo"));
    assert!(cp_usage(&["cp", "vm:", "./bar"]).contains("no path"));
    assert!(cp_usage(&["cp", ":/tmp/a", "./bar"]).contains("no machine's name"));

    // Usage errors for missing/extra args and unknown flags.
    assert!(cp_usage(&["cp"]).contains("needs a source and a destination"));
    assert!(cp_usage(&["cp", "vm:/a"]).contains("needs a source and a destination"));
    assert!(cp_usage(&["cp", "vm:/a", "./b", "./c"]).contains("takes only a source and a destination"));
    assert!(cp_usage(&["cp", "--bogus", "vm:/a", "./b"]).contains("no option --bogus"));
    assert!(cp_usage(&["cp", "--json=1", "vm:/a", "./b"]).contains("--json takes no value"));
}

#[test]
fn cp_wants_json_identifies_valid_json_cp_invocations_only() {
    assert!(wants_json(&strings(&["cp", "vm:/a", "./b", "--json"])));
    assert!(wants_json(&strings(&["cp", "-r", "vm:/dir", "./dir", "--json"])));
    assert!(wants_json(&strings(&["cp", "--json", "./b", r"game-test:C:\work\a.txt"])));
    assert!(!wants_json(&strings(&["cp", "vm:/a", "./b"])));
    assert!(!wants_json(&strings(&["cp", "--json", "./a", "./b"])));
    assert!(!wants_json(&strings(&["cp", "--json", "C:/foo", "./b"])));
    assert!(!wants_json(&strings(&["cp", "--json"])));
    assert!(!wants_json(&strings(&["exec", "vm", "--json", "--", "true"])));
    assert!(!wants_json(&[]));
}

#[test]
fn cp_text_mode_sanitizes_output_and_never_hangs_on_full_stderr_pipe() {
    let scratch = Scratch::new();
    let dst = scratch.path("out.txt");

    // 1. Success summary + sanitized guest message/skipped via bounded stderr.
    {
        let connector = ScriptedCpConnector {
            get_bytes: b"hello".to_vec(),
            result: CpResultPayload {
                error: None,
                message: Some("note \x1b]52;c;QUJD\x07ok".into()),
                files: 1,
                bytes: 5,
                skipped: vec!["\x1b[31msym".into()],
                failure_kind: None,
            },
            cancels: None,
        };
        let req = parse_cp(&strings(&["cp", "vm:/tmp/a", dst.to_str().unwrap()]));
        let mut diag = Vec::new();
        let code =
            execute(&connector, &req, CpMode::Text { diagnostics: &mut diag }, &fast_cp_options()).unwrap();
        assert_eq!(code, 0);
        let text = String::from_utf8(diag).unwrap();
        assert!(text.contains("Copied 1 file (5 bytes)."), "{text:?}");
        assert!(text.contains("note <1b>]52;c;QUJD<07>ok"), "{text:?}");
        assert!(text.contains("skipped: <1b>[31msym"), "{text:?}");
        assert!(!text.contains('\x1b') && !text.contains('\x07'));
        assert_eq!(fs::read(&dst).unwrap(), b"hello");
    }

    // 2. Full, unread stderr pipe completes promptly within bounded budget and restores O_NONBLOCK.
    {
        let (_pipe_reader, pipe_writer) = io::pipe().unwrap();
        let original = fcntl_getfl(&pipe_writer).unwrap();
        fcntl_setfl(&pipe_writer, original | OFlags::NONBLOCK).unwrap();
        let fill = [b'x'; 4096];
        while rustix::io::write(&pipe_writer, &fill).is_ok() {}
        fcntl_setfl(&pipe_writer, original).unwrap();

        let mut diag =
            BoundedFdWriter::new(fcntl_dupfd_cloexec(&pipe_writer, 0).unwrap(), Duration::from_millis(120));
        let connector = ScriptedCpConnector {
            get_bytes: Vec::new(),
            result: CpResultPayload {
                error: Some(ExecError::StartFailed),
                message: Some("failed on guest".into()),
                ..Default::default()
            },
            cancels: None,
        };
        let req = parse_cp(&strings(&["cp", "vm:/tmp/a", dst.to_str().unwrap()]));
        let started = Instant::now();
        let code =
            execute(&connector, &req, CpMode::Text { diagnostics: &mut diag }, &fast_cp_options()).unwrap();
        assert_eq!(code, 125);
        assert!(started.elapsed() < Duration::from_secs(2));
        assert!(!fcntl_getfl(&pipe_writer).unwrap().contains(OFlags::NONBLOCK));
    }
}

#[test]
fn cp_cancel_flag_returns_exit_130_and_strict_json_object() {
    let scratch = Scratch::new();
    let dst = scratch.path("cancelled.bin");
    let options = fast_cp_options();
    let connector = ScriptedCpConnector {
        get_bytes: Vec::new(),
        result: CpResultPayload {
            error: Some(ExecError::Cancelled),
            message: Some("cancelled in guest".into()),
            ..Default::default()
        },
        cancels: Some(options.cancel.clone()),
    };

    let req = parse_cp(&strings(&["cp", "vm:/tmp/big", dst.to_str().unwrap(), "--json"]));
    let mut out = Vec::new();
    let code = execute(&connector, &req, CpMode::Json { out: &mut out }, &options).unwrap();

    assert_eq!(code, 130);
    assert!(!dst.exists());
    let parsed: serde_json::Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(parsed["error"], "cancelled");
    assert_eq!(parsed["message"], "cancelled in guest");
    assert_eq!(parsed["files"], 0);
    assert_eq!(parsed["bytes"], 0);
    assert_eq!(parsed["skipped"], serde_json::json!([]));

    // PUT cancel with a guest leftover-file cleanup warning preserves both exit 130 and message.
    let src = scratch.write("upload-cancel.bin", b"hello");
    let warning =
        "the copy was cancelled, and its unfinished file, whose name starts with .gh-cp-, may still be there";
    let put_options = fast_cp_options();
    let put_connector = ScriptedCpConnector {
        get_bytes: Vec::new(),
        result: CpResultPayload {
            error: Some(ExecError::Cancelled),
            message: Some(warning.into()),
            ..Default::default()
        },
        cancels: Some(put_options.cancel.clone()),
    };
    let put_req = parse_cp(&strings(&["cp", src.to_str().unwrap(), "vm:/tmp/out", "--json"]));
    let mut put_out = Vec::new();
    let put_code =
        execute(&put_connector, &put_req, CpMode::Json { out: &mut put_out }, &put_options).unwrap();

    assert_eq!(put_code, 130);
    let put_parsed: serde_json::Value = serde_json::from_slice(&put_out).unwrap();
    assert_eq!(put_parsed["error"], "cancelled");
    assert_eq!(put_parsed["message"], warning);
    assert_eq!(put_parsed["files"], 0);
    assert_eq!(put_parsed["bytes"], 0);
    assert_eq!(put_parsed["skipped"], serde_json::json!([]));
}

fn spawn_windows_tcp_cp_guest(
    token: &str,
    serve_bytes: Vec<u8>,
) -> (TcpListener, u16, thread::JoinHandle<Vec<u8>>) {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let accept_listener = listener.try_clone().unwrap();
    let expected = format!("{token} frames1\n");
    let handle = thread::spawn(move || {
        let (mut stream, _) = accept_listener.accept().unwrap();
        let mut line = Vec::new();
        let mut byte = [0u8; 1];
        while stream.read(&mut byte).unwrap() == 1 {
            line.push(byte[0]);
            if byte[0] == b'\n' {
                break;
            }
        }
        assert_eq!(String::from_utf8_lossy(&line), expected);
        let mut reply = b"OK frames1\n".to_vec();
        reply.extend_from_slice(&encode_hello(&Hello::new(0x1122_3344_5566_7788, 32)));
        stream.write_all(&reply).unwrap();

        let mut session = BrokerSession::new(32);
        let mut decoder = FrameDecoder::new();
        let mut pending = Vec::new();
        let mut uploaded = Vec::new();
        let mut credit_return = CreditReturn::default();
        loop {
            let Some(frame) = read_frame(&mut stream, &mut decoder, &mut pending) else {
                return uploaded;
            };
            match session.receive(frame).unwrap() {
                BrokerEvent::Connected { hello, .. } => {
                    stream.write_all(&encode_hello(&hello.echo(32))).unwrap();
                }
                BrokerEvent::Open { stream_id, open: OpenKind::CpGet(_) } => {
                    for chunk in serve_bytes.chunks(MAX_PAYLOAD_LEN) {
                        session.send_output(stream_id, chunk.len()).unwrap();
                        stream.write_all(&encode_frame(FrameType::Data, stream_id, chunk).unwrap()).unwrap();
                    }
                    session.send_output(stream_id, 0).unwrap();
                    stream.write_all(&encode_frame(FrameType::Data, stream_id, &[]).unwrap()).unwrap();
                    assert!(session.finish(stream_id));
                    let payload = ResultPayload::Cp(CpResultPayload {
                        error: None,
                        message: None,
                        files: 1,
                        bytes: serve_bytes.len() as u64,
                        skipped: Vec::new(),
                        failure_kind: None,
                    })
                    .encode()
                    .unwrap();
                    stream.write_all(&encode_frame(FrameType::Result, stream_id, &payload).unwrap()).unwrap();
                    return uploaded;
                }
                BrokerEvent::Open { open: OpenKind::CpPut(_), .. } => {}
                BrokerEvent::Data { stream_id, bytes } => {
                    if bytes.is_empty() {
                        assert!(session.finish(stream_id));
                        let payload = ResultPayload::Cp(CpResultPayload {
                            error: None,
                            message: None,
                            files: 1,
                            bytes: uploaded.len() as u64,
                            skipped: Vec::new(),
                            failure_kind: None,
                        })
                        .encode()
                        .unwrap();
                        stream
                            .write_all(&encode_frame(FrameType::Result, stream_id, &payload).unwrap())
                            .unwrap();
                        return uploaded;
                    }
                    uploaded.extend_from_slice(&bytes);
                    if let Some(back) = credit_return.dealt_with(bytes.len())
                        && session.grant(stream_id, back).unwrap()
                    {
                        stream
                            .write_all(
                                &encode_frame(FrameType::Credit, stream_id, &CreditPayload(back).encode())
                                    .unwrap(),
                            )
                            .unwrap();
                    }
                }
                BrokerEvent::Credit { .. } | BrokerEvent::Dropped => {}
                other => panic!("unexpected broker event: {other:?}"),
            }
        }
    });
    (listener, port, handle)
}

#[test]
fn headless_run_with_exit_cp_routes_stopped_plain_unknown_and_windows_tcp() {
    // 1. Unknown machine -> start_failed (125) with strict JSON in --json mode, empty stdout in text mode.
    {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let dst = scratch.path("out.txt");
        let mut out = Vec::new();
        let code = run_with_exit(
            &context,
            &strings(&["cp", "ghost:/tmp/a", dst.to_str().unwrap(), "--json"]),
            &mut out,
        )
        .unwrap();
        assert_eq!(code, 125);
        let parsed: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(parsed["error"], "start_failed");
        assert_eq!(parsed["files"], 0);
        assert_eq!(parsed["bytes"], 0);
        assert_eq!(parsed["skipped"], serde_json::json!([]));

        let mut text_out = Vec::new();
        let code =
            run_with_exit(&context, &strings(&["cp", "ghost:/tmp/a", dst.to_str().unwrap()]), &mut text_out)
                .unwrap();
        assert_eq!(code, 125);
        assert!(text_out.is_empty(), "text mode must not write errors to stdout");
    }

    // 2. Stopped VM -> vm_not_running (125).
    {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let dst = scratch.path("out.txt");
        make(&context, "win-off", "Win Off", Kind::Windows);
        let mut out = Vec::new();
        let code = run_with_exit(
            &context,
            &strings(&["cp", r"win-off:C:\work\a.txt", dst.to_str().unwrap(), "--json"]),
            &mut out,
        )
        .unwrap();
        assert_eq!(code, 125);
        let parsed: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(parsed["error"], "vm_not_running");
    }

    // 3. Running Plain VM -> agent_unreachable (125).
    {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let dst = scratch.path("out.txt");
        let plain = make(&context, "plain-on", "Plain On", Kind::Plain);
        running(&context, &plain, 40);
        let mut out = Vec::new();
        let code = run_with_exit(
            &context,
            &strings(&["cp", "plain-on:/tmp/a", dst.to_str().unwrap(), "--json"]),
            &mut out,
        )
        .unwrap();
        assert_eq!(code, 125);
        let parsed: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(parsed["error"], "agent_unreachable");
    }

    // 4. Running Windows VM over verified TCP agent port 8765 (Get).
    {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let dst = scratch.path("out.txt");
        let win = make(&context, "win-on", "Win On", Kind::Windows);
        let token = make_token(&context, &win).unwrap();
        running(&context, &win, 41);

        let (_l1, p1, s1) = spawn_windows_tcp_cp_guest(&token, b"from-windows-guest".to_vec());
        let _qemu1 = act_as_qemu(&context, &win, None, &[(GUEST_AGENT_PORT, p1)]);
        let mut out = Vec::new();
        let code = run_with_exit(
            &context,
            &strings(&["cp", r"win-on:C:\work\a.txt", dst.to_str().unwrap(), "--json"]),
            &mut out,
        )
        .unwrap();
        assert_eq!(code, 0, "cp_get failed: {}", String::from_utf8_lossy(&out));
        s1.join().unwrap();
        let parsed: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(
            parsed,
            serde_json::json!({
                "error": null,
                "message": null,
                "files": 1,
                "bytes": 18,
                "skipped": [],
            })
        );
        assert_eq!(fs::read(&dst).unwrap(), b"from-windows-guest");
    }

    // 5. Running Windows VM over verified TCP agent port 8765 (Put).
    {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let src = scratch.write("to-windows.txt", b"from-linux-host");
        let win = make(&context, "win-put", "Win Put", Kind::Windows);
        let token = make_token(&context, &win).unwrap();
        running(&context, &win, 42);

        let (_l2, p2, s2) = spawn_windows_tcp_cp_guest(&token, Vec::new());
        let _qemu2 = act_as_qemu(&context, &win, None, &[(GUEST_AGENT_PORT, p2)]);
        let mut out = Vec::new();
        let code = run_with_exit(
            &context,
            &strings(&["cp", src.to_str().unwrap(), "win-put:C:/work/b.txt", "--json"]),
            &mut out,
        )
        .unwrap();
        assert_eq!(code, 0, "cp_put failed: {}", String::from_utf8_lossy(&out));
        let uploaded = s2.join().unwrap();
        assert_eq!(uploaded, b"from-linux-host");
        let parsed: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(parsed["files"], 1);
        assert_eq!(parsed["bytes"], 15);
        assert_eq!(parsed["error"], serde_json::Value::Null);
    }
}

const CLI_HELPER_MODE_ENV: &str = "GUESTHOUSE_CP_CLI_HELPER_MODE";
const CLI_HELPER_OUT_ENV: &str = "GUESTHOUSE_CP_CLI_HELPER_OUT";

fn fill_pipe_blocking() -> (io::PipeReader, io::PipeWriter) {
    let (reader, writer) = io::pipe().unwrap();
    let original = fcntl_getfl(&writer).unwrap();
    fcntl_setfl(&writer, original | OFlags::NONBLOCK).unwrap();
    let fill = [b'x'; 4096];
    while rustix::io::write(&writer, &fill).is_ok() {}
    fcntl_setfl(&writer, original).unwrap();
    assert!(!fcntl_getfl(&writer).unwrap().contains(OFlags::NONBLOCK));
    (reader, writer)
}

/// Subprocess helper driving the actual CLI entry point (`headless::run_cli_with_out`, used by
/// `bin/vm/linux.rs::main()`) and exiting with its exact process exit code.
#[test]
#[ignore = "a part of another test"]
fn cp_cli_entry_helper() {
    let Ok(mode) = std::env::var(CLI_HELPER_MODE_ENV) else {
        return;
    };
    let out_path = std::env::var(CLI_HELPER_OUT_ENV).expect("helper output path");
    let args = match mode.as_str() {
        "slot-json" => strings(&["cp", "vm:/tmp/a", "./b", "--json"]),
        "slot-text" => strings(&["cp", "vm:/tmp/a", "./b"]),
        "syntax-error" => strings(&["cp", "--bogus\x1b[31m", "vm:/tmp/a", "./b"]),
        other => panic!("unknown helper mode: {other}"),
    };
    assert!(is_cp(&args));
    let mut out = fs::File::create(&out_path).unwrap();
    let code = run_cli_with_out(&args, &mut out);
    drop(out);
    std::process::exit(i32::from(code));
}

#[test]
fn cp_cli_invalid_slot_and_syntax_errors_use_consistent_exit_codes_and_bounded_stderr() {
    let scratch = Scratch::new();

    // 1. Invalid `GUESTHOUSE_SLOT` in `--json` mode -> exit 125, exact complete JSON on stdout,
    //    does not block even when stderr is a full unread pipe.
    {
        let (_pipe_reader, pipe_writer) = fill_pipe_blocking();
        let out_path = scratch.path("slot-json.out");
        let started = Instant::now();
        let status = ProcessCommand::new(std::env::current_exe().unwrap())
            .args(["--ignored", "--exact", "headless::tests::cp_tests::cp_cli_entry_helper", "--nocapture"])
            .env(CLI_HELPER_MODE_ENV, "slot-json")
            .env(CLI_HELPER_OUT_ENV, &out_path)
            .env(crate::context::SLOT_VARIABLE, "not-a-slot")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::from(pipe_writer.try_clone().unwrap()))
            .status()
            .unwrap();
        let elapsed = started.elapsed();

        assert_eq!(status.code(), Some(125), "invalid slot --json must exit 125");
        assert!(elapsed < Duration::from_secs(2), "invalid slot --json stalled: {elapsed:?}");
        assert!(!fcntl_getfl(&pipe_writer).unwrap().contains(OFlags::NONBLOCK));

        let raw_stdout = fs::read_to_string(&out_path).unwrap();
        assert!(raw_stdout.ends_with('\n'), "JSON output must end with newline: {raw_stdout:?}");
        assert_eq!(raw_stdout.lines().count(), 1, "expected exactly one JSON line: {raw_stdout:?}");
        let parsed: serde_json::Value = serde_json::from_str(&raw_stdout).unwrap();
        assert_eq!(parsed["error"], "start_failed", "{parsed}");
        assert_eq!(parsed["files"], 0);
        assert_eq!(parsed["bytes"], 0);
        assert_eq!(parsed["skipped"], serde_json::json!([]));
        assert!(
            parsed["message"].as_str().unwrap_or("").contains("GUESTHOUSE_SLOT"),
            "expected GUESTHOUSE_SLOT in message: {parsed}"
        );
    }

    // 2. Invalid `GUESTHOUSE_SLOT` in text mode with a full unread stderr pipe -> exit 125
    //    (matching `--json` mode!), empty stdout, finishes promptly, restores O_NONBLOCK.
    {
        let (_pipe_reader, pipe_writer) = fill_pipe_blocking();
        let out_path = scratch.path("slot-text-blocked.out");
        let started = Instant::now();
        let status = ProcessCommand::new(std::env::current_exe().unwrap())
            .args(["--ignored", "--exact", "headless::tests::cp_tests::cp_cli_entry_helper", "--nocapture"])
            .env(CLI_HELPER_MODE_ENV, "slot-text")
            .env(CLI_HELPER_OUT_ENV, &out_path)
            .env(crate::context::SLOT_VARIABLE, "not-a-slot")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::from(pipe_writer.try_clone().unwrap()))
            .status()
            .unwrap();
        let elapsed = started.elapsed();

        assert_eq!(status.code(), Some(125), "invalid slot text mode must exit 125");
        assert!(elapsed < Duration::from_secs(2), "invalid slot text mode hung on full stderr: {elapsed:?}");
        assert!(!fcntl_getfl(&pipe_writer).unwrap().contains(OFlags::NONBLOCK));
        assert!(fs::read_to_string(&out_path).unwrap().is_empty());
    }

    // 3. Invalid `GUESTHOUSE_SLOT` in text mode with readable stderr emits sanitized diagnostic.
    {
        let out_path = scratch.path("slot-text-readable.out");
        let output = ProcessCommand::new(std::env::current_exe().unwrap())
            .args(["--ignored", "--exact", "headless::tests::cp_tests::cp_cli_entry_helper", "--nocapture"])
            .env(CLI_HELPER_MODE_ENV, "slot-text")
            .env(CLI_HELPER_OUT_ENV, &out_path)
            .env(crate::context::SLOT_VARIABLE, "bad\x1b[31mslot")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .output()
            .unwrap();

        assert_eq!(output.status.code(), Some(125));
        assert!(fs::read_to_string(&out_path).unwrap().is_empty());
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(stderr.contains(&format!("guesthouse-vm: {}:", ExecError::StartFailed)), "{stderr:?}");
        assert!(stderr.contains("GUESTHOUSE_SLOT"), "{stderr:?}");
        assert!(!stderr.contains('\x1b'), "stderr must be sanitized: {stderr:?}");
    }

    // 4. `cp` syntax error with full unread stderr pipe -> finishes promptly with exit 2 and
    //    restores O_NONBLOCK; readable stderr sanitizes control sequences from the bad flag.
    {
        let (_pipe_reader, pipe_writer) = fill_pipe_blocking();
        let out_path = scratch.path("syntax-blocked.out");
        let started = Instant::now();
        let status = ProcessCommand::new(std::env::current_exe().unwrap())
            .args(["--ignored", "--exact", "headless::tests::cp_tests::cp_cli_entry_helper", "--nocapture"])
            .env(CLI_HELPER_MODE_ENV, "syntax-error")
            .env(CLI_HELPER_OUT_ENV, &out_path)
            .env_remove(crate::context::SLOT_VARIABLE)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::from(pipe_writer.try_clone().unwrap()))
            .status()
            .unwrap();
        let elapsed = started.elapsed();

        assert_eq!(status.code(), Some(2), "cp syntax error must exit 2");
        assert!(elapsed < Duration::from_secs(2), "cp syntax error hung on full stderr: {elapsed:?}");
        assert!(!fcntl_getfl(&pipe_writer).unwrap().contains(OFlags::NONBLOCK));
        assert!(fs::read_to_string(&out_path).unwrap().is_empty());

        let readable_out = scratch.path("syntax-readable.out");
        let output = ProcessCommand::new(std::env::current_exe().unwrap())
            .args(["--ignored", "--exact", "headless::tests::cp_tests::cp_cli_entry_helper", "--nocapture"])
            .env(CLI_HELPER_MODE_ENV, "syntax-error")
            .env(CLI_HELPER_OUT_ENV, &readable_out)
            .env_remove(crate::context::SLOT_VARIABLE)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(2));
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(stderr.contains("cp has no option --bogus<1b>[31m"), "{stderr:?}");
        assert!(!stderr.contains('\x1b'), "usage stderr must be sanitized: {stderr:?}");
    }
}
