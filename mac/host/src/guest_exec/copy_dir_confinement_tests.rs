// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Darwin confinement, APFS collision, staging cleanup and hostile-archive tests for recursive `cp`.

use super::*;
use crate::guest_exec::copy::CpOptions;
use crate::guest_exec::copy_dir::{DirCopyOutcome, run_cp_dir_get, run_cp_dir_get_anchored, run_cp_dir_put};
use crate::guest_exec::copy_mcp::{CopyLimits, run_cp_dir_put_mcp};
use crate::guest_exec::mock_v2::{MockBroker, MockOutcome};
use crate::guest_exec::v2_client::Timing;
use crate::guest_exec::{AgentSockConnector, GuestPathStyle};
use guesthouse_guest_exec::pax::{PaxStats, PaxUnpacker, TAR_BLOCK_SIZE, encode_entry_headers};
use guesthouse_guest_exec::v2::{CLIENT_STREAM_ID, HelloV2, V2FrameDecoder, encode_cp_result_v2};
use guesthouse_guest_exec::{CpResultPayload, FrameType, encode_frame};
use std::collections::BTreeMap;
use std::ffi::CString;
use std::fs;
use std::io::Read;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::mpsc;

/// Nothing here takes a second; a copy that is still going after this long hangs.
const HANG: Duration = Duration::from_secs(20);

struct Env {
    tmp: tempfile::TempDir,
    parent: PathBuf,
}

impl Env {
    fn new() -> Self {
        let tmp = tempfile::Builder::new().prefix("ghcd").tempdir_in("/tmp").unwrap();
        let parent = tmp.path().join("out");
        fs::create_dir(&parent).unwrap();
        Self { tmp, parent }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.tmp.path().join(name)
    }

    fn sock(&self) -> PathBuf {
        self.path("b.sock")
    }

    fn connector(&self) -> AgentSockConnector {
        AgentSockConnector::for_socket(self.sock(), GuestPathStyle::Posix)
    }

    fn anchored(&self) -> AnchoredDir {
        AnchoredDir::open(&self.parent).unwrap()
    }

    fn sink(&self, name: &str) -> (AnchoredDirSink, StagedDirCleanup) {
        let cleanup = StagedDirCleanup::new();
        (AnchoredDirSink::new(self.anchored(), name.into(), cleanup.clone(), CommitGate::new()), cleanup)
    }

    /// Unpacks `archive` as the guest's answer into `out/<name>`.
    fn get(&self, name: &str, archive: &[u8], stats: PaxStats, limits: PaxLimits) -> DirCopyOutcome {
        let reply = MockOutcome::CpDirGet {
            bytes: archive.to_vec(),
            files: stats.files,
            reported_bytes: stats.bytes,
            error: None,
            message: None,
            skipped: vec![],
        };
        let broker = MockBroker::start(&self.sock(), 1, move |_| reply.clone());
        let outcome =
            run_cp_dir_get_anchored(&self.connector(), "/src", self.anchored(), name, limits, &quick());
        broker.join();
        outcome
    }

    /// Sends `source` to a guest that takes any folder, first as the CLI does and then as MCP does.
    fn put_both_ways(&self, source: &Path) -> (CpResult, DirCopyOutcome) {
        let broker = MockBroker::start(&self.sock(), 2, |_| MockOutcome::CpDirPut {
            files: 0,
            reported_bytes: Some(0),
            error: None,
            message: None,
            skipped: vec![],
        });
        let text = source.to_str().unwrap().to_owned();
        let (cli_connector, mcp_connector) = (self.connector(), self.connector());
        let cli_text = text.clone();
        let cli = bounded(move || run_cp_dir_put(&cli_connector, &cli_text, "/dst", &quick()));
        let opened = open_local_source_dir(&text).unwrap();
        let mcp = bounded(move || {
            let limits = CopyLimits { max_bytes: 1 << 20, timeout: HANG };
            run_cp_dir_put_mcp(&mcp_connector, opened, "/dst", false, limits, &quick())
        });
        broker.join();
        (cli, mcp)
    }

    fn assert_only(&self, expected: &[&str]) {
        assert_eq!(names_in(&self.parent), expected, "nothing else may be left behind");
    }
}

fn quick() -> CpOptions {
    let timing = Timing { look: Duration::from_millis(5), ..Timing::default() };
    CpOptions { timing, put_cancel_wait: Some(Duration::from_secs(1)), ..CpOptions::default() }
}

/// Runs `work` on its own thread, so that one that never ends fails the test instead of blocking it.
fn bounded<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> T {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || tx.send(work()));
    rx.recv_timeout(HANG).expect("the copy has to end by itself")
}

fn names_in(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> =
        fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
    names.sort();
    names
}

fn mode_of(path: &Path) -> u32 {
    fs::symlink_metadata(path).unwrap().mode() & 0o7777
}

fn chmod(path: &Path, mode: u32) {
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

fn mkfifo(path: &Path) {
    let c_path = CString::new(path.as_os_str().as_bytes()).unwrap();
    // SAFETY: `c_path` is a NUL-terminated path.
    assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) }, 0);
}

fn header(name: &str, flag: u8, size: usize, link: &str) -> Vec<u8> {
    let mut block = vec![0u8; TAR_BLOCK_SIZE];
    block[..name.len()].copy_from_slice(name.as_bytes());
    block[100..108].copy_from_slice(b"0000644\0");
    block[108..116].copy_from_slice(b"0000000\0");
    block[116..124].copy_from_slice(b"0000000\0");
    block[124..136].copy_from_slice(format!("{size:011o}\0").as_bytes());
    block[136..148].copy_from_slice(b"00000000000\0");
    block[148..156].fill(b' ');
    block[156] = flag;
    block[157..157 + link.len()].copy_from_slice(link.as_bytes());
    block[257..265].copy_from_slice(b"ustar\x0000");
    let sum: u32 = block.iter().map(|&b| u32::from(b)).sum();
    block[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
    block
}

fn entry(name: &str, flag: u8, data: &[u8]) -> Vec<u8> {
    let mut out = header(name, flag, data.len(), "");
    out.extend_from_slice(data);
    out.resize(out.len().next_multiple_of(TAR_BLOCK_SIZE), 0);
    out
}

fn pax(key: &str, value: &str) -> Vec<u8> {
    let body = key.len() + value.len() + 3;
    let mut len = body + 1;
    while len != body + len.to_string().len() {
        len = body + len.to_string().len();
    }
    entry("PaxHeader", b'x', format!("{len} {key}={value}\n").as_bytes())
}

fn folder(name: &str, mode: u32) -> Vec<u8> {
    encode_entry_headers(name, true, 0, mode, true).unwrap()
}

fn archive(parts: &[Vec<u8>]) -> Vec<u8> {
    let mut out = parts.concat();
    out.extend_from_slice(&[0; 2 * TAR_BLOCK_SIZE]);
    out
}

/// Entries that are all right, among them a read-only folder with something in it, so that every
/// refusal after them has a staging folder to take away.
fn good_start() -> Vec<u8> {
    [folder("good", 0o755), folder("good/ro", 0o500), entry("good/ro/f.txt", b'0', b"fine")].concat()
}

#[derive(Debug, PartialEq, Eq)]
enum Way {
    Invalid,
    Denied,
    TooLarge,
    Ended(ExecError),
}

fn way_of(outcome: DirCopyOutcome) -> (Way, String) {
    match outcome {
        DirCopyOutcome::Invalid(m) => (Way::Invalid, m),
        DirCopyOutcome::PermissionDenied(m) | DirCopyOutcome::PolicyRefused { message: m, .. } => {
            (Way::Denied, m)
        }
        DirCopyOutcome::GuestFailure { kind, mcp_message, .. } => match kind {
            guesthouse_guest_exec::CpFailureKind::ByteLimit
            | guesthouse_guest_exec::CpFailureKind::EntryLimit => (Way::TooLarge, mcp_message),
            guesthouse_guest_exec::CpFailureKind::PolicyDenied => (Way::Denied, mcp_message),
        },
        DirCopyOutcome::TooLarge(m) => (Way::TooLarge, m),
        DirCopyOutcome::Ended(CpResult { error: Some(error), message, files, bytes, .. }) => {
            assert_eq!((files, bytes), (0, 0));
            (Way::Ended(error), message.unwrap_or_default())
        }
        DirCopyOutcome::Ended(done) => panic!("it has to be refused, not {done:?}"),
    }
}

fn copied(outcome: DirCopyOutcome) -> (u64, u64) {
    match outcome {
        DirCopyOutcome::Ended(CpResult { error: None, files, bytes, .. }) => (files, bytes),
        other => panic!("it has to be copied, not {other:?}"),
    }
}

/// Every entry below `root` with its permissions, and a file's bytes.
fn tree(root: &Path) -> BTreeMap<String, (u32, Option<Vec<u8>>)> {
    fn walk(dir: &Path, prefix: &str, out: &mut BTreeMap<String, (u32, Option<Vec<u8>>)>) {
        for name in names_in(dir) {
            let (path, rel) = (dir.join(&name), format!("{prefix}{name}"));
            if fs::symlink_metadata(&path).unwrap().is_dir() {
                out.insert(rel.clone(), (mode_of(&path), None));
                walk(&path, &format!("{rel}/"), out);
            } else {
                out.insert(rel, (mode_of(&path), Some(fs::read(&path).unwrap())));
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(root, "", &mut out);
    out
}

fn pack(root: &Path) -> (Vec<u8>, PaxStats) {
    let opened = open_local_source_dir(root.to_str().unwrap()).unwrap();
    let limits = PaxLimits::default();
    let mut writer = PaxWriter::new(Vec::new(), limits);
    let off = AtomicBool::new(false);
    pack_dir_to_writer(&opened, limits, true, &off, &off, &mut writer).unwrap();
    writer.finish().unwrap()
}

#[test]
fn a_source_folder_that_is_a_symlink_is_refused_with_and_without_a_slash() {
    let env = Env::new();
    fs::create_dir(env.path("real")).unwrap();
    fs::write(env.path("real/secret"), b"x").unwrap();
    symlink(env.path("real"), env.path("link")).unwrap();
    symlink(env.path("nowhere"), env.path("dangling")).unwrap();
    for name in ["link", "link/", "link///", "dangling", "dangling/"] {
        let text = env.path(name).to_str().unwrap().to_owned();
        // No broker listens, so a refusal that came any later would say it is unreachable.
        let result = run_cp_dir_put(&env.connector(), &text, "/dst", &quick());
        assert_eq!(result.error, Some(ExecError::StartFailed), "{name}");
        assert_eq!(result.message.as_deref(), Some("Refusing to copy symbolic link."), "{name}");
        assert_eq!(result.skipped, [text], "{name}");
    }
    // Neither handle constructor follows it, whatever the slashes.
    for name in ["link", "link/"] {
        assert!(AnchoredDir::open_nofollow(&env.path(name)).is_err(), "{name}");
    }
    let root = AnchoredDir::open(env.tmp.path()).unwrap();
    assert!(root.open_sub_dir_nofollow("link").is_err());
    assert!(root.open_sub_dir_read_nofollow("link").is_err());
    for outside in ["..", ".", "real/secret", ""] {
        assert!(root.open_sub_dir_nofollow(outside).is_err(), "{outside:?}");
    }
    let file = env.path("real/secret").to_str().unwrap().to_owned();
    let result = run_cp_dir_put(&env.connector(), &file, "/dst", &quick());
    assert_eq!(result.message.as_deref(), Some("Source is not a folder; omit -r to copy a single file."));
}

#[test]
fn symlinks_and_special_files_inside_the_source_are_refused_by_cli_and_mcp() {
    let env = Env::new();
    fs::create_dir(env.path("outside")).unwrap();
    fs::write(env.path("outside/secret"), b"must not leave").unwrap();
    let source = env.path("src");
    let odd = source.join("deep/odd");
    let make: [(&str, &dyn Fn()); 5] = [
        ("symbolic link", &|| symlink(env.path("outside/secret"), &odd).unwrap()),
        ("symbolic link", &|| symlink(env.path("outside"), &odd).unwrap()),
        ("symbolic link", &|| symlink("nowhere", &odd).unwrap()),
        ("non-regular file", &|| mkfifo(&odd)),
        ("non-regular file", &|| drop(UnixListener::bind(&odd).unwrap())),
    ];
    for (idx, (what, make)) in make.iter().enumerate() {
        fs::create_dir_all(source.join("deep")).unwrap();
        fs::write(source.join("deep/a.txt"), b"before it").unwrap();
        make();
        let (cli, mcp) = env.put_both_ways(&source);
        assert_eq!(cli.error, Some(ExecError::StartFailed), "{cli:?}");
        let said = cli.message.unwrap();
        assert!(said.contains(what), "{said}");
        let (way, message) = way_of(mcp);
        assert_eq!(way, Way::Denied);
        assert_eq!(message, said);
        if idx < 3 {
            // Symlinks preserve the relative path in CLI `skipped` and keep MCP refusal generic.
            assert_eq!(cli.skipped, ["deep/odd"]);
            assert!(!message.contains("deep/odd"), "MCP symlink refusal must stay generic: {message}");
        } else {
            assert!(said.contains("'deep/odd'"), "{said}");
        }
        fs::remove_dir_all(&source).unwrap();
    }
}

#[test]
fn a_folder_on_another_volume_is_not_packed_for_mcp() {
    let env = Env::new();
    fs::create_dir_all(env.path("src/sub")).unwrap();
    fs::write(env.path("src/top"), b"x").unwrap();
    for (without, first) in [("none", "sub"), ("sub", "top")] {
        let _ = fs::remove_dir(env.path("src").join(without));
        let mut opened = open_local_source_dir(env.path("src").to_str().unwrap()).unwrap();
        // As if what is in it were mounted there: a real mount needs an administrator.
        opened.root_dev += 1;
        let limits = PaxLimits::default();
        let pack = |same_dev| {
            let mut writer = PaxWriter::new(Vec::new(), limits);
            let off = AtomicBool::new(false);
            pack_dir_to_writer(&opened, limits, same_dev, &off, &off, &mut writer)
        };
        assert_eq!(pack(true), Err(DirPackError::MountBoundary(first.into())));
        assert_eq!(pack(false), Ok(()));
    }
}

#[test]
fn every_hostile_archive_is_refused_with_no_target_and_no_staging_left() {
    let env = Env::new();
    let all = PaxLimits::default();
    let mut truncated = good_start();
    let cut_in_file = [good_start(), header("cut", b'0', 4096, ""), vec![7; 512]].concat();
    truncated.extend_from_slice(&entry("last", b'0', b"x"));
    let one_zero_block = [truncated.clone(), vec![0; TAR_BLOCK_SIZE]].concat();
    let ended_after = |parts: &[Vec<u8>]| archive(&[&[good_start()], parts].concat());
    let cut = Way::Ended(ExecError::ConnectionLost);
    let deep = vec!["d"; MAX_DIR_DEPTH + 1].join("/");

    let mut cases: Vec<(&str, Vec<u8>, PaxLimits, Way, &str)> = vec![
        ("no zero blocks", truncated, all, cut, "ended unexpectedly"),
        ("one zero block", one_zero_block, all, Way::Ended(ExecError::ConnectionLost), "ended unexpectedly"),
        ("cut in a file", cut_in_file, all, Way::Ended(ExecError::ConnectionLost), "ended unexpectedly"),
        (
            "hidden",
            ended_after(&[entry("good/.env", b'0', b"k=v")]),
            PaxLimits { allow_hidden: false, ..all },
            Way::Denied,
            "hidden",
        ),
        (
            "too many entries",
            ended_after(&[entry("four", b'0', b"")]),
            PaxLimits { max_entries: 3, ..all },
            Way::TooLarge,
            "3 entries",
        ),
        (
            "too many folders that no entry names",
            ended_after(&[entry("a/b/c/d/e/f", b'0', b"")]),
            PaxLimits { max_entries: 5, ..all },
            Way::TooLarge,
            "5 entries",
        ),
        (
            "too many bytes",
            ended_after(&[entry("big", b'0', &[1; 100])]),
            PaxLimits { max_bytes: 99, ..all },
            Way::TooLarge,
            "99 bytes",
        ),
    ];
    for (name, parts, way, said) in [
        ("symlink", vec![header("l", b'2', 0, "/etc/passwd")], Way::Denied, "0x32"),
        ("symlink, no target", vec![header("l", b'2', 0, "")], Way::Denied, "0x32"),
        ("hardlink", vec![header("l", b'1', 0, "good/ro/f.txt")], Way::Denied, "0x31"),
        ("hardlink, no target", vec![header("l", b'1', 0, "")], Way::Denied, "0x31"),
        ("fifo", vec![header("p", b'6', 0, "")], Way::Denied, "0x36"),
        ("character device", vec![header("d", b'3', 0, "")], Way::Denied, "0x33"),
        ("block device", vec![header("d", b'4', 0, "")], Way::Denied, "0x34"),
        ("global PAX", vec![entry("g", b'g', b"15 path=/etc/x\n")], Way::Denied, "0x67"),
        ("GNU long name", vec![entry("././@LongLink", b'L', b"/etc/passwd\0")], Way::Denied, "0x4c"),
        ("GNU long link", vec![entry("././@LongLink", b'K', b"/etc/passwd\0")], Way::Denied, "0x4b"),
        ("linkname on a file", vec![header("f", b'0', 0, "x")], Way::Invalid, "linkname"),
        ("PAX linkpath", vec![pax("linkpath", "/etc/passwd"), entry("f", b'0', b"")], Way::Denied, "0x32"),
        ("PAX sparse", vec![pax("GNU.sparse.major", "1"), entry("f", b'0', b"")], Way::Invalid, "sparse"),
        ("PAX traversal", vec![pax("path", "a/../../x"), entry("f", b'0', b"")], Way::Denied, "Unsafe"),
        ("PAX absolute", vec![pax("path", "/etc/passwd"), entry("f", b'0', b"")], Way::Denied, "root"),
        ("dangling PAX", vec![pax("path", "f")], Way::Invalid, "dangling"),
        (
            "two PAX headers",
            vec![pax("path", "f"), pax("path", "g"), entry("f", b'0', b"")],
            Way::Invalid,
            "consecutive",
        ),
        ("traversal", vec![entry("../evil", b'0', b"x")], Way::Denied, "Unsafe"),
        ("traversal inside", vec![entry("good/../../evil", b'0', b"x")], Way::Denied, "Unsafe"),
        ("traversal folder", vec![entry("good/..", b'5', b"")], Way::Denied, "Unsafe"),
        ("dot", vec![entry("./f", b'0', b"x")], Way::Denied, "Unsafe"),
        ("absolute", vec![entry("/etc/passwd", b'0', b"x")], Way::Denied, "root"),
        ("backslash", vec![entry("a\\b", b'0', b"x")], Way::Denied, "backslash"),
        ("too deep", vec![folder_unchecked(&deep)], Way::Denied, "deeper"),
        ("same file twice", vec![entry("f", b'0', b"1"), entry("f", b'0', b"2")], Way::Invalid, "Duplicate"),
        ("same folder twice", vec![entry("good", b'5', b"")], Way::Invalid, "Duplicate"),
        (
            "file, then its child",
            vec![entry("f", b'0', b""), entry("f/c", b'0', b"")],
            Way::Invalid,
            "Duplicate",
        ),
        ("folder, then a file", vec![entry("good", b'0', b"x")], Way::Invalid, "Duplicate"),
        ("folder with data", vec![entry("d", b'5', b"x")], Way::Invalid, "non-zero size"),
        ("bytes after the end", vec![vec![0; 1024], entry("late", b'0', b"x")], Way::Invalid, "after"),
        ("not a header", vec![vec![b'7'; 512]], Way::Invalid, "Malformed"),
    ] {
        cases.push((name, ended_after(&parts), all, way, said));
    }

    for (name, bytes, limits, way, said) in cases {
        // What the guest claims agrees with nothing, so only the archive's own fault can be named.
        let (got, message) = way_of(env.get("target", &bytes, PaxStats::default(), limits));
        assert_eq!(got, way, "{name}: {message}");
        assert!(message.contains(said), "{name}: {message}");
        assert!(fs::symlink_metadata(env.parent.join("target")).is_err(), "{name}");
        env.assert_only(&[]);
        assert_eq!(names_in(env.tmp.path()), ["b.sock", "out"], "{name}: nothing beside it either");
    }
}

/// A folder's header that this crate's own encoder refuses to write.
fn folder_unchecked(path: &str) -> Vec<u8> {
    [pax("path", path), entry("pax-dir/", b'5', b"")].concat()
}

#[test]
fn a_wrong_count_from_the_guest_leaves_nothing() {
    let env = Env::new();
    let bytes = archive(&[good_start()]);
    for stats in [PaxStats { files: 2, dirs: 0, bytes: 4 }, PaxStats { files: 1, dirs: 0, bytes: 5 }] {
        let (way, message) = way_of(env.get("target", &bytes, stats, PaxLimits::default()));
        assert_eq!(way, Way::Ended(ExecError::ConnectionLost));
        assert!(message.contains("mismatch"), "{message}");
        env.assert_only(&[]);
    }
}

/// Whether the volume takes both names for one, found out by making the first.
fn same_on_disk(env: &Env, one: &str, other: &str) -> bool {
    let probe = tempfile::tempdir_in(env.tmp.path()).unwrap();
    fs::write(probe.path().join(one), b"").unwrap();
    fs::symlink_metadata(probe.path().join(other)).is_ok()
}

#[test]
fn names_that_the_volume_takes_for_one_are_refused() {
    let env = Env::new();
    let insensitive = same_on_disk(&env, "Probe", "probe");
    assert_eq!(env.anchored().is_case_insensitive(), insensitive);

    // Upper and lower case in ASCII, beyond it, and the two spellings of one accented letter.
    for (one, other) in [("Foo", "foo"), ("Ärger", "ärger"), ("caf\u{e9}", "cafe\u{301}")] {
        let same = same_on_disk(&env, one, other);
        let spelled = |name: &str, tail: &str| {
            let path = format!("{name}{tail}");
            encode_entry_headers(&path, false, 0, 0o644, true).unwrap()
        };
        for (what, parts, files) in [
            ("two files", vec![spelled(one, ".txt"), spelled(other, ".txt")], 2),
            ("two folders", vec![folder(one, 0o755), folder(other, 0o755)], 0),
            ("two folders' files", vec![spelled(one, "/a"), spelled(other, "/b")], 2),
            ("a folder and a file in the other", vec![folder(one, 0o755), spelled(other, "/b")], 1),
            ("a folder and a file", vec![folder(one, 0o755), spelled(other, "")], 1),
            ("a file in one, then the other", vec![spelled(one, "/a"), folder(other, 0o755)], 1),
        ] {
            let stats = PaxStats { files, dirs: 0, bytes: 0 };
            let outcome = env.get("target", &archive(&parts), stats, PaxLimits::default());
            if same {
                let (way, message) = way_of(outcome);
                assert_eq!(way, Way::Invalid, "{what} {one} {other}: {message}");
                assert!(message.contains("Duplicate or conflicting"), "{what} {one} {other}: {message}");
                env.assert_only(&[]);
            } else {
                assert_eq!(copied(outcome).0, files, "{what} {one} {other}");
                fs::remove_dir_all(env.parent.join("target")).unwrap();
            }
        }
    }
}

#[test]
fn a_tree_comes_back_as_it_was_with_read_only_folders() {
    let env = Env::new();
    let source = env.path("src");
    let long = format!("{}/{}", "d".repeat(90), "e".repeat(90));
    for dir in ["empty", "ro/inner/deepest", "ordner/日本語", &long] {
        fs::create_dir_all(source.join(dir)).unwrap();
    }
    let binary: Vec<u8> = (0..300_000u32).map(|i| (i * 7 + i / 256) as u8).collect();
    fs::write(source.join("chunks.bin"), &binary).unwrap();
    fs::write(source.join("zero"), b"").unwrap();
    fs::write(source.join("block"), [9; TAR_BLOCK_SIZE]).unwrap();
    fs::write(source.join("ordner/日本語/Übung – ß.txt"), "grüße").unwrap();
    fs::write(source.join(&long).join("f".repeat(200)), b"long").unwrap();
    fs::write(source.join(".hidden"), b"dot").unwrap();
    fs::write(source.join("ro/inner/deepest/tool.sh"), b"#!/bin/sh\n").unwrap();
    chmod(&source.join("ro/inner/deepest/tool.sh"), 0o555);
    chmod(&source.join("ro/inner/deepest"), 0o500);
    chmod(&source.join("ro/inner"), 0o555);
    chmod(&source.join("ro"), 0o555);

    let (bytes, stats) = pack(&source);
    assert_eq!((stats.files, stats.dirs), (7, 8));
    assert_eq!(pack(&source).0, bytes, "the same folder packs to the same bytes");
    let done = copied(env.get("back", &bytes, stats, PaxLimits::default()));
    assert_eq!(done, (stats.files, stats.bytes));
    let (before, after) = (tree(&source), tree(&env.parent.join("back")));
    env.assert_only(&["back"]);
    // Emptied before anything is compared, as the folder above can't take read-only ones away.
    remove_dir_tree_at(&AnchoredDir::open(env.tmp.path()).unwrap(), "src").unwrap();
    remove_dir_tree_at(&env.anchored(), "back").unwrap();
    env.assert_only(&[]);
    assert_eq!(before.keys().collect::<Vec<_>>(), after.keys().collect::<Vec<_>>());
    assert!(before == after, "permissions and bytes are the same");
    assert_eq!(after["ro/inner/deepest"], (0o500, None));
}

/// Folders no one may enter are the hardest to take away: Darwin's `O_SEARCH` needs their `x`.
fn locked_folders() -> Vec<u8> {
    let mut parts = vec![folder("top", 0o755)];
    for mode in [0o555, 0o500, 0o400, 0o200, 0o000] {
        parts.push(folder(&format!("top/m{mode:03o}"), mode));
        parts.push(entry(&format!("top/m{mode:03o}/f"), b'0', b"x"));
    }
    archive(&parts)
}

#[test]
fn staging_with_locked_folders_goes_when_the_commit_fails_or_is_cancelled() {
    let unpacked = |env: &Env| {
        let (sink, cleanup) = env.sink("target");
        let mut unpacker = PaxUnpacker::new(sink, PaxLimits::default());
        unpacker.feed(&locked_folders()).unwrap();
        (unpacker.finish().unwrap().0, cleanup)
    };

    // Someone makes the target once all permissions are set: it stays theirs.
    let env = Env::new();
    let (mut sink, cleanup) = unpacked(&env);
    let target = env.parent.join("target");
    let looks = std::cell::Cell::new(0);
    let asked = |then: &dyn Fn()| {
        looks.set(looks.get() + 1);
        // One look before the first folder, one before each of the six, and one after the last.
        if looks.get() == 8 {
            then();
        }
    };
    let make_target = || {
        asked(&|| fs::write(&target, b"theirs").unwrap());
        false
    };
    let err = sink.commit(&make_target).unwrap_err();
    assert!(matches!(&err, CommitError::Io(e) if e.to_string().contains("already exists")), "{err:?}");
    drop(sink);
    assert_eq!(cleanup.last_error(), None);
    env.assert_only(&["target"]);
    assert_eq!(fs::read(&target).unwrap(), b"theirs");

    // Cancelled at the same point.
    let env = Env::new();
    let (mut sink, cleanup) = unpacked(&env);
    looks.set(0);
    let cancel = || {
        asked(&|| ());
        looks.get() == 8
    };
    assert!(matches!(sink.commit(&cancel), Err(CommitError::Cancelled)));
    env_has_staging(&env, true);
    drop(sink);
    assert_eq!(cleanup.last_error(), None);
    env_has_staging(&env, false);

    // Left alone, the same archive is put in place.
    let env = Env::new();
    let (mut sink, _) = unpacked(&env);
    sink.commit(&|| false).unwrap();
    drop(sink);
    env.assert_only(&["target"]);
    for mode in [0o555, 0o500, 0o400, 0o200, 0o000] {
        assert_eq!(mode_of(&env.parent.join(format!("target/top/m{mode:03o}"))), mode);
    }
    remove_dir_tree_at(&env.anchored(), "target").unwrap();
    env.assert_only(&[]);
}

fn env_has_staging(env: &Env, there: bool) {
    let names = names_in(&env.parent);
    assert_eq!(names.len(), usize::from(there), "{names:?}");
    assert!(names.iter().all(|n| n.starts_with(".gh-cp-") && n.ends_with(".tmp")), "{names:?}");
}

#[test]
fn staging_goes_when_an_archive_fails_or_is_cancelled_half_way() {
    // The sink is dropped in the middle of a file.
    let env = Env::new();
    let (sink, cleanup) = env.sink("target");
    let mut unpacker = PaxUnpacker::new(sink, PaxLimits::default());
    unpacker.feed(&good_start()).unwrap();
    unpacker.feed(&header("half", b'0', 1024, "")).unwrap();
    unpacker.feed(&[1; 100]).unwrap();
    env_has_staging(&env, true);
    let staging = env.parent.join(&names_in(&env.parent)[0]);
    assert_eq!(mode_of(&staging), 0o700, "no one else looks in while it fills");
    drop(unpacker);
    assert_eq!(cleanup.last_error(), None);
    env_has_staging(&env, false);

    // It is cancelled from outside while the sink still holds its handles, and stays gone.
    let (sink, cleanup) = env.sink("target");
    let mut unpacker = PaxUnpacker::new(sink, PaxLimits::default());
    unpacker.feed(&good_start()).unwrap();
    env_has_staging(&env, true);
    assert_eq!(cleanup.cleanup(), Ok(()));
    env_has_staging(&env, false);
    assert!(unpacker.feed(&entry("later/f", b'0', b"x")).is_err());
    drop(unpacker);
    env_has_staging(&env, false);

    // Cancelled before anything came: no staging folder is made at all.
    let (mut sink, cleanup) = env.sink("target");
    cleanup.cleanup().unwrap();
    assert!(sink.ensure_staging().is_err());
    env_has_staging(&env, false);
}

fn send(stream: &mut UnixStream, kind: FrameType, stream_id: u32, payload: &[u8]) {
    stream.write_all(&encode_frame(kind, stream_id, payload).unwrap()).unwrap();
}

/// A guest that greets, takes the OPEN, and hands the connection over to `then`.
fn guest(env: &Env, then: impl FnOnce(UnixStream) + Send + 'static) -> thread::JoinHandle<()> {
    let listener = UnixListener::bind(env.sock()).unwrap();
    thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        assert!(wait_for(&mut stream, FrameType::Hello));
        send(&mut stream, FrameType::Hello, 0, &HelloV2::new(4, 256 * 1024).encode().unwrap());
        assert!(wait_for(&mut stream, FrameType::Open));
        then(stream);
    })
}

/// Reads up to the first frame of `kind`, or says that the client left before it. One byte at a time
/// at first, so none that follows a HELLO or an OPEN is lost.
fn wait_for(stream: &mut UnixStream, kind: FrameType) -> bool {
    let mut decoder = V2FrameDecoder::new();
    let mut piece = vec![0u8; if kind == FrameType::Cancel { 65_536 } else { 1 }];
    while let Ok(read @ 1..) = stream.read(&mut piece) {
        let mut left = &piece[..read];
        while let Some(frame) = decoder.next_frame(&mut left).unwrap() {
            if frame.kind == kind {
                return true;
            }
        }
    }
    false
}

/// The client may be gone: one that is cancelled in the middle of a frame can't say so and leaves.
fn say_ended(stream: &mut UnixStream, error: ExecError) {
    let result = CpResultPayload { error: Some(error), message: Some("said".into()), ..Default::default() };
    let payload = encode_cp_result_v2(&result).unwrap();
    let _ = stream.write_all(&encode_frame(FrameType::Result, CLIENT_STREAM_ID, &payload).unwrap());
}

#[test]
fn a_download_cancelled_half_way_ends_and_leaves_nothing() {
    let env = Env::new();
    let options = quick();
    let cancel = options.cancel.clone();
    let parent = env.parent.clone();
    let served = guest(&env, move |mut stream| {
        let half = [good_start(), header("half", b'0', 1 << 20, ""), vec![5; 4096]].concat();
        send(&mut stream, FrameType::Data, CLIENT_STREAM_ID, &half);
        let until = Instant::now() + HANG;
        while names_in(&parent).is_empty() {
            assert!(Instant::now() < until, "no staging folder was made");
            thread::sleep(Duration::from_millis(1));
        }
        cancel.store(true, Ordering::Release);
        assert!(wait_for(&mut stream, FrameType::Cancel));
        say_ended(&mut stream, ExecError::Cancelled);
    });
    let (connector, dst) = (env.connector(), env.parent.join("target"));
    let result = bounded(move || run_cp_dir_get(&connector, "/src", dst.to_str().unwrap(), &options));
    served.join().unwrap();
    assert_eq!(result.error, Some(ExecError::Cancelled), "{result:?}");
    assert!(!result.message.unwrap().contains(".gh-cp-"), "nothing is left, so nothing is warned of");
    env.assert_only(&[]);
}

/// A folder that is much bigger than all that is sent without a CREDIT.
fn big_source(env: &Env) -> String {
    let source = env.path("big");
    fs::create_dir(&source).unwrap();
    for i in 0..4 {
        fs::write(source.join(format!("f{i}")), vec![i as u8; 400_000]).unwrap();
    }
    source.to_str().unwrap().to_owned()
}

#[test]
fn an_upload_that_is_cancelled_or_refused_half_way_ends() {
    for cancelled in [true, false] {
        let env = Env::new();
        let source = big_source(&env);
        let options = quick();
        let cancel = options.cancel.clone();
        let served = guest(&env, move |mut stream| {
            // By now the packer has filled the window and all there is between it and the socket.
            thread::sleep(Duration::from_millis(200));
            if cancelled {
                cancel.store(true, Ordering::Release);
                wait_for(&mut stream, FrameType::Cancel);
            }
            say_ended(&mut stream, if cancelled { ExecError::Cancelled } else { ExecError::StartFailed });
        });
        let connector = env.connector();
        let result = bounded(move || run_cp_dir_put(&connector, &source, "/dst", &options));
        served.join().unwrap();
        let expected = if cancelled { ExecError::Cancelled } else { ExecError::StartFailed };
        assert_eq!(result.error, Some(expected), "{result:?}");
    }
}

#[test]
fn an_upload_through_mcp_ends_when_its_time_is_up() {
    let env = Env::new();
    let opened = open_local_source_dir(&big_source(&env)).unwrap();
    let served = guest(&env, |mut stream| {
        wait_for(&mut stream, FrameType::Cancel);
        say_ended(&mut stream, ExecError::Cancelled);
    });
    let connector = env.connector();
    let outcome = bounded(move || {
        let limits = CopyLimits { max_bytes: 1 << 30, timeout: Duration::from_millis(300) };
        run_cp_dir_put_mcp(&connector, opened, "/dst", false, limits, &quick())
    });
    served.join().unwrap();
    assert_eq!(way_of(outcome).0, Way::Ended(ExecError::Timeout));
}

#[test]
fn whatever_is_at_the_destination_stays_as_it_is() {
    let env = Env::new();
    fs::create_dir(env.path("elsewhere")).unwrap();
    fs::write(env.parent.join("file"), b"mine").unwrap();
    fs::create_dir(env.parent.join("empty")).unwrap();
    fs::create_dir_all(env.parent.join("full/good")).unwrap();
    fs::write(env.parent.join("full/good/f"), b"mine").unwrap();
    symlink(env.path("elsewhere"), env.parent.join("link")).unwrap();
    symlink("nowhere", env.parent.join("dangling")).unwrap();
    let there = ["dangling", "empty", "file", "full", "link"];
    let ids = || {
        there.map(|n| fs::symlink_metadata(env.parent.join(n)).unwrap()).map(|m| (m.ino(), m.mtime_nsec()))
    };
    let before = ids();

    let bytes = archive(&[good_start()]);
    let stats = PaxStats { files: 1, dirs: 0, bytes: 4 };
    for name in there {
        let (way, message) = way_of(env.get(name, &bytes, stats, PaxLimits::default()));
        assert_eq!(way, Way::Ended(ExecError::StartFailed), "{name}");
        assert!(message.contains("already exists") || message.contains("symbolic link"), "{name}: {message}");
        // Nor does the rename that puts it in place, if the target came to be after the last look.
        env.anchored().mkdirat_in("staged", 0o700).unwrap();
        let err = env.anchored().rename_from_dir_excl(&env.anchored(), "staged", name).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::AlreadyExists, "{name}");
        fs::remove_dir(env.parent.join("staged")).unwrap();
        env.assert_only(&there);
    }

    // The CLI puts it inside a folder that is there, as `cp` does, and never into one of its name.
    fs::create_dir(env.path("holder")).unwrap();
    fs::create_dir(env.path("holder/src")).unwrap();
    for dst in ["out/file", "out/file/", "out/link", "out/link/", "out/dangling", "holder", "none/", "none/x"]
    {
        let dst = format!("{}/{dst}", env.tmp.path().display());
        let result = run_cp_dir_get(&env.connector(), "/src", &dst, &quick());
        assert_eq!(result.error, Some(ExecError::StartFailed), "{dst}: {result:?}");
    }
    assert_eq!(before, ids());
    assert_eq!(fs::read(env.parent.join("file")).unwrap(), b"mine");
    assert_eq!(fs::read(env.parent.join("full/good/f")).unwrap(), b"mine");
    for empty in ["elsewhere", "out/empty", "holder/src"] {
        assert_eq!(names_in(&env.path(empty)), [""; 0], "{empty}");
    }
}

#[test]
fn replacement_directory_at_staging_name_is_never_deleted_or_published() {
    // 1. Replacement during cleanup: sentinel in replacement stays intact; moved staging contents are cleared.
    let env = Env::new();
    let (sink, cleanup) = env.sink("target");
    let mut unpacker = PaxUnpacker::new(sink, PaxLimits::default());
    unpacker.feed(&good_start()).unwrap();
    let staging_name = names_in(&env.parent).pop().unwrap();
    let original_path = env.parent.join(&staging_name);
    let moved_aside = env.path("moved_aside_cleanup");
    fs::rename(&original_path, &moved_aside).unwrap();
    fs::create_dir(&original_path).unwrap();
    fs::write(original_path.join("sentinel.txt"), b"keep-me").unwrap();

    assert_eq!(cleanup.cleanup(), Ok(()));
    drop(unpacker);
    assert_eq!(fs::read(original_path.join("sentinel.txt")).unwrap(), b"keep-me");
    assert!(names_in(&moved_aside).is_empty(), "held staging container contents must be cleared");

    // 2. Replacement before commit: commit publishes genuine unpacked tree, not replacement, and preserves replacement.
    let env = Env::new();
    let (sink, _cleanup) = env.sink("published");
    let mut unpacker = PaxUnpacker::new(sink, PaxLimits::default());
    unpacker.feed(&archive(&[good_start()])).unwrap();
    let (mut sink, _) = unpacker.finish().unwrap();
    let staging_name = names_in(&env.parent).pop().unwrap();
    let original_path = env.parent.join(&staging_name);
    let moved_aside = env.path("moved_aside_commit");
    fs::rename(&original_path, &moved_aside).unwrap();
    fs::create_dir(&original_path).unwrap();
    fs::write(original_path.join("evil.txt"), b"replacement").unwrap();

    sink.commit(&|| false).unwrap();
    drop(sink);
    assert_eq!(fs::read(env.parent.join("published/good/ro/f.txt")).unwrap(), b"fine");
    assert!(!env.parent.join("published/evil.txt").exists());
    assert_eq!(fs::read(original_path.join("evil.txt")).unwrap(), b"replacement");
    remove_dir_tree_at(&env.anchored(), "published").unwrap();

    // 3. Inner `root` replacement inside container before commit: commit must fail, must NOT publish
    // the foreign replacement, must leave the replacement intact, and cleanup clears the held original.
    let env = Env::new();
    let (sink, cleanup) = env.sink("inner_target");
    let mut unpacker = PaxUnpacker::new(sink, PaxLimits::default());
    unpacker.feed(&archive(&[good_start()])).unwrap();
    let (mut sink, _) = unpacker.finish().unwrap();
    let staging_name = names_in(&env.parent).pop().unwrap();
    let inner_root = env.parent.join(&staging_name).join(STAGING_ROOT_NAME);
    let moved_inner = env.path("moved_inner_root");
    fs::rename(&inner_root, &moved_inner).unwrap();
    fs::create_dir(&inner_root).unwrap();
    fs::write(inner_root.join("evil.txt"), b"inner-replacement").unwrap();

    assert!(sink.commit(&|| false).is_err(), "commit must reject replaced inner root");
    drop(sink);
    assert!(!env.parent.join("inner_target").exists(), "foreign inner root must not be published");
    let _ = cleanup.cleanup();
    assert_eq!(fs::read(inner_root.join("evil.txt")).unwrap(), b"inner-replacement");
    assert!(names_in(&moved_inner).is_empty(), "held original root_dir contents must be cleared");
}

#[test]
fn recursive_cp_get_disconnect_after_first_data_frame_reports_connection_lost() {
    let env = Env::new();
    let served = guest(&env, move |mut stream| {
        // Send one archive DATA frame, then report AgentUnreachable (simulating guest drop before EOF).
        send(&mut stream, FrameType::Data, CLIENT_STREAM_ID, &good_start());
        say_ended(&mut stream, ExecError::AgentUnreachable);
    });
    let dst = env.parent.join("partial");
    let res = run_cp_dir_get(&env.connector(), "/src", dst.to_str().unwrap(), &quick());
    served.join().unwrap();
    assert_eq!(res.error, Some(ExecError::ConnectionLost), "{res:?}");
    env.assert_only(&[]);
}

#[test]
fn pack_dir_stops_enumeration_when_entry_limit_exceeded() {
    let env = Env::new();
    let src = env.path("many");
    fs::create_dir(&src).unwrap();
    for i in 0..8 {
        fs::write(src.join(format!("f{i}.txt")), b"x").unwrap();
    }
    let opened = open_local_source_dir(src.to_str().unwrap()).unwrap();
    let cancel = AtomicBool::new(false);
    let stop = AtomicBool::new(false);
    let limits = PaxLimits { max_entries: 3, ..PaxLimits::default() };
    let mut writer = PaxWriter::new(Vec::new(), limits);
    let err = pack_dir_to_writer(&opened, limits, false, &cancel, &stop, &mut writer).unwrap_err();
    assert_eq!(err, DirPackError::EntryLimit(3));

    // Nested directory budget: top-level listing (2 dirs) + child listing (2 files) exceeds max_entries = 3.
    let nested = env.path("nested_budget");
    fs::create_dir_all(nested.join("a")).unwrap();
    fs::create_dir_all(nested.join("b")).unwrap();
    fs::write(nested.join("a/1.txt"), b"1").unwrap();
    fs::write(nested.join("a/2.txt"), b"2").unwrap();
    let opened_nested = open_local_source_dir(nested.to_str().unwrap()).unwrap();
    let mut writer2 = PaxWriter::new(Vec::new(), limits);
    let err2 = pack_dir_to_writer(&opened_nested, limits, false, &cancel, &stop, &mut writer2).unwrap_err();
    assert_eq!(err2, DirPackError::EntryLimit(3));
}

#[test]
fn verify_fresh_empty_dir_rejects_non_empty_or_wrong_mode_without_deleting() {
    let env = Env::new();
    let (parent_dev, _) = env.anchored().dev_ino().unwrap();

    // Non-empty 0o700 directory must be rejected and its sentinel file untouched.
    let non_empty = env.parent.join("occupied");
    fs::create_dir(&non_empty).unwrap();
    fs::set_permissions(&non_empty, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(non_empty.join("sentinel.txt"), b"keep").unwrap();
    let occupied_dir = env.anchored().open_sub_dir_nofollow("occupied").unwrap();
    assert_eq!(
        verify_fresh_empty_dir(&occupied_dir, parent_dev).unwrap_err().kind(),
        ErrorKind::AlreadyExists
    );
    assert_eq!(fs::read(non_empty.join("sentinel.txt")).unwrap(), b"keep");

    // Wrong permissions (0o755) on an empty directory must be rejected.
    let wrong_mode = env.parent.join("mode755");
    fs::create_dir(&wrong_mode).unwrap();
    fs::set_permissions(&wrong_mode, fs::Permissions::from_mode(0o755)).unwrap();
    let wrong_dir = env.anchored().open_sub_dir_nofollow("mode755").unwrap();
    assert_eq!(verify_fresh_empty_dir(&wrong_dir, parent_dev).unwrap_err().kind(), ErrorKind::AlreadyExists);

    // Fresh empty 0o700 directory is accepted with its exact inode.
    let fresh = env.parent.join("fresh");
    fs::create_dir(&fresh).unwrap();
    fs::set_permissions(&fresh, fs::Permissions::from_mode(0o700)).unwrap();
    let fresh_dir = env.anchored().open_sub_dir_nofollow("fresh").unwrap();
    let expected_ino = fs::symlink_metadata(&fresh).unwrap().ino();
    assert_eq!(verify_fresh_empty_dir(&fresh_dir, parent_dev).unwrap(), expected_ino);
}

#[test]
fn pack_dir_accepts_empty_depth_128_and_rejects_depth_129() {
    let env = Env::new();
    let root = env.path("deep_tree");
    fs::create_dir(&root).unwrap();
    let mut cur = root.clone();
    for i in 0..MAX_DIR_DEPTH {
        cur.push(format!("d{i}"));
        fs::create_dir(&cur).unwrap();
    }
    let cancel = AtomicBool::new(false);
    let stop = AtomicBool::new(false);
    let limits = PaxLimits::default();

    // Depth 128 empty leaf directory must succeed (matching shared PAX validation).
    let opened = open_local_source_dir(root.to_str().unwrap()).unwrap();
    let mut writer = PaxWriter::new(Vec::new(), limits);
    pack_dir_to_writer(&opened, limits, false, &cancel, &stop, &mut writer).unwrap();
    let (_, stats) = writer.finish().unwrap();
    assert_eq!(stats.dirs, MAX_DIR_DEPTH as u64);

    // Adding a file inside depth 128 creates depth 129, which must be rejected.
    fs::write(cur.join("too_deep.txt"), b"x").unwrap();
    let opened2 = open_local_source_dir(root.to_str().unwrap()).unwrap();
    let mut writer2 = PaxWriter::new(Vec::new(), limits);
    let err = pack_dir_to_writer(&opened2, limits, false, &cancel, &stop, &mut writer2).unwrap_err();
    assert!(matches!(err, DirPackError::UnsafePath(_)), "{err:?}");
}
