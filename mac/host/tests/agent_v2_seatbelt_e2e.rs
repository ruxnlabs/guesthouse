// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! `guesthouse-vm`, the Seatbelt-confined `guesthouse-bus-helper agent-broker` and a guest, each as it
//! really runs: two programs of their own, and a stand-in guest in here that speaks the real protocol.
#![cfg(target_os = "macos")]

use guesthouse_core::process;
const NO_STDIN_MESSAGE: &str =
    "This guest can't take standard input for a command yet, so update Guesthouse Tools in the guest.";
const NO_CP_DIR_MESSAGE: &str =
    "This guest doesn't support folder copy yet, so update Guesthouse Tools in the guest.";
use guesthouse_guest_exec::pax::{PaxEntryHandler, PaxError, PaxLimits, PaxStats, PaxUnpacker, PaxWriter};
use guesthouse_guest_exec::v2::{
    DEFAULT_INITIAL_WINDOW, DEFAULT_MAX_STREAMS, HelloV2, OpenRequestV2, V2FrameDecoder, V2GuestEvent,
    V2GuestSession, encode_cp_result_v2, encode_exec_result_v2,
};
use guesthouse_guest_exec::{
    CpResultPayload, CreditPayload, CreditWindow, ExecError, ExecResultPayload, FrameType, MAX_PAYLOAD_LEN,
    encode_frame,
};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fs::{self, File, Permissions};
use std::io::{ErrorKind, Read, Write};
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const VM: &str = "boxy";
/// No call here takes more than a second or so; one that is still going after this long hangs.
const HANG: Duration = Duration::from_secs(30);
const TICK: Duration = Duration::from_millis(5);

unsafe extern "C" {
    /// Whether the kernel holds `pid` in a sandbox, if `operation` is null.
    fn sandbox_check(pid: libc::pid_t, operation: *const libc::c_char, kind: libc::c_int, ...)
    -> libc::c_int;
}

/// The broker's program beside `guesthouse-vm`. It is another package's, so Cargo doesn't build it for
/// this test by itself; asked here, it does so if it has to, and an old one is never what is tested.
fn helper_program() -> &'static Path {
    static BUILT: OnceLock<PathBuf> = OnceLock::new();
    BUILT.get_or_init(|| {
        let folder = Path::new(env!("CARGO_BIN_EXE_guesthouse-vm")).parent().unwrap();
        let program = folder.join("guesthouse-bus-helper");
        let build = ["build", "--locked", "-p", "guesthouse-bus-host", "--bin", "guesthouse-bus-helper"];
        let target =
            folder.parent().filter(|dir| folder.ends_with("debug") && dir.join("CACHEDIR.TAG").exists());
        if let (Some(cargo), Some(target)) = (std::env::var_os("CARGO"), target) {
            let mut command = Command::new(cargo);
            command.args(build).arg("--target-dir").arg(target).current_dir(env!("CARGO_MANIFEST_DIR"));
            assert!(command.status().unwrap().success(), "guesthouse-bus-helper has to build");
        }
        assert!(program.exists(), "{} is missing: cargo {}", program.display(), build.join(" "));
        program
    })
}

/// The broker, ended and waited for however the test ends.
struct Helper(Child);

impl Helper {
    fn start(run: &Path) -> Self {
        let client = run.join("agent-v2.sock");
        let mut command = Command::new(helper_program());
        command.arg("agent-broker").arg("--guest-socket").arg(run.join("agent-v2g.sock"));
        // Without an environment nothing can turn its jail off.
        command.arg("--client-socket").arg(&client).env_clear().stdin(Stdio::null());
        let mut helper = Self(command.spawn().unwrap());
        let until = Instant::now() + HANG;
        // It is there once the guest has answered, and gets its mode right after.
        while !fs::symlink_metadata(&client).is_ok_and(|m| m.permissions().mode() & 0o777 == 0o600) {
            assert_eq!(helper.0.try_wait().unwrap(), None, "the broker ended");
            assert!(Instant::now() < until, "the broker's socket never came");
            thread::sleep(TICK);
        }
        assert!(fs::symlink_metadata(&client).unwrap().file_type().is_socket());
        helper.assert_jailed();
        helper
    }

    fn assert_jailed(&mut self) {
        assert_eq!(self.0.try_wait().unwrap(), None, "the broker ended");
        // SAFETY: a null operation takes no further arguments, and the child isn't reaped yet.
        let jailed = unsafe { sandbox_check(self.0.id() as libc::pid_t, std::ptr::null(), 0) };
        assert_eq!(jailed, 1, "the broker has to be in its Seatbelt jail");
    }
}

impl Drop for Helper {
    fn drop(&mut self) {
        // SAFETY: the child isn't reaped yet, so the pid is still its own.
        unsafe { libc::kill(self.0.id() as libc::pid_t, libc::SIGTERM) };
        let until = Instant::now() + Duration::from_secs(3);
        while Instant::now() < until {
            if let Ok(Some(_)) = self.0.try_wait() {
                return;
            }
            thread::sleep(TICK);
        }
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Every OPEN that reached the guest, with the bytes that came for it.
type Log = Arc<Mutex<Vec<(OpenRequestV2, Vec<u8>)>>>;

struct Guest {
    log: Log,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Guest {
    /// Listens as the VMM does. `files` is the guest's `/`, and `old` one from before stdin and folders.
    fn start(socket: &Path, files: PathBuf, old: bool) -> Self {
        let listener = UnixListener::bind(socket).unwrap();
        listener.set_nonblocking(true).unwrap();
        let (log, stop) = (Log::default(), Arc::new(AtomicBool::new(false)));
        let (its_log, its_stop) = (log.clone(), stop.clone());
        let thread = thread::spawn(move || {
            while !its_stop.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((stream, _)) => Connection::new(stream, &files, old, &its_log).serve(&its_stop),
                    Err(_) => thread::sleep(TICK),
                }
            }
        });
        Self { log, stop, thread: Some(thread) }
    }

    fn opens(&self) -> Vec<OpenRequestV2> {
        self.log.lock().unwrap().iter().map(|(open, _)| open.clone()).collect()
    }

    fn last_input(&self) -> Vec<u8> {
        self.log.lock().unwrap().last().unwrap().1.clone()
    }
}

impl Drop for Guest {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let ended = self.thread.take().unwrap().join();
        if !thread::panicking() {
            ended.expect("the protocol was kept to");
        }
    }
}

enum Work {
    /// Gives back what comes in, as `cat` does, and takes no more than it can pass on.
    Cat {
        read: bool,
    },
    /// Reads nothing and ends only when its time is up.
    Hang {
        until: Option<Instant>,
    },
    Unpack(Box<PaxUnpacker<Disk>>),
    HoldCopy,
    Pack(PaxStats),
}

struct Stream {
    id: u32,
    entry: usize,
    work: Work,
    out: Vec<u8>,
    sending: CreditWindow,
    receiving: CreditWindow,
    started: Instant,
}

struct Connection<'a> {
    stream: UnixStream,
    /// Used verbatim when `old == true` so the default production `V2GuestSession` is exercised
    /// end-to-end behind the Seatbelt-jailed `agent-broker`.
    default_session: V2GuestSession,
    agreed_window: u32,
    files: &'a Path,
    old: bool,
    log: &'a Log,
    streams: Vec<Stream>,
}

impl<'a> Connection<'a> {
    fn new(stream: UnixStream, files: &'a Path, old: bool, log: &'a Log) -> Self {
        stream.set_nonblocking(false).unwrap();
        stream.set_read_timeout(Some(TICK)).unwrap();
        let default_session = V2GuestSession::new(DEFAULT_MAX_STREAMS, DEFAULT_INITIAL_WINDOW);
        Self {
            stream,
            default_session,
            agreed_window: DEFAULT_INITIAL_WINDOW,
            files,
            old,
            log,
            streams: Vec::new(),
        }
    }

    fn serve(mut self, stop: &AtomicBool) {
        let mut decoder = V2FrameDecoder::new();
        let mut piece = vec![0; MAX_PAYLOAD_LEN];
        while !stop.load(Ordering::Acquire) {
            match self.stream.read(&mut piece) {
                Ok(0) => return,
                Ok(read) => {
                    let mut left = &piece[..read];
                    while let Some(frame) = decoder.next_frame(&mut left).unwrap() {
                        if self.old {
                            let event = self.default_session.receive(frame).unwrap();
                            self.take_default_session(event);
                        } else {
                            self.take_feature_frame(frame);
                        }
                    }
                }
                Err(err) if matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
                Err(_) => return,
            }
            self.pump();
        }
    }

    fn send(&mut self, kind: FrameType, stream_id: u32, payload: &[u8]) {
        // The broker may be on its way out, which the next read notices.
        let _ = self.stream.write_all(&encode_frame(kind, stream_id, payload).unwrap());
    }

    fn take_default_session(&mut self, event: V2GuestEvent) {
        match event {
            V2GuestEvent::Connected { mut reply, .. } => {
                // Simulate an older guest that advertises only base features (no exec_stdin / cp_dir).
                reply.features.retain(|f| f != "exec_stdin" && f != "cp_dir");
                self.agreed_window = reply.initial_window;
                self.send(FrameType::Hello, 0, &reply.encode().unwrap());
            }
            V2GuestEvent::Open { stream_id, open } => {
                self.open(stream_id, OpenRequestV2::from_open_kind(&open));
            }
            V2GuestEvent::Data { stream_id, bytes } => self.data(stream_id, &bytes),
            V2GuestEvent::Cancel { stream_id } => self.end_failed(stream_id, ExecError::Cancelled),
            V2GuestEvent::Refused { stream_id, payload } => self.send(FrameType::Result, stream_id, &payload),
            V2GuestEvent::Credit { .. } | V2GuestEvent::Dropped => {}
        }
    }

    fn take_feature_frame(&mut self, frame: guesthouse_guest_exec::Frame) {
        match frame.kind {
            FrameType::Hello => {
                let host = HelloV2::decode(&frame.payload).unwrap();
                let max_streams = DEFAULT_MAX_STREAMS.min(host.max_streams).max(1);
                let window = DEFAULT_INITIAL_WINDOW.min(host.initial_window).max(MAX_PAYLOAD_LEN as u32);
                self.agreed_window = window;
                let mut reply = HelloV2::new(max_streams, window);
                reply.session = host.session;
                self.send(FrameType::Hello, 0, &reply.encode().unwrap());
            }
            FrameType::Open => {
                let open = serde_json::from_slice::<OpenRequestV2>(&frame.payload).unwrap();
                self.open(frame.stream_id, open);
            }
            FrameType::Data => {
                if let Some(stream) = self.streams.iter_mut().find(|s| s.id == frame.stream_id) {
                    stream.receiving.consume(frame.payload.len()).unwrap();
                }
                self.data(frame.stream_id, &frame.payload);
            }
            FrameType::Credit => {
                let CreditPayload(bytes) = CreditPayload::decode(&frame.payload).unwrap();
                if let Some(stream) = self.streams.iter_mut().find(|s| s.id == frame.stream_id) {
                    stream.sending.grant(bytes).unwrap();
                }
            }
            FrameType::Cancel => self.end_failed(frame.stream_id, ExecError::Cancelled),
            other => panic!("unexpected frame {other:?}"),
        }
    }

    fn at(&self, path: &str) -> PathBuf {
        self.files.join(path.trim_start_matches('/'))
    }

    fn open(&mut self, id: u32, open: OpenRequestV2) {
        let entry = {
            let mut log = self.log.lock().unwrap();
            log.push((open.clone(), Vec::new()));
            log.len() - 1
        };
        let started = Instant::now();
        let window = CreditWindow::with_initial(self.agreed_window);
        let mut stream = Stream {
            id,
            entry,
            work: Work::Cat { read: true },
            out: Vec::new(),
            sending: window.clone(),
            receiving: window,
            started,
        };
        match &open {
            OpenRequestV2::Exec { argv, stdin, timeout_ms, .. } => match argv[0].as_str() {
                "cat" => stream.work = Work::Cat { read: !*stdin },
                "early-exit" => {
                    self.streams.push(stream);
                    return self.end_exec(id, Some(7), None);
                }
                "hang" => {
                    let until = timeout_ms.map(|ms| started + Duration::from_millis(ms));
                    stream.work = Work::Hang { until };
                }
                other => panic!("no such command: {other}"),
            },
            OpenRequestV2::CpIn { path, recursive, .. } => {
                assert!(*recursive);
                if path == "/cancel-me" {
                    stream.work = Work::HoldCopy;
                } else {
                    let root = self.at(path);
                    fs::create_dir_all(root.parent().unwrap()).unwrap();
                    fs::create_dir(&root).unwrap();
                    let disk = Disk { root, file: None, modes: Vec::new() };
                    stream.work = Work::Unpack(Box::new(PaxUnpacker::new(disk, PaxLimits::default())));
                }
            }
            OpenRequestV2::CpOut { path, recursive } => {
                assert!(*recursive);
                let mut writer = PaxWriter::new(Vec::new(), PaxLimits::default());
                pack(&mut writer, &self.at(path), "");
                let (archive, stats) = writer.finish().unwrap();
                stream.out = archive;
                stream.work = Work::Pack(stats);
            }
        }
        self.streams.push(stream);
    }

    fn data(&mut self, id: u32, bytes: &[u8]) {
        let Some(at) = self.streams.iter().position(|s| s.id == id) else { return };
        let stream = &mut self.streams[at];
        self.log.lock().unwrap()[stream.entry].1.extend_from_slice(bytes);
        match &mut stream.work {
            Work::Cat { read } if bytes.is_empty() => *read = true,
            // Its credit goes back only once it is passed on.
            Work::Cat { .. } => stream.out.extend_from_slice(bytes),
            Work::Hang { .. } => {}
            Work::Unpack(_) if bytes.is_empty() => {
                let Work::Unpack(unpacker) = self.streams.remove(at).work else { unreachable!() };
                let (disk, stats) = unpacker.finish().unwrap();
                disk.set_modes();
                self.end_copy(id, stats);
            }
            Work::Unpack(unpacker) => {
                unpacker.feed(bytes).unwrap();
                self.give_back(id, bytes.len());
            }
            Work::HoldCopy => {}
            Work::Pack(_) => panic!("nothing is sent to a download"),
        }
    }

    fn give_back(&mut self, id: u32, bytes: usize) {
        if self.old {
            if self.default_session.grant(id, bytes as u32).unwrap() {
                self.send(FrameType::Credit, id, &CreditPayload(bytes as u32).encode());
            }
        } else if let Some(stream) = self.streams.iter_mut().find(|s| s.id == id) {
            stream.receiving.grant(bytes as u32).unwrap();
            self.send(FrameType::Credit, id, &CreditPayload(bytes as u32).encode());
        }
    }

    /// Sends what there is credit for, and ends what has nothing left to do.
    fn pump(&mut self) {
        for id in self.streams.iter().map(|s| s.id).collect::<Vec<_>>() {
            loop {
                let credit = if self.old {
                    self.default_session.sending_credit(id).unwrap() as usize
                } else {
                    self.streams.iter().find(|s| s.id == id).unwrap().sending.left() as usize
                };
                let stream = self.streams.iter_mut().find(|s| s.id == id).unwrap();
                let take = stream.out.len().min(credit).min(MAX_PAYLOAD_LEN);
                if take == 0 {
                    break;
                }
                let bytes: Vec<u8> = stream.out.drain(..take).collect();
                let is_cat = matches!(stream.work, Work::Cat { .. });
                if self.old {
                    self.default_session.send_output(id, take).unwrap();
                } else {
                    stream.sending.consume(take).unwrap();
                }
                self.send(if is_cat { FrameType::Stdout } else { FrameType::Data }, id, &bytes);
                if is_cat {
                    self.give_back(id, take);
                }
            }
            let stream = self.streams.iter().find(|s| s.id == id).unwrap();
            match &stream.work {
                Work::Cat { read: true } if stream.out.is_empty() => {
                    self.send(FrameType::Stderr, id, b"cat: done\n");
                    self.end_exec(id, Some(0), None);
                }
                Work::Pack(stats) if stream.out.is_empty() => {
                    let stats = *stats;
                    self.send(FrameType::Data, id, &[]);
                    self.streams.retain(|s| s.id != id);
                    self.end_copy(id, stats);
                }
                Work::Hang { until: Some(until) } if Instant::now() >= *until => {
                    self.end_failed(id, ExecError::Timeout);
                }
                _ => {}
            }
        }
    }

    fn end_exec(&mut self, id: u32, exit_code: Option<i64>, error: Option<ExecError>) {
        let at = self.streams.iter().position(|s| s.id == id).unwrap();
        let duration_ms = self.streams.remove(at).started.elapsed().as_millis() as u64 + 1;
        let result = ExecResultPayload { exit_code, error, duration_ms, ..Default::default() };
        self.result(id, &encode_exec_result_v2(&result).unwrap());
    }

    fn end_copy(&mut self, id: u32, stats: PaxStats) {
        let result = CpResultPayload { files: stats.files, bytes: stats.bytes, ..Default::default() };
        self.result(id, &encode_cp_result_v2(&result).unwrap());
    }

    fn end_failed(&mut self, id: u32, error: ExecError) {
        let Some(at) = self.streams.iter().position(|s| s.id == id) else { return };
        if matches!(self.streams[at].work, Work::Cat { .. } | Work::Hang { .. }) {
            return self.end_exec(id, None, Some(error));
        }
        self.streams.remove(at);
        let message = (error == ExecError::Cancelled).then(|| "the copy was cancelled".into());
        let result = CpResultPayload { error: Some(error), message, ..Default::default() };
        self.result(id, &encode_cp_result_v2(&result).unwrap());
    }

    fn result(&mut self, id: u32, payload: &[u8]) {
        if self.old {
            assert!(self.default_session.finish(id));
        }
        self.send(FrameType::Result, id, payload);
    }
}

/// Where the guest puts a folder that is copied in.
struct Disk {
    root: PathBuf,
    file: Option<(File, u32)>,
    modes: Vec<(PathBuf, u32)>,
}

impl Disk {
    fn set_modes(self) {
        for (path, mode) in self.modes.into_iter().rev() {
            fs::set_permissions(path, Permissions::from_mode(mode)).unwrap();
        }
    }
}

impl PaxEntryHandler for Disk {
    fn on_dir(&mut self, components: &[&str], mode: u32) -> Result<(), PaxError> {
        let path = self.root.join(components.join("/"));
        fs::create_dir(&path).unwrap();
        self.modes.push((path, mode));
        Ok(())
    }

    fn begin_file(&mut self, components: &[&str], _size: u64, mode: u32) -> Result<(), PaxError> {
        self.file = Some((File::create_new(self.root.join(components.join("/"))).unwrap(), mode));
        Ok(())
    }

    fn write_file_chunk(&mut self, chunk: &[u8]) -> Result<(), PaxError> {
        self.file.as_mut().unwrap().0.write_all(chunk).unwrap();
        Ok(())
    }

    fn end_file(&mut self) -> Result<(), PaxError> {
        let (file, mode) = self.file.take().unwrap();
        file.set_permissions(Permissions::from_mode(mode)).unwrap();
        Ok(())
    }
}

/// The names in `dir` in order, each with whether it is a folder and its permissions.
fn entries(dir: &Path) -> Vec<(String, bool, u32)> {
    let mut found: Vec<_> = fs::read_dir(dir)
        .unwrap()
        .map(|entry| {
            let entry = entry.unwrap();
            let meta = entry.metadata().unwrap();
            (entry.file_name().into_string().unwrap(), meta.is_dir(), meta.permissions().mode() & 0o777)
        })
        .collect();
    found.sort();
    found
}

fn pack(writer: &mut PaxWriter<Vec<u8>>, dir: &Path, prefix: &str) {
    for (name, is_dir, mode) in entries(dir) {
        let (path, rel) = (dir.join(&name), format!("{prefix}{name}"));
        if is_dir {
            writer.write_dir(&rel, mode).unwrap();
            pack(writer, &path, &format!("{rel}/"));
        } else {
            let bytes = fs::read(&path).unwrap();
            writer.begin_file(&rel, bytes.len() as u64, mode).unwrap();
            writer.write_file_chunk(&bytes).unwrap();
            writer.end_file().unwrap();
        }
    }
}

type Tree = BTreeMap<String, (u32, Option<Vec<u8>>)>;

fn tree(root: &Path) -> Tree {
    fn walk(dir: &Path, prefix: &str, out: &mut Tree) {
        for (name, is_dir, mode) in entries(dir) {
            let (path, rel) = (dir.join(&name), format!("{prefix}{name}"));
            out.insert(rel.clone(), (mode, (!is_dir).then(|| fs::read(&path).unwrap())));
            if is_dir {
                walk(&path, &format!("{rel}/"), out);
            }
        }
    }
    let mut out = Tree::new();
    walk(root, "", &mut out);
    out
}

fn assert_same_tree(one: &Path, other: &Path) {
    let (one, other) = (tree(one), tree(other));
    assert_eq!(one.keys().collect::<Vec<_>>(), other.keys().collect::<Vec<_>>());
    for (name, entry) in &one {
        assert!(*entry == other[name], "{name} differs");
    }
}

/// What a called program finds at its standard input.
enum Input {
    Bytes(Vec<u8>),
    /// These bytes, and then neither more of them nor an end.
    LeftOpen(Vec<u8>),
    Endless,
}

struct Done {
    code: i32,
    stdout: Vec<u8>,
    stderr: String,
    took: Duration,
}

impl Done {
    fn json(&self) -> Value {
        let text = std::str::from_utf8(&self.stdout).unwrap();
        assert_eq!(text.lines().count(), 1, "{text} {}", self.stderr);
        serde_json::from_str(text).unwrap()
    }
}

/// A home folder with one machine that counts as running, its broker and its guest. The broker is
/// dropped first and the folder last.
struct Rig {
    _helper: Mutex<Helper>,
    guest: Guest,
    tmp: tempfile::TempDir,
}

impl Rig {
    fn new(old_guest: bool) -> Self {
        // A socket's path may take 103 bytes, which `$TMPDIR` alone nearly does.
        let tmp = tempfile::Builder::new().prefix("ghe").tempdir_in("/tmp").unwrap();
        let support = tmp.path().join("home/Library/Application Support/Guesthouse");
        let (machine, run) = (support.join("Machines").join(VM), support.join("Run").join(VM));
        fs::create_dir_all(&machine).unwrap();
        fs::create_dir_all(&run).unwrap();
        for file in ["disk.img", "code.fd", "vars.fd"] {
            fs::write(machine.join(file), b"x").unwrap();
        }
        let settings = json!({
            "name": VM, "kind": "linux", "cores": 2, "memory_mb": 512, "disk": "disk.img",
            "firmware_code": "code.fd", "firmware_vars": "vars.fd",
            "allow_mcp": true, "allow_mcp_exec": true
        });
        fs::write(machine.join("machine.json"), settings.to_string()).unwrap();
        // This test is what runs in the VMM's place.
        let me = process::identify(std::process::id() as i32).unwrap();
        process::write_file(&run.join("machine.pid"), &me).unwrap();
        let files = tmp.path().join("guest");
        fs::create_dir(&files).unwrap();
        let guest = Guest::start(&run.join("agent-v2g.sock"), files, old_guest);
        let helper = Helper::start(&run);
        Self { _helper: Mutex::new(helper), guest, tmp }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.tmp.path().join(name)
    }

    fn call(&self, words: &[&str], input: Input) -> Done {
        let started = Instant::now();
        let mut child = Command::new(env!("CARGO_BIN_EXE_guesthouse-vm"))
            .args(words)
            .env_clear()
            .env("HOME", self.path("home"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let (stdout, stderr) = (read_all(child.stdout.take()), read_all(child.stderr.take()));
        let writer = feed(child.stdin.take().unwrap(), input);
        let code = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status.code();
            }
            if started.elapsed() > HANG {
                let _ = child.kill();
                let _ = child.wait();
                panic!("{words:?} hangs");
            }
            thread::sleep(TICK);
        };
        let took = started.elapsed();
        drop(writer.join().unwrap());
        let stderr = String::from_utf8(stderr.join().unwrap()).unwrap();
        Done { code: code.expect("no signal ended it"), stdout: stdout.join().unwrap(), stderr, took }
    }

    fn ask_mcp(&self, request: &Value) -> Value {
        // The end of its input would cancel it, so that stays open.
        let done = self.call(&["mcp-agent", VM], Input::LeftOpen(format!("{request}\n").into_bytes()));
        assert_eq!(done.code, 0, "{}", done.stderr);
        done.json()
    }

    fn assert_broker_lives(&self) {
        self._helper.lock().unwrap().assert_jailed();
        let done = self.call(&["exec", VM, "--", "cat"], Input::Bytes(Vec::new()));
        assert_eq!((done.code, done.stderr.as_str()), (0, "cat: done\n"));
    }
}

fn read_all(pipe: Option<impl Read + Send + 'static>) -> JoinHandle<Vec<u8>> {
    thread::spawn(move || {
        let mut bytes = Vec::new();
        pipe.unwrap().read_to_end(&mut bytes).unwrap();
        bytes
    })
}

/// Writes `input`, and hands the pipe back if it is to stay open.
fn feed(mut pipe: ChildStdin, input: Input) -> JoinHandle<Option<ChildStdin>> {
    thread::spawn(move || match input {
        Input::Bytes(bytes) => {
            // A program that doesn't read its input leaves it.
            let _ = pipe.write_all(&bytes);
            None
        }
        Input::LeftOpen(bytes) => {
            let _ = pipe.write_all(&bytes);
            Some(pipe)
        }
        Input::Endless => {
            while pipe.write_all(&[0x5a; 65_536]).is_ok() {}
            None
        }
    })
}

/// More than the 256 KiB that go without a CREDIT, with every byte there is and no short period.
fn binary(len: usize) -> Vec<u8> {
    (0..len).map(|i| (i ^ (i >> 8).wrapping_mul(31)) as u8).collect()
}

fn base64(bytes: &[u8]) -> String {
    const LETTERS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut text = String::new();
    for chunk in bytes.chunks(3) {
        let bits = (0..3).fold(0, |bits, i| bits << 8 | u32::from(*chunk.get(i).unwrap_or(&0)));
        for i in 0..4 {
            let letter = LETTERS[(bits >> (18 - 6 * i) & 63) as usize];
            text.push(if i <= chunk.len() { letter as char } else { '=' });
        }
    }
    text
}

fn stdin_of(open: &OpenRequestV2) -> bool {
    let OpenRequestV2::Exec { stdin, .. } = open else { panic!("a command was asked for") };
    *stdin
}

#[test]
fn stdin_goes_through_the_jailed_broker_and_back() {
    let rig = Rig::new(false);
    let payload = binary(700_001);
    assert_eq!((0..=255u8).filter(|b| !payload.contains(b)).count(), 0);

    let live = rig.call(&["exec", VM, "--stdin", "--", "cat"], Input::Bytes(payload.clone()));
    assert_eq!((live.code, live.stderr.as_str()), (0, "cat: done\n"));
    assert!(live.stdout == payload, "{} of {} bytes came back", live.stdout.len(), payload.len());
    assert!(rig.guest.last_input() == payload);

    let text: String = (0..60_000).map(|i| format!("{i:05}\n")).collect();
    let as_json =
        rig.call(&["exec", VM, "--stdin", "--json", "--", "cat"], Input::Bytes(text.clone().into()));
    assert_eq!((as_json.code, as_json.stderr.as_str()), (0, ""));
    let result = as_json.json();
    assert!(result["stdout"] == text, "all of it comes back");
    assert_eq!(result["stderr"], "cat: done\n");
    assert_eq!((&result["exit_code"], &result["truncated"]), (&json!(0), &json!(false)));
    assert!(result["error"].is_null());

    // An end right away, and no input at all: what is in the pipe then stays there.
    let empty = rig.call(&["exec", VM, "--stdin", "--", "cat"], Input::Bytes(Vec::new()));
    assert_eq!((empty.code, empty.stdout.len()), (0, 0));
    let without = rig.call(&["exec", VM, "--", "cat"], Input::LeftOpen(b"not for the guest".to_vec()));
    assert_eq!((without.code, without.stdout.len()), (0, 0));
    assert_eq!(rig.guest.last_input(), b"");
    let asked: Vec<bool> = rig.guest.opens().iter().map(stdin_of).collect();
    assert_eq!(asked, [true, true, true, false]);
}

#[test]
fn a_command_that_ends_first_leaves_its_input() {
    let rig = Rig::new(false);
    for input in [Input::Endless, Input::LeftOpen(Vec::new()), Input::LeftOpen(binary(300_000))] {
        let done = rig.call(&["exec", VM, "--stdin", "--", "early-exit"], input);
        assert_eq!((done.code, done.stderr.as_str()), (7, ""));
        assert!(done.took < Duration::from_secs(5), "{:?}", done.took);
    }
    let done = rig.call(&["exec", VM, "--stdin", "--json", "--", "early-exit"], Input::Endless);
    assert_eq!((done.code, &done.json()["exit_code"]), (7, &json!(7)));
    rig.assert_broker_lives();
}

#[test]
fn a_command_that_reads_nothing_times_out() {
    let rig = Rig::new(false);
    for input in [Input::Endless, Input::LeftOpen(Vec::new())] {
        let done = rig.call(&["exec", VM, "--stdin", "--timeout", "400ms", "--", "hang"], input);
        assert_eq!(done.code, 124, "{}", done.stderr);
        assert!(done.stderr.starts_with("guesthouse-vm: the time was up"), "{}", done.stderr);
        assert!((Duration::from_millis(400)..Duration::from_secs(5)).contains(&done.took), "{:?}", done.took);
        // Without a CREDIT no more than the window may ever reach the guest.
        assert!(rig.guest.last_input().len() <= DEFAULT_INITIAL_WINDOW as usize);
    }
    rig.assert_broker_lives();
}

#[test]
fn an_older_guest_is_never_asked_for_what_it_does_not_know() {
    let rig = Rig::new(true);
    let source = rig.path("src");
    fs::create_dir(&source).unwrap();
    fs::write(source.join("f"), b"x").unwrap();
    let (source, back) = (source.to_str().unwrap().to_owned(), rig.path("back"));
    let remote = format!("{VM}:/tmp/dst");

    let exec = ["exec", VM, "--stdin", "--json", "--", "cat"];
    let put = ["cp", "-r", &source, &remote, "--json"];
    let get = ["cp", "-r", &remote, back.to_str().unwrap(), "--json"];
    for (words, message) in
        [(&exec[..], NO_STDIN_MESSAGE), (&put[..], NO_CP_DIR_MESSAGE), (&get[..], NO_CP_DIR_MESSAGE)]
    {
        let done = rig.call(words, Input::LeftOpen(b"input".to_vec()));
        assert_eq!(done.code, 125, "{words:?}");
        let said = done.json();
        assert_eq!((&said["error"], &said["message"]), (&json!("start_failed"), &json!(message)));
    }
    assert!(rig.guest.opens().is_empty(), "no OPEN may reach it");
    assert!(!back.exists());
    // It still does what it always did, which also shows that an OPEN would have been noticed.
    rig.assert_broker_lives();
    assert_eq!(rig.guest.opens().len(), 1);
}

fn make_tree(root: &Path) {
    let long = format!("{}/{}", "d".repeat(80), "e".repeat(80));
    for dir in ["empty", "a/b/c", "ordner/日本語", "ro", &long] {
        fs::create_dir_all(root.join(dir)).unwrap();
    }
    fs::write(root.join("big.bin"), binary(400_000)).unwrap();
    fs::write(root.join("zero"), b"").unwrap();
    fs::write(root.join("a/b/c/deep.txt"), b"deep").unwrap();
    fs::write(root.join("ordner/日本語/Übung.txt"), "grüße").unwrap();
    fs::write(root.join(&long).join("f".repeat(120)), b"long").unwrap();
    fs::write(root.join("ro/tool"), b"#!/bin/sh\n").unwrap();
    fs::set_permissions(root.join("ro/tool"), Permissions::from_mode(0o755)).unwrap();
    fs::set_permissions(root.join("ro"), Permissions::from_mode(0o555)).unwrap();
}

#[test]
fn a_folder_goes_in_and_comes_back_the_same() {
    let rig = Rig::new(false);
    let (source, back) = (rig.path("src"), rig.path("back"));
    make_tree(&source);
    let remote = format!("{VM}:/tmp/dst");
    let bytes: usize = tree(&source).values().filter_map(|(_, bytes)| bytes.as_ref().map(Vec::len)).sum();

    let put = ["cp", "-r", source.to_str().unwrap(), &remote, "--json"];
    let get = ["cp", "-r", &remote, back.to_str().unwrap(), "--json"];
    for (words, made) in [(put, rig.path("guest/tmp/dst")), (get, back.clone())] {
        let done = rig.call(&words, Input::Bytes(Vec::new()));
        assert_eq!(done.code, 0, "{} {}", String::from_utf8_lossy(&done.stdout), done.stderr);
        let said = done.json();
        assert_eq!((&said["files"], &said["bytes"]), (&json!(6), &json!(bytes)));
        assert!(said["error"].is_null());
        assert_same_tree(&source, &made);
    }

    // A folder that is there gets it inside, as with `cp`, and what is there by its name stays.
    fs::create_dir_all(rig.path("holder/dst")).unwrap();
    fs::write(rig.path("holder/dst/mine"), b"mine").unwrap();
    let again =
        rig.call(&["cp", "-r", &remote, rig.path("holder").to_str().unwrap(), "--json"], Input::Endless);
    assert_eq!((again.code, &again.json()["error"]), (125, &json!("start_failed")));
    assert_eq!(entries(&rig.path("holder/dst")).len(), 1);
    assert_eq!(entries(&rig.path("holder")).len(), 1);
    let left: Vec<String> = entries(rig.tmp.path()).into_iter().map(|(name, ..)| name).collect();
    assert_eq!(left, ["back", "guest", "holder", "home", "src"], "no staging folder stays");
    for made in [&source, &back, &rig.path("guest/tmp/dst")] {
        fs::set_permissions(made.join("ro"), Permissions::from_mode(0o755)).unwrap();
    }
}

#[test]
fn mcp_exec_takes_base64_input() {
    let rig = Rig::new(false);
    let exec = |input: Value| json!({ "op": "exec", "command": "cat", "stdin_base64": input });

    // The answer is text, so what reached the guest is what shows that each byte came through.
    for bytes in [binary(256 * 3), binary(131_072), Vec::new()] {
        let said = rig.ask_mcp(&exec(base64(&bytes).into()));
        assert_eq!((&said["ok"], &said["result"]["exit_code"]), (&json!(true), &json!(0)), "{said}");
        assert!(rig.guest.last_input() == bytes, "{} bytes", bytes.len());
        assert!(stdin_of(rig.guest.opens().last().unwrap()));
    }
    let said = rig.ask_mcp(&exec(base64("grüße\n".as_bytes()).into()));
    assert_eq!(said["result"]["stdout"], "grüße\n");

    let opened = rig.guest.opens().len();
    for (input, code) in [
        (json!("no base64!"), "invalid_argument"),
        (json!("Zg"), "invalid_argument"),
        (json!("Zm9v\n"), "invalid_argument"),
        (json!(5), "invalid_argument"),
        (json!(base64(&binary(131_073))), "size_limit_exceeded"),
    ] {
        let said = rig.ask_mcp(&exec(input));
        assert_eq!((&said["ok"], &said["code"]), (&json!(false), &json!(code)), "{said}");
    }
    assert_eq!(rig.guest.opens().len(), opened, "none of these may reach the guest");
}

#[test]
fn mcp_copies_folders_and_hidden_files_only_where_allowed() {
    let rig = Rig::new(false);
    let work = rig.path("work");
    fs::create_dir_all(work.join("sub/empty")).unwrap();
    fs::write(work.join("sub/data.bin"), binary(300_000)).unwrap();
    fs::write(work.join("top.txt"), b"top").unwrap();
    for (name, hidden) in [("plain", None), ("dots", Some("--hidden"))] {
        let mut words = vec!["mcp-folder", VM, "add", name, work.to_str().unwrap(), "read-write"];
        words.extend(hidden);
        let done = rig.call(&words, Input::Bytes(Vec::new()));
        assert_eq!(done.code, 0, "{}", done.stderr);
    }
    let copy = |op: &str, folder: &str, host: &str, guest: &str| {
        rig.ask_mcp(&json!({
            "op": op, "folder": folder, "host_path": host, "guest_path": guest, "recursive": true
        }))
    };

    let said = copy("cp_in", "plain", ".", "/in");
    assert_eq!((&said["ok"], &said["result"]["files"]), (&json!(true), &json!(2)), "{said}");
    assert_eq!(said["result"]["bytes"], 300_003);
    assert_same_tree(&work, &rig.path("guest/in"));
    let said = copy("cp_out", "plain", "out", "/in");
    assert_eq!((&said["ok"], &said["result"]["files"]), (&json!(true), &json!(2)), "{said}");
    assert_same_tree(&rig.path("guest/in"), &work.join("out"));
    let opened = rig.guest.opens().len();
    for host in [".", "out"] {
        let said = copy("cp_out", "plain", host, "/in");
        assert_eq!((&said["ok"], &said["code"]), (&json!(false), &json!("invalid_argument")), "{said}");
    }
    assert_eq!(rig.guest.opens().len(), opened);

    // The same folder with a hidden file in it, in each direction.
    fs::write(work.join("sub/.env"), b"k=v").unwrap();
    fs::write(rig.path("guest/in/.env"), b"k=v").unwrap();
    let before = tree(&work);
    for (op, host, guest) in [("cp_in", ".", "/refused"), ("cp_out", "new", "/in")] {
        let said = copy(op, "plain", host, guest);
        assert_eq!((&said["ok"], &said["code"]), (&json!(false), &json!("permission_denied")), "{said}");
    }
    assert!(tree(&work) == before, "a refused copy leaves nothing in the folder");
    let said = copy("cp_in", "dots", ".", "/dots");
    assert_eq!(said["ok"], true, "{said}");
    assert_same_tree(&work, &rig.path("guest/dots"));
    let said = copy("cp_out", "dots", "new", "/in");
    assert_eq!((&said["ok"], &said["result"]["files"]), (&json!(true), &json!(3)), "{said}");
    assert_same_tree(&rig.path("guest/in"), &work.join("new"));
}

#[test]
fn sigint_during_saturated_folder_upload_delivers_cancel_through_jailed_broker() {
    let rig = Rig::new(false);
    let src = rig.path("big-upload");
    fs::create_dir_all(&src).unwrap();
    fs::write(src.join("blob.bin"), binary(1_500_000)).unwrap();

    let mut child = Command::new(env!("CARGO_BIN_EXE_guesthouse-vm"))
        .args(["cp", "-r", "--json", src.to_str().unwrap(), &format!("{VM}:/cancel-me")])
        .env_clear()
        .env("HOME", rig.path("home"))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let (stdout, stderr) = (read_all(child.stdout.take()), read_all(child.stderr.take()));

    // Wait until the guest has received initial-window DATA on /cancel-me and the stream saturates.
    let deadline = Instant::now() + Duration::from_secs(5);
    while rig.guest.opens().is_empty() || rig.guest.last_input().len() < DEFAULT_INITIAL_WINDOW as usize {
        assert!(Instant::now() < deadline, "upload never saturated guest window");
        thread::sleep(Duration::from_millis(15));
    }
    thread::sleep(Duration::from_millis(100));

    let started = Instant::now();
    // SAFETY: `child.id()` is our live child process; SIGINT triggers graceful copy cancellation.
    assert_eq!(unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGINT) }, 0);

    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        assert!(started.elapsed() < Duration::from_secs(5), "cancelled cp -r hung after SIGINT");
        thread::sleep(Duration::from_millis(15));
    };
    let out = String::from_utf8(stdout.join().unwrap()).unwrap();
    let err = String::from_utf8(stderr.join().unwrap()).unwrap();
    assert_eq!(status.code(), Some(130), "out={out} err={err}");
    let json: Value = serde_json::from_str(out.trim()).unwrap();
    assert_eq!(json["error"], "cancelled", "{json}");
    assert_eq!(json["message"], "the copy was cancelled", "{json}");
}
