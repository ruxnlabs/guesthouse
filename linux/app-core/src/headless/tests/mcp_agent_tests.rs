//! `mcp-agent` with a pretend guest that speaks to it as the broker behind `agent.sock` does.

use super::*;
use crate::guest_exec::clock::UP_BEFORE_START;
use crate::guest_exec::{ConnectError, GuestConnector, GuestPathStyle, GuestStream, WireMode};
use crate::headless::mcp_agent::{MAX_STDIN_BYTES, serve};
use crate::machine::{McpFolder, McpFolderMode};
use guesthouse_guest_exec::result::MCP_STREAM_LIMIT;
use guesthouse_guest_exec::v2::{
    AGENT_SOCKET_NAME, CLIENT_STREAM_ID, DEFAULT_INITIAL_WINDOW, FEATURE_EXEC_STDIN,
    FEATURE_EXEC_UNPRIVILEGED as PROMISE, HelloV2, V2FrameDecoder, decode_open_v2, encode_cp_result_v2,
    encode_exec_result_v2,
};
use guesthouse_guest_exec::{
    CpResultPayload, ExecError, ExecOpen, ExecResultPayload, Frame, FrameType, OpenKind, encode_frame,
};
use serde_json::{Value, json};
use std::io::{BufReader, Read};
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant};

/// The broker's end of one connection.
pub(super) struct Peer {
    stream: UnixStream,
    decoder: V2FrameDecoder,
    held: Vec<u8>,
}

impl Peer {
    fn new(stream: UnixStream) -> Self {
        Self { stream, decoder: V2FrameDecoder::new(), held: Vec::new() }
    }

    /// The next frame, or none once the other end is gone.
    pub(super) fn next(&mut self) -> Option<Frame> {
        loop {
            let mut left = &self.held[..];
            let frame = self.decoder.next_frame(&mut left).unwrap();
            self.held = left.to_vec();
            if frame.is_some() {
                return frame;
            }
            let mut piece = [0; 65536];
            match self.stream.read(&mut piece) {
                Ok(read @ 1..) => self.held.extend_from_slice(&piece[..read]),
                _ => return None,
            }
        }
    }

    /// Whether the frame went out whole.
    pub(super) fn send(&mut self, kind: FrameType, payload: &[u8]) -> bool {
        self.stream.write_all(&encode_frame(kind, CLIENT_STREAM_ID, payload).unwrap()).is_ok()
    }

    /// Waits for a CANCEL, and then closes as the broker does. Says whether one came.
    pub(super) fn wait_for_cancel(&mut self) -> bool {
        while let Some(frame) = self.next() {
            if frame.kind == FrameType::Cancel {
                return true;
            }
        }
        false
    }

    pub(super) fn exited(&mut self, result: ExecResultPayload) {
        self.send(FrameType::Result, &encode_exec_result_v2(&result).unwrap());
    }

    pub(super) fn copied(&mut self, bytes: u64) {
        let result = CpResultPayload { files: 1, bytes, ..Default::default() };
        self.send(FrameType::Result, &encode_cp_result_v2(&result).unwrap());
    }
}

type Script = Arc<dyn Fn(&mut Peer, OpenKind) + Send + Sync>;

/// A guest that does what the script says with whatever it is asked, and counts who connects.
#[derive(Clone)]
pub(super) struct Guest {
    script: Script,
    /// What the broker says that the guest can do. An older one closes the connection when it is asked.
    features: Option<&'static [&'static str]>,
    pub(super) connections: Arc<AtomicUsize>,
}

impl Guest {
    pub(super) fn new(script: impl Fn(&mut Peer, OpenKind) + Send + Sync + 'static) -> Self {
        Self {
            script: Arc::new(script),
            features: Some(&["exec", PROMISE, FEATURE_EXEC_STDIN]),
            connections: Arc::default(),
        }
    }

    /// One that nothing may reach.
    pub(super) fn never() -> Self {
        Self::new(|_, open| panic!("the guest was asked for {open:?}"))
    }

    pub(super) fn talk(&self, stream: UnixStream) {
        let mut peer = Peer::new(stream);
        // Nothing comes if the time was up before there was anything to say.
        let Some(mut open) = peer.next() else { return };
        let asked = open.kind == FrameType::Hello;
        if asked {
            let Some(features) = self.features else { return };
            let features = features.iter().map(|feature| (*feature).to_owned()).collect();
            let hello = HelloV2 { features, ..HelloV2::new(32, DEFAULT_INITIAL_WINDOW) };
            let hello = encode_frame(FrameType::Hello, 0, &hello.encode().unwrap()).unwrap();
            peer.stream.write_all(&hello).unwrap();
            let Some(next) = peer.next() else { return };
            open = next;
        }
        assert_eq!(open.kind, FrameType::Open);
        let open = decode_open_v2(&open.payload).unwrap();
        assert_eq!(
            matches!(&open, OpenKind::Exec(open) if open.unprivileged || open.desktop || open.stdin),
            asked,
            "{open:?}"
        );
        (self.script)(&mut peer, open);
    }
}

impl GuestConnector for Guest {
    fn connect(&self) -> std::result::Result<Box<dyn GuestStream>, ConnectError> {
        self.connections.fetch_add(1, Ordering::AcqRel);
        let (ours, theirs) = UnixStream::pair()?;
        let guest = self.clone();
        thread::spawn(move || guest.talk(theirs));
        Ok(Box::new(ours))
    }

    fn connect_unprivileged(&self) -> std::result::Result<Box<dyn GuestStream>, ConnectError> {
        self.connect()
    }

    fn path_style(&self) -> GuestPathStyle {
        GuestPathStyle::Posix
    }

    fn wire_mode(&self) -> WireMode {
        WireMode::V2Broker
    }
}

/// The line that `mcp-agent` answers with, its end too.
fn line_to(context: &Context, line: &[u8], guest: &Guest, keep_open: bool) -> String {
    let (mut ours, theirs) = UnixStream::pair().unwrap();
    let line = line.to_vec();
    // From a thread of its own, as a line can be longer than the socket holds.
    let writer = thread::spawn(move || {
        let _ = ours.write_all(&line);
        keep_open.then_some(ours)
    });
    let mut out = Vec::new();
    let connect = |_, _| -> Box<dyn GuestConnector> { Box::new(guest.clone()) };
    serve(context, "work", BufReader::new(theirs), &mut out, &Arc::default(), &connect).unwrap();
    drop(writer.join().unwrap());
    let text = String::from_utf8(out).unwrap();
    assert!(text.ends_with('\n') && text.matches('\n').count() == 1, "one line: {text:?}");
    let root = context.paths.home.parent().unwrap().display().to_string();
    assert!(!text.contains(&root), "no path of this PC's is said: {text}");
    text
}

fn answer_to(context: &Context, line: &[u8], guest: &Guest, keep_open: bool) -> Value {
    serde_json::from_str(&line_to(context, line, guest, keep_open)).unwrap()
}

/// What `mcp-agent` answers to `request`, with its input open until then.
pub(super) fn ask(context: &Context, request: &Value, guest: &Guest) -> Value {
    answer_to(context, format!("{request}\n").as_bytes(), guest, true)
}

/// Asks for something whose time is to be up while the guest has it. On a busy PC a short time can be gone before
/// that, and the guest never hears of it. So it is asked again with twice the time until the guest does.
/// Says how long the answer took after the time was up, too.
pub(super) fn ask_until_up(request: &mut Value, ask: impl Fn(&Value) -> Value) -> (Value, Duration) {
    for ms in [100_u64, 200, 400, 800, 1600, 3200, 6400] {
        request["timeout_ms"] = ms.into();
        let asked = Instant::now();
        let answer = ask(request);
        if result(&answer)["message"] != UP_BEFORE_START {
            return (answer, asked.elapsed().saturating_sub(Duration::from_millis(ms)));
        }
    }
    panic!("the time was always up before the guest had anything");
}

/// The code of a refusal, which says why in words too.
pub(super) fn code(answer: &Value) -> &str {
    assert_eq!(answer["ok"], false, "{answer}");
    assert!(!answer["message"].as_str().unwrap().is_empty() && answer.get("result").is_none(), "{answer}");
    answer["code"].as_str().unwrap()
}

pub(super) fn result(answer: &Value) -> &Value {
    assert_eq!(answer["ok"], true, "{answer}");
    &answer["result"]
}

/// A machine called work whose settings `change` was let at.
pub(super) fn machine(scratch: &Scratch, change: impl FnOnce(&mut Machine)) -> Context {
    let context = scratch_context(scratch);
    let mut machine = make(&context, "work", "Office PC", Kind::Plain);
    machine.allow_mcp = true;
    change(&mut machine);
    machine.save(&context).unwrap();
    context
}

fn exec_allowed(scratch: &Scratch) -> Context {
    machine(scratch, |machine| machine.allow_mcp_exec = true)
}

fn run_that() -> Value {
    json!({"op": "exec", "command": "id"})
}

fn exec_guest(result: ExecResultPayload) -> Guest {
    Guest::new(move |peer, _| peer.exited(result.clone()))
}

fn success() -> Guest {
    exec_guest(ExecResultPayload { exit_code: Some(0), duration_ms: 5, ..Default::default() })
}

#[test]
fn nothing_is_done_for_a_machine_with_mcp_off_whatever_else_is_allowed() {
    let scratch = Scratch::new();
    let context = machine(&scratch, |machine| {
        (machine.allow_mcp, machine.allow_mcp_exec, machine.allow_mcp_admin) = (false, true, true);
    });
    let copy = json!({"op": "cp_in", "folder": "x", "host_path": "a", "guest_path": "/b"});
    for request in [run_that(), copy, json!({"op": "?"}), json!(3)] {
        assert_eq!(code(&ask(&context, &request, &Guest::never())), "permission_denied", "{request}");
    }
}

#[test]
fn commands_need_their_own_permission_and_administrator_rights_one_more() {
    let scratch = Scratch::new();
    let context = machine(&scratch, |machine| machine.allow_mcp_admin = true);
    assert_eq!(code(&ask(&context, &run_that(), &Guest::never())), "permission_denied");

    let as_admin = json!({"op": "exec", "command": "id", "admin": true});
    said(&context, "set work allow-mcp-exec on").1.unwrap();
    said(&context, "set work allow-mcp-admin off").1.unwrap();
    assert_eq!(code(&ask(&context, &as_admin, &Guest::never())), "permission_denied");
    assert_eq!(result(&ask(&context, &run_that(), &success()))["exit_code"], 0);

    said(&context, "set work allow-mcp-admin on").1.unwrap();
    let guest = Guest::new(|peer, open| {
        let OpenKind::Exec(open) = open else { panic!("{open:?}") };
        assert!(open.admin && !open.unprivileged);
        peer.exited(ExecResultPayload { exit_code: Some(7), ..Default::default() });
    });
    assert_eq!(result(&ask(&context, &as_admin, &guest))["exit_code"], 7);
}

/// The settings don't allow admin rights, so neither may the command have them where the user has nothing less.
#[test]
fn a_command_without_the_permission_for_admin_rights_is_refused_where_it_would_have_them() {
    let scratch = Scratch::new();
    let context = exec_allowed(&scratch);
    let opens = Arc::new(AtomicUsize::new(0));
    let counted = opens.clone();
    let answers = Guest::new(move |peer, _| {
        counted.fetch_add(1, Ordering::AcqRel);
        peer.exited(ExecResultPayload { exit_code: Some(0), ..Default::default() });
    });
    // A guest that doesn't know the promise, and a broker that doesn't know the question.
    for (features, why) in [(Some(&["exec"][..]), "update Guesthouse Tools"), (None, "start it again")] {
        let answer = ask(&context, &run_that(), &Guest { features, ..answers.clone() });
        assert_eq!(code(&answer), "permission_denied");
        assert!(answer["message"].as_str().unwrap().contains(why), "{answer}");
        assert_eq!(opens.load(Ordering::Acquire), 0, "nothing of the command is sent");
    }
    assert_eq!(result(&ask(&context, &run_that(), &answers))["exit_code"], 0);
    assert_eq!(opens.load(Ordering::Acquire), 1);

    // One whose user has nothing but admin rights says so itself, or leaves the broker's word for it.
    for (message, said) in [
        (Some("only admin\u{1b} rights"), "only admin<1b> rights"),
        (None, "it may not have administrator rights, and can't be kept from them"),
    ] {
        let (error, message) = (Some(ExecError::PermissionDenied), message.map(str::to_owned));
        let guest = exec_guest(ExecResultPayload { error, message, ..Default::default() });
        let answer = ask(&context, &run_that(), &guest);
        assert_eq!((code(&answer), answer["message"].as_str()), ("permission_denied", Some(said)));
    }
}

/// The settings count as they are when the request comes, not when the program was started.
#[test]
fn a_permission_taken_back_while_it_waits_counts() {
    let scratch = Scratch::new();
    let context = exec_allowed(&scratch);
    let (mut ours, theirs) = UnixStream::pair().unwrap();
    let agent = {
        let context = context.clone();
        thread::spawn(move || {
            let mut out = Vec::new();
            let connect = |_, _| -> Box<dyn GuestConnector> { Box::new(Guest::never()) };
            serve(&context, "work", BufReader::new(theirs), &mut out, &Arc::default(), &connect).unwrap();
            serde_json::from_slice::<Value>(&out).unwrap()
        })
    };
    said(&context, "set work allow-mcp-exec off").1.unwrap();
    writeln!(ours, "{}", run_that()).unwrap();
    assert_eq!(code(&agent.join().unwrap()), "permission_denied");
}

#[test]
fn a_command_reaches_the_guest_as_it_was_asked_for() {
    let scratch = Scratch::new();
    let context = exec_allowed(&scratch);
    let (seen, opened) = mpsc::channel();
    let guest = Guest::new(move |peer, open| {
        seen.send(open).unwrap();
        peer.send(FrameType::Stdout, b"out");
        peer.send(FrameType::Stderr, b"err");
        peer.exited(ExecResultPayload { exit_code: Some(3), duration_ms: 12, ..Default::default() });
    });
    let request = json!({
        "op": "exec", "command": "sh", "args": ["-c", "a b"], "cwd": "/tmp", "env": {"A": "1", "B": ""},
        "timeout_ms": 600_000
    });
    let answer = ask(&context, &request, &guest);
    // Neither a message, nor children that were killed, nor a flag for what `error` says already.
    let expected = json!({
        "exit_code": 3, "error": null, "duration_ms": 12, "stdout": "out", "stderr": "err", "truncated": false
    });
    assert_eq!(result(&answer), &expected);
    let expected = ExecOpen {
        command: "sh".into(),
        args: vec!["-c".into(), "a b".into()],
        cwd: Some("/tmp".into()),
        env: vec![("A".into(), "1".into()), ("B".into(), String::new())],
        admin: false,
        unprivileged: true,
        desktop: false,
        stdin: false,
        timeout_ms: Some(600_000),
        lens: None,
    };
    // The guest has what is left of the time.
    let open = |asked: u64| {
        let OpenKind::Exec(mut open) = opened.recv().unwrap() else { panic!() };
        let left = open.timeout_ms.replace(asked).unwrap();
        assert!(left <= asked && left > asked - 4_000, "{left} of {asked}");
        open
    };
    assert_eq!(open(600_000), expected);

    ask(&context, &json!({"op": "exec", "command": "id", "args": null, "cwd": null, "env": null}), &guest);
    let plain = open(600_000);
    assert_eq!((plain.args.len(), plain.cwd, plain.env.len()), (0, None, 0));

    ask(&context, &json!({"op": "exec", "command": "id", "timeout_ms": null}), &guest);
    open(600_000);

    ask(&context, &json!({"op": "exec", "command": "id", "timeout_ms": 5_000}), &guest);
    open(5_000);
    assert_eq!(
        (crate::headless::mcp_agent::EXEC_TIMEOUT_MS, crate::headless::mcp_agent::COPY_TIMEOUT_MS),
        (600_000, 120_000)
    );
}

#[test]
fn each_stream_is_cut_to_32_kib_and_that_is_said() {
    let scratch = Scratch::new();
    let context = exec_allowed(&scratch);
    for (length, truncated) in [(32 * 1024, false), (32 * 1024 + 1, true), (200 * 1024, true)] {
        let guest = Guest::new(move |peer, _| {
            for piece in vec![b'x'; length].chunks(60_000) {
                peer.send(FrameType::Stdout, piece);
            }
            peer.send(FrameType::Stderr, b"small");
            peer.exited(ExecResultPayload { exit_code: Some(0), ..Default::default() });
        });
        let answer = ask(&context, &run_that(), &guest);
        let result = result(&answer);
        assert_eq!(result["stdout"].as_str().unwrap().len(), length.min(32 * 1024));
        assert_eq!((result["stderr"].as_str(), &result["truncated"]), (Some("small"), &json!(truncated)));
    }
}

/// `ruxn-mcp` reads at most 512 KiB of an answer, and JSON writes a control character in six bytes.
#[test]
fn worst_case_escaped_streams_stay_within_512_kib_json_response_budget() {
    let scratch = Scratch::new();
    let context = exec_allowed(&scratch);
    for (length, truncated) in [(MCP_STREAM_LIMIT, false), (MCP_STREAM_LIMIT + 1, true)] {
        let guest = Guest::new(move |peer, _| {
            peer.send(FrameType::Stdout, &vec![1; length]);
            peer.send(FrameType::Stderr, &vec![1; length]);
            peer.exited(ExecResultPayload { exit_code: Some(0), ..Default::default() });
        });
        let line = line_to(&context, format!("{}\n", run_that()).as_bytes(), &guest, true);
        assert!((2 * 6 * MCP_STREAM_LIMIT..=512 * 1024).contains(&line.len()), "{} bytes", line.len());
        let answer = serde_json::from_str(&line).unwrap();
        let result = result(&answer);
        let kept = "\u{1}".repeat(MCP_STREAM_LIMIT);
        assert!(result["stdout"] == kept.as_str() && result["stderr"] == kept.as_str());
        assert_eq!((&result["exit_code"], &result["truncated"]), (&json!(0), &json!(truncated)));
    }
}

#[test]
fn copy_preparation_time_counts_against_timeout_ms() {
    let scratch = Scratch::new();
    let folder = scratch.path("home/files");
    fs::create_dir_all(&folder).unwrap();
    fs::write(folder.join("a.txt"), "inside").unwrap();
    let context = machine(&scratch, |machine| {
        let path = folder.display().to_string();
        machine.mcp_folders =
            vec![McpFolder { name: "files".into(), path, mode: McpFolderMode::ReadWrite, hidden: false }];
    });
    for (op, host_path) in [("cp_in", "a.txt"), ("cp_out", "new.txt")] {
        let (mut ours, theirs) = UnixStream::pair().unwrap();
        let request = json!({
            "op": op, "folder": "files", "host_path": host_path, "guest_path": "/guest/file", "timeout_ms": 15
        });
        writeln!(ours, "{request}").unwrap();
        let guest = Guest::never();
        let connect = |_, _| -> Box<dyn GuestConnector> {
            thread::sleep(Duration::from_millis(30));
            Box::new(guest.clone())
        };
        let mut out = Vec::new();
        serve(&context, "work", BufReader::new(theirs), &mut out, &Arc::default(), &connect).unwrap();
        let answer = serde_json::from_slice(&out).unwrap();
        let message = "The time was up. Nothing was started.";
        let expected = json!({"error": "timeout", "message": message, "files": 0, "bytes": 0});
        assert_eq!(result(&answer), &expected, "{op}");
        assert_eq!(guest.connections.load(Ordering::Acquire), 0, "{op}");
        assert_eq!(crate::machine::sorted_names(&folder), ["a.txt"], "{op}");
    }
}

/// The way to the guest is looked for in that time too.
#[test]
fn a_command_whose_time_is_up_before_it_is_sent_isnt_begun() {
    let scratch = Scratch::new();
    let context = exec_allowed(&scratch);
    let (mut ours, theirs) = UnixStream::pair().unwrap();
    writeln!(ours, "{}", json!({"op": "exec", "command": "id", "timeout_ms": 15})).unwrap();
    let guest = Guest::never();
    let connect = |_, _| -> Box<dyn GuestConnector> {
        thread::sleep(Duration::from_millis(30));
        Box::new(guest.clone())
    };
    let mut out = Vec::new();
    serve(&context, "work", BufReader::new(theirs), &mut out, &Arc::default(), &connect).unwrap();
    let answer = serde_json::from_slice(&out).unwrap();
    let result = result(&answer);
    assert_eq!((&result["error"], &result["exit_code"]), (&json!("timeout"), &Value::Null), "{answer}");
    assert_eq!(result["message"], "The time was up. Nothing was started.");
}

#[test]
fn a_command_that_failed_has_no_exit_code() {
    let scratch = Scratch::new();
    let context = exec_allowed(&scratch);
    let guest = exec_guest(ExecResultPayload {
        exit_code: Some(1),
        error: Some(ExecError::Timeout),
        message: Some("too slow".into()),
        killed_children: true,
        ..Default::default()
    });
    let answer = ask(&context, &run_that(), &guest);
    let result = result(&answer);
    assert_eq!((&result["exit_code"], &result["error"]), (&Value::Null, &json!("timeout")));
    assert_eq!((&result["message"], &result["killed_children"]), (&json!("too slow"), &json!(true)));
    assert!(result.get("exit_code").is_some() && result.get("timed_out").is_none(), "{result}");
}

#[test]
fn a_wrong_request_is_refused_by_the_name_of_its_field_and_no_secret_is_repeated() {
    let scratch = Scratch::new();
    let context = exec_allowed(&scratch);
    let exec = |more: Value| {
        let mut request = run_that();
        request.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
        request
    };
    for (request, named) in [
        (json!(["hunter2"]), "JSON object"),
        (json!({"command": "id"}), "op"),
        (json!({"op": "hunter2"}), "op"),
        (json!({"op": "exec"}), "command"),
        (exec(json!({"command": ""})), "command"),
        (exec(json!({"command": "a\0hunter2"})), "command"),
        (exec(json!({"args": "hunter2"})), "args"),
        (exec(json!({"args": ["a", 1]})), "args"),
        (exec(json!({"args": ["hunter2\0"]})), "args"),
        (exec(json!({"cwd": ""})), "cwd"),
        (exec(json!({"cwd": "\0"})), "cwd"),
        (exec(json!({"env": {"TOKEN": "hunter2\0"}})), "env"),
        (exec(json!({"env": {"TOKEN": ["hunter2"]}})), "env"),
        (exec(json!({"env": {"": "hunter2"}})), "env"),
        (exec(json!({"env": {"hunter2=": "x"}})), "env"),
        (exec(json!({"env": {"A\0": "x"}})), "env"),
        (exec(json!({"env": "hunter2"})), "env"),
        (exec(json!({"admin": "yes"})), "admin"),
        (exec(json!({"timeout_ms": 0})), "timeout_ms"),
        (exec(json!({"timeout_ms": 600_001})), "timeout_ms"),
        (exec(json!({"timeout_ms": -5})), "timeout_ms"),
        (exec(json!({"timeout_ms": 1.5})), "timeout_ms"),
        (exec(json!({"evn": {"TOKEN": "hunter2"}})), "field"),
    ] {
        let answer = ask(&context, &request, &Guest::never());
        assert_eq!(code(&answer), "invalid_argument", "{request}");
        assert!(answer["message"].as_str().unwrap().contains(named), "{request}: {answer}");
        assert!(!answer.to_string().contains("hunter2"), "{answer}");
    }
}

#[test]
fn a_failed_command_says_nothing_of_its_environment() {
    let scratch = Scratch::new();
    let context = exec_allowed(&scratch);
    let request = json!({"op": "exec", "command": "id", "env": {"TOKEN": "hunter2"}});
    // The connection ends with no word, and the OPEN is too long for a frame.
    let answers = [
        ask(&context, &request, &Guest::new(|_, _| {})),
        ask(
            &context,
            &json!({"op": "exec", "command": "id", "env": {"TOKEN": "hunter2".repeat(20_000)}}),
            &Guest::never(),
        ),
    ];
    for (answer, error) in answers.iter().zip(["connection_lost", "start_failed"]) {
        assert_eq!(result(answer)["error"], error, "{}", result(answer)["message"]);
        assert!(!answer.to_string().contains("hunter2"));
    }
}

#[test]
fn what_is_not_one_line_of_json_in_bounds_is_refused() {
    let scratch = Scratch::new();
    let context = exec_allowed(&scratch);
    let guest = Guest::never();
    let long = [vec![b' '; 256 * 1024], b"{}\n".to_vec()].concat();
    let lines: [&[u8]; 5] = [b"\n", b"{\"op\":\n", b"{} {}\n", b"\xff\n", &long];
    for line in lines {
        assert_eq!(code(&answer_to(&context, line, &guest, true)), "invalid_argument");
    }
    assert_eq!(code(&answer_to(&context, b"", &guest, false)), "invalid_argument");
    // As long as it may be, it is read.
    let request = run_that().to_string();
    let padded = format!("{request}{}\n", " ".repeat(256 * 1024 - request.len()));
    assert_eq!(result(&answer_to(&context, padded.as_bytes(), &success(), true))["exit_code"], 0);
}

#[test]
fn a_machine_that_is_not_there_is_said_without_naming_the_others() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    make(&context, "private", "Private", Kind::Plain);
    let answer = ask(&context, &run_that(), &Guest::never());
    assert_eq!(code(&answer), "not_found");
    assert!(!answer.to_string().to_lowercase().contains("private"), "{answer}");
}

/// Serves `request` until `stop` ended it, and gives the answer and how long that took.
pub(super) fn stopped(
    context: &Context,
    request: &Value,
    guest: &Guest,
    by_signal: bool,
) -> (Value, Duration) {
    let (mut ours, theirs) = UnixStream::pair().unwrap();
    writeln!(ours, "{request}").unwrap();
    let cancel: Arc<AtomicBool> = Arc::default();
    let stopper = {
        let (cancel, connections) = (cancel.clone(), guest.connections.clone());
        thread::spawn(move || {
            while connections.load(Ordering::Acquire) == 0 {
                thread::sleep(Duration::from_millis(1));
            }
            // Some way into it, whatever more came on the input until then.
            ours.write_all(b"more\nwords").unwrap();
            thread::sleep(Duration::from_millis(50));
            let at = Instant::now();
            if by_signal {
                cancel.store(true, Ordering::Release);
                return (at, Some(ours));
            }
            (at, None)
        })
    };
    let mut out = Vec::new();
    let connect = |_, _| -> Box<dyn GuestConnector> { Box::new(guest.clone()) };
    serve(context, "work", BufReader::new(theirs), &mut out, &cancel, &connect).unwrap();
    let (at, _input) = stopper.join().unwrap();
    (serde_json::from_slice(&out).unwrap(), at.elapsed())
}

#[test]
fn the_end_of_its_input_or_a_signal_cancels_what_runs() {
    let scratch = Scratch::new();
    let context = exec_allowed(&scratch);
    for by_signal in [false, true] {
        let (told, cancelled) = mpsc::channel();
        let guest = Guest::new(move |peer, _| told.send(peer.wait_for_cancel()).unwrap());
        let (answer, took) = stopped(&context, &run_that(), &guest, by_signal);
        assert_eq!(result(&answer)["error"], "cancelled", "{answer}");
        assert!(cancelled.recv().unwrap(), "the guest is told to end it");
        assert!(took < Duration::from_secs(2), "{took:?}");
    }
}

#[test]
fn a_signal_ends_the_wait_for_a_request() {
    let scratch = Scratch::new();
    let context = exec_allowed(&scratch);
    let (_ours, theirs) = UnixStream::pair().unwrap();
    let mut out = Vec::new();
    let cancel = Arc::new(AtomicBool::new(true));
    let connect = |_, _| -> Box<dyn GuestConnector> { Box::new(Guest::never()) };
    serve(&context, "work", BufReader::new(theirs), &mut out, &cancel, &connect).unwrap();
    assert_eq!(code(&serde_json::from_slice(&out).unwrap()), "cancelled");
}

/// The way there is the one `exec` and `cp` take, and starts with the machine's `agent.sock`.
#[test]
fn a_running_machine_is_reached_through_its_agent_socket_and_one_that_is_off_is_not_running() {
    let scratch = Scratch::new();
    let context = exec_allowed(&scratch);
    let served = |context: &Context| {
        let (mut ours, theirs) = UnixStream::pair().unwrap();
        writeln!(ours, "{}", run_that()).unwrap();
        let mut out = Vec::new();
        let connect = |machine, cancel| super::super::exec::connector_for(context.clone(), machine, cancel);
        serve(context, "Office PC", BufReader::new(theirs), &mut out, &Arc::default(), &connect).unwrap();
        serde_json::from_slice::<Value>(&out).unwrap()
    };
    assert_eq!(result(&served(&context))["error"], "vm_not_running");

    running(&context, &crate::machine::load(&context, "work").unwrap(), 40);
    context.make_run_folder(None).unwrap();
    let listener = UnixListener::bind(context.run_folder(None).join(AGENT_SOCKET_NAME)).unwrap();
    let broker = thread::spawn(move || success().talk(listener.accept().unwrap().0));
    let answer = served(&context);
    broker.join().unwrap();
    assert_eq!((&result(&answer)["exit_code"], &result(&answer)["error"]), (&json!(0), &Value::Null));
}

fn encode_base64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0];
        let b1 = chunk.get(1).copied().unwrap_or(0);
        let b2 = chunk.get(2).copied().unwrap_or(0);
        out.push(TABLE[(b0 >> 2) as usize] as char);
        out.push(TABLE[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[(((b1 & 0x0F) << 2) | (b2 >> 6)) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 { TABLE[(b2 & 0x3F) as usize] as char } else { '=' });
    }
    out
}

#[test]
fn exec_stdin_base64_streams_utf8_binary_empty_and_multiframe_up_to_128_kib() {
    let scratch = Scratch::new();
    let context = exec_allowed(&scratch);

    // 1. Omitted or null stdin_base64 keeps stdin: false and sends no DATA frames.
    for req in [
        json!({"op": "exec", "command": "cat"}),
        json!({"op": "exec", "command": "cat", "stdin_base64": null}),
    ] {
        let guest = Guest::new(|peer, open| {
            let OpenKind::Exec(open) = open else { panic!("{open:?}") };
            assert!(!open.stdin);
            peer.exited(ExecResultPayload { exit_code: Some(0), ..Default::default() });
        });
        assert_eq!(result(&ask(&context, &req, &guest))["exit_code"], 0);
    }

    // 2. Empty string "" sets stdin: true and sends a single 0-byte DATA EOF frame.
    {
        let guest = Guest::new(|peer, open| {
            let OpenKind::Exec(open) = open else { panic!("{open:?}") };
            assert!(open.stdin);
            let eof = peer.next().expect("0-byte DATA EOF");
            assert_eq!((eof.kind, eof.payload.len()), (FrameType::Data, 0));
            peer.exited(ExecResultPayload { exit_code: Some(0), ..Default::default() });
        });
        let req = json!({"op": "exec", "command": "cat", "stdin_base64": ""});
        assert_eq!(result(&ask(&context, &req, &guest))["exit_code"], 0);
    }

    // 3. Binary payload with NULs and invalid UTF-8 roundtrips verbatim over DATA frames.
    {
        let raw = b"alpha\x00\xFF\xFEomega\n".to_vec();
        let expected = raw.clone();
        let guest = Guest::new(move |peer, open| {
            let OpenKind::Exec(open) = open else { panic!("{open:?}") };
            assert!(open.stdin);
            let mut got = Vec::new();
            while let Some(frame) = peer.next() {
                assert_eq!(frame.kind, FrameType::Data);
                if frame.payload.is_empty() {
                    break;
                }
                got.extend_from_slice(&frame.payload);
            }
            assert_eq!(got, expected);
            peer.send(FrameType::Stdout, format!("len={}", got.len()).as_bytes());
            peer.exited(ExecResultPayload { exit_code: Some(0), ..Default::default() });
        });
        let req = json!({"op": "exec", "command": "wc", "stdin_base64": encode_base64(&raw)});
        let ans = ask(&context, &req, &guest);
        assert_eq!(result(&ans)["stdout"], format!("len={}", raw.len()));
    }

    // 4. Exact 128 KiB boundary (131_072 raw bytes) streams across multiple 64 KiB DATA frames.
    {
        let big: Vec<u8> = (0..MAX_STDIN_BYTES).map(|i| ((i * 17 + 3) & 0xFF) as u8).collect();
        let expected = big.clone();
        let guest = Guest::new(move |peer, open| {
            let OpenKind::Exec(open) = open else { panic!("{open:?}") };
            assert!(open.stdin);
            let mut got = Vec::new();
            let mut frames = 0usize;
            while let Some(frame) = peer.next() {
                assert_eq!(frame.kind, FrameType::Data);
                if frame.payload.is_empty() {
                    break;
                }
                frames += 1;
                got.extend_from_slice(&frame.payload);
            }
            assert!(frames >= 2, "128 KiB stdin must span multiple DATA frames, got {frames}");
            assert_eq!(got, expected);
            peer.exited(ExecResultPayload { exit_code: Some(0), ..Default::default() });
        });
        let req = json!({"op": "exec", "command": "cat", "stdin_base64": encode_base64(&big)});
        assert_eq!(result(&ask(&context, &req, &guest))["exit_code"], 0);
    }

    // 5. Admin exec with stdin_base64 still queries HELLO for exec_stdin even though unprivileged is false.
    {
        let context_admin = machine(&scratch, |m| {
            m.allow_mcp_exec = true;
            m.allow_mcp_admin = true;
        });
        let guest = Guest::new(|peer, open| {
            let OpenKind::Exec(open) = open else { panic!("{open:?}") };
            assert!(open.admin && !open.unprivileged && open.stdin);
            let chunk = peer.next().unwrap();
            assert_eq!((chunk.kind, chunk.payload.as_slice()), (FrameType::Data, &b"hi"[..]));
            let eof = peer.next().unwrap();
            assert_eq!((eof.kind, eof.payload.len()), (FrameType::Data, 0));
            peer.exited(ExecResultPayload { exit_code: Some(0), ..Default::default() });
        });
        let req =
            json!({"op": "exec", "command": "cat", "admin": true, "stdin_base64": encode_base64(b"hi")});
        assert_eq!(result(&ask(&context_admin, &req, &guest))["exit_code"], 0);
    }
}

#[test]
fn exec_stdin_base64_rejects_invalid_and_oversized_without_leaking_contents() {
    let scratch = Scratch::new();
    let context = exec_allowed(&scratch);

    // Invalid types, unpadded, whitespace, URL-safe alphabet, non-canonical trailing bits, mid-padding.
    for bad in [
        json!(123),
        json!(true),
        json!(["aGk="]),
        json!("aGk"),
        json!("aGk=\n"),
        json!("aG k="),
        json!("AB=="),
        json!("AAB="),
        json!("===="),
        json!("A==="),
        json!("AA=A"),
        json!("AA==AAAA"),
        json!("a-b_"),
        json!("hunter2!"),
    ] {
        let req = json!({"op": "exec", "command": "cat", "stdin_base64": bad});
        let ans = ask(&context, &req, &Guest::never());
        assert_eq!(code(&ans), "invalid_argument", "{bad}");
        assert!(ans["message"].as_str().unwrap().contains("stdin_base64"), "{ans}");
        assert!(!ans.to_string().contains("hunter2"), "input leaked: {ans}");
    }

    // 131_073 raw bytes (1 byte over MAX_STDIN_BYTES) -> size_limit_exceeded without leaking contents.
    let mut over = b"SUPER_SECRET_STDIN_PAYLOAD".to_vec();
    over.resize(MAX_STDIN_BYTES + 1, b'A');
    let encoded_over = encode_base64(&over);
    let req = json!({"op": "exec", "command": "cat", "stdin_base64": encoded_over});
    let ans = ask(&context, &req, &Guest::never());
    assert_eq!(code(&ans), "size_limit_exceeded", "{ans}");
    assert!(ans["message"].as_str().unwrap().contains("131072"), "{ans}");
    assert!(!ans.to_string().contains("SUPER_SECRET"), "secret leaked: {ans}");

    // Oversized invalid base64 (decoded length > MAX_STDIN_BYTES) still reports invalid_argument.
    let mut bad_huge = encoded_over;
    bad_huge.pop();
    bad_huge.push('!');
    let req = json!({"op": "exec", "command": "cat", "stdin_base64": bad_huge});
    assert_eq!(code(&ask(&context, &req, &Guest::never())), "invalid_argument");
}

#[test]
fn exec_stdin_base64_older_guest_and_permission_priority() {
    let scratch = Scratch::new();
    let context = exec_allowed(&scratch);

    // 1. Guest supports unprivileged but NOT exec_stdin -> ok:true, result.error == "start_failed", 0 OPENs.
    let opens = Arc::new(AtomicUsize::new(0));
    let counted = opens.clone();
    let old_stdin_guest = Guest {
        features: Some(&["exec", PROMISE]),
        ..Guest::new(move |peer, _| {
            counted.fetch_add(1, Ordering::AcqRel);
            peer.exited(ExecResultPayload { exit_code: Some(0), ..Default::default() });
        })
    };
    for b64 in ["", "aGk="] {
        let req = json!({"op": "exec", "command": "cat", "stdin_base64": b64});
        let ans = ask(&context, &req, &old_stdin_guest);
        let res = result(&ans);
        assert_eq!(res["error"], "start_failed", "{ans}");
        assert!(res["message"].as_str().unwrap().contains("update Guesthouse Tools"), "{ans}");
    }
    assert_eq!(opens.load(Ordering::Acquire), 0, "older guest must never receive OPEN");

    // 2. Guest missing BOTH unprivileged and exec_stdin: permission_denied still takes precedence!
    let older_guest = Guest { features: Some(&["exec"]), ..Guest::never() };
    let req = json!({"op": "exec", "command": "cat", "stdin_base64": "aGk="});
    assert_eq!(code(&ask(&context, &req, &older_guest)), "permission_denied");
}
