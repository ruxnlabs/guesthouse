use super::*;
use crate::guest_exec::connect::{ConnectError, GuestConnector, GuestStream};
use crate::guest_exec::{ExecOptions, Timing};
use crate::headless::args::{Command, parse};
use crate::headless::exec::{EnvArg, ExecMode, ExecRequest, execute, parse_duration_ms};
use guesthouse_guest_exec::frame::encode_hello;
use guesthouse_guest_exec::{
    ExecError, ExecResultPayload, Frame, FrameDecoder, FrameType, Hello, MAX_PAYLOAD_LEN, ResultPayload,
    encode_frame, windows_exit_code,
};
use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

pub(super) fn strings(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| (*s).to_owned()).collect()
}

pub(super) fn parse_exec<'a>(args: &'a [String]) -> ExecRequest<'a> {
    match parse(args).expect("expected valid exec command").command {
        Command::Exec(request) => request,
        other => panic!("expected Command::Exec, got {other:?}"),
    }
}

pub(super) fn exec_usage(args: &[&str]) -> String {
    match parse(&strings(args)) {
        Err(Problem::Usage(text)) => text,
        other => panic!("{args:?} gave {other:?}"),
    }
}

pub(super) fn fast_options() -> ExecOptions {
    ExecOptions {
        timing: Timing {
            hello: Duration::from_millis(500),
            late: Duration::from_millis(100),
            after_cancel: Duration::from_millis(500),
            look: Duration::from_millis(5),
            write: Duration::from_secs(5),
        },
        ..ExecOptions::default()
    }
}

#[derive(Clone, Default)]
pub(super) struct SharedBuffer(Arc<Mutex<Vec<u8>>>);

impl SharedBuffer {
    pub(super) fn bytes(&self) -> Vec<u8> {
        self.0.lock().unwrap().clone()
    }
}

impl Write for SharedBuffer {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct FailingConnector(ConnectError);

impl GuestConnector for FailingConnector {
    fn connect(&self) -> std::result::Result<Box<dyn GuestStream>, ConnectError> {
        Err(self.0.clone())
    }
}

/// Scripted one-shot wire-format-v1 guest over a real `UnixStream::pair()`.
pub(super) struct ScriptedGuestConnector {
    pub(super) stdout_chunks: Vec<Vec<u8>>,
    pub(super) stderr_chunks: Vec<Vec<u8>>,
    pub(super) result: ExecResultPayload,
    pub(super) wait_for_cancel: bool,
}

impl ScriptedGuestConnector {
    pub(super) fn exiting(code: i64) -> Self {
        Self {
            stdout_chunks: Vec::new(),
            stderr_chunks: Vec::new(),
            result: ExecResultPayload { exit_code: Some(code), duration_ms: 12, ..Default::default() },
            wait_for_cancel: false,
        }
    }

    fn failing(error: ExecError, message: &str) -> Self {
        Self {
            stdout_chunks: Vec::new(),
            stderr_chunks: Vec::new(),
            result: ExecResultPayload {
                error: Some(error),
                message: Some(message.to_owned()),
                duration_ms: 9,
                ..Default::default()
            },
            wait_for_cancel: false,
        }
    }
}

fn read_frame(stream: &mut UnixStream, decoder: &mut FrameDecoder, pending: &mut Vec<u8>) -> Option<Frame> {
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

impl GuestConnector for ScriptedGuestConnector {
    fn connect(&self) -> std::result::Result<Box<dyn GuestStream>, ConnectError> {
        let (client_end, mut guest_end) = UnixStream::pair()?;
        let stdout_chunks = self.stdout_chunks.clone();
        let stderr_chunks = self.stderr_chunks.clone();
        let result = self.result.clone();
        let wait_for_cancel = self.wait_for_cancel;
        thread::spawn(move || {
            let mut decoder = FrameDecoder::new();
            let mut pending = Vec::new();
            let Some(hello_frame) = read_frame(&mut guest_end, &mut decoder, &mut pending) else { return };
            let hello = Hello::decode(&hello_frame.payload).unwrap();
            let _ = guest_end.write_all(&encode_hello(&hello.echo(32)));
            let Some(open_frame) = read_frame(&mut guest_end, &mut decoder, &mut pending) else { return };
            let sid = open_frame.stream_id;
            for chunk in stdout_chunks {
                let _ = guest_end.write_all(&encode_frame(FrameType::Stdout, sid, &chunk).unwrap());
            }
            for chunk in stderr_chunks {
                let _ = guest_end.write_all(&encode_frame(FrameType::Stderr, sid, &chunk).unwrap());
            }
            if wait_for_cancel {
                let Some(cancel) = read_frame(&mut guest_end, &mut decoder, &mut pending) else { return };
                assert_eq!(cancel.kind, FrameType::Cancel);
            }
            let payload = ResultPayload::Exec(result).encode().unwrap();
            let _ = guest_end.write_all(&encode_frame(FrameType::Result, sid, &payload).unwrap());
        });
        Ok(Box::new(client_end))
    }
}

#[test]
fn exec_parser_requires_separator_machine_and_non_empty_command() {
    assert!(exec_usage(&["exec"]).contains("needs --"));
    assert!(exec_usage(&["exec", "ubuntu"]).contains("needs --"));
    assert!(exec_usage(&["exec", "ubuntu", "echo", "hi"]).contains("needs --"));
    assert!(exec_usage(&["exec", "--", "echo", "hi"]).contains("needs a machine"));
    assert!(exec_usage(&["exec", "ubuntu", "--"]).contains("needs a command after --"));
    assert!(exec_usage(&["exec", "ubuntu", "--", ""]).contains("non-empty command"));
    assert!(exec_usage(&["exec", "ubuntu", "extra", "--", "echo"]).contains("only one machine"));
}

#[test]
fn exec_parser_handles_repeatable_env_and_rejects_malformed_without_leaking_secrets() {
    let args = strings(&[
        "exec",
        "ubuntu",
        "--env",
        "FOO=bar",
        "--env",
        "EMPTY=",
        "--env",
        "EQUALS=a=b=c",
        "--env",
        "FROM_HOST",
        "--env",
        "FOO=override",
        "--",
        "env",
    ]);
    let parsed = parse_exec(&args);
    assert_eq!(
        parsed.env,
        vec![
            EnvArg::Set { key: "FOO", value: "bar" },
            EnvArg::Set { key: "EMPTY", value: "" },
            EnvArg::Set { key: "EQUALS", value: "a=b=c" },
            EnvArg::FromHost("FROM_HOST"),
            EnvArg::Set { key: "FOO", value: "override" },
        ]
    );

    let empty_key = exec_usage(&["exec", "ubuntu", "--env", "=hunter2", "--", "true"]);
    assert!(empty_key.contains("--env key cannot be empty."), "{empty_key}");
    assert!(!empty_key.contains("hunter2"), "secret leaked in usage error: {empty_key}");

    let nul_val = exec_usage(&["exec", "ubuntu", "--env", "K=hun\0ter2", "--", "true"]);
    assert!(nul_val.contains("--env cannot contain a NUL byte."), "{nul_val}");
    assert!(!nul_val.contains("ter2"), "secret leaked in usage error: {nul_val}");

    assert!(
        exec_usage(&["exec", "ubuntu", "--env", "", "--", "true"]).contains("--env key cannot be empty.")
    );
    assert!(exec_usage(&["exec", "ubuntu", "--env", "--", "true"]).contains("--env needs KEY or KEY=VALUE."));
    assert!(
        exec_usage(&["exec", "ubuntu", "--env", "--json", "--", "true"])
            .contains("--env needs KEY or KEY=VALUE.")
    );
}

#[test]
fn exec_parser_handles_durations_and_has_no_default_timeout() {
    let no_timeout_args = strings(&["exec", "ubuntu", "--", "true"]);
    assert_eq!(parse_exec(&no_timeout_args).timeout_ms, None, "CLI must have no default timeout");

    assert_eq!(parse_duration_ms("500ms"), Ok(500));
    assert_eq!(parse_duration_ms("30s"), Ok(30_000));
    assert_eq!(parse_duration_ms("10m"), Ok(600_000));
    assert_eq!(parse_duration_ms("1h"), Ok(3_600_000));
    assert_eq!(parse_duration_ms("1m30s"), Ok(90_000));
    assert_eq!(parse_duration_ms("1h2m3s4ms"), Ok(3_723_004));
    assert_eq!(parse_duration_ms("45"), Ok(45_000));

    for bad in
        ["", "0", "0s", "0ms", "0m0s", "-5s", "10d", "1m30", "1.5s", "abc", "ms", "999999999999999999h"]
    {
        assert!(parse_duration_ms(bad).is_err(), "{bad:?} should be rejected");
        let err = exec_usage(&["exec", "ubuntu", "--timeout", bad, "--", "true"]);
        assert!(err.starts_with("guesthouse-vm:"), "{bad:?}: {err}");
    }
}

#[test]
fn exec_parser_rejects_unknown_options_duplicate_flags_and_swallowed_flags() {
    assert!(exec_usage(&["exec", "ubuntu", "--bogus", "--", "true"]).contains("no option --bogus"));
    assert!(exec_usage(&["exec", "ubuntu", "-j", "--", "true"]).contains("no option -j"));
    assert!(exec_usage(&["exec", "ubuntu", "--cwd", "", "--", "true"]).contains("--cwd cannot be empty"));
    assert!(exec_usage(&["exec", "ubuntu", "--cwd", "--", "true"]).contains("--cwd needs a directory"));
    assert!(
        exec_usage(&["exec", "ubuntu", "--cwd", "--admin", "--", "true"]).contains("--cwd needs a directory")
    );
    assert!(
        exec_usage(&["exec", "ubuntu", "--timeout", "--", "true"]).contains("--timeout needs a duration")
    );
    assert!(
        exec_usage(&["exec", "ubuntu", "--timeout", "--json", "--", "true"])
            .contains("--timeout needs a duration")
    );
    assert!(
        exec_usage(&["exec", "ubuntu", "--timeout", "5s", "--timeout", "10s", "--", "true"])
            .contains("Give --timeout only once")
    );
    assert!(
        exec_usage(&["exec", "ubuntu", "--cwd", "/a", "--cwd", "/b", "--", "true"])
            .contains("Give --cwd only once")
    );
}

#[test]
fn exec_parser_preserves_verbatim_args_after_separator() {
    let args = strings(&[
        "exec",
        "--admin",
        "--json",
        "ubuntu",
        "--timeout",
        "1m30s",
        "--cwd",
        "/var/tmp",
        "--",
        "python3",
        "--flag",
        "--",
        "hello world",
        "quote\"and'single",
        r"back\slash\path",
        "",
        "héllo 🚀",
    ]);
    let parsed = parse_exec(&args);
    assert_eq!(parsed.machine, "ubuntu");
    assert!(parsed.admin);
    assert!(parsed.json);
    assert_eq!(parsed.timeout_ms, Some(90_000));
    assert_eq!(parsed.cwd, Some("/var/tmp"));
    assert_eq!(parsed.command, "python3");
    assert_eq!(
        parsed.args,
        vec!["--flag", "--", "hello world", "quote\"and'single", r"back\slash\path", "", "héllo 🚀"]
    );
}

#[test]
fn exec_exit_codes_and_json_vs_live_stderr_reporting() {
    let win_crash = windows_exit_code(0xC000_0005);
    assert_eq!(win_crash, 3_221_225_477);

    let cases: &[(i64, u8, bool)] = &[
        (0, 0, false),
        (7, 7, false),
        (122, 122, false),
        (123, 123, true),
        (256, 123, true),
        (-1, 123, true),
        (win_crash, 123, true),
    ];

    for &(guest_code, expected_cli, expects_stderr_note) in cases {
        let connector = ScriptedGuestConnector::exiting(guest_code);
        let live_args = strings(&["exec", "ubuntu", "--", "prog"]);
        let live_req = parse_exec(&live_args);
        let mut diag = Vec::new();
        let code = execute(
            &connector,
            &live_req,
            ExecMode::Live {
                stdout: Box::new(io::sink()),
                stderr: Box::new(io::sink()),
                diagnostics: &mut diag,
            },
            &fast_options(),
        )
        .unwrap();
        assert_eq!(code, expected_cli, "live exit code for guest {guest_code}");
        let diag_text = String::from_utf8(diag).unwrap();
        if expects_stderr_note {
            assert!(
                diag_text.contains(&format!("guest exited with code {guest_code}")),
                "expected real exit code {guest_code} in stderr: {diag_text:?}"
            );
        } else {
            assert!(diag_text.is_empty(), "unexpected stderr for guest {guest_code}: {diag_text:?}");
        }

        let json_args = strings(&["exec", "ubuntu", "--json", "--", "prog"]);
        let json_req = parse_exec(&json_args);
        let mut out = Vec::new();
        let json_code =
            execute(&connector, &json_req, ExecMode::Json { out: &mut out, limit: 1024 }, &fast_options())
                .unwrap();
        assert_eq!(json_code, expected_cli, "json exit code for guest {guest_code}");
        let parsed: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(parsed["exit_code"], guest_code);
        assert_eq!(parsed["error"], serde_json::Value::Null);
    }
}

#[test]
fn exec_all_error_variants_map_to_documented_exit_codes_and_json() {
    let cases: &[(ExecError, &str, u8)] = &[
        (ExecError::Timeout, "timeout", 124),
        (ExecError::Cancelled, "cancelled", 130),
        (ExecError::VmNotRunning, "vm_not_running", 125),
        (ExecError::AgentUnreachable, "agent_unreachable", 125),
        (ExecError::NoDesktopSession, "no_desktop_session", 125),
        (ExecError::StartFailed, "start_failed", 125),
        (ExecError::ConnectionLost, "connection_lost", 125),
        (ExecError::Busy, "busy", 125),
    ];

    for &(variant, wire_name, expected_cli) in cases {
        let json_args = strings(&["exec", "ubuntu", "--json", "--", "prog"]);
        let json_req = parse_exec(&json_args);
        let live_args = strings(&["exec", "ubuntu", "--", "prog"]);
        let live_req = parse_exec(&live_args);

        // Route VmNotRunning / AgentUnreachable through ConnectError as well, others through guest RESULT.
        let (json_code, out, live_code, diag) =
            if matches!(variant, ExecError::VmNotRunning | ExecError::AgentUnreachable) {
                let connector = FailingConnector(ConnectError {
                    error: variant,
                    message: format!("detail \x1b[31m{wire_name}"),
                });
                let mut out = Vec::new();
                let jc = execute(
                    &connector,
                    &json_req,
                    ExecMode::Json { out: &mut out, limit: 1024 },
                    &fast_options(),
                )
                .unwrap();
                let mut diag = Vec::new();
                let lc = execute(
                    &connector,
                    &live_req,
                    ExecMode::Live {
                        stdout: Box::new(io::sink()),
                        stderr: Box::new(io::sink()),
                        diagnostics: &mut diag,
                    },
                    &fast_options(),
                )
                .unwrap();
                (jc, out, lc, diag)
            } else {
                let connector =
                    ScriptedGuestConnector::failing(variant, &format!("detail \x1b[31m{wire_name}"));
                let mut out = Vec::new();
                let jc = execute(
                    &connector,
                    &json_req,
                    ExecMode::Json { out: &mut out, limit: 1024 },
                    &fast_options(),
                )
                .unwrap();
                let mut diag = Vec::new();
                let lc = execute(
                    &connector,
                    &live_req,
                    ExecMode::Live {
                        stdout: Box::new(io::sink()),
                        stderr: Box::new(io::sink()),
                        diagnostics: &mut diag,
                    },
                    &fast_options(),
                )
                .unwrap();
                (jc, out, lc, diag)
            };

        assert_eq!(json_code, expected_cli, "json code for {wire_name}");
        assert_eq!(live_code, expected_cli, "live code for {wire_name}");
        let parsed: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(parsed["exit_code"], serde_json::Value::Null);
        assert_eq!(parsed["error"], wire_name);
        assert!(parsed.get("duration_ms").is_some());
        assert!(parsed.get("stdout").is_some());
        assert!(parsed.get("stderr").is_some());
        assert!(parsed.get("truncated").is_some());
        assert!(parsed.get("killed_children").is_some());

        let diag_text = String::from_utf8(diag).unwrap();
        assert!(diag_text.contains(wire_name), "{diag_text:?}");
        assert!(!diag_text.contains('\x1b'), "escape sequence was not sanitized in stderr: {diag_text:?}");
    }
}

#[test]
fn exec_live_preserves_raw_invalid_utf8_while_json_uses_replacement_char() {
    let raw_out = vec![0xFF, 0xFE, 0x00, 0x1B, b'[', b'3', b'1', b'm', b'o', b'k'];
    let raw_err = vec![0x80, 0xC3, 0x28, b'!'];
    let connector = ScriptedGuestConnector {
        stdout_chunks: vec![raw_out.clone()],
        stderr_chunks: vec![raw_err.clone()],
        result: ExecResultPayload { exit_code: Some(0), duration_ms: 4, ..Default::default() },
        wait_for_cancel: false,
    };

    // Live mode: raw bytes untouched.
    let live_args = strings(&["exec", "ubuntu", "--", "dump"]);
    let live_req = parse_exec(&live_args);
    let out_buf = SharedBuffer::default();
    let err_buf = SharedBuffer::default();
    let mut diag = Vec::new();
    let code = execute(
        &connector,
        &live_req,
        ExecMode::Live {
            stdout: Box::new(out_buf.clone()),
            stderr: Box::new(err_buf.clone()),
            diagnostics: &mut diag,
        },
        &fast_options(),
    )
    .unwrap();
    assert_eq!(code, 0);
    assert_eq!(out_buf.bytes(), raw_out);
    assert_eq!(err_buf.bytes(), raw_err);
    assert!(diag.is_empty());

    // JSON mode: invalid UTF-8 becomes U+FFFD.
    let json_args = strings(&["exec", "ubuntu", "--json", "--", "dump"]);
    let json_req = parse_exec(&json_args);
    let mut json_out = Vec::new();
    let json_code =
        execute(&connector, &json_req, ExecMode::Json { out: &mut json_out, limit: 1024 }, &fast_options())
            .unwrap();
    assert_eq!(json_code, 0);
    let parsed: serde_json::Value = serde_json::from_slice(&json_out).unwrap();
    assert_eq!(parsed["stdout"], "\u{FFFD}\u{FFFD}\0\x1b[31mok");
    assert_eq!(parsed["stderr"], "\u{FFFD}\u{FFFD}(!");
}

#[test]
fn exec_open_payload_secrets_never_appear_in_error_messages() {
    let secret = "SECRET_API_KEY_99887766";
    let huge = format!("{secret}{}", "x".repeat(MAX_PAYLOAD_LEN + 100));
    let args =
        strings(&["exec", "ubuntu", "--json", "--env", &format!("TOKEN={huge}"), "--", "echo", secret]);
    let req = parse_exec(&args);
    let connector =
        FailingConnector(ConnectError { error: ExecError::AgentUnreachable, message: "unused".into() });

    let mut json_out = Vec::new();
    let code = execute(&connector, &req, ExecMode::Json { out: &mut json_out, limit: 1024 }, &fast_options())
        .unwrap();
    assert_eq!(code, 125);
    let text = String::from_utf8(json_out).unwrap();
    assert!(!text.contains(secret), "secret leaked in TooLarge JSON error: {text}");
    let parsed: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(parsed["error"], "start_failed");

    let live_args = strings(&["exec", "ubuntu", "--env", &format!("TOKEN={huge}"), "--", "echo", secret]);
    let live_req = parse_exec(&live_args);
    let mut diag = Vec::new();
    let live_code = execute(
        &connector,
        &live_req,
        ExecMode::Live { stdout: Box::new(io::sink()), stderr: Box::new(io::sink()), diagnostics: &mut diag },
        &fast_options(),
    )
    .unwrap();
    assert_eq!(live_code, 125);
    let diag_text = String::from_utf8(diag).unwrap();
    assert!(!diag_text.contains(secret), "secret leaked in TooLarge stderr: {diag_text}");
}

#[test]
fn exec_cancel_flag_cancels_running_command_with_exit_130() {
    let connector = ScriptedGuestConnector {
        stdout_chunks: Vec::new(),
        stderr_chunks: Vec::new(),
        result: ExecResultPayload {
            error: Some(ExecError::Cancelled),
            message: Some("cancelled in guest".into()),
            duration_ms: 25,
            killed_children: true,
            ..Default::default()
        },
        wait_for_cancel: true,
    };
    let options = fast_options();
    let cancel = options.cancel.clone();
    let trigger = thread::spawn(move || {
        thread::sleep(Duration::from_millis(30));
        cancel.store(true, Ordering::Release);
    });

    let args = strings(&["exec", "ubuntu", "--json", "--", "sleep", "60"]);
    let req = parse_exec(&args);
    let mut out = Vec::new();
    let code = execute(&connector, &req, ExecMode::Json { out: &mut out, limit: 1024 }, &options).unwrap();
    trigger.join().unwrap();

    assert_eq!(code, 130);
    let parsed: serde_json::Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(parsed["error"], "cancelled");
    assert_eq!(parsed["exit_code"], serde_json::Value::Null);
    assert_eq!(parsed["killed_children"], true);
}

#[test]
fn headless_run_with_exit_json_bypasses_plain_for_stopped_vm() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    make(&context, "ubuntu", "Ubuntu Lab", Kind::Linux);
    let args = strings(&["exec", "ubuntu", "--json", "--", "echo", "hi"]);
    let mut out = Vec::new();
    let code = run_with_exit(&context, &args, &mut out).unwrap();
    assert_eq!(code, 125);
    let text = String::from_utf8(out).unwrap();
    assert_eq!(text.lines().count(), 1, "JSON output must be strictly one line: {text:?}");
    let parsed: serde_json::Value = serde_json::from_str(text.trim()).unwrap();
    assert_eq!(parsed["error"], "vm_not_running");
    assert_eq!(parsed["exit_code"], serde_json::Value::Null);
    assert!(USAGE.contains("exec MACHINE [--timeout DUR]"));
}

#[test]
fn headless_run_with_exit_json_reports_unknown_and_ambiguous_machines_as_start_failed_125() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);

    // 1. Empty library: unknown machine with --json emits valid ExecResult JSON and exits 125.
    let mut out = Vec::new();
    let code = run_with_exit(&context, &strings(&["exec", "ghost", "--json", "--", "echo", "hi"]), &mut out)
        .unwrap();
    assert_eq!(code, 125);
    let text = String::from_utf8(out).unwrap();
    assert_eq!(text.lines().count(), 1, "JSON output must be one line: {text:?}");
    let parsed: serde_json::Value = serde_json::from_str(text.trim()).unwrap();
    assert_eq!(parsed["error"], "start_failed");
    assert_eq!(parsed["exit_code"], serde_json::Value::Null);
    assert!(parsed["message"].as_str().unwrap_or("").contains("no machines"), "{parsed}");

    // 2. Populated library: unknown machine with --json and without --json both return 125.
    make(&context, "one", "Lab", Kind::Linux);
    make(&context, "two", "LAB", Kind::Linux);

    let mut unknown_json = Vec::new();
    let code = run_with_exit(
        &context,
        &strings(&["exec", "ghost", "--json", "--", "echo", "hi"]),
        &mut unknown_json,
    )
    .unwrap();
    assert_eq!(code, 125);
    let parsed: serde_json::Value = serde_json::from_slice(&unknown_json).unwrap();
    assert_eq!(parsed["error"], "start_failed");
    assert_eq!(parsed["exit_code"], serde_json::Value::Null);
    assert!(parsed["message"].as_str().unwrap_or("").contains("ghost"), "{parsed}");

    let mut unknown_live = Vec::new();
    let code =
        run_with_exit(&context, &strings(&["exec", "ghost", "--", "echo", "hi"]), &mut unknown_live).unwrap();
    assert_eq!(code, 125);
    assert!(unknown_live.is_empty(), "non-JSON mode must not write errors to stdout");

    // 3. Ambiguous machine name with --json emits valid ExecResult JSON and exits 125.
    let mut ambig_json = Vec::new();
    let code =
        run_with_exit(&context, &strings(&["exec", "lab", "--json", "--", "echo", "hi"]), &mut ambig_json)
            .unwrap();
    assert_eq!(code, 125);
    let text = String::from_utf8(ambig_json).unwrap();
    assert_eq!(text.lines().count(), 1, "JSON output must be one line: {text:?}");
    let parsed: serde_json::Value = serde_json::from_str(text.trim()).unwrap();
    assert_eq!(parsed["error"], "start_failed");
    assert_eq!(parsed["exit_code"], serde_json::Value::Null);
    let msg = parsed["message"].as_str().unwrap_or("");
    assert!(msg.contains("one (Lab)") && msg.contains("two (LAB)"), "{parsed}");

    // 4. Ambiguous machine name without --json also exits 125 with empty stdout.
    let mut ambig_live = Vec::new();
    let code =
        run_with_exit(&context, &strings(&["exec", "lab", "--", "echo", "hi"]), &mut ambig_live).unwrap();
    assert_eq!(code, 125);
    assert!(ambig_live.is_empty(), "non-JSON mode must not write errors to stdout");
}

#[test]
fn exec_parser_never_leaks_equals_option_values_such_as_env_secrets() {
    let env_eq = exec_usage(&["exec", "ubuntu", "--env=TOKEN=supersecret", "--", "true"]);
    assert!(!env_eq.contains("supersecret"), "secret leaked in error: {env_eq}");
    assert!(!env_eq.contains("TOKEN"), "env key leaked in error: {env_eq}");
    assert!(env_eq.contains("--env"), "{env_eq}");

    for flag in [
        "--unknown=supersecret",
        "-e=TOKEN=supersecret",
        "--json=supersecret",
        "--admin=supersecret",
        "--cwd=/tmp/supersecret",
        "--timeout=supersecret",
        "--=supersecret",
    ] {
        let err = exec_usage(&["exec", "ubuntu", flag, "--", "true"]);
        assert!(!err.contains("supersecret"), "value leaked for {flag}: {err}");
    }

    // Missing value followed by `--env=TOKEN=supersecret` (or any `--`-prefixed token) must not
    // echo the offending token for `--timeout`, `--cwd`, or `--env`.
    let timeout_swallow =
        exec_usage(&["exec", "ubuntu", "--timeout", "--env=TOKEN=supersecret", "--", "true"]);
    assert!(timeout_swallow.contains("--timeout needs a duration."), "{timeout_swallow}");
    assert!(!timeout_swallow.contains("supersecret"), "secret leaked via --timeout: {timeout_swallow}");
    assert!(!timeout_swallow.contains("TOKEN"), "key leaked via --timeout: {timeout_swallow}");

    let cwd_swallow = exec_usage(&["exec", "ubuntu", "--cwd", "--env=TOKEN=supersecret", "--", "true"]);
    assert!(cwd_swallow.contains("--cwd needs a directory."), "{cwd_swallow}");
    assert!(!cwd_swallow.contains("supersecret"), "secret leaked via --cwd: {cwd_swallow}");
    assert!(!cwd_swallow.contains("TOKEN"), "key leaked via --cwd: {cwd_swallow}");

    let env_swallow = exec_usage(&["exec", "ubuntu", "--env", "--env=TOKEN=supersecret", "--", "true"]);
    assert!(env_swallow.contains("--env needs KEY or KEY=VALUE."), "{env_swallow}");
    assert!(!env_swallow.contains("supersecret"), "secret leaked via --env: {env_swallow}");
    assert!(!env_swallow.contains("TOKEN"), "key leaked via --env: {env_swallow}");

    // Tokens containing `=` passed directly to `--timeout` or `parse_duration_ms` must never echo
    // secrets either.
    for raw in [
        "TOKEN=supersecret",
        "-e=TOKEN=supersecret",
        "10s=supersecret",
        "10=supersecret",
        "999999999999999999999999=supersecret",
    ] {
        let direct = parse_duration_ms(raw).unwrap_err();
        assert!(!direct.contains("supersecret"), "parse_duration_ms leaked {raw}: {direct}");
        assert!(!direct.contains("TOKEN"), "parse_duration_ms leaked key for {raw}: {direct}");
        let cli = exec_usage(&["exec", "ubuntu", "--timeout", raw, "--", "true"]);
        assert!(!cli.contains("supersecret"), "CLI leaked {raw}: {cli}");
        assert!(!cli.contains("TOKEN"), "CLI leaked key for {raw}: {cli}");
    }
}

#[test]
fn exec_wants_json_identifies_valid_json_exec_invocations_only() {
    use crate::headless::exec::wants_json;

    assert!(wants_json(&strings(&["exec", "ubuntu", "--json", "--", "true"])));
    assert!(wants_json(&strings(&["exec", "--timeout", "5s", "--json", "ubuntu", "--", "echo", "hi"])));
    assert!(!wants_json(&strings(&["exec", "ubuntu", "--", "echo", "--json"])));
    assert!(!wants_json(&strings(&["exec", "ubuntu", "--", "true"])));
    assert!(!wants_json(&strings(&["exec", "--json"])));
    assert!(!wants_json(&strings(&["exec", "ubuntu", "--json", "--"])));
    assert!(!wants_json(&strings(&["list", "--json"])));
    assert!(!wants_json(&[]));
}

enum TcpGuestOutcome {
    Result(ExecResultPayload),
    DropMidExec { partial_stdout: Vec<u8> },
}

/// Spawns a loopback TCP server speaking `TOKEN frames1\n` -> `OK frames1\n` + wire v1 frames.
fn spawn_windows_tcp_guest(
    token: &str,
    outcome: TcpGuestOutcome,
) -> (std::net::TcpListener, u16, thread::JoinHandle<()>) {
    use guesthouse_guest_exec::{BrokerEvent, BrokerSession, OpenKind};
    use std::net::{Ipv4Addr, TcpListener};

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
        reply.extend_from_slice(&encode_hello(&Hello::new(0x7777_8888_9999_0001, 32)));
        stream.write_all(&reply).unwrap();

        let mut session = BrokerSession::new(32);
        let mut decoder = FrameDecoder::new();
        let mut pending = Vec::new();
        loop {
            let frame = loop {
                let mut left = &pending[..];
                if let Some(frame) = decoder.next_frame(&mut left).unwrap() {
                    pending = left.to_vec();
                    break Some(frame);
                }
                pending = left.to_vec();
                let mut chunk = [0u8; 4096];
                match stream.read(&mut chunk) {
                    Ok(0) => break None,
                    Ok(n) => pending.extend_from_slice(&chunk[..n]),
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                    Err(_) => break None,
                }
            };
            let Some(frame) = frame else { return };
            match session.receive(frame).unwrap() {
                BrokerEvent::Connected { hello, .. } => {
                    stream.write_all(&encode_hello(&hello.echo(32))).unwrap();
                }
                BrokerEvent::Open { stream_id, open: OpenKind::Exec(_) } => match outcome {
                    TcpGuestOutcome::Result(result) => {
                        assert!(session.finish(stream_id));
                        let payload = ResultPayload::Exec(result).encode().unwrap();
                        stream
                            .write_all(&encode_frame(FrameType::Result, stream_id, &payload).unwrap())
                            .unwrap();
                        return;
                    }
                    TcpGuestOutcome::DropMidExec { partial_stdout } => {
                        if !partial_stdout.is_empty() {
                            session.send_output(stream_id, partial_stdout.len()).unwrap();
                            stream
                                .write_all(
                                    &encode_frame(FrameType::Stdout, stream_id, &partial_stdout).unwrap(),
                                )
                                .unwrap();
                        }
                        let _ = stream.shutdown(std::net::Shutdown::Both);
                        return;
                    }
                },
                BrokerEvent::Credit { .. } | BrokerEvent::Dropped => {}
                other => panic!("unexpected broker event: {other:?}"),
            }
        }
    });
    (listener, port, handle)
}

#[test]
fn headless_run_with_exit_routes_windows_plain_and_stopped_vms() {
    use crate::agent::make_token;
    use crate::network::GUEST_AGENT_PORT;
    use crate::testing::act_as_qemu;

    // 1. Stopped Windows and Plain VMs both report vm_not_running (exit 125).
    for (id, kind) in [("win-off", Kind::Windows), ("plain-off", Kind::Plain)] {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        make(&context, id, id, kind);
        let mut out = Vec::new();
        let code =
            run_with_exit(&context, &strings(&["exec", id, "--json", "--", "whoami"]), &mut out).unwrap();
        assert_eq!(code, 125, "{id}");
        let parsed: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(parsed["error"], "vm_not_running", "{id}: {parsed}");
        assert_eq!(parsed["exit_code"], serde_json::Value::Null);
    }

    // 2. Running Plain VM routes to agent_unreachable (exit 125), and says so if the agent may still come.
    for (linux_gpu, message) in [
        (false, "No guest agent is available for this machine."),
        (
            true,
            "The guest's agent isn't there yet. It answers once the guest has started, if Guesthouse's agent is \
             installed there.",
        ),
    ] {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let mut plain = make(&context, "plain-on", "Plain On", Kind::Plain);
        plain.linux_gpu = linux_gpu;
        plain.save(&context).unwrap();
        running(&context, &plain, 40);
        let mut out = Vec::new();
        let code =
            run_with_exit(&context, &strings(&["exec", "plain-on", "--json", "--", "id"]), &mut out).unwrap();
        assert_eq!(code, 125);
        let parsed: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(parsed["error"], "agent_unreachable", "{parsed}");
        assert_eq!(parsed["message"], message);
    }

    // 3. Running Windows VM routes end-to-end through TcpExecConnector over verified QEMU port 8765.
    {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let win = make(&context, "win-on", "Win On", Kind::Windows);
        let token = make_token(&context, &win).unwrap();
        running(&context, &win, 40);
        let (_listener, port, server) = spawn_windows_tcp_guest(
            &token,
            TcpGuestOutcome::Result(ExecResultPayload {
                exit_code: Some(0),
                duration_ms: 8,
                ..Default::default()
            }),
        );
        let _qemu = act_as_qemu(&context, &win, None, &[(GUEST_AGENT_PORT, port)]);

        let mut out = Vec::new();
        let code = run_with_exit(&context, &strings(&["exec", "win-on", "--json", "--", "whoami"]), &mut out)
            .unwrap();
        server.join().unwrap();
        assert_eq!(code, 0);
        let parsed: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(parsed["exit_code"], 0);
        assert_eq!(parsed["error"], serde_json::Value::Null);
    }
}

#[test]
fn headless_exec_with_tcp_connector_handles_simulated_windows_guest_results() {
    use crate::guest_exec::TcpExecConnector;
    use guesthouse_guest_exec::windows_cmd::BATCH_HINT;
    use std::net::{Ipv4Addr, SocketAddr};

    let token = "cafebabe0123456789abcdef01234567";

    let run_both_modes = |cmd_args: &[&str], outcome_json: TcpGuestOutcome, outcome_live: TcpGuestOutcome| {
        let (_l1, p1, s1) = spawn_windows_tcp_guest(token, outcome_json);
        let json_args = strings(&[&["exec", "win", "--json", "--"], cmd_args].concat());
        let json_req = parse_exec(&json_args);
        let opts_json = fast_options();
        let conn_json = TcpExecConnector::for_address(
            SocketAddr::from((Ipv4Addr::LOCALHOST, p1)),
            token,
            opts_json.cancel.clone(),
        );
        let mut json_out = Vec::new();
        let json_code =
            execute(&conn_json, &json_req, ExecMode::Json { out: &mut json_out, limit: 1024 }, &opts_json)
                .unwrap();
        s1.join().unwrap();
        let parsed: serde_json::Value = serde_json::from_slice(&json_out).unwrap();

        let (_l2, p2, s2) = spawn_windows_tcp_guest(token, outcome_live);
        let live_args = strings(&[&["exec", "win", "--"], cmd_args].concat());
        let live_req = parse_exec(&live_args);
        let opts_live = fast_options();
        let conn_live = TcpExecConnector::for_address(
            SocketAddr::from((Ipv4Addr::LOCALHOST, p2)),
            token,
            opts_live.cancel.clone(),
        );
        let live_stdout = SharedBuffer::default();
        let mut diag = Vec::new();
        let live_code = execute(
            &conn_live,
            &live_req,
            ExecMode::Live {
                stdout: Box::new(live_stdout.clone()),
                stderr: Box::new(io::sink()),
                diagnostics: &mut diag,
            },
            &opts_live,
        )
        .unwrap();
        s2.join().unwrap();
        (json_code, parsed, live_code, live_stdout.bytes(), String::from_utf8(diag).unwrap())
    };

    // 1. no_desktop_session -> exit 125, JSON "error": "no_desktop_session".
    let no_session = || {
        TcpGuestOutcome::Result(ExecResultPayload {
            error: Some(ExecError::NoDesktopSession),
            message: Some("nobody is signed in to the guest's desktop".into()),
            duration_ms: 5,
            ..Default::default()
        })
    };
    let (jc, parsed, lc, _, diag) = run_both_modes(&["whoami"], no_session(), no_session());
    assert_eq!((jc, lc), (125, 125));
    assert_eq!(parsed["error"], "no_desktop_session");
    assert_eq!(parsed["exit_code"], serde_json::Value::Null);
    assert!(diag.contains("nobody is signed in"), "{diag:?}");

    // 2. npm -> start_failed with exact hint `use cmd.exe /d /c npm test` (exit 125).
    let npm_batch = || {
        TcpGuestOutcome::Result(ExecResultPayload {
            error: Some(ExecError::StartFailed),
            message: Some(BATCH_HINT.to_owned()),
            duration_ms: 3,
            ..Default::default()
        })
    };
    let (jc, parsed, lc, _, diag) = run_both_modes(&["npm", "test"], npm_batch(), npm_batch());
    assert_eq!((jc, lc), (125, 125));
    assert_eq!(parsed["error"], "start_failed");
    assert_eq!(parsed["exit_code"], serde_json::Value::Null);
    assert!(parsed["message"].as_str().unwrap_or("").contains("use cmd.exe /d /c npm test"), "{parsed}");
    assert!(diag.contains("use cmd.exe /d /c npm test"), "{diag:?}");

    // 3. Crash 0xC0000005 -> JSON "exit_code": 3221225477, CLI 123, stderr notice in live mode.
    let win_crash = || {
        TcpGuestOutcome::Result(ExecResultPayload {
            exit_code: Some(windows_exit_code(0xC000_0005)),
            duration_ms: 11,
            ..Default::default()
        })
    };
    let (jc, parsed, lc, _, diag) = run_both_modes(&["crash.exe"], win_crash(), win_crash());
    assert_eq!((jc, lc), (123, 123));
    assert_eq!(parsed["exit_code"], 3_221_225_477_u64);
    assert_eq!(parsed["error"], serde_json::Value::Null);
    assert!(diag.contains("guest exited with code 3221225477"), "{diag:?}");

    // 4. Connection drop mid-exec -> connection_lost (exit 125).
    let drop_mid = || TcpGuestOutcome::DropMidExec { partial_stdout: b"before-drop".to_vec() };
    let (jc, parsed, lc, live_out, diag) = run_both_modes(&["long.exe"], drop_mid(), drop_mid());
    assert_eq!((jc, lc), (125, 125));
    assert_eq!(parsed["error"], "connection_lost");
    assert_eq!(parsed["exit_code"], serde_json::Value::Null);
    assert_eq!(parsed["stdout"], "before-drop");
    assert_eq!(live_out, b"before-drop");
    assert!(diag.contains("connection to the guest was lost"), "{diag:?}");
}
