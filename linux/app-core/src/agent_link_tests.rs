use super::*;
use crate::agent::{GuestAgent, TcpAgent};
use crate::network::GUEST_AGENT_PORT;
use crate::testing::{QemuStandIn, Scratch, act_as_qemu, scratch_context};
use crate::text::{base64_decode, base64_encode};
use guesthouse_agent_link_core::{GuestSession, MAX_SCRIPT_BYTES, WORD_FAILED, WORD_RUN, WORD_SAID};
use std::fs;
use std::net::{Ipv4Addr, TcpListener};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

const TOKEN: &str = "0123456789abcdef0123456789abcdef";
const NEW_TOKEN: &str = "fedcba9876543210fedcba9876543210";

fn start_stand_in(
    handler: impl Fn(TcpStream, usize) + Send + Sync + 'static,
) -> (u16, Arc<AtomicUsize>, thread::JoinHandle<()>) {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let count = Arc::new(AtomicUsize::new(0));
    let seen = Arc::clone(&count);
    let handler = Arc::new(handler);
    let handle = thread::spawn(move || {
        listener.set_nonblocking(false).unwrap();
        while let Ok((stream, _)) = listener.accept() {
            let n = seen.fetch_add(1, Ordering::SeqCst) + 1;
            let h = Arc::clone(&handler);
            thread::spawn(move || h(stream, n));
        }
    });
    (port, count, handle)
}

fn read_line_bytes(stream: &mut TcpStream) -> Vec<u8> {
    let mut out = Vec::new();
    let mut b = [0u8; 1];
    while let Ok(1) = stream.read(&mut b) {
        out.push(b[0]);
        if b[0] == b'\n' {
            break;
        }
    }
    out
}

#[test]
fn mode_table_matches_switch_and_mark() {
    assert_eq!(decide_mode(None, false), AgentMode::Legacy);
    assert_eq!(decide_mode(None, true), AgentMode::SealedOnly);
    assert_eq!(decide_mode(Some("1"), false), AgentMode::SealedWithFallback);
    assert_eq!(decide_mode(Some("1"), true), AgentMode::SealedOnly);
    assert_eq!(decide_mode(Some("0"), false), AgentMode::Legacy);
    assert_eq!(decide_mode(Some("0"), true), AgentMode::Legacy);
    assert_eq!(decide_mode(Some(""), false), AgentMode::Legacy);
    assert_eq!(decide_mode(Some(""), true), AgentMode::SealedOnly);
    assert_eq!(decide_mode(Some("yes"), false), AgentMode::Legacy);
    assert_eq!(decide_mode(Some("yes"), true), AgentMode::SealedOnly);
}

#[test]
fn write_mark_creates_private_empty_file_and_refuses_symlinks() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let vm = Machine::new("m", "m", &scratch.path("m.qcow2").display().to_string(), "/v");
    vm.save(&context).unwrap();

    write_mark(&context, &vm).unwrap();
    let path = mark_file(&context, &vm);
    let meta = fs::symlink_metadata(&path).unwrap();
    assert!(meta.is_file());
    assert_eq!(meta.len(), 0);
    assert_eq!(meta.permissions().mode() & 0o777, 0o600);

    // A symlink at the mark's path must be refused rather than followed.
    remove_mark(&context, &vm);
    assert!(!path.exists());
    let target = scratch.write("outside", "keep");
    std::os::unix::fs::symlink(&target, &path).unwrap();
    assert!(write_mark(&context, &vm).is_err());
    assert_eq!(fs::read_to_string(&target).unwrap(), "keep");
}

#[test]
fn without_switch_and_mark_wire_bytes_and_connection_count_are_unchanged() {
    let captured = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
    let cap = Arc::clone(&captured);
    let (port, conns, _server) = start_stand_in(move |mut stream, _| {
        let line = read_line_bytes(&mut stream);
        cap.lock().unwrap().push(line);
        let _ = stream.write_all(b"up\r\n");
    });

    let qemu = QemuStandIn::forwarding(GUEST_AGENT_PORT, port);
    let end = qemu.end().with_agent_mode(AgentMode::Legacy);
    let answer = TcpAgent.ask(&end, TOKEN, "'up' # é", 5);
    assert_eq!(answer, "up\r\n");
    assert_eq!(conns.load(Ordering::SeqCst), 1, "exactly one connection");
    let lines = captured.lock().unwrap();
    let expected = format!("{TOKEN} {}\n", base64_encode("'up' # é".as_bytes()));
    assert_eq!(lines[0], expected.as_bytes(), "wire bytes must match legacy byte for byte");
}

#[test]
fn sealed_exchange_round_trips_and_never_sends_token_bytes() {
    let wire_seen = Arc::new(Mutex::new(Vec::<u8>::new()));
    let seen_clone = Arc::clone(&wire_seen);
    let (port, conns, _server) = start_stand_in(move |mut stream, n| {
        let hello = read_line_bytes(&mut stream);
        seen_clone.lock().unwrap().extend_from_slice(&hello);
        let g = format!("{n:032x}");
        let (line2, session) = GuestSession::start(TOKEN.as_bytes(), &hello, &g).unwrap();
        stream.write_all(line2.as_bytes()).unwrap();
        let (opener, sealer) = session.into_parts();

        // Record every raw byte sent by the host for the run frame before opening it.
        struct Tap<'a> {
            inner: &'a mut TcpStream,
            log: Arc<Mutex<Vec<u8>>>,
        }
        impl Read for Tap<'_> {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                let k = self.inner.read(buf)?;
                self.log.lock().unwrap().extend_from_slice(&buf[..k]);
                Ok(k)
            }
        }
        let mut tap = Tap { inner: &mut stream, log: Arc::clone(&seen_clone) };
        let frame = opener.open_from(&mut tap, &[WORD_RUN], MAX_SCRIPT_BYTES).unwrap();
        let script = String::from_utf8(frame.body).unwrap();
        match script.as_str() {
            "empty" => sealer.seal_to(&mut stream, WORD_SAID, b"").unwrap(),
            "fail" => sealer.seal_to(&mut stream, WORD_FAILED, b"").unwrap(),
            other => sealer.seal_to(&mut stream, WORD_SAID, format!("echo:{other}").as_bytes()).unwrap(),
        }
    });

    let qemu = QemuStandIn::forwarding(GUEST_AGENT_PORT, port);
    let end = qemu.end().with_agent_mode(AgentMode::SealedOnly);
    assert_eq!(TcpAgent.ask(&end, TOKEN, "'up' # é", 5), "echo:'up' # é");
    assert_eq!(TcpAgent.ask(&end, TOKEN, "empty", 5), "");
    assert_eq!(TcpAgent.ask(&end, TOKEN, "fail", 5), "");
    assert_eq!(conns.load(Ordering::SeqCst), 3);

    let all_wire = wire_seen.lock().unwrap();
    assert!(
        !all_wire.windows(8).any(|w| TOKEN.as_bytes().windows(8).any(|t| t == w)),
        "token bytes must never appear on the wire"
    );
    assert!(
        !all_wire.windows(4).any(|w| w == b"echo" || w == b"'up'"),
        "plaintext script must never appear on the wire"
    );
}

#[test]
fn switch_1_falls_back_to_legacy_on_empty_close_and_mark_never_does() {
    // Legacy stand-in: closes silently on gh-agent-2 line, answers legacy line.
    let wire_seen = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
    let seen_clone = Arc::clone(&wire_seen);
    let (port, conns, _server) = start_stand_in(move |mut stream, _| {
        let line = read_line_bytes(&mut stream);
        seen_clone.lock().unwrap().push(line.clone());
        if line.starts_with(b"gh-agent-2 ") {
            // Old agent reads the unknown line to \n and closes without sending a byte.
            return;
        }
        let text = String::from_utf8_lossy(&line);
        if let Some((tok, b64)) = text.trim().split_once(' ')
            && tok == TOKEN
            && let Some(decoded) = base64_decode(b64)
        {
            let _ = stream.write_all(format!("legacy:{}", String::from_utf8_lossy(&decoded)).as_bytes());
        }
    });

    let qemu = QemuStandIn::forwarding(GUEST_AGENT_PORT, port);

    // With `SealedWithFallback` (switch 1, no mark): tries v2, falls back to legacy on conn 2.
    let fallback_end = qemu.end().with_agent_mode(AgentMode::SealedWithFallback);
    assert_eq!(TcpAgent.ask(&fallback_end, TOKEN, "Get-Date", 5), "legacy:Get-Date");
    assert_eq!(conns.load(Ordering::SeqCst), 2);

    // With `SealedOnly` (machine has `agent-v2`): tries v2, gets empty close, NO fallback,
    // and not a single byte of TOKEN is sent.
    wire_seen.lock().unwrap().clear();
    conns.store(0, Ordering::SeqCst);
    let marked_end = qemu.end().with_agent_mode(AgentMode::SealedOnly);
    assert_eq!(TcpAgent.ask(&marked_end, TOKEN, "Get-Date", 5), "");
    assert_eq!(conns.load(Ordering::SeqCst), 1, "marked machine must never fall back");
    let sent = wire_seen.lock().unwrap();
    assert_eq!(sent.len(), 1);
    assert!(sent[0].starts_with(b"gh-agent-2 "));
    assert!(
        !sent[0].windows(8).any(|w| TOKEN.as_bytes().windows(8).any(|t| t == w)),
        "no byte of K may be sent when marked"
    );
}

#[test]
fn no_fallback_on_bad_proof_timeout_partial_line_or_eof_after_run() {
    enum Case {
        BadProof,
        Timeout,
        PartialLine,
        EofAfterRun,
        PartialAnswer,
    }
    for (name, case) in [
        ("bad_proof", Case::BadProof),
        ("timeout", Case::Timeout),
        ("partial_line", Case::PartialLine),
        ("eof_after_run", Case::EofAfterRun),
        ("partial_answer", Case::PartialAnswer),
    ] {
        let runs = Arc::new(AtomicUsize::new(0));
        let runs_c = Arc::clone(&runs);
        let (bad_tx, bad_rx) = std::sync::mpsc::channel::<usize>();
        let bad_tx = Arc::new(Mutex::new(Some(bad_tx)));
        let bad_tx_c = Arc::clone(&bad_tx);
        let case = Arc::new(case);
        let case_c = Arc::clone(&case);
        let (port, conns, _server) = start_stand_in(move |mut stream, _| {
            let hello = read_line_bytes(&mut stream);
            if !hello.starts_with(b"gh-agent-2 ") {
                // Would only be reached if host wrongly fell back to legacy!
                runs_c.fetch_add(1, Ordering::SeqCst);
                let _ = stream.write_all(b"LEGACY_RAN");
                return;
            }
            match *case_c {
                Case::BadProof => {
                    let wrong_p = "0".repeat(64);
                    let _ = stream.write_all(format!("gh-agent-2 {} {wrong_p}\n", "a".repeat(32)).as_bytes());
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                    let mut rest = Vec::new();
                    let _ = stream.read_to_end(&mut rest);
                    if let Some(tx) = bad_tx_c.lock().unwrap().take() {
                        let _ = tx.send(rest.len());
                    }
                }
                Case::Timeout => {
                    thread::sleep(Duration::from_secs(3));
                }
                Case::PartialLine => {
                    let _ = stream.write_all(b"gh-agent-2 ");
                }
                Case::EofAfterRun => {
                    let (line2, session) =
                        GuestSession::start(TOKEN.as_bytes(), &hello, &"b".repeat(32)).unwrap();
                    stream.write_all(line2.as_bytes()).unwrap();
                    let (opener, _sealer) = session.into_parts();
                    let _frame = opener.open_from(&mut stream, &[WORD_RUN], MAX_SCRIPT_BYTES).unwrap();
                    runs_c.fetch_add(1, Ordering::SeqCst);
                    // Close without sending any answer frame.
                }
                Case::PartialAnswer => {
                    let (line2, session) =
                        GuestSession::start(TOKEN.as_bytes(), &hello, &"c".repeat(32)).unwrap();
                    stream.write_all(line2.as_bytes()).unwrap();
                    let (opener, sealer) = session.into_parts();
                    let _frame = opener.open_from(&mut stream, &[WORD_RUN], MAX_SCRIPT_BYTES).unwrap();
                    runs_c.fetch_add(1, Ordering::SeqCst);
                    let mut full = Vec::new();
                    sealer.seal_to(&mut full, WORD_SAID, b"partial-output").unwrap();
                    // Cut off the last 10 bytes of the tag so the answer is incomplete.
                    let _ = stream.write_all(&full[..full.len() - 10]);
                }
            }
        });

        let qemu = QemuStandIn::forwarding(GUEST_AGENT_PORT, port);
        let end = qemu.end().with_agent_mode(AgentMode::SealedWithFallback);
        let answer = TcpAgent.ask(&end, TOKEN, "Do-Once", 1);
        assert_eq!(answer, "", "{name}: must return empty and never a partial or fallback answer");
        assert_eq!(conns.load(Ordering::SeqCst), 1, "{name}: must not open a second fallback connection");
        let expected_runs = match *case {
            Case::EofAfterRun | Case::PartialAnswer => 1,
            Case::BadProof | Case::Timeout | Case::PartialLine => 0,
        };
        assert_eq!(runs.load(Ordering::SeqCst), expected_runs, "{name}: script must run at most once");
        if matches!(*case, Case::BadProof) {
            let sent_after = bad_rx.recv_timeout(Duration::from_secs(3)).unwrap();
            assert_eq!(sent_after, 0, "host must send zero bytes after a bad guest proof");
        }
    }
}

#[test]
fn cut_short_token_rotation_recovers_via_recovered_token_over_v2() {
    let scripts_run = Arc::new(Mutex::new(Vec::<String>::new()));
    let scripts_c = Arc::clone(&scripts_run);
    let wire_seen = Arc::new(Mutex::new(Vec::<u8>::new()));
    let wire_c = Arc::clone(&wire_seen);

    // Stand-in guest already moved to NEW_TOKEN and speaks gh-agent-2.
    let (port, _conns, _server) = start_stand_in(move |mut stream, n| {
        let hello = read_line_bytes(&mut stream);
        wire_c.lock().unwrap().extend_from_slice(&hello);
        assert!(hello.starts_with(b"gh-agent-2 "), "must stay on v2 throughout recovery");
        let g = format!("{n:032x}");
        let (line2, session) = GuestSession::start(NEW_TOKEN.as_bytes(), &hello, &g).unwrap();
        stream.write_all(line2.as_bytes()).unwrap();
        let (opener, sealer) = session.into_parts();
        let Ok(frame) = opener.open_from(&mut stream, &[WORD_RUN], MAX_SCRIPT_BYTES) else {
            // Host closed after proof mismatch with OLD_TOKEN before sending any run frame.
            return;
        };
        let script = String::from_utf8(frame.body).unwrap();
        scripts_c.lock().unwrap().push(script.clone());
        let reply = if script == "'up'" { "up\r\n".to_owned() } else { format!("ran:{script}") };
        let _ = sealer.seal_to(&mut stream, WORD_SAID, reply.as_bytes());
    });

    let scratch = Scratch::new();
    let mut context = scratch_context(&scratch);
    context.agent = Arc::new(TcpAgent);
    let vm = Machine::new("rot", "rot", &scratch.path("rot.qcow2").display().to_string(), "/v");
    vm.save(&context).unwrap();
    fs::write(vm.token_file(&context), format!("{TOKEN}\n")).unwrap();
    fs::write(crate::token_change::next_token_file(&context, &vm), format!("{NEW_TOKEN}\n")).unwrap();
    // Mark the machine as v2 so GuestEnd::agent chooses SealedOnly even without env switch.
    write_mark(&context, &vm).unwrap();
    let _qemu = act_as_qemu(&context, &vm, None, &[(GUEST_AGENT_PORT, port)]);

    let answer = context.ask_guest(&vm, "Get-Thing", 5, None);
    assert_eq!(answer, "ran:Get-Thing");
    assert_eq!(fs::read_to_string(vm.token_file(&context)).unwrap().trim(), NEW_TOKEN);
    assert!(!crate::token_change::next_token_file(&context, &vm).exists());

    let ran = scripts_run.lock().unwrap();
    assert_eq!(ran.as_slice(), ["'up'", "Get-Thing"], "script must only run once under NEW_TOKEN");
    let wire = wire_seen.lock().unwrap();
    for tok in [TOKEN, NEW_TOKEN] {
        assert!(!wire.windows(8).any(|w| tok.as_bytes().windows(8).any(|t| t == w)));
    }
}

const CHILD_CASE_ENV: &str = "GUESTHOUSE_TEST_AGENT_LINK_CASE";

#[test]
fn env_switch_controls_guest_end_agent_end_to_end() {
    if let Ok(case) = std::env::var(CHILD_CASE_ENV) {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let vm = Machine::new("m", "m", &scratch.path("m.qcow2").display().to_string(), "/v");
        vm.save(&context).unwrap();
        let marked = case.ends_with("_marked");
        if marked {
            write_mark(&context, &vm).unwrap();
        }
        let end = GuestEnd::agent(&context, &vm, None);
        let got = (end.agent_mode(), end.try_hvsock());
        let want = match case.as_str() {
            "unset_plain" | "zero_plain" | "zero_marked" => (AgentMode::Legacy, false),
            "one_plain" => (AgentMode::SealedWithFallback, false),
            "unset_marked" | "one_marked" => (AgentMode::SealedOnly, true),
            other => panic!("unexpected case {other}"),
        };
        assert_eq!(got, want, "case {case}");
        let sealed_check = GuestEnd::agent_sealed(&context, &vm, None);
        assert_eq!(
            (sealed_check.agent_mode(), sealed_check.try_hvsock()),
            (AgentMode::SealedOnly, false),
            "pre-mark sealed check must never try hvsock: {case}"
        );
        return;
    }

    let cases = [
        ("unset_plain", None),
        ("unset_marked", None),
        ("one_plain", Some("1")),
        ("one_marked", Some("1")),
        ("zero_plain", Some("0")),
        ("zero_marked", Some("0")),
    ];
    for (name, val) in cases {
        let mut cmd = Command::new(std::env::current_exe().unwrap());
        cmd.args(["--exact", "agent_link::tests::env_switch_controls_guest_end_agent_end_to_end"]);
        cmd.env(CHILD_CASE_ENV, name);
        match val {
            Some(v) => cmd.env(SWITCH_ENV, v),
            None => cmd.env_remove(SWITCH_ENV),
        };
        let out = cmd.output().unwrap();
        assert!(
            out.status.success(),
            "case {name} failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

#[test]
fn a_trickling_sealed_answer_ends_on_time_with_no_partial_text_and_no_fallback() {
    let (port, conns, _server) = start_stand_in(move |mut stream, _| {
        let hello = read_line_bytes(&mut stream);
        let (line2, session) = GuestSession::start(TOKEN.as_bytes(), &hello, &"d".repeat(32)).unwrap();
        stream.write_all(line2.as_bytes()).unwrap();
        let (opener, sealer) = session.into_parts();
        let _frame = opener.open_from(&mut stream, &[WORD_RUN], MAX_SCRIPT_BYTES).unwrap();
        let mut full = Vec::new();
        sealer.seal_to(&mut full, WORD_SAID, &[b'x'; 200]).unwrap();
        for &byte in &full {
            if stream.write_all(&[byte]).is_err() {
                break;
            }
            thread::sleep(Duration::from_millis(50));
        }
    });

    let qemu = QemuStandIn::forwarding(GUEST_AGENT_PORT, port);
    let end = qemu.end().with_agent_mode(AgentMode::SealedWithFallback);
    let begun = Instant::now();
    let answer = TcpAgent.ask(&end, TOKEN, "Slow-Answer", 1);
    assert_eq!(answer, "", "must never return a partial sealed answer");
    assert!(begun.elapsed() < Duration::from_secs(3), "took {:?}", begun.elapsed());
    assert_eq!(conns.load(Ordering::SeqCst), 1, "must not fall back after sending run");
}

const SILENT_CASE_ENV: &str = "GUESTHOUSE_TEST_SILENT_AGENT_CASE";

#[test]
fn silent_agent_message_reports_empty_close_and_bad_proof_without_misleading_hints() {
    if let Ok(case) = std::env::var(SILENT_CASE_ENV) {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let vm = Machine::new("m", "m", &scratch.path("m.qcow2").display().to_string(), "/v");
        vm.save(&context).unwrap();
        fs::write(vm.token_file(&context), format!("{TOKEN}\n")).unwrap();
        let marked = !case.starts_with("unmarked_");
        if marked {
            write_mark(&context, &vm).unwrap();
        }
        let wire_seen = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
        let wire_c = Arc::clone(&wire_seen);
        let case_s = case.clone();
        let (port, conns, _server) = start_stand_in(move |mut stream, _| {
            let line = read_line_bytes(&mut stream);
            wire_c.lock().unwrap().push(line);
            match case_s.as_str() {
                "marked_empty_close" | "unmarked_empty_close" | "zero_empty_close" => {}
                "marked_bad_proof" => {
                    let wrong = "0".repeat(64);
                    let _ = stream.write_all(format!("gh-agent-2 {} {wrong}\n", "a".repeat(32)).as_bytes());
                }
                "marked_garbage" => {
                    let _ = stream.write_all(b"not-an-agent\n");
                }
                _ => {}
            }
        });
        let _qemu = act_as_qemu(&context, &vm, None, &[(GUEST_AGENT_PORT, port)]);

        let message = silent_agent_message(&context, &vm);
        assert!(message.starts_with(AGENT_NEVER_ANSWERED), "{case}: {message}");
        let mark_path = mark_file(&context, &vm).display().to_string();
        match case.as_str() {
            "marked_empty_close" => {
                assert_eq!(
                    message,
                    format!(
                        "{AGENT_NEVER_ANSWERED} If this Windows or its tools were put back or installed by \
                         an older Guesthouse or outside of it, its tools may be older than this machine's \
                         note says. Only if you did that, move {mark_path} away and start it again."
                    )
                );
                assert_eq!(conns.load(Ordering::SeqCst), 1);
                let seen = wire_seen.lock().unwrap();
                assert!(seen[0].starts_with(b"gh-agent-2 "));
                assert!(!seen[0].windows(8).any(|w| TOKEN.as_bytes().windows(8).any(|t| t == w)));
            }
            "marked_bad_proof" | "marked_garbage" => {
                assert_eq!(
                    message,
                    format!(
                        "{AGENT_NEVER_ANSWERED} Something answered on the agent's port without the \
                         machine's token."
                    )
                );
                assert!(!message.contains(MARK_FILE), "must not mention agent-v2 on bad proof: {message}");
                assert!(!message.contains("Move "), "must not suggest moving the note: {message}");
                assert_eq!(conns.load(Ordering::SeqCst), 1);
            }
            "unmarked_empty_close" | "zero_empty_close" => {
                assert_eq!(message, AGENT_NEVER_ANSWERED);
                assert_eq!(conns.load(Ordering::SeqCst), 0, "must not probe when sealed-only is inactive");
            }
            other => panic!("unexpected case {other}"),
        }
        return;
    }

    for (name, val) in [
        ("marked_empty_close", None),
        ("marked_bad_proof", None),
        ("marked_garbage", None),
        ("unmarked_empty_close", None),
        ("zero_empty_close", Some("0")),
    ] {
        let mut cmd = Command::new(std::env::current_exe().unwrap());
        cmd.args([
            "--exact",
            "agent_link::tests::silent_agent_message_reports_empty_close_and_bad_proof_without_misleading_hints",
        ]);
        cmd.env(SILENT_CASE_ENV, name);
        match val {
            Some(v) => cmd.env(SWITCH_ENV, v),
            None => cmd.env_remove(SWITCH_ENV),
        };
        let out = cmd.output().unwrap();
        assert!(
            out.status.success(),
            "case {name} failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

fn read_line_unix(stream: &mut UnixStream) -> Vec<u8> {
    let mut out = Vec::new();
    let mut b = [0u8; 1];
    while let Ok(1) = stream.read(&mut b) {
        out.push(b[0]);
        if b[0] == b'\n' {
            break;
        }
    }
    out
}

fn start_unix_stand_in(
    path: &Path,
    handler: impl Fn(UnixStream, usize) + Send + Sync + 'static,
) -> (Arc<AtomicUsize>, thread::JoinHandle<()>) {
    let listener = UnixListener::bind(path).unwrap();
    let count = Arc::new(AtomicUsize::new(0));
    let seen = Arc::clone(&count);
    let handler = Arc::new(handler);
    let handle = thread::spawn(move || {
        while let Ok((stream, _)) = listener.accept() {
            let n = seen.fetch_add(1, Ordering::SeqCst) + 1;
            let h = Arc::clone(&handler);
            thread::spawn(move || h(stream, n));
        }
    });
    (count, handle)
}

fn start_sealed_tcp_stand_in(reply_prefix: &'static str) -> (u16, Arc<AtomicUsize>, thread::JoinHandle<()>) {
    start_stand_in(move |mut stream, n| {
        let hello = read_line_bytes(&mut stream);
        if !hello.starts_with(b"gh-agent-2 ") {
            let text = String::from_utf8_lossy(&hello);
            if let Some((tok, b64)) = text.trim().split_once(' ')
                && tok == TOKEN
                && let Some(decoded) = base64_decode(b64)
            {
                let _ = stream.write_all(format!("legacy:{}", String::from_utf8_lossy(&decoded)).as_bytes());
            }
            return;
        }
        let g = format!("{n:032x}");
        let Ok((line2, session)) = GuestSession::start(TOKEN.as_bytes(), &hello, &g) else {
            return;
        };
        if stream.write_all(line2.as_bytes()).is_err() {
            return;
        }
        let (opener, sealer) = session.into_parts();
        let Ok(frame) = opener.open_from(&mut stream, &[WORD_RUN], MAX_SCRIPT_BYTES) else {
            return;
        };
        let script = String::from_utf8(frame.body).unwrap();
        let _ = sealer.seal_to(&mut stream, WORD_SAID, format!("{reply_prefix}:{script}").as_bytes());
    })
}

#[test]
fn hvsock_is_used_only_for_marked_sealed_only_and_keeps_writes_open_until_answer() {
    let (tcp_port, tcp_conns, _tcp_server) = start_sealed_tcp_stand_in("tcp");
    let qemu = QemuStandIn::forwarding(GUEST_AGENT_PORT, tcp_port);
    let end = qemu.end().with_agent_mode(AgentMode::SealedOnly);
    let hv_path = end.run_folder().join(HV_AGENT_SOCKET);

    let wire = Arc::new(Mutex::new(Vec::<u8>::new()));
    let wire_c = Arc::clone(&wire);
    let saw_early_eof = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let eof_c = Arc::clone(&saw_early_eof);
    let (hv_conns, _hv_server) = start_unix_stand_in(&hv_path, move |mut stream, n| {
        let hello = read_line_unix(&mut stream);
        wire_c.lock().unwrap().extend_from_slice(&hello);
        let g = format!("{n:032x}");
        let (line2, session) = GuestSession::start(TOKEN.as_bytes(), &hello, &g).unwrap();
        stream.write_all(line2.as_bytes()).unwrap();
        let (opener, sealer) = session.into_parts();
        let frame = opener.open_from(&mut stream, &[WORD_RUN], MAX_SCRIPT_BYTES).unwrap();
        // Verify the host did NOT half-close writes before receiving the full answer.
        stream.set_read_timeout(Some(Duration::from_millis(80))).unwrap();
        let mut probe = [0u8; 1];
        if matches!(stream.read(&mut probe), Ok(0)) {
            eof_c.store(true, Ordering::SeqCst);
        }
        stream.set_read_timeout(None).unwrap();
        let script = String::from_utf8(frame.body).unwrap();
        let _ = sealer.seal_to(&mut stream, WORD_SAID, format!("hv:{script}").as_bytes());
    });

    // Marked SealedOnly goes over hv-agent.sock without touching TCP.
    assert_eq!(TcpAgent.ask(&end, TOKEN, "'up' # é", 5), "hv:'up' # é");
    assert_eq!(hv_conns.load(Ordering::SeqCst), 1);
    assert_eq!(tcp_conns.load(Ordering::SeqCst), 0);
    assert!(!saw_early_eof.load(Ordering::SeqCst), "host must not SHUT_WR before full answer");
    let seen = wire.lock().unwrap();
    assert!(!seen.windows(8).any(|w| TOKEN.as_bytes().windows(8).any(|t| t == w)));

    // Legacy and SealedWithFallback (unmarked machine) never touch hv-agent.sock.
    let legacy_end = qemu.end().with_agent_mode(AgentMode::Legacy);
    assert_eq!(TcpAgent.ask(&legacy_end, TOKEN, "old", 5), "legacy:old");
    let fallback_end = qemu.end().with_agent_mode(AgentMode::SealedWithFallback);
    assert_eq!(TcpAgent.ask(&fallback_end, TOKEN, "probe", 5), "tcp:probe");
    assert_eq!(hv_conns.load(Ordering::SeqCst), 1, "legacy and unmarked modes must never touch hvsock");
    assert_eq!(tcp_conns.load(Ordering::SeqCst), 2);
}

#[test]
fn hvsock_symlink_is_refused_and_tcp_takes_over() {
    let (tcp_port, tcp_conns, _tcp_server) = start_sealed_tcp_stand_in("tcp");
    let qemu = QemuStandIn::forwarding(GUEST_AGENT_PORT, tcp_port);
    let end = qemu.end().with_agent_mode(AgentMode::SealedOnly);
    let scratch = Scratch::new();
    let outside = scratch.path("outside.sock");
    let (outside_conns, _outside_server) = start_unix_stand_in(&outside, |_stream, _| {});
    std::os::unix::fs::symlink(&outside, end.run_folder().join(HV_AGENT_SOCKET)).unwrap();

    assert_eq!(TcpAgent.ask(&end, TOKEN, "'up'", 5), "tcp:'up'");
    assert_eq!(outside_conns.load(Ordering::SeqCst), 0, "symlinked hv-agent.sock must never be connected");
    assert_eq!(tcp_conns.load(Ordering::SeqCst), 1);
}

const OTHER_HV_SOCK_ENV: &str = "GUESTHOUSE_TEST_OTHER_HV_SOCKET";

#[test]
#[ignore = "helper subprocess for hvsock_wrong_pid_falls_back_to_tcp_and_enters_cooldown"]
fn other_process_hvsock_listener() {
    let Ok(path) = std::env::var(OTHER_HV_SOCK_ENV) else { return };
    let listener = UnixListener::bind(&path).unwrap();
    println!("ready");
    let _ = io::stdout().flush();
    let (mut stream, _) = listener.accept().unwrap();
    stream.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    let mut heard = Vec::new();
    let _ = stream.read_to_end(&mut heard);
    println!("heard {}", heard.len());
}

#[test]
fn hvsock_wrong_pid_falls_back_to_tcp_and_enters_cooldown() {
    let (tcp_port, tcp_conns, _tcp_server) = start_sealed_tcp_stand_in("tcp");
    let qemu = QemuStandIn::forwarding(GUEST_AGENT_PORT, tcp_port);
    let end = qemu.end().with_agent_mode(AgentMode::SealedOnly);
    let hv_path = end.run_folder().join(HV_AGENT_SOCKET);

    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["--ignored", "--exact", "agent_link::tests::other_process_hvsock_listener", "--nocapture"])
        .env(OTHER_HV_SOCK_ENV, &hv_path)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let out = child.stdout.as_mut().unwrap();
    let (mut line, mut byte) = (String::new(), [0u8; 1]);
    loop {
        line.clear();
        while out.read(&mut byte).unwrap() == 1 && byte[0] != b'\n' {
            line.push(byte[0] as char);
        }
        if line.trim() == "ready" {
            break;
        }
    }

    // First call rejects wrong peer PID without sending a byte, sets cooldown, and answers via TCP.
    assert_eq!(TcpAgent.ask(&end, TOKEN, "one", 5), "tcp:one");
    // Second call skips hv-agent.sock during cooldown and answers directly via TCP.
    assert_eq!(TcpAgent.ask(&end, TOKEN, "two", 5), "tcp:two");
    assert_eq!(tcp_conns.load(Ordering::SeqCst), 2);
    let said = String::from_utf8(child.wait_with_output().unwrap().stdout).unwrap();
    assert!(said.contains("heard 0\n"), "wrong-PID listener must receive zero bytes: {said}");
}

#[test]
fn hvsock_full_queue_falls_back_to_tcp_without_waiting() {
    use rustix::net::{AddressFamily, SocketAddrUnix, SocketFlags, SocketType, socket_with};

    let (tcp_port, tcp_conns, _tcp_server) = start_sealed_tcp_stand_in("tcp");
    let qemu = QemuStandIn::forwarding(GUEST_AGENT_PORT, tcp_port);
    let end = qemu.end().with_agent_mode(AgentMode::SealedOnly);
    let hv_path = end.run_folder().join(HV_AGENT_SOCKET);

    let address = SocketAddrUnix::new(&hv_path).unwrap();
    let listener = socket_with(AddressFamily::UNIX, SocketType::STREAM, SocketFlags::CLOEXEC, None).unwrap();
    rustix::net::bind(&listener, &address).unwrap();
    rustix::net::listen(&listener, 1).unwrap();
    let mut waiting = Vec::new();
    loop {
        let fd = socket_with(
            AddressFamily::UNIX,
            SocketType::STREAM,
            SocketFlags::CLOEXEC | SocketFlags::NONBLOCK,
            None,
        )
        .unwrap();
        if rustix::net::connect(&fd, &address).is_err() {
            break;
        }
        waiting.push(fd);
        assert!(waiting.len() < 64, "the listen queue never filled");
    }

    let begun = Instant::now();
    assert_eq!(TcpAgent.ask(&end, TOKEN, "queued", 5), "tcp:queued");
    assert!(begun.elapsed() < Duration::from_secs(2), "took {:?}", begun.elapsed());
    assert_eq!(tcp_conns.load(Ordering::SeqCst), 1);
    drop(waiting);
}

#[test]
fn hvsock_silent_socket_falls_back_to_tcp_within_two_seconds_and_skips_during_cooldown() {
    let (tcp_port, tcp_conns, _tcp_server) = start_sealed_tcp_stand_in("tcp");
    let qemu = QemuStandIn::forwarding(GUEST_AGENT_PORT, tcp_port);
    let end = qemu.end().with_agent_mode(AgentMode::SealedOnly);
    let hv_path = end.run_folder().join(HV_AGENT_SOCKET);

    let (hv_conns, _hv_server) = start_unix_stand_in(&hv_path, |mut stream, _| {
        let _hello = read_line_unix(&mut stream);
        thread::sleep(Duration::from_secs(6));
    });

    let begun = Instant::now();
    assert_eq!(TcpAgent.ask(&end, TOKEN, "first", 10), "tcp:first");
    let elapsed = begun.elapsed();
    assert!(
        elapsed >= Duration::from_millis(1500) && elapsed < Duration::from_secs(4),
        "silent hvsock must fall back around 2 s, took {elapsed:?}"
    );
    assert_eq!(hv_conns.load(Ordering::SeqCst), 1);
    assert_eq!(tcp_conns.load(Ordering::SeqCst), 1);

    // Next call during the 10 s cooldown goes straight to TCP without touching hv-agent.sock.
    let second = Instant::now();
    assert_eq!(TcpAgent.ask(&end, TOKEN, "second", 10), "tcp:second");
    assert!(second.elapsed() < Duration::from_secs(1), "cooldown call took {:?}", second.elapsed());
    assert_eq!(hv_conns.load(Ordering::SeqCst), 1, "must skip hv-agent.sock during cooldown");
    assert_eq!(tcp_conns.load(Ordering::SeqCst), 2);
}

#[test]
fn hvsock_bad_proof_or_bad_line_logs_sets_cooldown_and_falls_back_to_sealed_tcp() {
    for (name, reply, expected_log) in [
        (
            "bad_proof",
            format!("gh-agent-2 {} {}\n", "a".repeat(32), "0".repeat(64)),
            "Hyper-V agent socket did not verify; trying sealed TCP",
        ),
        ("bad_line", "HOLDER\n".to_owned(), "Hyper-V agent socket did not verify; trying sealed TCP"),
        (
            "partial_line",
            "HOLDER".to_owned(),
            "Hyper-V agent socket sent an unexpected opening line; trying sealed TCP",
        ),
    ] {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let vm = Machine::new("vm", "vm", &scratch.path("vm.qcow2").display().to_string(), "/v");
        vm.save(&context).unwrap();
        write_mark(&context, &vm).unwrap();
        let (tcp_port, tcp_conns, _tcp_server) = start_sealed_tcp_stand_in("tcp");
        let _qemu = act_as_qemu(&context, &vm, None, &[(GUEST_AGENT_PORT, tcp_port)]);
        let end = GuestEnd::new(&context, &vm, None, GUEST_AGENT_PORT).with_agent_mode(AgentMode::SealedOnly);
        let hv_path = end.run_folder().join(HV_AGENT_SOCKET);

        let (bad_tx, bad_rx) = std::sync::mpsc::channel::<usize>();
        let bad_tx = Arc::new(Mutex::new(Some(bad_tx)));
        let bad_tx_c = Arc::clone(&bad_tx);
        let (hv_conns, _hv_server) = start_unix_stand_in(&hv_path, move |mut stream, _| {
            let _hello = read_line_unix(&mut stream);
            let _ = stream.write_all(reply.as_bytes());
            let _ = stream.shutdown(std::net::Shutdown::Write);
            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
            let mut rest = Vec::new();
            let _ = stream.read_to_end(&mut rest);
            if let Some(tx) = bad_tx_c.lock().unwrap().take() {
                let _ = tx.send(rest.len());
            }
        });

        // First call stops on hv-agent.sock without sending a run frame, logs, sets cooldown,
        // and falls back to sealed TCP (never legacy).
        assert_eq!(TcpAgent.ask(&end, TOKEN, "Do-Once", 5), "tcp:Do-Once", "{name}");
        let sent_after = bad_rx.recv_timeout(Duration::from_secs(3)).unwrap();
        assert_eq!(sent_after, 0, "{name}: host must send zero bytes on hvsock after bad reply");
        assert_eq!(hv_conns.load(Ordering::SeqCst), 1, "{name}");
        assert_eq!(tcp_conns.load(Ordering::SeqCst), 1, "{name}");

        let log = crate::log::read_log(&context);
        assert!(log.contains(expected_log), "{name}: log missing entry: {log}");
        assert!(!log.contains(TOKEN), "{name}: log must never contain token");

        // Second call during cooldown goes straight to sealed TCP without touching hv-agent.sock.
        assert_eq!(TcpAgent.ask(&end, TOKEN, "Again", 5), "tcp:Again", "{name}");
        assert_eq!(hv_conns.load(Ordering::SeqCst), 1, "{name}: must skip hvsock during cooldown");
        assert_eq!(tcp_conns.load(Ordering::SeqCst), 2, "{name}");
    }
}

#[test]
fn hvsock_drop_after_run_never_falls_back_to_tcp() {
    enum Case {
        EofAfterRun,
        PartialAnswer,
    }
    for (name, case) in [("eof_after_run", Case::EofAfterRun), ("partial_answer", Case::PartialAnswer)] {
        let (tcp_port, tcp_conns, _tcp_server) = start_sealed_tcp_stand_in("tcp");
        let qemu = QemuStandIn::forwarding(GUEST_AGENT_PORT, tcp_port);
        let end = qemu.end().with_agent_mode(AgentMode::SealedOnly);
        let hv_path = end.run_folder().join(HV_AGENT_SOCKET);

        let runs = Arc::new(AtomicUsize::new(0));
        let runs_c = Arc::clone(&runs);
        let case = Arc::new(case);
        let case_c = Arc::clone(&case);
        let (_hv_conns, _hv_server) = start_unix_stand_in(&hv_path, move |mut stream, _| {
            let hello = read_line_unix(&mut stream);
            match *case_c {
                Case::EofAfterRun => {
                    let (line2, session) =
                        GuestSession::start(TOKEN.as_bytes(), &hello, &"b".repeat(32)).unwrap();
                    stream.write_all(line2.as_bytes()).unwrap();
                    let (opener, _sealer) = session.into_parts();
                    let _frame = opener.open_from(&mut stream, &[WORD_RUN], MAX_SCRIPT_BYTES).unwrap();
                    runs_c.fetch_add(1, Ordering::SeqCst);
                }
                Case::PartialAnswer => {
                    let (line2, session) =
                        GuestSession::start(TOKEN.as_bytes(), &hello, &"c".repeat(32)).unwrap();
                    stream.write_all(line2.as_bytes()).unwrap();
                    let (opener, sealer) = session.into_parts();
                    let _frame = opener.open_from(&mut stream, &[WORD_RUN], MAX_SCRIPT_BYTES).unwrap();
                    runs_c.fetch_add(1, Ordering::SeqCst);
                    let mut full = Vec::new();
                    sealer.seal_to(&mut full, WORD_SAID, b"partial-hv").unwrap();
                    let _ = stream.write_all(&full[..full.len() - 10]);
                }
            }
        });

        let answer = TcpAgent.ask(&end, TOKEN, "Do-Once", 5);
        assert_eq!(answer, "", "{name}: must fail without TCP fallback");
        assert_eq!(tcp_conns.load(Ordering::SeqCst), 0, "{name}: must not touch TCP");
        assert_eq!(runs.load(Ordering::SeqCst), 1, "{name}: script must run at most once");
    }
}
