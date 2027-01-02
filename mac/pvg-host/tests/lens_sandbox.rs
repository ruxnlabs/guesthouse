// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! `<run_dir>/lens-events.jsonl` across Seatbelt and process boundaries.
//!
//! The first three tests drive the real `guesthouse-pvg-host` through QEMU's greeting: no log
//! unless asked for, a V1 log written through a descriptor opened before Seatbelt while the run
//! folder itself stays refused, and a planted symlink that ends the process instead of being
//! followed (gated on `debug_assertions` because `Host::start` relies on `GUESTHOUSE_KOSM=stub`
//! and `GUESTHOUSE_PVG_FRAME_DIR`, which `environment::development` strips in release builds).
//! The last test shares a small log between a sandboxed child and an unconfined parent.
#![cfg(target_os = "macos")]

use guesthouse_helper_mac::jail;
use guesthouse_helper_mac::lens_log::{
    LENS_EVENTS_FILE, LENS_EVENTS_PREVIOUS_FILE, LensEvent, LensLog, MAX_EVENT_LINE_BYTES, RotationMode,
    StampedEvent,
};
use std::env;
use std::ffi::{c_char, c_int};
use std::fs::{self, File};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus};
use std::thread;
use std::time::{Duration, Instant};

const CHILD_VAR: &str = "LENS_SANDBOX_TEST_CHILD";
const ROOT_VAR: &str = "LENS_SANDBOX_TEST_ROOT";
const WAIT: Duration = Duration::from_secs(15);

unsafe extern "C" {
    fn sandbox_check(pid: libc::pid_t, operation: *const c_char, kind: c_int, ...) -> c_int;
}

fn is_sandboxed(pid: u32) -> bool {
    // SAFETY: null operation asks only whether `pid` has a Seatbelt sandbox active.
    unsafe { sandbox_check(pid.cast_signed(), std::ptr::null(), 0) == 1 }
}

fn refused<T>(res: std::io::Result<T>) -> bool {
    matches!(res, Err(e) if e.kind() == ErrorKind::PermissionDenied)
}

fn wait_for(what: &str, mut check: impl FnMut() -> bool) {
    let deadline = Instant::now() + WAIT;
    while !check() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        thread::sleep(Duration::from_millis(5));
    }
}

/// A folder of the test's own, with a name short enough for the sockets in it.
struct Root(PathBuf);

impl Root {
    fn new(name: &str) -> Root {
        let dir = env::temp_dir().join(format!("ghl-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Root(fs::canonicalize(&dir).unwrap())
    }
}

impl Drop for Root {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Kills and reaps a spawned test child on drop if it was not already waited to exit.
struct ChildGuard {
    child: Option<Child>,
}

impl ChildGuard {
    fn new(child: Child) -> Self {
        Self { child: Some(child) }
    }

    fn id(&self) -> u32 {
        self.child.as_ref().expect("child still active").id()
    }

    fn try_wait(&mut self) -> std::io::Result<Option<ExitStatus>> {
        match self.child.as_mut() {
            Some(child) => {
                let status = child.try_wait()?;
                if status.is_some() {
                    self.child = None;
                }
                Ok(status)
            }
            None => Ok(None),
        }
    }

    fn wait_bounded(&mut self, timeout: Duration, detail: impl FnOnce() -> String) -> ExitStatus {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(status) = self.try_wait().unwrap() {
                return status;
            }
            assert!(Instant::now() < deadline, "child did not exit within {timeout:?}:\n{}", detail());
            thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// One V1 row, taken apart strictly: this crate has no JSON parser among its dependencies.
struct Row<'a> {
    pid: u32,
    seq: u64,
    kind: &'a str,
    data: Vec<(&'a str, &'a str)>,
}

impl<'a> Row<'a> {
    /// `vm` is the name as it stands in the file, escaped.
    fn parse(line: &'a str, vm: &str) -> Option<Row<'a>> {
        let (pid, rest) = line.strip_prefix("{\"id\":\"h")?.split_once('-')?;
        let (seq, rest) = rest.split_once("\",\"ts_ns\":")?;
        let (ts_ns, rest) = rest.split_once(",\"guest_ts_ns\":null,\"source\":\"host\",\"vm\":\"")?;
        let (kind, rest) = rest.strip_prefix(vm)?.strip_prefix("\",\"kind\":\"")?.split_once('"')?;
        let data = rest.strip_prefix(",\"pid\":null,\"proc\":null,\"data\":{")?.strip_suffix("}}")?;
        (ts_ns.parse::<u64>().ok()? > 0).then_some(())?;
        Some(Row {
            pid: pid.parse().ok()?,
            seq: seq.parse().ok()?,
            kind,
            data: data.split(',').map(member).collect::<Option<_>>()?,
        })
    }

    fn get(&self, key: &str) -> Option<&'a str> {
        self.data.iter().find(|(name, _)| *name == key).map(|&(_, value)| value)
    }

    fn number(&self, key: &str) -> Option<u64> {
        self.get(key)?.parse().ok()
    }
}

/// `"key":value` of a flat payload: an integer, a boolean, `null` or a plain word in quotes.
fn member(text: &str) -> Option<(&str, &str)> {
    let word = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_');
    let (key, value) = text.strip_prefix('"')?.split_once("\":")?;
    let quoted = value.strip_prefix('"').and_then(|v| v.strip_suffix('"'));
    let plain = matches!(value, "null" | "true" | "false") || value.parse::<i64>().is_ok();
    (word(key) && (plain || quoted.is_some_and(word))).then_some((key, value))
}

/// Every line of `text` as a row, and nothing between or after them.
fn rows<'a>(text: &'a str, vm: &str) -> Vec<Row<'a>> {
    assert!(text.ends_with('\n'), "the log must end with a whole line: {text:?}");
    for banned in ["possible_causes", "NaN", "Infinity"] {
        assert!(!text.contains(banned), "{banned} in:\n{text}");
    }
    text.lines()
        .map(|line| {
            assert!(line.len() <= MAX_EVENT_LINE_BYTES, "{} bytes: {line}", line.len());
            Row::parse(line, vm).unwrap_or_else(|| panic!("not a V1 row: {line}"))
        })
        .collect()
}

/// Subtests driving the real `guesthouse-pvg-host` binary with development-only environment
/// overrides (`GUESTHOUSE_KOSM=stub`, `GUESTHOUSE_PVG_FRAME_DIR`, `GUESTHOUSE_NO_FRAME_SYNC_BROKER`).
/// Release builds ignore development switches via `environment::development`, so gate these tests
/// to debug builds to avoid false failures under `cargo test --release`.
#[cfg(debug_assertions)]
mod binary_host_tests {
    use super::*;
    use guesthouse_helper_mac::link::{MESSAGE_BYTES, send};
    use std::io::{Read, Write};
    use std::os::fd::AsFd;
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::os::unix::net::UnixStream;
    use std::process::Stdio;

    const RAM_GPA: u64 = 0x4000_0000;
    const RAM_BYTES: u64 = 1 << 20;
    const HOSTMEM_BYTES: u64 = 16 << 20;

    const HELLO: u32 = 1;
    const RANGE: u32 = 2;
    const RESET: u32 = 5;
    const DOORBELL: u32 = 6;
    const EARLY_FB: u32 = 9;
    const HOSTMEM: u32 = 10;
    const REPLY: u32 = 0x80;
    const READY: u32 = 0x82;

    fn wire_msg(kind: u32, a: u64, b: u64, c: u64) -> [u8; MESSAGE_BYTES] {
        let mut m = [0u8; MESSAGE_BYTES];
        m[0..4].copy_from_slice(&kind.to_le_bytes());
        m[8..16].copy_from_slice(&a.to_le_bytes());
        m[16..24].copy_from_slice(&b.to_le_bytes());
        m[24..32].copy_from_slice(&c.to_le_bytes());
        m
    }

    fn shared_file(path: &Path, bytes: u64) -> File {
        let file = File::options().read(true).write(true).create(true).truncate(true).open(path).unwrap();
        file.set_len(bytes).unwrap();
        file
    }

    /// The real `guesthouse-pvg-host`, with this test in QEMU's place. The folder is its run folder.
    struct Host {
        child: Child,
        dir: PathBuf,
        qemu: Option<UnixStream>,
        /// The other end of the guest's doorbell, held open as QEMU holds it.
        _bell: UnixStream,
    }

    impl Host {
        /// Starts it with `vars` and says QEMU's greeting to the end.
        fn start(dir: &Path, vars: &[(&str, &str)]) -> Host {
            let frame_dir = dir.join("frames");
            fs::create_dir_all(&frame_dir).unwrap();
            let ram = shared_file(&dir.join("ram.bin"), RAM_BYTES);
            // A file, not a pipe: the keeper it starts holds the same stderr for as long as QEMU lives.
            let stderr = File::create(dir.join("stderr.txt")).unwrap();
            let name = dir.file_name().unwrap().to_str().unwrap();
            let mut cmd = Command::new(env!("CARGO_BIN_EXE_guesthouse-pvg-host"));
            for unset in ["GUESTHOUSE_JAIL", "GUESTHOUSE_LENS_EVENTS", "GUESTHOUSE_VM_NAME"] {
                cmd.env_remove(unset);
            }
            cmd.env("GUESTHOUSE_KOSM", "stub")
                .env("GUESTHOUSE_NO_FRAME_SYNC_BROKER", "1")
                .env(guesthouse_pvg_host::sandbox::ENV_FRAME_DIR, &frame_dir)
                .envs(vars.iter().copied())
                .arg("--socket")
                .arg(dir.join("host.sock"))
                .arg("--control")
                .arg(dir.join("control.sock"))
                .args(["--frames", &format!("guesthouse.{name}"), "--modes", "640x480@60"])
                .stdin(Stdio::null())
                .stderr(stderr);
            let (bell, held) = UnixStream::pair().unwrap();
            bell.set_nonblocking(true).unwrap();
            let mut host = Host { child: cmd.spawn().unwrap(), dir: dir.to_owned(), qemu: None, _bell: held };

            let mut qemu = host.connect("host.sock");
            qemu.set_read_timeout(Some(WAIT)).unwrap();
            send(
                &qemu,
                &{
                    let mut m = wire_msg(HELLO, 1, 0, 0);
                    m[4] = 1;
                    m
                },
                None,
            )
            .unwrap();
            send(&qemu, &wire_msg(RANGE, RAM_GPA, RAM_BYTES, 0), Some(ram.as_fd())).unwrap();
            assert_eq!(read_kind(&mut qemu), READY);
            send(&qemu, &wire_msg(DOORBELL, 0, 0, 0), Some(bell.as_fd())).unwrap();
            host.qemu = Some(qemu);
            host
        }

        fn connect(&mut self, socket: &str) -> UnixStream {
            let deadline = Instant::now() + WAIT;
            loop {
                match UnixStream::connect(self.dir.join(socket)) {
                    Ok(stream) => return stream,
                    Err(why) => {
                        let ended = self.child.try_wait().unwrap();
                        assert!(
                            ended.is_none() && Instant::now() < deadline,
                            "{socket}: {why} (ended: {ended:?})\n{}",
                            self.stderr()
                        );
                        thread::sleep(Duration::from_millis(10));
                    }
                }
            }
        }

        fn control(&mut self, line: &str) -> String {
            let mut stream = self.connect("control.sock");
            stream.set_read_timeout(Some(WAIT)).unwrap();
            writeln!(stream, "{line}").unwrap();
            let mut reply = String::new();
            stream.read_to_string(&mut reply).unwrap();
            reply.trim().to_owned()
        }

        /// An answer to `status` comes from the serving loop, which runs only after Seatbelt.
        fn assert_serving_confined(&mut self) {
            let status = self.control("status");
            assert!(status.starts_with("ok picture "), "unexpected status: {status}");
            assert!(is_sandboxed(self.child.id()), "pvg-host must run inside Seatbelt");
        }

        fn qemu(&mut self) -> &mut UnixStream {
            self.qemu.as_mut().unwrap()
        }

        fn stderr(&self) -> String {
            fs::read_to_string(self.dir.join("stderr.txt")).unwrap_or_default()
        }

        fn wait(&mut self) -> ExitStatus {
            let deadline = Instant::now() + WAIT;
            loop {
                if let Some(status) = self.child.try_wait().unwrap() {
                    return status;
                }
                assert!(Instant::now() < deadline, "pvg-host did not end:\n{}", self.stderr());
                thread::sleep(Duration::from_millis(10));
            }
        }

        /// A reset, then QEMU's end, which is the process's ordinary end too.
        fn finish(&mut self) {
            let qemu = self.qemu();
            send(qemu, &wire_msg(RESET, 0, 0, 0), None).unwrap();
            assert_eq!(read_kind(qemu), REPLY);
            self.qemu = None;
            let status = self.wait();
            assert!(status.success(), "pvg-host ended with {status:?}:\n{}", self.stderr());
        }
    }

    impl Drop for Host {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    fn read_kind(qemu: &mut UnixStream) -> u32 {
        let mut message = [0u8; MESSAGE_BYTES];
        qemu.read_exact(&mut message).unwrap();
        u32::from_le_bytes(message[0..4].try_into().unwrap())
    }

    #[test]
    fn pvg_host_binary_off_by_default_is_quiet_and_wakes_on_lens_ask_under_seatbelt() {
        use guesthouse_helper_mac::lens_ask::{AskDepth, LENS_ASK_FILE, LENS_GPU_FILE, LensAskLease};
        for (name, vars) in [("unset", &[][..]), ("zero", &[("GUESTHOUSE_LENS_EVENTS", "0")][..])] {
            let root = Root::new(name);
            let mut host = Host::start(&root.0, vars);
            host.assert_serving_confined();

            // Pre-opened files exist (0600) before Seatbelt, but the log stays empty while quiet.
            for file in [LENS_EVENTS_FILE, LENS_ASK_FILE, LENS_GPU_FILE] {
                let meta = fs::symlink_metadata(root.0.join(file)).unwrap();
                assert!(meta.file_type().is_file(), "{name}: {file} missing");
                assert_eq!(meta.permissions().mode() & 0o777, 0o600, "{name}: {file} mode");
            }
            thread::sleep(Duration::from_millis(250));
            assert_eq!(
                fs::metadata(root.0.join(LENS_EVENTS_FILE)).unwrap().len(),
                0,
                "{name}: quiet helper must write nothing to lens-events.jsonl"
            );

            // Asking through `lens-ask` wakes the already-sandboxed helper without a restart.
            let lease = LensAskLease::acquire(&root.0, AskDepth::Light, 0).unwrap().unwrap();
            wait_for("on-demand gpu.vram sample", || {
                fs::read_to_string(root.0.join(LENS_EVENTS_FILE))
                    .is_ok_and(|text| text.contains("\"kind\":\"gpu.vram\""))
            });
            drop(lease);
            host.finish();
        }
    }

    #[test]
    fn pvg_host_binary_enabled_writes_v1_jsonl_pre_seatbelt_and_keeps_run_dir_confined() {
        let root = Root::new("on");
        let log = root.0.join(LENS_EVENTS_FILE);
        let mut host = Host::start(
            &root.0,
            &[("GUESTHOUSE_LENS_EVENTS", "1"), ("GUESTHOUSE_VM_NAME", "win\"test\\mac")],
        );
        let hostmem = shared_file(&root.0.join("hostmem.bin"), HOSTMEM_BYTES);
        send(host.qemu(), &wire_msg(HOSTMEM, HOSTMEM_BYTES, 0, 0), Some(hostmem.as_fd())).unwrap();
        host.assert_serving_confined();

        // A picture that can be written where frames may go, so the refusal below is Seatbelt's and
        // not the lack of a picture.
        send(host.qemu(), &wire_msg(EARLY_FB, RAM_GPA, 64 | (64 << 32), 64 * 64 * 4), None).unwrap();
        let allowed = root.0.join("frames/shot.ppm");
        wait_for("the early picture", || host.control(&format!("frame {}", allowed.display())) == "ok 64 64");
        assert!(allowed.is_file());
        let escape = root.0.join("escape.ppm");
        let reply = host.control(&format!("frame {}", escape.display()));
        assert!(reply.starts_with("error "), "the run folder must stay refused, got: {reply}");
        assert!(!escape.exists());

        // The sampler runs once a second, on a thread started after Seatbelt.
        let sampled = format!("\"hostmem_bytes\":{HOSTMEM_BYTES}}}");
        wait_for("a gpu.vram sample", || fs::read_to_string(&log).is_ok_and(|text| text.contains(&sampled)));
        let pid = host.child.id();
        host.finish();

        let meta = fs::symlink_metadata(&log).unwrap();
        assert!(meta.file_type().is_file());
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);
        let text = fs::read_to_string(&log).unwrap();
        let rows = rows(&text, r#"win\"test\\mac"#);
        for (row, seq) in rows.iter().zip(1..) {
            assert_eq!((row.pid, row.seq), (pid, seq), "ids must count up from 1:\n{text}");
        }
        assert!(rows.iter().all(|row| row.get("cap_exceeded").is_none()), "{text}");
        let sample = rows
            .iter()
            .find(|row| row.kind == "gpu.vram" && row.number("hostmem_bytes") == Some(HOSTMEM_BYTES))
            .unwrap_or_else(|| panic!("no gpu.vram sample in:\n{text}"));
        assert!(sample.get("used_bytes").is_some_and(|v| v == "null" || v.parse::<u64>().is_ok()), "{text}");
        assert_eq!(sample.get("cap_bytes"), Some("null"), "{text}");
        assert!(
            sample.get("recommended_max_bytes").is_some_and(|v| v == "null" || v.parse::<u64>().is_ok()),
            "{text}"
        );
        assert!(sample.number("footprint_bytes").is_some_and(|bytes| bytes > 0), "{text}");
    }

    #[test]
    fn pvg_host_binary_refuses_preplaced_symlink_fail_closed() {
        use guesthouse_helper_mac::lens_ask::{LENS_ASK_FILE, LENS_GPU_FILE};
        for (tag, file, vars) in [
            ("link-log", LENS_EVENTS_FILE, &[("GUESTHOUSE_LENS_EVENTS", "1")][..]),
            ("link-ask", LENS_ASK_FILE, &[][..]),
            ("link-gpu", LENS_GPU_FILE, &[][..]),
        ] {
            let root = Root::new(tag);
            let outside = root.0.join("outside.dat");
            fs::write(&outside, "untouched\n").unwrap();
            symlink(&outside, root.0.join(file)).unwrap();

            let mut host = Host::start(&root.0, vars);
            // QEMU's end stays open: the process has to end for the symlink, not because QEMU went.
            let status = host.wait();
            let stderr = host.stderr();
            assert_eq!(status.code(), Some(1), "{tag}: must fail closed:\n{stderr}");
            let why = std::io::Error::from_raw_os_error(libc::ELOOP).to_string();
            assert!(stderr.contains(&why), "{tag}: expected {why:?} in:\n{stderr}");
            assert_eq!(fs::read_to_string(&outside).unwrap(), "untouched\n");
            assert!(fs::symlink_metadata(root.0.join(file)).unwrap().is_symlink());
        }
    }
}

const CAP: u64 = 4096;
const CAP_VM: &str = "cap-vm";
/// Each its own log: two processes meet at the cap only once in each.
const ROUNDS: usize = 8;

fn cap_event(n: u64) -> LensEvent {
    if n.is_multiple_of(2) {
        return LensEvent::VmResumed { paused_ms: Some(n) };
    }
    LensEvent::GpuPresent {
        seq: n,
        present_time: n * 16_666_667,
        slot: Some(1),
        width: 1920,
        height: 1080,
        zero_copy: true,
        gpu_ns: None,
    }
}

/// Fills `log` from event 2 on, once `other` is ready to do the same. Event 1 is written before,
/// so each side is in every log. Returns how many rows went in.
fn fill_together(log: &mut LensLog, cache: &Path, round: usize, me: &str, other: &str) -> u64 {
    assert!(log.write_event(StampedEvent::now(cap_event(1))));
    fs::write(cache.join(format!("{me}-{round}")), b"").unwrap();
    let theirs = cache.join(format!("{other}-{round}"));
    let deadline = Instant::now() + WAIT;
    while !theirs.exists() {
        assert!(Instant::now() < deadline, "{me}: {other} never came to round {round}");
        std::hint::spin_loop();
    }
    let mut written = 1;
    while log.write_event(StampedEvent::now(cap_event(written + 1))) {
        written += 1;
    }
    written
}

#[test]
fn seatbelt_child_and_unconfined_parent_concurrent_cap_enforcement() {
    const NAME: &str = "seatbelt_child_and_unconfined_parent_concurrent_cap_enforcement";
    if env::var(CHILD_VAR).as_deref() == Ok(NAME) {
        sandboxed_cap_writer(&PathBuf::from(env::var_os(ROOT_VAR).unwrap()));
        return;
    }

    let root = Root::new("cap");
    let cache = root.0.join("cache");
    fs::create_dir_all(&cache).unwrap();
    let runs: Vec<PathBuf> = (0..ROUNDS).map(|round| root.0.join(format!("run-{round}"))).collect();
    for run in &runs {
        fs::create_dir_all(run).unwrap();
    }
    let output = File::create(root.0.join("child.txt")).unwrap();
    let mut child = ChildGuard::new(
        Command::new(env::current_exe().unwrap())
            .env(CHILD_VAR, NAME)
            .env(ROOT_VAR, &root.0)
            .env_remove("GUESTHOUSE_JAIL")
            .args(["--exact", NAME, "--nocapture"])
            .stdout(output.try_clone().unwrap())
            .stderr(output)
            .spawn()
            .unwrap(),
    );
    let child_pid = child.id();
    let said = || fs::read_to_string(root.0.join("child.txt")).unwrap_or_default();
    wait_for("the child to be confined", || {
        assert!(child.try_wait().unwrap().is_none(), "the child ended early:\n{}", said());
        cache.join("confined").exists()
    });
    assert!(is_sandboxed(child_pid));
    assert!(!is_sandboxed(std::process::id()));

    let mut parent_rows = Vec::new();
    for (round, run) in runs.iter().enumerate() {
        let mut log = LensLog::open(run, CAP_VM, CAP)
            .unwrap()
            .with_rotation_mode(RotationMode::StopAtCap)
            .with_present_rollup(false);
        parent_rows.push(fill_together(&mut log, &cache, round, "parent", "child"));
    }
    let status = child.wait_bounded(WAIT, said);
    assert!(status.success(), "the child failed ({status:?}):\n{}", said());

    for (run, parent_count) in runs.iter().zip(parent_rows) {
        let text = fs::read_to_string(run.join(LENS_EVENTS_FILE)).unwrap();
        let bytes = text.len() as u64;
        assert!(bytes <= CAP, "{bytes} bytes are over the shared cap");
        assert!(bytes > CAP - 512, "{bytes} bytes: the writers stopped before the cap");
        let rows = rows(&text, CAP_VM);
        let of = |pid: u32| rows.iter().filter(move |row| row.pid == pid);
        let (ours, theirs) = (of(std::process::id()).count(), of(child_pid).count());
        let ours_events = of(std::process::id()).filter(|row| row.kind != "log.full").count();
        assert_eq!(ours_events as u64, parent_count);
        assert!(theirs >= 1, "nothing from the sandboxed child:\n{text}");
        assert_eq!(ours + theirs, rows.len(), "a row of neither writer:\n{text}");
        for pid in [std::process::id(), child_pid] {
            let pid_rows: Vec<_> = of(pid).collect();
            let total = pid_rows.len();
            for (idx, (row, n)) in pid_rows.into_iter().zip(1..).enumerate() {
                assert_eq!(row.seq, n, "rows lost or out of order:\n{text}");
                if idx + 1 == total && row.kind == "log.full" {
                    assert_eq!(row.number("max_bytes"), Some(CAP), "{text}");
                    continue;
                }
                if n % 2 == 0 {
                    assert_eq!((row.kind, row.number("paused_ms")), ("vm.pause", Some(n)), "{text}");
                } else {
                    assert_eq!((row.kind, row.number("seq")), ("gpu.present", Some(n)), "{text}");
                    assert_eq!(row.get("gpu_ns"), Some("null"), "{text}");
                }
            }
        }
        assert_eq!(rows.last().map(|r| r.kind), Some("log.full"), "missing closing log.full:\n{text}");
        assert_eq!(rows.iter().filter(|r| r.kind == "log.full").count(), 1, "duplicate log.full:\n{text}");
    }
}

fn sandboxed_cap_writer(root: &Path) {
    let cache = root.join("cache");
    let run = |round: usize| root.join(format!("run-{round}"));
    let mut logs: Vec<LensLog> = (0..ROUNDS)
        .map(|round| {
            LensLog::open(&run(round), CAP_VM, CAP)
                .unwrap()
                .with_rotation_mode(RotationMode::StopAtCap)
                .with_present_rollup(false)
        })
        .collect();
    let probe = File::open(run(0).join(LENS_EVENTS_FILE)).unwrap();

    jail::pvg_host(std::slice::from_ref(&cache), &[]).unwrap().expect("the sandbox must be on");
    assert!(is_sandboxed(std::process::id()));
    let log = run(0).join(LENS_EVENTS_FILE);
    assert!(refused(fs::read(&log)), "reading the log by its path must be refused");
    assert!(refused(File::options().append(true).open(&log)), "opening the log must be refused");
    assert!(refused(File::create(run(0).join("new.txt"))), "a new file must be refused");
    assert!(refused(fs::read_dir(run(0))), "listing the run folder must be refused");
    assert!(LensLog::open(&run(0), CAP_VM, CAP).is_err(), "a second open must be refused");
    // Without `flock` working under Seatbelt, writes are skipped rather than appended unlocked.
    probe.try_lock().expect("flock must work on a descriptor from before Seatbelt");
    drop(probe);

    fs::write(cache.join("confined"), b"").unwrap();
    for (round, log) in logs.iter_mut().enumerate() {
        fill_together(log, &cache, round, "child", "parent");
    }
}

#[test]
fn seatbelt_child_ring2_rotation_and_one_second_rollup_preserve_late_fault() {
    const NAME: &str = "seatbelt_child_ring2_rotation_and_one_second_rollup_preserve_late_fault";
    /// With these there is one rotation, and no second one, which would take the frames' rows away.
    const FILE_CAP: u64 = 1536;
    const LATE_FAULTS: u64 = 4;
    if env::var(CHILD_VAR).as_deref() == Ok(NAME) {
        let root = PathBuf::from(env::var_os(ROOT_VAR).unwrap());
        let cache = root.join("cache");
        let run = root.join("run");
        let mut log = LensLog::open(&run, "ring2-vm", FILE_CAP).unwrap();
        jail::pvg_host(std::slice::from_ref(&cache), &[]).unwrap().expect("the sandbox must be on");
        assert!(is_sandboxed(std::process::id()));
        assert!(refused(fs::File::create(run.join("blocked.txt"))));

        let mut mono = 1_000_000_000u64;
        for i in 0..120u64 {
            let delta = if i == 40 { 55_000_000 } else { 16_666_667 };
            mono += delta;
            assert!(log.write_event(StampedEvent {
                ts_ns: 1_700_000_000_000_000_000 + mono,
                event: LensEvent::GpuPresent {
                    seq: i,
                    present_time: mono,
                    slot: Some(0),
                    width: 1920,
                    height: 1080,
                    zero_copy: true,
                    gpu_ns: None,
                },
            }));
        }
        for i in 0..LATE_FAULTS {
            assert!(log.write_event(StampedEvent {
                ts_ns: 1_700_000_005_000_000_000 + i,
                event: LensEvent::GpuFault {
                    space: Some(i),
                    stopped: i + 1 == LATE_FAULTS,
                    reason: "late_fault",
                    code: Some(3),
                },
            }));
        }
        drop(log);
        return;
    }

    let root = Root::new("ring2");
    let cache = root.0.join("cache");
    let run = root.0.join("run");
    fs::create_dir_all(&cache).unwrap();
    fs::create_dir_all(&run).unwrap();
    let output = File::create(root.0.join("child.txt")).unwrap();
    let mut child = ChildGuard::new(
        Command::new(env::current_exe().unwrap())
            .env(CHILD_VAR, NAME)
            .env(ROOT_VAR, &root.0)
            .env_remove("GUESTHOUSE_JAIL")
            .args(["--exact", NAME, "--nocapture"])
            .stdout(output.try_clone().unwrap())
            .stderr(output)
            .spawn()
            .unwrap(),
    );
    let said = || fs::read_to_string(root.0.join("child.txt")).unwrap_or_default();
    let status = child.wait_bounded(WAIT, said);
    assert!(status.success(), "ring2 child failed ({status:?}):\n{}", said());

    let active = fs::read_to_string(run.join(LENS_EVENTS_FILE)).unwrap();
    let prev = fs::read_to_string(run.join(LENS_EVENTS_PREVIOUS_FILE)).unwrap();
    assert!(active.len() as u64 <= FILE_CAP && prev.len() as u64 <= FILE_CAP);
    assert!(!prev.is_empty(), "expected post-Seatbelt Ring2 rotation into .1.jsonl");
    let combined = format!("{prev}{active}");
    assert!(combined.contains("\"layer\":\"rollup\""), "{combined}");
    assert!(combined.contains("\"layer\":\"frame_done\""), "{combined}");
    assert!(active.contains("\"reason\":\"late_fault\""), "{active}");
    assert_eq!(combined.matches("\"reason\":\"late_fault\"").count() as u64, LATE_FAULTS, "{combined}");
}
