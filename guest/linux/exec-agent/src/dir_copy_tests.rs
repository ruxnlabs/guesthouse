use super::*;
use crate::cgroup::tests::{Pretend, can_make_groups};
use crate::copy;
use crate::copy_worker::{Agent, STREAM};
use crate::exec::Runner;
use crate::test_host::PATIENCE;
use crate::test_host_v2::HostV2;
use guesthouse_guest_exec::pax::{DEFAULT_CP_DIR_MAX_BYTES, TAR_BLOCK_SIZE, encode_entry_headers};
use guesthouse_guest_exec::{
    CpOpen, CpPutOpen, CpResultPayload, FrameDecoder, FrameType, OpenKind, encode_frame,
};
use std::fs::{self, Permissions};
use std::os::unix::fs::{MetadataExt, symlink};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};
use std::thread;
use std::time::{Duration, Instant};

const WINDOW: u32 = 256 * 1024;
const LEAST_WINDOW: u32 = 65_536;

/// Temporary test workspace owned by the copy worker's user; restores dir modes before cleanup.
struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str) -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir()
            .canonicalize()
            .unwrap()
            .join(format!("exec-agent-{}-dircp-{tag}-{id}", std::process::id()));
        fs::create_dir(&root).unwrap();
        fs::set_permissions(&root, Permissions::from_mode(0o777)).unwrap();
        Self(root)
    }

    fn path(&self, rel: &str) -> String {
        self.0.join(rel).to_str().unwrap().to_owned()
    }

    fn names(&self) -> Vec<String> {
        let mut names: Vec<_> = fs::read_dir(&self.0)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }
}

fn make_tree_writable(path: &Path) {
    if let Ok(meta) = fs::symlink_metadata(path)
        && meta.is_dir()
    {
        let _ = fs::set_permissions(path, Permissions::from_mode(0o700));
        if let Ok(entries) = fs::read_dir(path) {
            for entry in entries.flatten() {
                make_tree_writable(&entry.path());
            }
        }
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        make_tree_writable(&self.0);
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn runner() -> Runner {
    Runner::new(None, (sys::effective_uid() == 0).then(|| "daemon".to_owned()))
}

fn host_v2(window: u32) -> (HostV2, Option<Pretend>) {
    let (runner, pretend) = (runner(), (!can_make_groups()).then(|| Pretend::new(false)));
    let group = pretend.as_ref().map(Pretend::opener);
    let mut host = HostV2::with_agent(4, move |ticket, open| match (&group, &open) {
        (None, open) => runner.serve_any(ticket, open),
        (Some(group), OpenKind::Exec(open)) => {
            runner.serve_in(Ok(group()), ticket, open, Instant::now());
        }
        (Some(group), open) => copy::serve(&runner, Ok(group()), ticket, open),
    })
    .0;
    assert_eq!(host.connect(32, window).initial_window, window);
    (host, pretend)
}

fn cp_get_dir(path: &str) -> OpenKind {
    OpenKind::CpGet(CpOpen { path: path.to_owned(), recursive: true })
}

fn cp_put_dir(path: &str, mode: Option<u32>) -> OpenKind {
    OpenKind::CpPut(CpPutOpen { path: path.to_owned(), size_hint: None, mode, recursive: true })
}

fn assert_refused(result: &CpResultPayload, needle: &str) {
    assert_eq!(result.error, Some(ExecError::StartFailed), "{result:?}");
    assert_eq!((result.files, result.bytes), (0, 0), "{result:?}");
    assert!(
        result.message.as_deref().is_some_and(|msg| msg.contains(needle)),
        "expected {needle:?} in {result:?}"
    );
}

fn some_bytes(len: usize) -> Vec<u8> {
    let mut state = 0x9E37_79B9_7F4A_7C15_u64;
    (0..len)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state as u8
        })
        .collect()
}

fn build_raw_header(name: &[u8], mode: u32, size: u64, typeflag: u8) -> [u8; TAR_BLOCK_SIZE] {
    let mut block = [0u8; TAR_BLOCK_SIZE];
    block[..name.len()].copy_from_slice(name);
    let write_oct = |slot: &mut [u8], val: u64| {
        let digits = slot.len() - 1;
        let text = format!("{val:0digits$o}");
        slot[..digits].copy_from_slice(text.as_bytes());
        slot[digits] = 0;
    };
    write_oct(&mut block[100..108], u64::from(mode & 0o777));
    write_oct(&mut block[108..116], 0);
    write_oct(&mut block[116..124], 0);
    write_oct(&mut block[124..136], size);
    write_oct(&mut block[136..148], 0);
    block[148..156].fill(b' ');
    block[156] = typeflag;
    block[257..263].copy_from_slice(b"ustar\0");
    block[263..265].copy_from_slice(b"00");
    let sum: u32 = block.iter().map(|&b| u32::from(b)).sum();
    block[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
    block
}

fn pax_record(key: &str, value: &str) -> Vec<u8> {
    let body = 1 + key.len() + 1 + value.len() + 1;
    let mut digits = 1usize;
    let total = loop {
        let cand = digits + body;
        let need = (cand.ilog10() as usize) + 1;
        if need == digits {
            break cand;
        }
        digits = need;
    };
    format!("{total} {key}={value}\n").into_bytes()
}

fn archive_with_pax(records: &[(&str, &str)], typeflag: u8, ustar_size: u64) -> Vec<u8> {
    let mut pax = Vec::new();
    for &(k, v) in records {
        pax.extend_from_slice(&pax_record(k, v));
    }
    let mut out = Vec::new();
    out.extend_from_slice(&build_raw_header(b"PaxHeaders.0/e", 0o644, pax.len() as u64, b'x'));
    out.extend_from_slice(&pax);
    let rem = pax.len() % TAR_BLOCK_SIZE;
    if rem != 0 {
        out.resize(out.len() + TAR_BLOCK_SIZE - rem, 0);
    }
    out.extend_from_slice(&build_raw_header(b"placeholder", 0o644, ustar_size, typeflag));
    out.extend_from_slice(&[0u8; TAR_BLOCK_SIZE * 2]);
    out
}

fn workers_with(scratch: &Scratch) -> Vec<String> {
    let is_staging = |file: &Path| {
        let name = file.file_name().and_then(|n| n.to_str());
        file.starts_with(&scratch.0) && name.is_some_and(|n| n.starts_with(".gh-cp-"))
    };
    fs::read_dir("/proc")
        .unwrap()
        .flatten()
        .filter_map(|entry| {
            let pid = entry.file_name().into_string().ok()?;
            pid.parse::<u32>().ok()?;
            let mut fds = fs::read_dir(entry.path().join("fd")).ok()?.flatten();
            fds.any(|fd| fs::read_link(fd.path()).is_ok_and(|p| is_staging(&p))).then_some(pid)
        })
        .collect()
}

fn send_signal(sig: &str, pid: &str) {
    assert!(Command::new("kill").args([sig, pid]).status().unwrap().success());
}

#[test]
fn round_trip_nested_empty_utf8_long_paths_binary_and_readonly_modes() {
    let scratch = Scratch::new("roundtrip");
    let src = scratch.0.join("src");
    let long_name = "f".repeat(140);
    let seg_a = "dir_alpha_".repeat(9);
    let seg_b = "dir_beta__".repeat(9);
    let deep_leaf = format!("{}.bin", "leaf_".repeat(20));
    let deep_rel = format!("{seg_a}/{seg_b}/{deep_leaf}");
    assert!(long_name.len() > 100 && deep_rel.len() > 260);

    let bin_bytes = some_bytes(3 * LEAST_WINDOW as usize + 123);
    fs::create_dir_all(src.join("empty_sub")).unwrap();
    fs::create_dir_all(src.join("nested/empty_child")).unwrap();
    fs::create_dir_all(src.join(&seg_a).join(&seg_b)).unwrap();
    fs::create_dir_all(src.join("ro_dir/ro_inner")).unwrap();

    fs::write(src.join("zero.txt"), b"").unwrap();
    fs::set_permissions(src.join("zero.txt"), Permissions::from_mode(0o644)).unwrap();

    fs::write(src.join("nested/Übung-日本語.txt"), b"utf8 payload").unwrap();
    fs::set_permissions(src.join("nested/Übung-日本語.txt"), Permissions::from_mode(0o640)).unwrap();

    fs::write(src.join(&long_name), b"long-name-content").unwrap();
    fs::set_permissions(src.join(&long_name), Permissions::from_mode(0o755)).unwrap();

    fs::write(src.join(&deep_rel), &bin_bytes).unwrap();
    fs::set_permissions(src.join(&deep_rel), Permissions::from_mode(0o600)).unwrap();

    fs::write(src.join("ro_dir/ro_inner/locked.txt"), b"readonly").unwrap();
    fs::set_permissions(src.join("ro_dir/ro_inner/locked.txt"), Permissions::from_mode(0o444)).unwrap();
    fs::set_permissions(src.join("empty_sub"), Permissions::from_mode(0o750)).unwrap();
    fs::set_permissions(src.join("ro_dir/ro_inner"), Permissions::from_mode(0o555)).unwrap();
    fs::set_permissions(src.join("ro_dir"), Permissions::from_mode(0o555)).unwrap();

    let expected_files = 5u64;
    let expected_bytes = (12 + 17 + bin_bytes.len() + 8) as u64;

    for (idx, window) in [LEAST_WINDOW, WINDOW].into_iter().enumerate() {
        let (mut host, _group) = host_v2(window);
        // Trailing slash on source directory path is allowed.
        let src_arg = if idx == 0 { format!("{}/", scratch.path("src")) } else { scratch.path("src") };
        host.open(1, &cp_get_dir(&src_arg));
        let got = host.finish(1);
        assert!(got.is_whole);
        assert_eq!(
            got.cp_result(),
            CpResultPayload { files: expected_files, bytes: expected_bytes, ..Default::default() }
        );

        let dst_name = format!("dst-{idx}");
        let dst_arg =
            if idx == 0 { format!("{}/", scratch.path(&dst_name)) } else { scratch.path(&dst_name) };
        host.open_with_file(2, &cp_put_dir(&dst_arg, Some(0o6750)), got.file.clone());
        let put = host.finish(2);
        assert_eq!(
            put.cp_result(),
            CpResultPayload { files: expected_files, bytes: expected_bytes, ..Default::default() }
        );

        let dst = scratch.0.join(&dst_name);
        assert_eq!(fs::metadata(&dst).unwrap().mode() & 0o7777, 0o750);
        assert!(dst.join("empty_sub").is_dir());
        assert_eq!(fs::metadata(dst.join("empty_sub")).unwrap().mode() & 0o7777, 0o750);
        assert!(dst.join("nested/empty_child").is_dir());
        assert_eq!(fs::read(dst.join("zero.txt")).unwrap(), b"");
        assert_eq!(fs::metadata(dst.join("zero.txt")).unwrap().mode() & 0o7777, 0o644);
        assert_eq!(fs::read(dst.join("nested/Übung-日本語.txt")).unwrap(), b"utf8 payload");
        assert_eq!(fs::metadata(dst.join("nested/Übung-日本語.txt")).unwrap().mode() & 0o7777, 0o640);
        assert_eq!(fs::read(dst.join(&long_name)).unwrap(), b"long-name-content");
        assert_eq!(fs::metadata(dst.join(&long_name)).unwrap().mode() & 0o7777, 0o755);
        assert_eq!(fs::read(dst.join(&deep_rel)).unwrap(), bin_bytes);
        assert_eq!(fs::metadata(dst.join(&deep_rel)).unwrap().mode() & 0o7777, 0o600);
        assert_eq!(fs::read(dst.join("ro_dir/ro_inner/locked.txt")).unwrap(), b"readonly");
        assert_eq!(fs::metadata(dst.join("ro_dir/ro_inner/locked.txt")).unwrap().mode() & 0o7777, 0o444);
        assert_eq!(fs::metadata(dst.join("ro_dir/ro_inner")).unwrap().mode() & 0o7777, 0o555);
        assert_eq!(fs::metadata(dst.join("ro_dir")).unwrap().mode() & 0o7777, 0o555);

        // Packing the unpacked destination again yields byte-for-byte identical archive output.
        host.open(3, &cp_get_dir(&scratch.path(&dst_name)));
        let got_again = host.finish(3);
        assert!(got_again.is_whole);
        assert_eq!(got_again.cp_result(), got.cp_result());
        assert_eq!(got_again.file, got.file);
    }
}

#[test]
fn empty_root_directory_round_trips_with_zero_files_and_bytes() {
    let (scratch, (mut host, _group)) = (Scratch::new("empty"), host_v2(WINDOW));
    fs::create_dir(scratch.path("empty_src")).unwrap();

    host.open(1, &cp_get_dir(&scratch.path("empty_src")));
    let got = host.finish(1);
    assert!(got.is_whole);
    assert_eq!(got.file, vec![0u8; TAR_BLOCK_SIZE * 2]);
    assert_eq!(got.cp_result(), CpResultPayload { files: 0, bytes: 0, ..Default::default() });

    // Publish with default permissions and with explicit read-only root mode.
    host.open_with_file(2, &cp_put_dir(&scratch.path("empty_dst"), None), got.file.clone());
    assert_eq!(host.finish(2).cp_result(), CpResultPayload { files: 0, bytes: 0, ..Default::default() });
    assert!(scratch.0.join("empty_dst").is_dir());
    assert_eq!(fs::read_dir(scratch.path("empty_dst")).unwrap().count(), 0);

    host.open_with_file(3, &cp_put_dir(&scratch.path("ro_empty"), Some(0o555)), got.file);
    assert_eq!(host.finish(3).cp_result(), CpResultPayload { files: 0, bytes: 0, ..Default::default() });
    assert_eq!(fs::metadata(scratch.path("ro_empty")).unwrap().mode() & 0o7777, 0o555);
}

#[test]
fn cp_get_refuses_symlinks_special_files_regular_files_and_bad_paths() {
    let (scratch, elsewhere, (mut host, _group)) =
        (Scratch::new("get-bad"), Scratch::new("get-outside"), host_v2(WINDOW));
    fs::write(elsewhere.path("secret"), b"secret").unwrap();
    fs::write(scratch.path("plain-file"), b"hi").unwrap();
    symlink(&elsewhere.0, scratch.path("root-link")).unwrap();
    fs::create_dir(scratch.path("has-link")).unwrap();
    fs::create_dir(scratch.path("has-link/sub")).unwrap();
    symlink(elsewhere.path("secret"), scratch.path("has-link/sub/escape")).unwrap();

    fs::create_dir(scratch.path("has-fifo")).unwrap();
    assert!(Command::new("mkfifo").arg(scratch.path("has-fifo/pipe")).status().unwrap().success());
    fs::create_dir(scratch.path("has-sock")).unwrap();
    let _sock = UnixListener::bind(scratch.path("has-sock/sock")).unwrap();
    let root_fifo = scratch.path("root-pipe");
    assert!(Command::new("mkfifo").arg(&root_fifo).status().unwrap().success());

    // Source root regular file (with and without trailing slash).
    for path in [scratch.path("plain-file"), format!("{}/", scratch.path("plain-file"))] {
        host.open(1, &cp_get_dir(&path));
        let got = host.finish(1);
        assert!(!got.is_whole);
        assert_refused(&got.cp_result(), "source is not a directory");
    }

    // Source root symlink and symlink in parent path.
    for (path, expected_skipped) in [
        (scratch.path("root-link"), scratch.path("root-link")),
        (format!("{}/", scratch.path("root-link")), scratch.path("root-link")),
        (scratch.path("root-link/sub"), scratch.path("root-link")),
    ] {
        host.open(1, &cp_get_dir(&path));
        let res = host.finish(1).cp_result();
        assert_refused(&res, "symbolic link");
        assert_eq!(res.skipped, vec![expected_skipped]);
    }

    // Nested symlink inside source directory.
    host.open(1, &cp_get_dir(&scratch.path("has-link")));
    let res = host.finish(1).cp_result();
    assert_refused(&res, "symbolic link");
    assert_eq!(res.skipped, vec!["sub/escape"]);
    assert_eq!(res.failure_kind, Some(guesthouse_guest_exec::CpFailureKind::PolicyDenied));

    // Special files at root and nested (must refuse immediately without hanging on FIFO).
    for path in [root_fifo, "/dev/null".to_owned(), scratch.path("has-fifo"), scratch.path("has-sock")] {
        let begun = Instant::now();
        host.open(1, &cp_get_dir(&path));
        let res = host.finish(1).cp_result();
        assert_refused(&res, "only directories and regular files are copied");
        assert_eq!(res.failure_kind, Some(guesthouse_guest_exec::CpFailureKind::PolicyDenied));
        assert!(begun.elapsed() < PATIENCE / 4);
    }

    // Windows-unsafe filenames inside Linux source directory.
    for (i, bad_name) in
        ["CON", "a:b", "bad<name", "trailing.", "trailing ", r"back\slash"].into_iter().enumerate()
    {
        let dir = scratch.0.join(format!("unsafe-{i}"));
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join(bad_name), b"x").unwrap();
        host.open(1, &cp_get_dir(dir.to_str().unwrap()));
        let res = host.finish(1).cp_result();
        assert_refused(&res, "unsafe path");
    }

    // Bad source paths (never quoting private path names in error messages).
    let long_path = "/x".repeat(3000);
    for (path, needle) in [
        ("", "the path is empty"),
        ("/tmp/private-name\0x", "zero byte"),
        ("/tmp/private-name/../etc", "a .. in it"),
        (long_path.as_str(), "too long"),
        (&scratch.path("missing-private-name"), "source is not there"),
    ] {
        host.open(1, &cp_get_dir(path));
        let res = host.finish(1).cp_result();
        assert_refused(&res, needle);
        assert!(!res.message.as_deref().unwrap_or("").contains("private-name"));
    }
}

#[test]
fn cp_put_refuses_existing_targets_and_bad_paths_without_modifying_anything() {
    let (scratch, elsewhere, (mut host, _group)) =
        (Scratch::new("put-exists"), Scratch::new("put-outside"), host_v2(WINDOW));
    let valid_archive = vec![0u8; TAR_BLOCK_SIZE * 2];

    fs::write(scratch.path("existing-file"), b"original").unwrap();
    fs::create_dir(scratch.path("existing-dir")).unwrap();
    fs::write(scratch.path("existing-dir/keep"), b"stay").unwrap();
    fs::write(elsewhere.path("target"), b"untouched").unwrap();
    symlink(elsewhere.path("target"), scratch.path("link-file")).unwrap();
    symlink(&elsewhere.0, scratch.path("link-dir")).unwrap();
    symlink(elsewhere.path("dangling"), scratch.path("link-dangling")).unwrap();

    // Existing file and existing directory (with/without trailing slash).
    for path in [
        scratch.path("existing-file"),
        scratch.path("existing-dir"),
        format!("{}/", scratch.path("existing-dir")),
    ] {
        host.open_with_file(1, &cp_put_dir(&path, None), valid_archive.clone());
        let res = host.finish(1).cp_result();
        assert_refused(
            &res,
            "destination already exists; refusing to overwrite or merge into an existing path",
        );
    }

    // Existing symlinks and symlink parent folder.
    for (path, expected_skipped) in [
        (scratch.path("link-file"), scratch.path("link-file")),
        (scratch.path("link-dir"), scratch.path("link-dir")),
        (format!("{}/", scratch.path("link-dir")), scratch.path("link-dir")),
        (scratch.path("link-dangling"), scratch.path("link-dangling")),
        (scratch.path("link-dir/new"), scratch.path("link-dir")),
    ] {
        host.open_with_file(1, &cp_put_dir(&path, None), valid_archive.clone());
        let res = host.finish(1).cp_result();
        assert_refused(&res, "symbolic link");
        assert_eq!(res.skipped, vec![expected_skipped]);
    }

    // Invalid destination paths.
    let long_path = "/x".repeat(3000);
    for path in [
        "",
        "/",
        "///",
        ".",
        "./",
        &scratch.path("."),
        &scratch.path("existing-dir/."),
        &scratch.path("existing-dir/./"),
        "..",
        &scratch.path("../escape"),
        &scratch.path("a\0b"),
        long_path.as_str(),
    ] {
        host.open_with_file(1, &cp_put_dir(path, None), valid_archive.clone());
        let res = host.finish(1).cp_result();
        assert_eq!(res.error, Some(ExecError::StartFailed), "path={path:?} -> {res:?}");
    }

    assert_eq!(fs::read(scratch.path("existing-file")).unwrap(), b"original");
    assert_eq!(fs::read(scratch.path("existing-dir/keep")).unwrap(), b"stay");
    assert_eq!(fs::read(elsewhere.path("target")).unwrap(), b"untouched");
    assert_eq!(
        scratch.names(),
        vec!["existing-dir", "existing-file", "link-dangling", "link-dir", "link-file"]
    );
}

#[test]
fn cp_put_rejects_malicious_and_malformed_archives_and_leaves_no_staging() {
    let (scratch, (mut host, _group)) = (Scratch::new("put-malformed"), host_v2(WINDOW));

    let mut valid_one = PaxWriter::new(Vec::new(), PaxLimits::default());
    valid_one.begin_file("ok.txt", 4, 0o644).unwrap();
    valid_one.write_file_chunk(b"test").unwrap();
    valid_one.end_file().unwrap();
    let (good_tar, _) = valid_one.finish().unwrap();

    let mut bad_checksum = good_tar.clone();
    bad_checksum[0] ^= 1;

    let mut trailing_garbage = good_tar.clone();
    trailing_garbage.extend_from_slice(&[0xAB; TAR_BLOCK_SIZE]);

    let build_entries = |entries: &[(&str, bool)]| {
        let mut out = Vec::new();
        for &(p, is_dir) in entries {
            let mode = if is_dir { 0o755 } else { 0o644 };
            out.extend_from_slice(
                &guesthouse_guest_exec::pax::encode_entry_headers(p, is_dir, 0, mode, true).unwrap(),
            );
        }
        out.extend_from_slice(&[0u8; TAR_BLOCK_SIZE * 2]);
        out
    };

    let mut cases: Vec<(&str, Vec<u8>)> = vec![
        ("hardlink", {
            let mut out = build_raw_header(b"hard", 0o644, 0, b'1').to_vec();
            out.extend_from_slice(&[0u8; TAR_BLOCK_SIZE * 2]);
            out
        }),
        ("symlink", {
            let mut out = build_raw_header(b"sym", 0o777, 0, b'2').to_vec();
            out.extend_from_slice(&[0u8; TAR_BLOCK_SIZE * 2]);
            out
        }),
        ("char-dev", {
            let mut out = build_raw_header(b"chr", 0o600, 0, b'3').to_vec();
            out.extend_from_slice(&[0u8; TAR_BLOCK_SIZE * 2]);
            out
        }),
        ("fifo", {
            let mut out = build_raw_header(b"fifo", 0o600, 0, b'6').to_vec();
            out.extend_from_slice(&[0u8; TAR_BLOCK_SIZE * 2]);
            out
        }),
        ("abs-path", archive_with_pax(&[("path", "/etc/evil")], b'0', 0)),
        ("dotdot", archive_with_pax(&[("path", "../escape")], b'0', 0)),
        ("nested-dotdot", archive_with_pax(&[("path", "sub/../escape")], b'0', 0)),
        ("win-con", archive_with_pax(&[("path", "CON")], b'0', 0)),
        ("win-colon", archive_with_pax(&[("path", "file:stream")], b'0', 0)),
        ("win-lt", archive_with_pax(&[("path", "bad<name")], b'0', 0)),
        ("win-dot", archive_with_pax(&[("path", "trailing.")], b'0', 0)),
        ("win-space", archive_with_pax(&[("path", "trailing ")], b'0', 0)),
        ("dup-file", build_entries(&[("a.txt", false), ("a.txt", false)])),
        ("dup-dir", build_entries(&[("d", true), ("d", true)])),
        ("conflict-file-dir", build_entries(&[("a", false), ("a/b.txt", false)])),
        ("empty-truncated", Vec::new()),
        ("truncated-eof", good_tar[..good_tar.len() - TAR_BLOCK_SIZE].to_vec()),
        ("bad-checksum", bad_checksum),
        ("trailing-garbage", trailing_garbage),
        (
            "oversized-pax-bytes",
            archive_with_pax(
                &[("path", "huge.bin"), ("size", &(DEFAULT_CP_DIR_MAX_BYTES + 1).to_string())],
                b'0',
                0,
            ),
        ),
    ];

    // Also include a stream that fails mid-unpack after creating a subdir + file inside staging.
    let mut partial_then_bad = encode_entry_headers("created_dir", true, 0, 0o555, true).unwrap();
    partial_then_bad
        .extend_from_slice(&encode_entry_headers("created_dir/ok.txt", false, 0, 0o644, true).unwrap());
    partial_then_bad.extend_from_slice(&build_raw_header(b"created_dir/evil", 0o777, 0, b'2'));
    partial_then_bad.extend_from_slice(&[0u8; TAR_BLOCK_SIZE * 2]);
    cases.push(("mid-stream-symlink", partial_then_bad));

    for (label, archive) in cases {
        let dst = scratch.path(&format!("out-{label}"));
        host.open_with_file(1, &cp_put_dir(&dst, None), archive);
        let res = host.finish(1).cp_result();
        assert_eq!(res.error, Some(ExecError::StartFailed), "{label}: {res:?}");
        assert!(!Path::new(&dst).exists(), "{label} should not publish destination");
        assert!(scratch.names().is_empty(), "{label} left staging entries behind: {:?}", scratch.names());
    }
}

/// Runs `put_dir_with_limits` directly on a socket pair with small limits or race hooks.
fn run_direct_put(
    open: CpPutOpen,
    home: Option<PathBuf>,
    archive: Vec<u8>,
    limits: PaxLimits,
    before_eof: Option<Box<dyn FnOnce() + Send>>,
) -> Result<Copied, Failure> {
    let (mut peer, worker_sock) = UnixStream::pair().unwrap();
    let driver = thread::spawn(move || {
        let mut decoder = FrameDecoder::at_frame_start();
        let mut buf = [0u8; 4096];
        let mut folder = None;
        loop {
            let (read, passed) = sys::receive(peer.as_fd(), &mut buf).unwrap();
            if read == 0 {
                return;
            }
            if passed.is_some() {
                folder = passed;
            }
            let mut left = &buf[..read];
            if let Some(frame) = decoder.next_frame(&mut left).unwrap() {
                assert_eq!((frame.kind, frame.payload.is_empty()), (FrameType::Open, true));
                assert!(folder.is_some());
                break;
            }
        }
        peer.write_all(&encode_frame(FrameType::Open, STREAM, &[]).unwrap()).unwrap();
        for chunk in archive.chunks(1024) {
            if peer.write_all(&encode_frame(FrameType::Data, STREAM, chunk).unwrap()).is_err() {
                return;
            }
            let mut credit_buf = [0u8; 64];
            let Ok((read, _)) = sys::receive(peer.as_fd(), &mut credit_buf) else { return };
            if read == 0 {
                return;
            }
            let mut left = &credit_buf[..read];
            let _ = decoder.next_frame(&mut left);
        }
        if let Some(hook) = before_eof {
            hook();
        }
        let _ = peer.write_all(&encode_frame(FrameType::Data, STREAM, &[]).unwrap());
        let mut sink = [0u8; 64];
        let _ = peer.read(&mut sink);
    });

    let mut agent = Agent::new(worker_sock);
    let result = put_dir_with_limits(&mut agent, &open, home.as_deref(), ".gh-cp-direct.tmp", limits);
    drop(agent);
    driver.join().unwrap();
    result
}

/// Runs `get_dir_with_limits` directly on a socket pair and returns received archive bytes.
fn run_direct_get(path: &str, home: Option<&Path>, limits: PaxLimits) -> Result<(Copied, Vec<u8>), Failure> {
    let (mut peer, worker_sock) = UnixStream::pair().unwrap();
    let reader = thread::spawn(move || {
        let mut decoder = FrameDecoder::at_frame_start();
        let mut out = Vec::new();
        let mut buf = vec![0u8; MAX_PAYLOAD_LEN];
        loop {
            match peer.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(read) => {
                    let mut left = &buf[..read];
                    while let Some(frame) = decoder.next_frame(&mut left).unwrap() {
                        assert_eq!(frame.kind, FrameType::Data);
                        assert!(!frame.payload.is_empty());
                        out.extend_from_slice(&frame.payload);
                    }
                }
            }
        }
        out
    });

    let mut agent = Agent::new(worker_sock);
    let result = get_dir_with_limits(&mut agent, path, home, limits);
    drop(agent);
    let archive = reader.join().unwrap();
    result.map(|copied| (copied, archive))
}

#[test]
fn unit_limits_depth_relative_home_and_concurrent_target_race() {
    let scratch = Scratch::new("unit-limits");
    let src = scratch.0.join("src");
    fs::create_dir(&src).unwrap();
    fs::write(src.join("a.txt"), b"12345").unwrap();
    fs::write(src.join("b.txt"), b"67890").unwrap();
    fs::write(src.join("c.txt"), b"abcde").unwrap();

    // Relative path via HOME works for both get and put.
    let (copied, archive) = run_direct_get("src/", Some(&scratch.0), PaxLimits::default()).unwrap();
    assert_eq!((copied.files, copied.bytes), (3, 15));

    let put_ok = run_direct_put(
        CpPutOpen { path: "rel_dst/".into(), size_hint: None, mode: None, recursive: true },
        Some(scratch.0.clone()),
        archive.clone(),
        PaxLimits::default(),
        None,
    )
    .unwrap();
    assert_eq!((put_ok.files, put_ok.bytes), (3, 15));
    assert_eq!(fs::read(scratch.0.join("rel_dst/b.txt")).unwrap(), b"67890");

    // Entry limit enforced on both get and put, preserving typed EntryLimit failure_kind.
    let tiny_entries = PaxLimits { max_entries: 2, ..PaxLimits::default() };
    let get_entry_err = run_direct_get("src", Some(&scratch.0), tiny_entries).unwrap_err();
    assert!(get_entry_err.why.message.contains("entries"));
    assert_eq!(get_entry_err.why.failure_kind, Some(guesthouse_guest_exec::CpFailureKind::EntryLimit));
    let err = run_direct_put(
        CpPutOpen { path: "too_many".into(), size_hint: None, mode: None, recursive: true },
        Some(scratch.0.clone()),
        archive.clone(),
        tiny_entries,
        None,
    )
    .unwrap_err();
    assert!(err.why.message.contains("entries"), "{}", err.why.message);
    assert_eq!(err.why.failure_kind, Some(guesthouse_guest_exec::CpFailureKind::EntryLimit));
    assert!(!scratch.0.join("too_many").exists() && !scratch.0.join(".gh-cp-direct.tmp").exists());

    // Byte limit enforced on both get and put, preserving typed ByteLimit failure_kind.
    let tiny_bytes = PaxLimits { max_bytes: 10, ..PaxLimits::default() };
    let get_byte_err = run_direct_get("src", Some(&scratch.0), tiny_bytes).unwrap_err();
    assert!(get_byte_err.why.message.contains("byte limit"));
    assert_eq!(get_byte_err.why.failure_kind, Some(guesthouse_guest_exec::CpFailureKind::ByteLimit));
    let err = run_direct_put(
        CpPutOpen { path: "too_big".into(), size_hint: None, mode: None, recursive: true },
        Some(scratch.0.clone()),
        archive.clone(),
        tiny_bytes,
        None,
    )
    .unwrap_err();
    assert!(err.why.message.contains("byte limit"), "{}", err.why.message);
    assert!(!scratch.0.join("too_big").exists() && !scratch.0.join(".gh-cp-direct.tmp").exists());

    // Excessive directory depth refused on get.
    let mut deep = scratch.0.join("deep");
    for i in 0..=MAX_DIR_DEPTH {
        deep.push(format!("d{i}"));
    }
    fs::create_dir_all(&deep).unwrap();
    let depth_err = run_direct_get("deep", Some(&scratch.0), PaxLimits::default()).unwrap_err();
    assert!(depth_err.why.message.contains("deeper than"), "{}", depth_err.why.message);

    // Target created concurrently before publish is refused without overwriting, and staging is cleaned.
    let race_dst = scratch.0.join("race_dst");
    let race_clone = race_dst.clone();
    let race_err = run_direct_put(
        CpPutOpen { path: "race_dst".into(), size_hint: None, mode: None, recursive: true },
        Some(scratch.0.clone()),
        archive,
        PaxLimits::default(),
        Some(Box::new(move || {
            fs::write(&race_clone, b"appeared-late").unwrap();
        })),
    )
    .unwrap_err();
    assert!(race_err.why.message.contains("destination already exists"), "{}", race_err.why.message);
    assert_eq!(fs::read(&race_dst).unwrap(), b"appeared-late");
    assert!(!scratch.0.join(".gh-cp-direct.tmp").exists());
}

#[test]
fn cancel_new_session_and_worker_kill_remove_staging_tree_with_readonly_subdir() {
    let (scratch, (mut host, _group)) = (Scratch::new("cleanup"), host_v2(WINDOW));
    let mut partial = encode_entry_headers("sub", true, 0, 0o555, true).unwrap();
    partial.extend_from_slice(&encode_entry_headers("sub/big.bin", false, 512 * 1024, 0o444, true).unwrap());
    partial.extend_from_slice(&vec![0x5Au8; 16 * 1024]);

    // 1) Polite cancel and 2) new session mid-transfer.
    for is_cancel in [true, false] {
        host.open(1, &cp_put_dir(&scratch.path("dst"), None));
        host.send(FrameType::Data, 1, &partial);
        let until = Instant::now() + PATIENCE;
        while !scratch.names().iter().any(|n| n.starts_with(".gh-cp-")) {
            assert!(Instant::now() < until, "staging dir was not created");
            thread::sleep(Duration::from_millis(5));
        }
        if is_cancel {
            host.cancel(1);
            assert_eq!(host.finish(1).cp_result().error, Some(ExecError::Cancelled));
        } else {
            host.connect(32, WINDOW);
        }
        assert!(scratch.names().is_empty(), "left behind: {:?}", scratch.names());
    }

    // 3) Hard SIGKILL on worker while staging contains a 0o555 read-only subdir with a 0o444 file.
    host.open(1, &cp_put_dir(&scratch.path("killed"), None));
    host.send(FrameType::Data, 1, &partial);
    let until = Instant::now() + PATIENCE;
    let stage_name = loop {
        if let Some(name) = scratch.names().into_iter().find(|n| n.starts_with(".gh-cp-")) {
            let sub = scratch.0.join(&name).join("sub");
            if sub.exists() {
                break name;
            }
        }
        assert!(Instant::now() < until, "staging subdir was not created");
        thread::sleep(Duration::from_millis(5));
    };
    let ro_dir = scratch.0.join(&stage_name).join("ro_dir");
    fs::create_dir(&ro_dir).unwrap();
    fs::write(ro_dir.join("locked.txt"), b"x").unwrap();
    fs::set_permissions(ro_dir.join("locked.txt"), Permissions::from_mode(0o444)).unwrap();
    fs::set_permissions(&ro_dir, Permissions::from_mode(0o555)).unwrap();

    let workers = workers_with(&scratch);
    let [worker] = &workers[..] else { panic!("expected one staging worker, got {workers:?}") };
    send_signal("-KILL", worker);
    let res = host.finish(1).cp_result();
    assert_eq!(res.error, Some(ExecError::ConnectionLost), "{res:?}");
    assert!(
        !res.message.as_deref().unwrap_or("").contains("may still be there"),
        "cleanup should have succeeded: {res:?}"
    );
    assert!(scratch.names().is_empty(), "staging tree left behind after SIGKILL: {:?}", scratch.names());
}

#[test]
fn cp_put_handles_implicit_dirs_and_explicit_dir_modes_arriving_after_children() {
    let (scratch, (mut host, _group)) = (Scratch::new("implicit-dirs"), host_v2(WINDOW));
    let mut writer = PaxWriter::new(Vec::new(), PaxLimits::default());
    writer.begin_file("a/b/file.txt", 5, 0o640).unwrap();
    writer.write_file_chunk(b"hello").unwrap();
    writer.end_file().unwrap();
    // Explicit directory entry arriving after its child file must still apply its requested mode.
    writer.write_dir("a", 0o555).unwrap();
    let (archive, stats) = writer.finish().unwrap();

    let dst = scratch.path("out");
    host.open_with_file(1, &cp_put_dir(&dst, None), archive);
    let res = host.finish(1).cp_result();
    assert_eq!(res, CpResultPayload { files: stats.files, bytes: stats.bytes, ..Default::default() });
    assert_eq!(fs::read(scratch.0.join("out/a/b/file.txt")).unwrap(), b"hello");
    assert_eq!(fs::metadata(scratch.0.join("out/a/b/file.txt")).unwrap().mode() & 0o7777, 0o640);
    assert_eq!(
        fs::metadata(scratch.0.join("out/a/b")).unwrap().mode() & 0o7777,
        sys::usual_dir_permissions()
    );
    assert_eq!(fs::metadata(scratch.0.join("out/a")).unwrap().mode() & 0o7777, 0o555);
}

#[test]
fn cp_get_cancel_mid_stream_ends_cleanly_without_eof() {
    let (scratch, (mut host, _group)) = (Scratch::new("get-cancel"), host_v2(LEAST_WINDOW));
    let src = scratch.0.join("big");
    fs::create_dir(&src).unwrap();
    fs::write(src.join("blob.bin"), some_bytes(8 * LEAST_WINDOW as usize)).unwrap();

    host.open(1, &cp_get_dir(src.to_str().unwrap()));
    // Wait until at least one DATA frame arrives, then cancel without granting further credit.
    loop {
        let frame = host.next();
        assert_eq!(frame.stream_id, 1);
        if frame.kind == FrameType::Data {
            assert!(!frame.payload.is_empty());
            break;
        }
    }
    host.cancel(1);
    loop {
        let frame = host.next();
        assert_eq!(frame.stream_id, 1);
        match frame.kind {
            FrameType::Data => assert!(!frame.payload.is_empty(), "cancelled cp_get must not emit EOF"),
            FrameType::Result => {
                let res = guesthouse_guest_exec::v2::decode_cp_result_v2(&frame.payload).unwrap();
                assert_eq!(res.error, Some(ExecError::Cancelled), "{res:?}");
                break;
            }
            other => panic!("unexpected frame after cancel: {other:?}"),
        }
    }
}
