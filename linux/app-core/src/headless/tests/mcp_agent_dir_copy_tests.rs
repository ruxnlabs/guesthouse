//! Recursive directory copy tests for `guesthouse-vm mcp-agent` (`CopyAsk.recursive = true`).
//!
//! Covers folder mode allowlists, `host_path: "."` semantics, hidden-entry enforcement across the
//! full tree, symlink/overwrite/traversal refusal, byte and 10,000-entry caps, `cp_dir` feature
//! negotiation, retry permission re-checks, and cancellation/timeout cleanup.

use super::mcp_agent_tests::{ask_until_up, code, machine, result};
use super::*;
use crate::guest_exec::{ConnectError, GuestConnector, GuestPathStyle, GuestStream, WireMode};
use crate::headless::mcp_agent::serve;
use crate::machine::{McpFolder, McpFolderMode};
use guesthouse_guest_exec::frame::CONNECTION_STREAM;
use guesthouse_guest_exec::pax::{
    MCP_CP_DIR_MAX_ENTRIES, PaxEntryHandler, PaxError, PaxLimits, PaxUnpacker, PaxWriter, TAR_BLOCK_SIZE,
    encode_entry_headers,
};
use guesthouse_guest_exec::v2::{
    CLIENT_STREAM_ID, DEFAULT_INITIAL_WINDOW, FEATURE_CP_DIR, HelloV2, V2FrameDecoder, decode_open_v2,
    encode_cp_result_v2,
};
use guesthouse_guest_exec::{
    CpFailureKind, CpResultPayload, ExecError, Frame, FrameType, OpenKind, encode_frame,
};
use rustix::fs::{CWD, FileType, Mode, mknodat};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::io::{BufReader, Read};
use std::os::unix::fs::symlink;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::Duration;

const MIB: usize = 1024 * 1024;

struct DirPeer {
    stream: UnixStream,
    decoder: V2FrameDecoder,
    held: Vec<u8>,
}

impl DirPeer {
    fn new(stream: UnixStream) -> Self {
        Self { stream, decoder: V2FrameDecoder::new(), held: Vec::new() }
    }

    fn next(&mut self) -> Option<Frame> {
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

    fn send(&mut self, kind: FrameType, payload: &[u8]) -> bool {
        self.stream.write_all(&encode_frame(kind, CLIENT_STREAM_ID, payload).unwrap()).is_ok()
    }

    fn send_result(&mut self, payload: CpResultPayload) {
        self.send(FrameType::Result, &encode_cp_result_v2(&payload).unwrap());
    }

    fn wait_for_cancel(&mut self) -> bool {
        while let Some(frame) = self.next() {
            if frame.kind == FrameType::Cancel {
                return true;
            }
        }
        false
    }

    fn recv_all_data(&mut self) -> Option<Vec<u8>> {
        let mut out = Vec::new();
        loop {
            let frame = self.next()?;
            match frame.kind {
                FrameType::Data if frame.payload.is_empty() => return Some(out),
                FrameType::Data => out.extend_from_slice(&frame.payload),
                FrameType::Cancel => return None,
                _ => return None,
            }
        }
    }
}

type DirScript = Arc<dyn Fn(&mut DirPeer, OpenKind) + Send + Sync>;

#[derive(Clone)]
struct DirGuest {
    script: DirScript,
    features: Option<&'static [&'static str]>,
    wire_mode: WireMode,
    retry_unreachable: bool,
    connections: Arc<AtomicUsize>,
    opens: Arc<AtomicUsize>,
}

impl DirGuest {
    fn new(script: impl Fn(&mut DirPeer, OpenKind) + Send + Sync + 'static) -> Self {
        Self {
            script: Arc::new(script),
            features: Some(&["exec", "cp", FEATURE_CP_DIR]),
            wire_mode: WireMode::V2Broker,
            retry_unreachable: false,
            connections: Arc::default(),
            opens: Arc::default(),
        }
    }

    fn never() -> Self {
        Self::new(|_, open| panic!("the guest should not have been contacted: {open:?}"))
    }

    fn without_cp_dir() -> Self {
        Self { features: Some(&["exec", "cp"]), ..Self::never() }
    }

    fn old_broker() -> Self {
        Self { features: None, ..Self::never() }
    }

    fn v1_transport() -> Self {
        Self { wire_mode: WireMode::V1Direct, ..Self::never() }
    }

    fn talk(&self, stream: UnixStream) {
        let mut peer = DirPeer::new(stream);
        let Some(mut first) = peer.next() else { return };
        if first.kind == FrameType::Hello {
            assert_eq!(first.stream_id, CONNECTION_STREAM);
            let Some(features) = self.features else { return };
            let hello = HelloV2 {
                features: features.iter().map(|s| (*s).to_owned()).collect(),
                ..HelloV2::new(32, DEFAULT_INITIAL_WINDOW)
            };
            let raw = encode_frame(FrameType::Hello, CONNECTION_STREAM, &hello.encode().unwrap()).unwrap();
            if peer.stream.write_all(&raw).is_err() {
                return;
            }
            let Some(next) = peer.next() else { return };
            first = next;
        }
        assert_eq!(first.kind, FrameType::Open);
        self.opens.fetch_add(1, Ordering::AcqRel);
        let open = decode_open_v2(&first.payload).unwrap();
        (self.script)(&mut peer, open);
    }
}

impl GuestConnector for DirGuest {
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
        self.wire_mode
    }

    fn may_come(&self, error: ExecError) -> bool {
        self.retry_unreachable && error == ExecError::AgentUnreachable
    }

    fn may_ask_again(&self, _since: Duration) -> bool {
        self.retry_unreachable
    }
}

fn ask_dir(context: &Context, request: &Value, guest: &DirGuest) -> Value {
    let (mut ours, theirs) = UnixStream::pair().unwrap();
    let line = format!("{request}\n").into_bytes();
    let writer = thread::spawn(move || {
        let _ = ours.write_all(&line);
        ours
    });
    let mut out = Vec::new();
    let connect = |_, _| -> Box<dyn GuestConnector> { Box::new(guest.clone()) };
    serve(context, "work", BufReader::new(theirs), &mut out, &Arc::default(), &connect).unwrap();
    drop(writer.join().unwrap());
    let text = String::from_utf8(out).unwrap();
    assert!(text.ends_with('\n') && text.matches('\n').count() == 1, "one line: {text:?}");
    let root = context.paths.home.parent().unwrap().display().to_string();
    assert!(!text.contains(&root), "host path leaked in response: {text}");
    serde_json::from_str(&text).unwrap()
}

struct DirPc {
    context: Context,
    folder: PathBuf,
    outside: PathBuf,
    _scratch: Scratch,
}

fn dir_pc(mode: McpFolderMode, hidden: bool) -> DirPc {
    let scratch = Scratch::new();
    let (folder, outside) = (scratch.path("home/files"), scratch.path("home/outside"));
    fs::create_dir_all(folder.join("sub/empty")).unwrap();
    fs::create_dir_all(outside.join("sub")).unwrap();
    fs::write(folder.join("root.txt"), "root-data").unwrap();
    fs::write(folder.join("sub/a.txt"), "alpha").unwrap();
    fs::write(outside.join("secret"), "secret").unwrap();
    let context = machine(&scratch, |machine| {
        machine.mcp_folders =
            vec![McpFolder { name: "files".into(), path: folder.display().to_string(), mode, hidden }];
        machine.mcp_cp_max_mib = Some(1);
    });
    DirPc { context, folder, outside, _scratch: scratch }
}

fn dir_req(op: &str, host_path: &str, guest_path: &str) -> Value {
    json!({
        "op": op,
        "folder": "files",
        "host_path": host_path,
        "guest_path": guest_path,
        "recursive": true,
    })
}

#[derive(Default)]
struct MemTree {
    dirs: Vec<String>,
    files: BTreeMap<String, Vec<u8>>,
    cur: Option<String>,
}

impl PaxEntryHandler for MemTree {
    fn on_dir(&mut self, components: &[&str], _mode: u32) -> std::result::Result<(), PaxError> {
        self.dirs.push(components.join("/"));
        Ok(())
    }

    fn begin_file(
        &mut self,
        components: &[&str],
        _size: u64,
        _mode: u32,
    ) -> std::result::Result<(), PaxError> {
        let path = components.join("/");
        self.files.insert(path.clone(), Vec::new());
        self.cur = Some(path);
        Ok(())
    }

    fn write_file_chunk(&mut self, data: &[u8]) -> std::result::Result<(), PaxError> {
        let name = self.cur.as_ref().expect("active file");
        self.files.get_mut(name).unwrap().extend_from_slice(data);
        Ok(())
    }

    fn end_file(&mut self) -> std::result::Result<(), PaxError> {
        self.cur = None;
        Ok(())
    }
}

fn archive_of(dirs: &[&str], files: &[(&str, &[u8])]) -> Vec<u8> {
    let mut writer = PaxWriter::new(Vec::new(), PaxLimits { allow_hidden: true, ..PaxLimits::default() });
    for dir in dirs {
        writer.write_dir(dir, 0o755).unwrap();
    }
    for (path, body) in files {
        writer.begin_file(path, body.len() as u64, 0o644).unwrap();
        if !body.is_empty() {
            writer.write_file_chunk(body).unwrap();
        }
        writer.end_file().unwrap();
    }
    let (bytes, _) = writer.finish().unwrap();
    bytes
}

fn dir_taker() -> (DirGuest, mpsc::Receiver<(String, MemTree)>) {
    let (tx, rx) = mpsc::channel();
    let guest = DirGuest::new(move |peer, open| {
        let OpenKind::CpPut(put) = open else { panic!("expected CpPut, got {open:?}") };
        assert!(put.recursive);
        let Some(tar) = peer.recv_all_data() else {
            peer.send_result(CpResultPayload {
                error: Some(ExecError::Cancelled),
                message: Some("cancelled".into()),
                ..Default::default()
            });
            return;
        };
        let mut unpacker =
            PaxUnpacker::new(MemTree::default(), PaxLimits { allow_hidden: true, ..PaxLimits::default() });
        unpacker.feed(&tar).unwrap();
        let (tree, stats) = unpacker.finish().unwrap();
        peer.send_result(CpResultPayload { files: stats.files, bytes: stats.bytes, ..Default::default() });
        let _ = tx.send((put.path, tree));
    });
    (guest, rx)
}

fn dir_giver(tar: Vec<u8>, files: u64, bytes: u64) -> DirGuest {
    DirGuest::new(move |peer, open| {
        let OpenKind::CpGet(get) = open else { panic!("expected CpGet, got {open:?}") };
        assert!(get.recursive);
        for chunk in tar.chunks(32 * 1024) {
            if !peer.send(FrameType::Data, chunk) {
                return;
            }
        }
        if peer.send(FrameType::Data, b"") {
            peer.send_result(CpResultPayload { files, bytes, ..Default::default() });
        }
    })
}

#[test]
fn mcp_dir_copy_round_trips_respects_modes_empty_dirs_and_long_names() {
    use McpFolderMode::{Read, ReadWrite, Write};
    let long_seg = "x".repeat(120);
    let deep_name = format!("{long_seg}/{long_seg}/{}", "y".repeat(60));
    assert!(deep_name.len() > 260);

    for (mode, may_read, may_write) in [(Read, true, false), (Write, false, true), (ReadWrite, true, true)] {
        let pc = dir_pc(mode, false);
        if may_read {
            // Copy named subdirectory with trailing slash on guest_path -> appends basename.
            let (guest, rx) = dir_taker();
            let ans = ask_dir(&pc.context, &dir_req("cp_in", "sub", "/guest/"), &guest);
            assert_eq!(result(&ans), &json!({"bytes": 5, "error": null, "files": 1}));
            let (dst, tree) = rx.recv().unwrap();
            assert_eq!(dst, "/guest/sub");
            assert_eq!(tree.dirs, vec!["empty"]);
            assert_eq!(tree.files.get("a.txt").map(Vec::as_slice), Some(&b"alpha"[..]));

            // Copy folder root via host_path "." into a concrete guest_path.
            let (guest, rx) = dir_taker();
            let ans = ask_dir(&pc.context, &dir_req("cp_in", ".", "/guest/proj"), &guest);
            assert_eq!(result(&ans), &json!({"bytes": 14, "error": null, "files": 2}));
            let (dst, tree) = rx.recv().unwrap();
            assert_eq!(dst, "/guest/proj");
            assert_eq!(tree.files.get("root.txt").map(Vec::as_slice), Some(&b"root-data"[..]));
            assert_eq!(tree.files.get("sub/a.txt").map(Vec::as_slice), Some(&b"alpha"[..]));

            // Empty directory reports files: 0, bytes: 0, error: null.
            let (guest, rx) = dir_taker();
            let ans = ask_dir(&pc.context, &dir_req("cp_in", "sub/empty", "/guest/empty"), &guest);
            assert_eq!(result(&ans), &json!({"bytes": 0, "error": null, "files": 0}));
            let (_, tree) = rx.recv().unwrap();
            assert!(tree.dirs.is_empty() && tree.files.is_empty());
        } else {
            let ans = ask_dir(&pc.context, &dir_req("cp_in", ".", "/guest/proj"), &DirGuest::never());
            assert_eq!(code(&ans), "permission_denied");
        }

        if may_write {
            // Download nested tree including empty directory and >260-byte PAX path.
            let tar = archive_of(
                &["nested", "nested/empty", &long_seg, &format!("{long_seg}/{long_seg}")],
                &[("nested/f.txt", b"hello"), (&deep_name, b"long-payload")],
            );
            let ans = ask_dir(&pc.context, &dir_req("cp_out", "out-1", "/guest/src"), &dir_giver(tar, 2, 17));
            assert_eq!(result(&ans), &json!({"bytes": 17, "error": null, "files": 2}));
            assert_eq!(fs::read(pc.folder.join("out-1/nested/f.txt")).unwrap(), b"hello");
            assert!(pc.folder.join("out-1/nested/empty").is_dir());
            assert_eq!(fs::read(pc.folder.join("out-1").join(&deep_name)).unwrap(), b"long-payload");

            // Empty archive from guest succeeds with files: 0, bytes: 0.
            let empty_tar = archive_of(&[], &[]);
            let ans = ask_dir(
                &pc.context,
                &dir_req("cp_out", "out-empty", "/guest/empty"),
                &dir_giver(empty_tar, 0, 0),
            );
            assert_eq!(result(&ans), &json!({"bytes": 0, "error": null, "files": 0}));
            assert!(pc.folder.join("out-empty").is_dir());
        } else {
            let ans = ask_dir(&pc.context, &dir_req("cp_out", "out-1", "/guest/src"), &DirGuest::never());
            assert_eq!(code(&ans), "permission_denied");
        }
    }
}

#[test]
fn mcp_dir_copy_enforces_dot_rules_overwrites_links_and_invalid_fields() {
    let pc = dir_pc(McpFolderMode::ReadWrite, false);
    symlink(pc.outside.join("secret"), pc.folder.join("link-file")).unwrap();
    symlink(&pc.outside, pc.folder.join("link-dir")).unwrap();
    symlink("sub", pc.folder.join("near-dir")).unwrap();
    mknodat(CWD, pc.folder.join("pipe"), FileType::Fifo, Mode::from_raw_mode(0o600), 0).unwrap();

    // host_path "." is rejected on cp_out recursive, and on cp_in with trailing slash on guest_path.
    assert_eq!(
        code(&ask_dir(&pc.context, &dir_req("cp_out", ".", "/guest/src"), &DirGuest::never())),
        "invalid_argument"
    );
    assert_eq!(
        code(&ask_dir(&pc.context, &dir_req("cp_in", ".", "/guest/"), &DirGuest::never())),
        "invalid_argument"
    );
    assert_eq!(
        code(&ask_dir(&pc.context, &dir_req("cp_in", ".", r"C:\guest\"), &DirGuest::never())),
        "invalid_argument"
    );

    // Non-bool recursive is rejected cleanly.
    for bad in [json!("true"), json!(1), json!([])] {
        let mut req = dir_req("cp_in", "sub", "/guest/sub");
        req["recursive"] = bad;
        assert_eq!(code(&ask_dir(&pc.context, &req, &DirGuest::never())), "invalid_argument");
    }

    // cp_in refuses non-directories (regular file, FIFO) with invalid_argument, missing with not_found.
    for path in ["root.txt", "pipe", "", "./sub", "sub/", "sub//empty", "a\\b", "a\0b"] {
        assert_eq!(
            code(&ask_dir(&pc.context, &dir_req("cp_in", path, "/guest/dst"), &DirGuest::never())),
            "invalid_argument",
            "cp_in {path:?}"
        );
    }
    for path in ["missing", "root.txt/child"] {
        assert_eq!(
            code(&ask_dir(&pc.context, &dir_req("cp_in", path, "/guest/dst"), &DirGuest::never())),
            "not_found",
            "cp_in {path:?}"
        );
    }

    // cp_out refuses overwriting existing dir, regular file, or FIFO (invalid_argument), missing parent (not_found).
    for path in ["sub", "root.txt", "pipe", "./out", "out/"] {
        assert_eq!(
            code(&ask_dir(&pc.context, &dir_req("cp_out", path, "/guest/src"), &DirGuest::never())),
            "invalid_argument",
            "cp_out {path:?}"
        );
    }
    assert_eq!(
        code(&ask_dir(
            &pc.context,
            &dir_req("cp_out", "missing-parent/out", "/guest/src"),
            &DirGuest::never()
        )),
        "not_found"
    );
    assert!(!pc.folder.join("missing-parent").exists());

    // Symlinks and path traversal are permission_denied in both directions.
    for path in ["link-dir", "link-file", "near-dir", "link-dir/sub", "../outside", "/etc", "C:foo"] {
        for op in ["cp_in", "cp_out"] {
            assert_eq!(
                code(&ask_dir(&pc.context, &dir_req(op, path, "/guest/x"), &DirGuest::never())),
                "permission_denied",
                "{op} {path:?}"
            );
        }
    }

    // Symlink nested inside host source directory is refused during recursive cp_in with permission_denied.
    fs::create_dir_all(pc.folder.join("with-link")).unwrap();
    symlink(pc.outside.join("secret"), pc.folder.join("with-link/escape")).unwrap();
    let (guest, _rx) = dir_taker();
    let ans = ask_dir(&pc.context, &dir_req("cp_in", "with-link", "/guest/dst"), &guest);
    assert_eq!(code(&ans), "permission_denied");
    assert!(!ans["message"].as_str().unwrap().contains('/'));
}

#[test]
fn mcp_dir_copy_enforces_hidden_policy_across_entire_tree() {
    let pc = dir_pc(McpFolderMode::ReadWrite, false);
    fs::create_dir_all(pc.folder.join(".git")).unwrap();
    fs::write(pc.folder.join(".git/config"), "[core]\n").unwrap();
    fs::write(pc.folder.join("sub/.secret"), "nope").unwrap();

    // Direct hidden host_path is refused before connecting.
    for op in ["cp_in", "cp_out"] {
        let ans = ask_dir(&pc.context, &dir_req(op, ".git", "/guest/x"), &DirGuest::never());
        assert_eq!(code(&ans), "permission_denied");
        let msg = ans["message"].as_str().unwrap();
        assert!(!msg.contains("files") && !msg.contains('/'), "{msg}");
    }

    // Hidden file nested inside "sub" or "." is refused during recursive cp_in.
    let (guest, _rx) = dir_taker();
    let ans = ask_dir(&pc.context, &dir_req("cp_in", "sub", "/guest/sub"), &guest);
    assert_eq!(code(&ans), "permission_denied");
    assert!(!ans["message"].as_str().unwrap().contains('/'));

    let (guest, _rx) = dir_taker();
    let ans = ask_dir(&pc.context, &dir_req("cp_in", ".", "/guest/root"), &guest);
    assert_eq!(code(&ans), "permission_denied");

    // Hidden entry sent inside guest archive is refused on recursive cp_out, leaving no staging dir.
    let tar_hidden = archive_of(&[".git"], &[(".git/hooks", b"evil")]);
    let ans =
        ask_dir(&pc.context, &dir_req("cp_out", "from-guest", "/guest/src"), &dir_giver(tar_hidden, 1, 4));
    assert_eq!(code(&ans), "permission_denied");
    assert!(!pc.folder.join("from-guest").exists());
    assert!(
        crate::machine::sorted_names(&pc.folder).iter().all(|n| !n.starts_with(".gh-cp-")),
        "no staging dir left"
    );

    // With hidden: true on the folder, hidden files/dirs round-trip in both directions.
    let allowed = dir_pc(McpFolderMode::ReadWrite, true);
    fs::create_dir_all(allowed.folder.join(".git")).unwrap();
    fs::write(allowed.folder.join(".git/config"), "[core]\n").unwrap();
    let (guest, rx) = dir_taker();
    let ans = ask_dir(&allowed.context, &dir_req("cp_in", ".", "/guest/repo"), &guest);
    assert_eq!(result(&ans)["error"], Value::Null);
    let (_, tree) = rx.recv().unwrap();
    assert_eq!(tree.files.get(".git/config").map(Vec::as_slice), Some(&b"[core]\n"[..]));

    let tar_ok = archive_of(&[".envdir"], &[(".envdir/.env", b"K=V")]);
    let ans =
        ask_dir(&allowed.context, &dir_req("cp_out", "got-hidden", "/guest/src"), &dir_giver(tar_ok, 1, 3));
    assert_eq!(result(&ans), &json!({"bytes": 3, "error": null, "files": 1}));
    assert_eq!(fs::read(allowed.folder.join("got-hidden/.envdir/.env")).unwrap(), b"K=V");
}

#[test]
fn mcp_dir_copy_enforces_byte_limit_and_entry_limit_without_leaving_staging() {
    let pc = dir_pc(McpFolderMode::ReadWrite, false);

    // 1. cp_in exceeding 1 MiB byte limit -> size_limit_exceeded.
    fs::create_dir_all(pc.folder.join("bigdir")).unwrap();
    fs::write(pc.folder.join("bigdir/a.bin"), vec![b'a'; 700 * 1024]).unwrap();
    fs::write(pc.folder.join("bigdir/b.bin"), vec![b'b'; 500 * 1024]).unwrap();
    let (guest, _rx) = dir_taker();
    let ans = ask_dir(&pc.context, &dir_req("cp_in", "bigdir", "/guest/big"), &guest);
    assert_eq!(code(&ans), "size_limit_exceeded");
    assert!(ans["message"].as_str().unwrap().contains("1 MiB"), "{ans}");

    // 2. cp_out exceeding 1 MiB byte limit from a guest -> size_limit_exceeded + zero staging dirs.
    let big_body = vec![b'z'; MIB + 1];
    let big_tar = archive_of(&[], &[("huge.bin", &big_body)]);
    let ans = ask_dir(
        &pc.context,
        &dir_req("cp_out", "too-big-out", "/guest/big"),
        &dir_giver(big_tar, 1, (MIB + 1) as u64),
    );
    assert_eq!(code(&ans), "size_limit_exceeded");
    assert!(!pc.folder.join("too-big-out").exists());
    assert!(crate::machine::sorted_names(&pc.folder).iter().all(|n| !n.starts_with(".gh-cp-")));

    // 3. cp_out exceeding MCP_CP_DIR_MAX_ENTRIES (10,000) empty files -> size_limit_exceeded.
    let many_guest = DirGuest::new(move |peer, _| {
        let mut buf = Vec::with_capacity(64 * 1024);
        for i in 0..=MCP_CP_DIR_MAX_ENTRIES {
            let name = format!("f{i:05}");
            buf.extend_from_slice(&encode_entry_headers(&name, false, 0, 0o644, false).unwrap());
            if buf.len() >= 32 * 1024 {
                if !peer.send(FrameType::Data, &buf) {
                    return;
                }
                buf.clear();
            }
        }
        buf.extend_from_slice(&[0u8; TAR_BLOCK_SIZE * 2]);
        if !peer.send(FrameType::Data, &buf) {
            return;
        }
        if peer.send(FrameType::Data, b"") {
            peer.send_result(CpResultPayload {
                files: MCP_CP_DIR_MAX_ENTRIES + 1,
                bytes: 0,
                ..Default::default()
            });
        }
    });
    let ans = ask_dir(&pc.context, &dir_req("cp_out", "too-many", "/guest/many"), &many_guest);
    assert_eq!(code(&ans), "size_limit_exceeded");
    assert!(ans["message"].as_str().unwrap().contains("10000"), "{ans}");
    assert!(!pc.folder.join("too-many").exists());
    assert!(crate::machine::sorted_names(&pc.folder).iter().all(|n| !n.starts_with(".gh-cp-")));
}

#[test]
fn mcp_dir_copy_refuses_older_guest_broker_and_v1_cleanly_without_sending_open() {
    let pc = dir_pc(McpFolderMode::ReadWrite, false);
    for (label, guest) in [
        ("older-guest", DirGuest::without_cp_dir()),
        ("older-broker", DirGuest::old_broker()),
        ("v1", DirGuest::v1_transport()),
    ] {
        for (op, host_path) in [("cp_in", "sub"), ("cp_out", "new-dir")] {
            let ans = ask_dir(&pc.context, &dir_req(op, host_path, "/guest/x"), &guest);
            let res = result(&ans);
            assert_eq!(res["error"], "start_failed", "{label} {op}: {ans}");
            assert_eq!(res["files"], 0, "{label} {op}: {ans}");
            assert_eq!(res["bytes"], 0, "{label} {op}: {ans}");
            assert!(!res["message"].as_str().unwrap().is_empty(), "{label} {op}: {ans}");
            assert_eq!(guest.opens.load(Ordering::Acquire), 0, "{label} {op} must not send OPEN");
        }
    }
    assert!(!pc.folder.join("new-dir").exists());
}

#[test]
fn mcp_dir_copy_timeout_and_revoked_folder_permission_on_retry() {
    let pc = dir_pc(McpFolderMode::ReadWrite, false);

    // Timeout on recursive cp_out cancels cleanly and leaves no staging dir.
    let (tx, rx) = mpsc::channel();
    let slow = DirGuest::new(move |peer, _| {
        let _ = tx.send(peer.wait_for_cancel());
    });
    let mut req = dir_req("cp_out", "timed-out", "/guest/slow");
    let (ans, late) = ask_until_up(&mut req, |req| ask_dir(&pc.context, req, &slow));
    assert!(late < Duration::from_secs(3), "{late:?}");
    assert!(rx.recv_timeout(Duration::from_secs(10)).unwrap());
    let res = result(&ans);
    assert_eq!(res["error"], "timeout");
    assert!(res["message"].as_str().unwrap().starts_with("The time was up."));
    assert!(!pc.folder.join("timed-out").exists());
    assert!(crate::machine::sorted_names(&pc.folder).iter().all(|n| !n.starts_with(".gh-cp-")));

    // Revoking folder permission before retry stops with permission_denied.
    let req = dir_req("cp_in", "sub", "/guest/sub");
    let context_for_revoke = pc.context.clone();
    let revoked = Arc::new(AtomicBool::new(false));
    let revoked_flag = revoked.clone();
    let mut guest = DirGuest::new(move |peer, open| {
        assert!(matches!(open, OpenKind::CpPut(put) if put.recursive));
        if !revoked_flag.swap(true, Ordering::AcqRel) {
            let mut m = crate::machine::load(&context_for_revoke, "work").unwrap();
            m.mcp_folders.clear();
            m.save(&context_for_revoke).unwrap();
            peer.send_result(CpResultPayload {
                error: Some(ExecError::AgentUnreachable),
                message: Some("agent restarting".into()),
                ..Default::default()
            });
            return;
        }
        panic!("must not reach guest after folder permission was revoked");
    });
    guest.retry_unreachable = true;
    let ans = ask_dir(&pc.context, &req, &guest);
    assert_eq!(code(&ans), "permission_denied");
}

#[test]
fn mcp_single_file_copy_remains_unchanged_with_recursive_false_or_omitted() {
    let pc = dir_pc(McpFolderMode::ReadWrite, false);
    for req in [
        json!({"op": "cp_in", "folder": "files", "host_path": "root.txt", "guest_path": "/guest/root.txt"}),
        json!({"op": "cp_in", "folder": "files", "host_path": "root.txt", "guest_path": "/guest/root.txt", "recursive": false}),
    ] {
        let guest = DirGuest::new(|peer, open| {
            let OpenKind::CpPut(put) = open else { panic!("{open:?}") };
            assert!(!put.recursive);
            let data = peer.recv_all_data().unwrap();
            assert_eq!(data, b"root-data");
            peer.send_result(CpResultPayload { files: 1, bytes: data.len() as u64, ..Default::default() });
        });
        let ans = ask_dir(&pc.context, &req, &guest);
        assert_eq!(result(&ans), &json!({"bytes": 9, "error": null, "files": 1}));
    }
    // Single-file cp_in still rejects host_path ".".
    let req = json!({"op": "cp_in", "folder": "files", "host_path": ".", "guest_path": "/guest/root", "recursive": false});
    assert_eq!(code(&ask_dir(&pc.context, &req, &DirGuest::never())), "invalid_argument");
}

#[test]
fn mcp_dir_copy_counts_implicit_parents_toward_entry_cap_and_maps_policy_violations_to_permission_denied() {
    let pc = dir_pc(McpFolderMode::ReadWrite, false);

    // 1. H1: 5,001 files with distinct implicit parent directories = 10,002 entries -> size_limit_exceeded.
    let implicit_many = DirGuest::new(move |peer, _| {
        let mut buf = Vec::with_capacity(64 * 1024);
        for i in 0..5_001u64 {
            let name = format!("p{i:04}/f");
            buf.extend_from_slice(&encode_entry_headers(&name, false, 0, 0o644, false).unwrap());
            if buf.len() >= 32 * 1024 {
                if !peer.send(FrameType::Data, &buf) {
                    return;
                }
                buf.clear();
            }
        }
        buf.extend_from_slice(&[0u8; TAR_BLOCK_SIZE * 2]);
        if !peer.send(FrameType::Data, &buf) {
            return;
        }
        if peer.send(FrameType::Data, b"") {
            peer.send_result(CpResultPayload { files: 5_001, bytes: 0, ..Default::default() });
        }
    });
    let ans = ask_dir(&pc.context, &dir_req("cp_out", "implicit-many", "/guest/src"), &implicit_many);
    assert_eq!(code(&ans), "size_limit_exceeded");
    assert!(ans["message"].as_str().unwrap().contains("10000"), "{ans}");
    assert!(!pc.folder.join("implicit-many").exists());
    assert!(crate::machine::sorted_names(&pc.folder).iter().all(|n| !n.starts_with(".gh-cp-")));

    // 2. M4 (cp_in): nested FIFO inside source directory -> permission_denied (no host paths).
    fs::create_dir_all(pc.folder.join("with-fifo")).unwrap();
    mknodat(CWD, pc.folder.join("with-fifo/pipe"), FileType::Fifo, Mode::from_raw_mode(0o600), 0).unwrap();
    let (guest, _rx) = dir_taker();
    let ans = ask_dir(&pc.context, &dir_req("cp_in", "with-fifo", "/guest/fifo"), &guest);
    assert_eq!(code(&ans), "permission_denied");
    assert!(!ans["message"].as_str().unwrap().contains('/'));

    // 3. M4 (cp_out): archive containing a symlink entry -> permission_denied, zero staging dirs.
    let mut symlink_block = [0u8; TAR_BLOCK_SIZE];
    symlink_block[..4].copy_from_slice(b"link");
    symlink_block[100..108].copy_from_slice(b"0000777\0");
    symlink_block[108..116].copy_from_slice(b"0000000\0");
    symlink_block[116..124].copy_from_slice(b"0000000\0");
    symlink_block[124..136].copy_from_slice(b"00000000000\0");
    symlink_block[136..148].copy_from_slice(b"00000000000\0");
    symlink_block[148..156].fill(b' ');
    symlink_block[156] = b'2'; // SYMTYPE
    symlink_block[157..168].copy_from_slice(b"/etc/passwd");
    symlink_block[257..263].copy_from_slice(b"ustar\0");
    symlink_block[263..265].copy_from_slice(b"00");
    let csum: u32 = symlink_block.iter().map(|&b| u32::from(b)).sum();
    symlink_block[148..156].copy_from_slice(format!("{csum:06o}\0 ").as_bytes());
    let mut evil_tar = symlink_block.to_vec();
    evil_tar.extend_from_slice(&[0u8; TAR_BLOCK_SIZE * 2]);
    let ans = ask_dir(&pc.context, &dir_req("cp_out", "evil-link", "/guest/src"), &dir_giver(evil_tar, 0, 0));
    assert_eq!(code(&ans), "permission_denied");
    assert!(!pc.folder.join("evil-link").exists());
    assert!(crate::machine::sorted_names(&pc.folder).iter().all(|n| !n.starts_with(".gh-cp-")));

    // 4. M4 (cp_out): archive containing an escaping `../escape` path -> permission_denied.
    let mut esc_block = [0u8; TAR_BLOCK_SIZE];
    esc_block[..9].copy_from_slice(b"../escape");
    esc_block[100..108].copy_from_slice(b"0000644\0");
    esc_block[108..116].copy_from_slice(b"0000000\0");
    esc_block[116..124].copy_from_slice(b"0000000\0");
    esc_block[124..136].copy_from_slice(b"00000000000\0");
    esc_block[136..148].copy_from_slice(b"00000000000\0");
    esc_block[148..156].fill(b' ');
    esc_block[156] = b'0';
    esc_block[257..263].copy_from_slice(b"ustar\0");
    esc_block[263..265].copy_from_slice(b"00");
    let csum: u32 = esc_block.iter().map(|&b| u32::from(b)).sum();
    esc_block[148..156].copy_from_slice(format!("{csum:06o}\0 ").as_bytes());
    let mut esc_tar = esc_block.to_vec();
    esc_tar.extend_from_slice(&[0u8; TAR_BLOCK_SIZE * 2]);
    let ans =
        ask_dir(&pc.context, &dir_req("cp_out", "evil-escape", "/guest/src"), &dir_giver(esc_tar, 1, 0));
    assert_eq!(code(&ans), "permission_denied");
    assert!(!pc.folder.join("evil-escape").exists());
    assert!(crate::machine::sorted_names(&pc.folder).iter().all(|n| !n.starts_with(".gh-cp-")));
}

#[test]
fn mcp_dir_copy_refuses_retry_after_byte_limit_lowered_and_waits_for_v2_on_starting_vm() {
    // 1. M3: Lowering mcp_cp_max_mib between retries refuses the retry with permission_denied.
    let pc = dir_pc(McpFolderMode::ReadWrite, false);
    {
        let mut m = crate::machine::load(&pc.context, "work").unwrap();
        m.mcp_cp_max_mib = Some(64);
        m.save(&pc.context).unwrap();
    }
    let ctx_for_lower = pc.context.clone();
    let lowered = Arc::new(AtomicBool::new(false));
    let lowered_flag = lowered.clone();
    let mut guest = DirGuest::new(move |peer, open| {
        assert!(matches!(open, OpenKind::CpPut(put) if put.recursive));
        if !lowered_flag.swap(true, Ordering::AcqRel) {
            let mut m = crate::machine::load(&ctx_for_lower, "work").unwrap();
            m.mcp_cp_max_mib = Some(1);
            m.save(&ctx_for_lower).unwrap();
            peer.send_result(CpResultPayload {
                error: Some(ExecError::AgentUnreachable),
                message: Some("agent restarting".into()),
                ..Default::default()
            });
            return;
        }
        panic!("must not reach guest after byte limit was lowered");
    });
    guest.retry_unreachable = true;
    let ans = ask_dir(&pc.context, &dir_req("cp_in", "sub", "/guest/sub"), &guest);
    assert_eq!(code(&ans), "permission_denied");

    // 2. M2: With wait_ms on a Linux VM whose connector starts on v1 and transitions to v2,
    // AwaitedConnector::connect_v2 retries cleanly and succeeds once v2 appears.
    let pc_wait = dir_pc(McpFolderMode::ReadWrite, false);
    {
        let mut m = crate::machine::load(&pc_wait.context, "work").unwrap();
        m.kind = Kind::Linux;
        m.save(&pc_wait.context).unwrap();
        running(&pc_wait.context, &m, 41);
    }
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_ref = calls.clone();
    let (v2_guest, rx) = dir_taker();
    let mut req = dir_req("cp_in", "sub", "/guest/waited");
    req["wait_ms"] = 5_000.into();

    let (mut ours, theirs) = UnixStream::pair().unwrap();
    let line = format!("{req}\n").into_bytes();
    let writer = thread::spawn(move || {
        let _ = ours.write_all(&line);
        ours
    });
    let mut out = Vec::new();
    let connect = move |_, _| -> Box<dyn GuestConnector> {
        if calls_ref.fetch_add(1, Ordering::AcqRel) < 2 {
            Box::new(DirGuest::v1_transport())
        } else {
            Box::new(v2_guest.clone())
        }
    };
    serve(&pc_wait.context, "work", BufReader::new(theirs), &mut out, &Arc::default(), &connect).unwrap();
    drop(writer.join().unwrap());
    let ans: Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(result(&ans), &json!({"bytes": 5, "error": null, "files": 1}));
    assert_eq!(rx.recv().unwrap().0, "/guest/waited");
    assert!(calls.load(Ordering::Acquire) >= 3);
}

#[test]
fn mcp_dir_copy_preserves_early_guest_limit_and_policy_refusals() {
    let pc = dir_pc(McpFolderMode::ReadWrite, false);

    // 1. Guest refuses early on entry limit (e.g. 100,001 entries before streaming DATA) -> size_limit_exceeded.
    let guest_entry_limit = DirGuest::new(|peer, _| {
        peer.send_result(CpResultPayload {
            error: Some(ExecError::StartFailed),
            message: Some("directory exceeds entry limit of 100000 entries".into()),
            failure_kind: Some(CpFailureKind::EntryLimit),
            ..Default::default()
        });
    });
    let ans = ask_dir(&pc.context, &dir_req("cp_out", "guest-too-many", "/guest/big"), &guest_entry_limit);
    assert_eq!(code(&ans), "size_limit_exceeded");
    assert!(ans["message"].as_str().unwrap().contains("10000"), "{ans}");
    assert!(!pc.folder.join("guest-too-many").exists());

    // 2. Guest refuses early on byte limit -> size_limit_exceeded.
    let guest_byte_limit = DirGuest::new(|peer, _| {
        peer.send_result(CpResultPayload {
            error: Some(ExecError::StartFailed),
            message: Some("directory exceeds byte limit".into()),
            failure_kind: Some(CpFailureKind::ByteLimit),
            ..Default::default()
        });
    });
    let ans = ask_dir(&pc.context, &dir_req("cp_out", "guest-too-big", "/guest/huge"), &guest_byte_limit);
    assert_eq!(code(&ans), "size_limit_exceeded");
    assert!(ans["message"].as_str().unwrap().contains("1 MiB"), "{ans}");
    assert!(!pc.folder.join("guest-too-big").exists());

    // 3. Guest refuses early on source symlink / FIFO / unsafe path (cp_out) -> permission_denied.
    let guest_policy = DirGuest::new(|peer, _| {
        peer.send_result(CpResultPayload {
            error: Some(ExecError::StartFailed),
            message: Some("source entry is a symbolic link, and links are not followed".into()),
            skipped: vec!["sub/escape".into()],
            failure_kind: Some(CpFailureKind::PolicyDenied),
            ..Default::default()
        });
    });
    let ans = ask_dir(&pc.context, &dir_req("cp_out", "guest-link", "/guest/has-link"), &guest_policy);
    assert_eq!(code(&ans), "permission_denied");
    assert!(!ans["message"].as_str().unwrap().contains('/'));
    assert!(!pc.folder.join("guest-link").exists());

    // 4. Guest refuses early on destination symlink (cp_in) -> permission_denied.
    let guest_put_policy = DirGuest::new(|peer, _| {
        peer.send_result(CpResultPayload {
            error: Some(ExecError::StartFailed),
            message: Some("destination is a symbolic link, and links are not followed".into()),
            skipped: vec!["/guest/link".into()],
            failure_kind: Some(CpFailureKind::PolicyDenied),
            ..Default::default()
        });
    });
    let ans = ask_dir(&pc.context, &dir_req("cp_in", "sub", "/guest/link"), &guest_put_policy);
    assert_eq!(code(&ans), "permission_denied");

    // 5. Ordinary guest failure (e.g. missing source dir) without failure_kind stays {"ok": true, "result": ...}.
    let guest_missing = DirGuest::new(|peer, _| {
        peer.send_result(CpResultPayload {
            error: Some(ExecError::StartFailed),
            message: Some("source is not there".into()),
            ..Default::default()
        });
    });
    let ans = ask_dir(&pc.context, &dir_req("cp_out", "guest-missing", "/guest/nope"), &guest_missing);
    assert_eq!(result(&ans)["error"], "start_failed");
    assert!(!pc.folder.join("guest-missing").exists());
}
