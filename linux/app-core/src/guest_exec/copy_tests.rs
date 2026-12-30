use super::Timing;
use super::connect::{GuestPathStyle, GuestStream};
use super::copy::{CpOptions, run_cp_get, run_cp_get_to_sink, run_cp_put, run_cp_put_from_reader};
use super::copy_fs::{
    AnchoredDir, CommitError, CommitGate, CpSink, FOLDER_UNSUPPORTED_MESSAGE, validate_untrusted_name,
};
use super::mock::{OneStream, stream_pair, wait_until};
use super::mock_guest::{PATTERN, hex_digest};
use super::tests::{FarEnd, broker_and_guest, command, quick, run_kept};
use crate::testing::Scratch;
use guesthouse_guest_exec::{
    CpResult, CpResultPayload, ExecError, FrameType, INITIAL_CREDIT, MAX_PAYLOAD_LEN, ResultPayload,
};
use rustix::fs::{CWD, FileType, Mode, mknodat};
use sha2::{Digest, Sha256};
use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::fs::symlink;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::channel;
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const MIB: u64 = 1024 * 1024;
const GIB: u64 = 1024 * MIB;

fn quick_cp() -> CpOptions {
    CpOptions {
        cancel: Arc::new(AtomicBool::new(false)),
        timing: Timing {
            hello: Duration::from_millis(500),
            late: Duration::from_millis(100),
            after_cancel: Duration::from_millis(500),
            look: Duration::from_millis(5),
            write: Duration::from_secs(5),
        },
        wait: None,
        each_try: None,
        put_cancel_wait: None,
        put_frame_wait: None,
    }
}

struct HashingSink {
    hasher: Sha256,
    bytes: u64,
    prepared: bool,
    committed: bool,
}

impl HashingSink {
    fn new() -> Self {
        Self { hasher: Sha256::new(), bytes: 0, prepared: false, committed: false }
    }

    fn finish_hex(self) -> (u64, String, bool) {
        (self.bytes, hex_digest(self.hasher.finalize()), self.committed)
    }
}

impl CpSink for HashingSink {
    fn prepare(&mut self) -> io::Result<()> {
        self.prepared = true;
        Ok(())
    }

    fn write_chunk(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.hasher.update(bytes);
        self.bytes += bytes.len() as u64;
        Ok(())
    }

    fn commit(&mut self, is_cancelled: &dyn Fn() -> bool, gate: &CommitGate) -> Result<(), CommitError> {
        if is_cancelled() || !gate.claim_commit() {
            return Err(CommitError::Cancelled);
        }
        self.committed = true;
        Ok(())
    }
}

/// Deterministic chunk-indexed stream reader that hashes every byte it produces with `O(1)` memory.
struct SyntheticReader {
    remaining: u64,
    chunk_idx: u64,
    piece: Vec<u8>,
    pos: usize,
    valid: usize,
    hasher: Sha256,
}

impl SyntheticReader {
    fn new(total: u64) -> Self {
        Self {
            remaining: total,
            chunk_idx: 0,
            piece: PATTERN.repeat(MAX_PAYLOAD_LEN / PATTERN.len()),
            pos: 0,
            valid: 0,
            hasher: Sha256::new(),
        }
    }

    fn finish_hex(self) -> String {
        hex_digest(self.hasher.finalize())
    }
}

impl Read for SyntheticReader {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if self.pos == self.valid {
            if self.remaining == 0 {
                return Ok(0);
            }
            self.piece[..8].copy_from_slice(&self.chunk_idx.to_le_bytes());
            self.chunk_idx += 1;
            let len = self.remaining.min(self.piece.len() as u64) as usize;
            self.remaining -= len as u64;
            self.pos = 0;
            self.valid = len;
        }
        let take = (self.valid - self.pos).min(out.len());
        let slice = &self.piece[self.pos..self.pos + take];
        out[..take].copy_from_slice(slice);
        self.hasher.update(slice);
        self.pos += take;
        Ok(take)
    }
}

fn dir_entries(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

fn read_vm_hwm_kib() -> Option<u64> {
    let text = fs::read_to_string("/proc/self/status").ok()?;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("VmHWM:") {
            let number = rest.split_whitespace().next()?;
            return number.parse().ok();
        }
    }
    None
}

#[test]
fn cp_get_and_put_round_trip_real_files_empty_binary_and_multi_mib() {
    let scratch = Scratch::new();
    let (broker, guest, _port) = broker_and_guest(32);

    // 1. Empty 0-byte file round trip (Put then Get).
    let empty_src = scratch.write("empty.bin", b"");
    let put_empty = run_cp_put(&*broker, empty_src.to_str().unwrap(), "/guest/empty.bin", &quick_cp());
    assert_eq!(put_empty, CpResult { error: None, message: None, files: 1, bytes: 0, skipped: Vec::new() });
    assert_eq!(guest.read_file("/guest/empty.bin").as_deref(), Some(&b""[..]));

    let empty_dst = scratch.path("empty-out.bin");
    let get_empty = run_cp_get(&*broker, "/guest/empty.bin", empty_dst.to_str().unwrap(), &quick_cp());
    assert_eq!(get_empty, CpResult { error: None, message: None, files: 1, bytes: 0, skipped: Vec::new() });
    assert_eq!(fs::read(&empty_dst).unwrap(), b"");

    // 2. Exact INITIAL_CREDIT (256 KiB) boundary + binary NUL / non-UTF-8 bytes.
    let mut exact_credit = vec![0u8; INITIAL_CREDIT as usize];
    for (idx, byte) in exact_credit.iter_mut().enumerate() {
        *byte = (idx.wrapping_mul(31).wrapping_add(7) & 0xFF) as u8;
    }
    let exact_src = scratch.write("exact256k.bin", &exact_credit);
    broker.set_path_style(GuestPathStyle::Windows);
    let put_exact = run_cp_put(&*broker, exact_src.to_str().unwrap(), r"C:\work\", &quick_cp());
    broker.set_path_style(GuestPathStyle::Posix);
    assert_eq!(put_exact.error, None);
    assert_eq!(put_exact.bytes, u64::from(INITIAL_CREDIT));
    assert_eq!(guest.read_file(r"C:\work\exact256k.bin").as_deref(), Some(exact_credit.as_slice()));

    // 3. Multi-MiB real file on disk -> Put to trailing `/` dir -> Get into trailing `/` dir.
    let mut big = Vec::with_capacity((4 * MIB) as usize);
    for chunk_idx in 0u64..(4 * MIB / MAX_PAYLOAD_LEN as u64) {
        let mut block = PATTERN.repeat(MAX_PAYLOAD_LEN / PATTERN.len());
        block[..8].copy_from_slice(&chunk_idx.to_le_bytes());
        big.extend_from_slice(&block);
    }
    let expected_sha = hex_digest(Sha256::digest(&big));
    let big_src = scratch.write("payload.dat", &big);
    let put_big = run_cp_put(&*broker, big_src.to_str().unwrap(), "/guest/dir/", &quick_cp());
    assert_eq!(put_big.error, None);
    assert_eq!((put_big.files, put_big.bytes), (1, 4 * MIB));
    assert_eq!(guest.put_digest("/guest/dir/payload.dat"), Some((4 * MIB, expected_sha.clone())));

    let out_dir = scratch.path("download");
    fs::create_dir_all(&out_dir).unwrap();
    let dst_with_slash = format!("{}/", out_dir.display());
    let get_big = run_cp_get(&*broker, "/guest/dir/payload.dat", &dst_with_slash, &quick_cp());
    assert_eq!(get_big.error, None);
    assert_eq!((get_big.files, get_big.bytes), (1, 4 * MIB));
    let downloaded = fs::read(out_dir.join("payload.dat")).unwrap();
    assert_eq!(hex_digest(Sha256::digest(&downloaded)), expected_sha);
    assert_eq!(dir_entries(&out_dir), vec!["payload.dat"]);
}

#[test]
fn cp_get_and_put_stream_16_mib_synthetic_with_exact_sha256_and_bounded_credit() {
    let total = 16 * MIB;
    let (broker, guest, _port) = broker_and_guest(32);

    // 1. Streaming CpGet (16 MiB).
    let path = format!("synthetic:{total}");
    let (get_res, sink) = run_cp_get_to_sink(&*broker, &path, HashingSink::new(), &quick_cp());
    assert_eq!(get_res.error, None, "{get_res:?}");
    assert_eq!((get_res.files, get_res.bytes), (1, total));
    let (got_bytes, got_sha, committed) = sink.expect("sink returned").finish_hex();
    assert!(committed);
    assert_eq!((got_bytes, got_sha.clone()), guest.get_digest(&path).unwrap());
    assert!(
        broker.most_waiting.load(Ordering::Relaxed) <= (INITIAL_CREDIT as usize) * 2,
        "broker client queue exceeded credit bound: {}",
        broker.most_waiting.load(Ordering::Relaxed)
    );

    // 2. Streaming CpPut (16 MiB).
    let (put_res, reader) =
        run_cp_put_from_reader(&*broker, SyntheticReader::new(total), "sink:16mib", Some(total), &quick_cp());
    assert_eq!(put_res.error, None, "{put_res:?}");
    assert_eq!((put_res.files, put_res.bytes), (1, total));
    let sent_sha = reader.expect("reader returned").finish_hex();
    assert_eq!(guest.put_digest("sink:16mib"), Some((total, sent_sha)));
    assert!(
        broker.most_guest_waiting.load(Ordering::Relaxed) <= (INITIAL_CREDIT as usize) * 2,
        "broker guest queue exceeded credit bound: {}",
        broker.most_guest_waiting.load(Ordering::Relaxed)
    );
}

#[test]
#[ignore = "10 GiB streaming checksum test; run with --release -- --ignored --nocapture"]
fn cp_get_10_gib_synthetic_streaming_sha256_and_bounded_memory() {
    let total = 10 * GIB;
    let (broker, guest, _port) = broker_and_guest(32);
    let path = format!("synthetic:{total}");

    let started = Instant::now();
    let (result, sink) = run_cp_get_to_sink(&*broker, &path, HashingSink::new(), &quick_cp());
    let elapsed = started.elapsed();

    assert_eq!(result.error, None, "{result:?}");
    assert_eq!((result.files, result.bytes), (1, total));
    let (got_bytes, got_sha, committed) = sink.expect("sink returned").finish_hex();
    assert!(committed);
    let (sent_bytes, sent_sha) = guest.get_digest(&path).expect("guest recorded sha256");
    assert_eq!((got_bytes, got_sha.as_str()), (sent_bytes, sent_sha.as_str()));

    let most_waiting = broker.most_waiting.load(Ordering::Relaxed);
    let peak_rss_kib = read_vm_hwm_kib().unwrap_or(0);
    let mib_per_sec = (total as f64 / MIB as f64) / elapsed.as_secs_f64();
    eprintln!(
        "10 GiB CpGet: elapsed={:.2}s ({:.1} MiB/s), sha256={}, most_waiting={} B, VmHWM={} KiB",
        elapsed.as_secs_f64(),
        mib_per_sec,
        got_sha,
        most_waiting,
        peak_rss_kib,
    );
    assert!(most_waiting <= (INITIAL_CREDIT as usize) * 2, "unbounded queue: {most_waiting}");
    assert!(peak_rss_kib < 256 * 1024, "peak RSS grew past 256 MiB: {peak_rss_kib} KiB");
}

#[test]
#[ignore = "10 GiB streaming checksum test; run with --release -- --ignored --nocapture"]
fn cp_put_10_gib_synthetic_streaming_sha256_and_bounded_memory() {
    let total = 10 * GIB;
    let (broker, guest, _port) = broker_and_guest(32);

    let started = Instant::now();
    let (result, reader) =
        run_cp_put_from_reader(&*broker, SyntheticReader::new(total), "sink:10gib", Some(total), &quick_cp());
    let elapsed = started.elapsed();

    assert_eq!(result.error, None, "{result:?}");
    assert_eq!((result.files, result.bytes), (1, total));
    let sent_sha = reader.expect("reader returned").finish_hex();
    let (recv_bytes, recv_sha) = guest.put_digest("sink:10gib").expect("guest recorded sha256");
    assert_eq!((recv_bytes, recv_sha.as_str()), (total, sent_sha.as_str()));

    let most_guest_waiting = broker.most_guest_waiting.load(Ordering::Relaxed);
    let peak_rss_kib = read_vm_hwm_kib().unwrap_or(0);
    let mib_per_sec = (total as f64 / MIB as f64) / elapsed.as_secs_f64();
    eprintln!(
        "10 GiB CpPut: elapsed={:.2}s ({:.1} MiB/s), sha256={}, most_guest_waiting={} B, VmHWM={} KiB",
        elapsed.as_secs_f64(),
        mib_per_sec,
        recv_sha,
        most_guest_waiting,
        peak_rss_kib,
    );
    assert!(most_guest_waiting <= (INITIAL_CREDIT as usize) * 2, "unbounded queue: {most_guest_waiting}");
    assert!(peak_rss_kib < 256 * 1024, "peak RSS grew past 256 MiB: {peak_rss_kib} KiB");
}

/// Sink that pauses credit return while `paused` is true so tests can verify that a stalled `cp`
/// never blocks a concurrent `exec` on the same multiplexed connection.
struct PausableHashingSink {
    inner: HashingSink,
    paused: Arc<(Mutex<bool>, Condvar)>,
    first_chunk: Option<std::sync::mpsc::Sender<()>>,
    chunk_delay: Duration,
}

impl CpSink for PausableHashingSink {
    fn prepare(&mut self) -> io::Result<()> {
        self.inner.prepare()
    }

    fn write_chunk(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.inner.write_chunk(bytes)?;
        if let Some(tx) = self.first_chunk.take() {
            let _ = tx.send(());
        }
        let (lock, cond) = &*self.paused;
        let _guard = cond.wait_while(lock.lock().unwrap(), |paused| *paused).unwrap();
        if !self.chunk_delay.is_zero() {
            thread::sleep(self.chunk_delay);
        }
        Ok(())
    }

    fn commit(&mut self, is_cancelled: &dyn Fn() -> bool, gate: &CommitGate) -> Result<(), CommitError> {
        self.inner.commit(is_cancelled, gate)
    }
}

#[test]
fn concurrent_exec_finishes_in_milliseconds_during_active_and_stalled_cp() {
    let (broker, guest, _port) = broker_and_guest(32);

    // 1. Actively streaming CpGet (8 MiB, paced slightly so it stays mid-stream) + concurrent exec.
    {
        let total = 8 * MIB;
        let path = format!("synthetic:{total}");
        let paused = Arc::new((Mutex::new(false), Condvar::new()));
        let (first_tx, first_rx) = channel();
        let broker_cp = Arc::clone(&broker);
        let path_cp = path.clone();
        let cp_thread = thread::spawn(move || {
            let sink = PausableHashingSink {
                inner: HashingSink::new(),
                paused,
                first_chunk: Some(first_tx),
                chunk_delay: Duration::from_millis(2),
            };
            let (res, sink) = run_cp_get_to_sink(&*broker_cp, &path_cp, sink, &quick_cp());
            (res, sink.expect("sink returned").inner.finish_hex())
        });

        first_rx.recv_timeout(Duration::from_secs(5)).expect("cp started streaming");

        let exec_started = Instant::now();
        let exec_res = run_kept(&*broker, command("say", &["hello-during-cp", ""]), &quick());
        let exec_elapsed = exec_started.elapsed();
        eprintln!("concurrent exec during active 8 MiB cp_get: {exec_elapsed:?}");
        assert_eq!((exec_res.exit_code(), exec_res.error()), (Some(0), None));
        assert_eq!(exec_res.stdout, "hello-during-cp");
        assert!(
            exec_elapsed < Duration::from_millis(200),
            "concurrent exec took too long during active cp: {exec_elapsed:?}"
        );
        assert!(!cp_thread.is_finished(), "exec should finish well before the large cp finishes");

        let (cp_res, (got_bytes, got_sha, committed)) = cp_thread.join().unwrap();
        assert_eq!(cp_res.error, None, "{cp_res:?}");
        assert!(committed);
        assert_eq!((got_bytes, got_sha), guest.get_digest(&path).unwrap());
    }

    // 2. Stalled CpGet credit slows ONLY CpGet, NOT concurrent exec!
    {
        let total = 2 * MIB;
        let path = format!("synthetic:{total}");
        let paused = Arc::new((Mutex::new(true), Condvar::new()));
        let paused_cp = Arc::clone(&paused);
        let (first_tx, first_rx) = channel();
        let broker_cp = Arc::clone(&broker);
        let path_cp = path.clone();
        let cp_thread = thread::spawn(move || {
            let sink = PausableHashingSink {
                inner: HashingSink::new(),
                paused: paused_cp,
                first_chunk: Some(first_tx),
                chunk_delay: Duration::ZERO,
            };
            let (res, sink) = run_cp_get_to_sink(&*broker_cp, &path_cp, sink, &quick_cp());
            (res, sink.expect("sink returned").inner.finish_hex())
        });

        first_rx.recv_timeout(Duration::from_secs(5)).expect("cp received first chunk");
        let cp_stream_id = *guest.opened().last().unwrap();
        wait_until("cp_get exhausted initial credit", || {
            guest.sent(cp_stream_id) == u64::from(INITIAL_CREDIT)
        });

        let exec_started = Instant::now();
        let exec_res = run_kept(&*broker, command("say", &["fast-while-get-stalled", ""]), &quick());
        let exec_elapsed = exec_started.elapsed();
        eprintln!("concurrent exec during stalled cp_get credit: {exec_elapsed:?}");
        assert_eq!((exec_res.exit_code(), exec_res.error()), (Some(0), None));
        assert_eq!(exec_res.stdout, "fast-while-get-stalled");
        assert!(
            exec_elapsed < Duration::from_millis(200),
            "exec blocked behind stalled cp_get: {exec_elapsed:?}"
        );
        assert_eq!(
            guest.sent(cp_stream_id),
            u64::from(INITIAL_CREDIT),
            "stalled cp_get must still be paused at its credit limit"
        );

        // Release pause and verify stalled cp_get resumes cleanly to completion.
        *paused.0.lock().unwrap() = false;
        paused.1.notify_all();
        let (cp_res, (got_bytes, got_sha, committed)) = cp_thread.join().unwrap();
        assert_eq!(cp_res.error, None, "{cp_res:?}");
        assert!(committed);
        assert_eq!((got_bytes, got_sha), guest.get_digest(&path).unwrap());
    }

    // 3. Stalled CpPut credit slows ONLY CpPut, NOT concurrent exec!
    {
        let opts = quick_cp();
        let cancel = opts.cancel.clone();
        let broker_put = Arc::clone(&broker);
        let put_thread = thread::spawn(move || {
            let (res, _) = run_cp_put_from_reader(
                &*broker_put,
                SyntheticReader::new(2 * MIB),
                "stall-credit",
                Some(2 * MIB),
                &opts,
            );
            res
        });

        wait_until("cp_put stalled at initial credit", || {
            guest.opened().last().is_some_and(|&sid| guest.put_received(sid) == u64::from(INITIAL_CREDIT))
        });

        let exec_started = Instant::now();
        let exec_res = run_kept(&*broker, command("say", &["fast-while-put-stalled", ""]), &quick());
        let exec_elapsed = exec_started.elapsed();
        eprintln!("concurrent exec during stalled cp_put credit: {exec_elapsed:?}");
        assert_eq!((exec_res.exit_code(), exec_res.error()), (Some(0), None));
        assert_eq!(exec_res.stdout, "fast-while-put-stalled");
        assert!(
            exec_elapsed < Duration::from_millis(200),
            "exec blocked behind stalled cp_put: {exec_elapsed:?}"
        );

        cancel.store(true, Ordering::Release);
        let put_res = put_thread.join().unwrap();
        assert_eq!(put_res.error, Some(ExecError::Cancelled), "{put_res:?}");
    }
}

#[test]
fn malicious_guest_paths_names_and_target_symlinks_write_zero_bytes_outside_target_dir() {
    let scratch = Scratch::new();
    let target_dir = scratch.path("safe/target");
    let outside_dir = scratch.path("outside");
    fs::create_dir_all(&target_dir).unwrap();
    fs::create_dir_all(&outside_dir).unwrap();
    let secret = outside_dir.join("secret.txt");
    fs::write(&secret, b"do-not-touch").unwrap();

    // 1. Direct untrusted-name validation rejects traversal, absolute paths, drives, devices, ADS,
    //    trailing dots/spaces, and control characters.
    let anchored = AnchoredDir::open(&target_dir).unwrap();
    for bad in [
        "../../evil",
        "/etc/passwd",
        r"C:\evil",
        "CON.txt",
        "con",
        "NUL.tar.gz",
        "COM1.log",
        "LPT9",
        "foo:stream",
        "file.txt::$DATA",
        "trailing.",
        "trailing ",
        "bad\x07name",
        "bad\nname",
        "bad\0name",
        ".",
        "..",
        "",
    ] {
        assert!(validate_untrusted_name(bad).is_err(), "must reject {bad:?}");
        assert!(anchored.check_target_name(bad, true).is_err(), "anchored must reject {bad:?}");
    }

    let (broker, guest, _port) = broker_and_guest(32);
    let target_slash = format!("{}/", target_dir.display());

    // 2. Malicious basenames derived from remote_src when dst is a directory are rejected BEFORE
    //    sending OPEN (guest never sees a single stream).
    for bad_remote in [
        r"C:\work\CON.txt",
        r"C:\work\foo:stream",
        "/tmp/..",
        "/tmp/.",
        "/tmp/dir/",
        r"C:\work\",
        "/tmp/trail.",
        "/tmp/trail ",
        "/tmp/ctrl\x1bname",
        "C:",
    ] {
        let res = run_cp_get(&*broker, bad_remote, &target_slash, &quick_cp());
        assert_eq!(res.error, Some(ExecError::StartFailed), "{bad_remote}: {res:?}");
    }
    assert!(guest.opened().is_empty(), "invalid names must be rejected before OPEN");
    assert!(dir_entries(&target_dir).is_empty());

    // 3. Symlink placed inside target_dir pointing outside: refused, ZERO bytes written outside!
    let evil_link = target_dir.join("victim.txt");
    symlink(&secret, &evil_link).unwrap();
    let res_link_in_dir = run_cp_get(&*broker, "/guest/victim.txt", &target_slash, &quick_cp());
    assert_eq!(res_link_in_dir.error, Some(ExecError::StartFailed), "{res_link_in_dir:?}");
    assert_eq!(fs::read(&secret).unwrap(), b"do-not-touch");

    // 4. Direct symlink destination (no trailing slash) and symlink target directory (with and
    //    without trailing slash): final-component symlinks are all refused before OPEN!
    let res_direct_link = run_cp_get(&*broker, "/guest/a.txt", evil_link.to_str().unwrap(), &quick_cp());
    assert_eq!(res_direct_link.error, Some(ExecError::StartFailed), "{res_direct_link:?}");

    let dir_link = scratch.path("link-dir");
    symlink(&outside_dir, &dir_link).unwrap();
    for dst in [dir_link.display().to_string(), format!("{}/", dir_link.display())] {
        let res = run_cp_get(&*broker, "/guest/a.txt", &dst, &quick_cp());
        assert_eq!(res.error, Some(ExecError::StartFailed), "dst={dst}: {res:?}");
    }
    assert!(guest.opened().is_empty(), "symlink destinations must fail before OPEN");
    assert_eq!(dir_entries(&outside_dir), vec!["secret.txt"]);
    assert_eq!(fs::read(&secret).unwrap(), b"do-not-touch");

    // 5. Remote paths containing `../../`, `/etc/passwd`, `C:\evil` when copying into `target_dir/`
    //    never escape `target_dir`: only the validated basename inside `target_dir` can be written.
    for (style, remote, expected_name) in [
        (GuestPathStyle::Posix, "../../evil", "evil"),
        (GuestPathStyle::Posix, "/etc/passwd", "passwd"),
        (GuestPathStyle::Windows, r"C:\evil", "evil"),
    ] {
        broker.set_path_style(style);
        guest.add_file(remote, b"confined-bytes".to_vec());
        let res = run_cp_get(&*broker, remote, &target_slash, &quick_cp());
        assert_eq!(res.error, None, "{remote}: {res:?}");
        assert_eq!(fs::read(target_dir.join(expected_name)).unwrap(), b"confined-bytes");
    }
    broker.set_path_style(GuestPathStyle::Posix);
    assert!(!scratch.path("evil").exists());
    assert!(!scratch.path("safe/evil").exists());
    assert_eq!(dir_entries(&outside_dir), vec!["secret.txt"]);
}

#[test]
fn symlink_directory_and_fifo_local_sources_are_refused_safely() {
    let scratch = Scratch::new();
    let (broker, guest, _port) = broker_and_guest(32);

    // 1. Local symlink source -> refused & reported in `skipped`.
    let real_file = scratch.write("real.txt", b"secret");
    let link_src = scratch.path("sym.txt");
    symlink(&real_file, &link_src).unwrap();
    let link_str = link_src.to_str().unwrap();
    let sym_res = run_cp_put(&*broker, link_str, "/guest/sym.txt", &quick_cp());
    assert_eq!(sym_res.error, Some(ExecError::StartFailed));
    assert_eq!(sym_res.skipped, vec![link_str.to_owned()]);
    assert_eq!((sym_res.files, sym_res.bytes), (0, 0));

    // 2. Local directory source (with and without trailing `/`) -> clear folder-format-pending error.
    let folder = scratch.path("my-folder");
    fs::create_dir_all(&folder).unwrap();
    for src in [folder.display().to_string(), format!("{}/", folder.display())] {
        let dir_res = run_cp_put(&*broker, &src, "/guest/folder", &quick_cp());
        assert_eq!(dir_res.error, Some(ExecError::StartFailed));
        assert_eq!(dir_res.message.as_deref(), Some(FOLDER_UNSUPPORTED_MESSAGE));
    }

    // 3. Local FIFO (named pipe) -> refused immediately without blocking on open!
    let fifo = scratch.path("named.pipe");
    mknodat(CWD, &fifo, FileType::Fifo, Mode::from_raw_mode(0o600), 0).unwrap();
    let fifo_res = run_cp_put(&*broker, fifo.to_str().unwrap(), "/guest/pipe", &quick_cp());
    assert_eq!(fifo_res.error, Some(ExecError::StartFailed));
    assert!(fifo_res.message.as_deref().unwrap_or("").contains("non-regular"), "{fifo_res:?}");

    // 4. Local file with invalid Windows basename uploaded to remote trailing `\` -> refused!
    let con_file = scratch.write("CON.txt", b"hello");
    broker.set_path_style(GuestPathStyle::Windows);
    let con_res = run_cp_put(&*broker, con_file.to_str().unwrap(), r"C:\work\", &quick_cp());
    broker.set_path_style(GuestPathStyle::Posix);
    assert_eq!(con_res.error, Some(ExecError::StartFailed));
    assert!(guest.opened().is_empty(), "all refused local sources must fail before OPEN");
}

#[test]
fn toctou_symlink_swap_before_commit_refuses_rename_and_unlinks_temp_file() {
    let scratch = Scratch::new();
    let target_dir = scratch.path("dir");
    let outside = scratch.write("outside.txt", b"untouched");
    fs::create_dir_all(&target_dir).unwrap();

    let anchored = AnchoredDir::open(&target_dir).unwrap();
    let mut temp = anchored.create_temp().unwrap();
    assert!(temp.is_unnamed(), "expected O_TMPFILE primary staging on Linux");
    temp.write_all(b"new-content").unwrap();
    assert!(dir_entries(&target_dir).is_empty(), "O_TMPFILE staging must create zero dir entries");

    // Swap a symlink into the final name right before commit!
    symlink(&outside, target_dir.join("target.txt")).unwrap();
    let err = match temp.commit("target.txt", &|| false, &CommitGate::new()) {
        Err(CommitError::Io(err)) => err,
        other => panic!("expected io permission error, got {other:?}"),
    };
    assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
    assert_eq!(fs::read(&outside).unwrap(), b"untouched");
    assert_eq!(dir_entries(&target_dir), vec!["target.txt"], "temp file must be unlinked on failed commit");
}

#[test]
fn interrupted_cp_get_deletes_temp_file_and_leaves_existing_target_untouched() {
    let scratch = Scratch::new();
    let target_dir = scratch.path("out");
    fs::create_dir_all(&target_dir).unwrap();
    let existing = target_dir.join("precious.bin");
    fs::write(&existing, b"original-precious-data").unwrap();
    let existing_str = existing.to_str().unwrap();

    // 1. Mid-transfer disconnect (`drop-after:131072`).
    {
        let (broker, _guest, _port) = broker_and_guest(32);
        let res = run_cp_get(&*broker, "drop-after:131072", existing_str, &quick_cp());
        assert_eq!(res.error, Some(ExecError::ConnectionLost), "{res:?}");
        assert_eq!(fs::read(&existing).unwrap(), b"original-precious-data");
        assert_eq!(dir_entries(&target_dir), vec!["precious.bin"]);
    }

    // 2. Missing EOF DATA before RESULT ok (`missing-eof:131072`).
    {
        let (broker, _guest, _port) = broker_and_guest(32);
        let res = run_cp_get(&*broker, "missing-eof:131072", existing_str, &quick_cp());
        assert_eq!(res.error, Some(ExecError::ConnectionLost), "{res:?}");
        assert!(res.message.as_deref().unwrap_or("").contains("end-of-file"), "{res:?}");
        assert_eq!(fs::read(&existing).unwrap(), b"original-precious-data");
        assert_eq!(dir_entries(&target_dir), vec!["precious.bin"]);
    }

    // 3. Unexpected DATA after EOF (`data-after-eof:65536`).
    {
        let (broker, _guest, _port) = broker_and_guest(32);
        let res = run_cp_get(&*broker, "data-after-eof:65536", existing_str, &quick_cp());
        assert_eq!(res.error, Some(ExecError::ConnectionLost), "{res:?}");
        assert_eq!(fs::read(&existing).unwrap(), b"original-precious-data");
        assert_eq!(dir_entries(&target_dir), vec!["precious.bin"]);
    }

    // 4. Guest error mid-transfer (`fail-after:131072`).
    {
        let (broker, _guest, _port) = broker_and_guest(32);
        let res = run_cp_get(&*broker, "fail-after:131072", existing_str, &quick_cp());
        assert_eq!(res.error, Some(ExecError::ConnectionLost), "{res:?}");
        assert_eq!(fs::read(&existing).unwrap(), b"original-precious-data");
        assert_eq!(dir_entries(&target_dir), vec!["precious.bin"]);
    }

    // 5. Cancel mid-transfer into a brand-new path -> no final file, no temp file left!
    {
        let (broker, guest, _port) = broker_and_guest(32);
        let new_file = target_dir.join("aborted.bin");
        let opts = quick_cp();
        let cancel = opts.cancel.clone();
        let broker_cp = Arc::clone(&broker);
        let new_str = new_file.to_str().unwrap().to_owned();
        let handle = thread::spawn(move || {
            let mut reader_path = format!("synthetic:{}", 32 * MIB);
            // Make sure we cancel while data is actively flowing.
            let _ = &mut reader_path;
            run_cp_get(&*broker_cp, &reader_path, &new_str, &opts)
        });
        wait_until("cp_get sent initial bytes", || {
            guest.opened().first().is_some_and(|&sid| guest.sent(sid) > 0)
        });
        cancel.store(true, Ordering::Release);
        let res = handle.join().unwrap();
        assert_eq!(res.error, Some(ExecError::Cancelled), "{res:?}");
        assert!(!new_file.exists(), "partial file must not be published under final name");
        assert_eq!(dir_entries(&target_dir), vec!["precious.bin"], "no temp file may remain");
    }
}

#[test]
fn cp_put_handles_early_guest_error_premature_ok_and_mid_transfer_disconnect() {
    let scratch = Scratch::new();
    let payload = vec![b'A'; 512 * 1024];
    let src = scratch.write("upload.bin", &payload);
    let src_str = src.to_str().unwrap();

    // 1. Immediate early guest error on OPEN -> stops sending immediately and returns guest CpResult.
    {
        let (broker, _guest, _port) = broker_and_guest(32);
        let res = run_cp_put(&*broker, src_str, "reject-early", &quick_cp());
        assert_eq!(res.error, Some(ExecError::StartFailed), "{res:?}");
        assert!(res.message.as_deref().unwrap_or("").contains("permission denied"), "{res:?}");
    }

    // 2. Guest directory rejection on OPEN.
    {
        let (broker, _guest, _port) = broker_and_guest(32);
        let res = run_cp_put(&*broker, src_str, "dir:/guest/folder", &quick_cp());
        assert_eq!(res.error, Some(ExecError::StartFailed), "{res:?}");
        assert!(res.message.as_deref().unwrap_or("").contains("folder"), "{res:?}");
    }

    // 3. Guest error mid-upload after 128 KiB -> stops sending immediately and returns guest error.
    {
        let (broker, _guest, _port) = broker_and_guest(32);
        let res = run_cp_put(&*broker, src_str, "reject-after:131072", &quick_cp());
        assert_eq!(res.error, Some(ExecError::StartFailed), "{res:?}");
        assert!(res.message.as_deref().unwrap_or("").contains("no space"), "{res:?}");
    }

    // 4. Premature RESULT ok before EOF sent -> rejected as ConnectionLost.
    {
        let (broker, _guest, _port) = broker_and_guest(32);
        let res = run_cp_put(&*broker, src_str, "premature-ok", &quick_cp());
        assert_eq!(res.error, Some(ExecError::ConnectionLost), "{res:?}");
    }

    // 5. Disconnect mid-upload -> ConnectionLost.
    {
        let (broker, _guest, _port) = broker_and_guest(32);
        let res = run_cp_put(&*broker, src_str, "drop-put-after:131072", &quick_cp());
        assert_eq!(res.error, Some(ExecError::ConnectionLost), "{res:?}");
    }
}

#[test]
fn cp_distinguishes_before_open_agent_unreachable_from_after_open_connection_lost() {
    let scratch = Scratch::new();
    let dst = scratch.path("out.bin");

    // 1. Disconnect during HELLO (before OPEN sent) -> AgentUnreachable.
    {
        let (near, far) = stream_pair();
        let connector = OneStream::new(near);
        let far_handle = thread::spawn(move || {
            let mut far = FarEnd::of(far);
            let _ = far.wait_for(FrameType::Hello);
            far.stream.shutdown_both().unwrap();
        });
        let res = run_cp_get(&connector, "/tmp/a", dst.to_str().unwrap(), &quick_cp());
        far_handle.join().unwrap();
        assert_eq!(res.error, Some(ExecError::AgentUnreachable), "{res:?}");
        assert!(!dst.exists());
    }

    // 2. Disconnect right after OPEN arrives -> ConnectionLost.
    {
        let (near, far) = stream_pair();
        let connector = OneStream::new(near);
        let far_handle = thread::spawn(move || {
            let mut far = FarEnd::of(far);
            far.answer_hello();
            let open = far.wait_for(FrameType::Open);
            assert_eq!(open.stream_id, 1);
            far.stream.shutdown_both().unwrap();
        });
        let res = run_cp_get(&connector, "/tmp/a", dst.to_str().unwrap(), &quick_cp());
        far_handle.join().unwrap();
        assert_eq!(res.error, Some(ExecError::ConnectionLost), "{res:?}");
        assert!(!dst.exists());
    }

    // 3. Guest sends ResultPayload::Exec on a cp stream -> ConnectionLost.
    {
        let (near, far) = stream_pair();
        let connector = OneStream::new(near);
        let far_handle = thread::spawn(move || {
            let mut far = FarEnd::of(far);
            far.answer_hello();
            let _ = far.wait_for(FrameType::Open);
            far.finish(&ResultPayload::failed_exec(ExecError::StartFailed, "wrong kind"));
        });
        let res = run_cp_get(&connector, "/tmp/a", dst.to_str().unwrap(), &quick_cp());
        far_handle.join().unwrap();
        assert_eq!(res.error, Some(ExecError::ConnectionLost), "{res:?}");
        assert!(!dst.exists());
    }
}

/// Stream wrapper that sets `cancel` at an exact write boundary after HELLO:
/// - `split_after == None`: right after the full `OPEN` frame is written (before `flush`).
/// - `split_after == Some(n)`: after writing `n` bytes of the first `DATA` frame (mid-frame).
struct CancelOnWriteStream<S> {
    inner: S,
    cancel: Arc<AtomicBool>,
    split_after: Option<usize>,
    writes_after_hello: usize,
    hello_done: bool,
    fired: bool,
}

impl<S: Read> Read for CancelOnWriteStream<S> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        if n > 0 {
            self.hello_done = true;
        }
        Ok(n)
    }
}

impl<S: Write> Write for CancelOnWriteStream<S> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if !self.hello_done || self.fired {
            return self.inner.write(buf);
        }
        self.writes_after_hello += 1;
        match self.split_after {
            None if self.writes_after_hello == 1 => {
                let n = self.inner.write(buf)?;
                assert_eq!(n, buf.len());
                self.fired = true;
                self.cancel.store(true, Ordering::Release);
                Ok(n)
            }
            Some(part) if self.writes_after_hello == 2 => {
                let n = self.inner.write(&buf[..part.min(buf.len())])?;
                self.fired = true;
                self.cancel.store(true, Ordering::Release);
                Ok(n)
            }
            _ => self.inner.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

impl<S: GuestStream> GuestStream for CancelOnWriteStream<S> {
    fn set_timeouts(&self, read: Duration, write: Duration) -> io::Result<()> {
        self.inner.set_timeouts(read, write)
    }

    fn shutdown_both(&self) -> io::Result<()> {
        self.inner.shutdown_both()
    }
}

#[test]
fn cp_cancel_right_after_full_open_or_mid_data_frame_still_sends_cancel_and_keeps_guest_result() {
    let scratch = Scratch::new();
    let src = scratch.write("upload.bin", vec![b'P'; 128 * 1024]);
    let dst = scratch.path("download.bin");
    let warning = "unfinished .gh-cp- file may still remain";

    for (split_after, guest_error, expected_msg) in [
        (None, ExecError::Cancelled, warning),
        (None, ExecError::ConnectionLost, "guest cleanup timed out"),
        (Some(17), ExecError::Cancelled, warning),
        (Some(17), ExecError::ConnectionLost, "guest cleanup timed out"),
    ] {
        let options = quick_cp();
        let (near, far) = stream_pair();
        let stream = CancelOnWriteStream {
            inner: near,
            cancel: options.cancel.clone(),
            split_after,
            writes_after_hello: 0,
            hello_done: false,
            fired: false,
        };
        let connector = OneStream::new(stream);
        let msg = expected_msg.to_owned();
        let far_handle = thread::spawn(move || {
            let mut far = FarEnd::of(far);
            far.answer_hello();
            let _ = far.wait_for(FrameType::Open);
            let _ = far.wait_for(FrameType::Cancel);
            far.finish(&ResultPayload::Cp(CpResultPayload {
                error: Some(guest_error),
                message: Some(msg),
                files: 0,
                bytes: 0,
                skipped: Vec::new(),
                failure_kind: None,
            }));
        });
        let res = run_cp_put(&connector, src.to_str().unwrap(), "/guest/dst.bin", &options);
        far_handle.join().unwrap();
        assert_eq!(res.error, Some(guest_error), "split={split_after:?}: {res:?}");
        assert_eq!(res.message.as_deref(), Some(expected_msg), "split={split_after:?}: {res:?}");
    }

    // Same full-OPEN boundary on `run_cp_get`.
    for (guest_error, expected_msg) in
        [(ExecError::Cancelled, warning), (ExecError::ConnectionLost, "guest worker stuck")]
    {
        let options = quick_cp();
        let (near, far) = stream_pair();
        let stream = CancelOnWriteStream {
            inner: near,
            cancel: options.cancel.clone(),
            split_after: None,
            writes_after_hello: 0,
            hello_done: false,
            fired: false,
        };
        let connector = OneStream::new(stream);
        let msg = expected_msg.to_owned();
        let far_handle = thread::spawn(move || {
            let mut far = FarEnd::of(far);
            far.answer_hello();
            let _ = far.wait_for(FrameType::Open);
            let _ = far.wait_for(FrameType::Cancel);
            far.finish(&ResultPayload::Cp(CpResultPayload {
                error: Some(guest_error),
                message: Some(msg),
                files: 0,
                bytes: 0,
                skipped: Vec::new(),
                failure_kind: None,
            }));
        });
        let res = run_cp_get(&connector, "/guest/src.bin", dst.to_str().unwrap(), &options);
        far_handle.join().unwrap();
        assert_eq!(res.error, Some(guest_error), "{res:?}");
        assert_eq!(res.message.as_deref(), Some(expected_msg), "{res:?}");
    }
}
