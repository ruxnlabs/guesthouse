// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Worker accept loops (`Publisher` and `StatsListener`) must back off on descriptor exhaustion
//! (`EMFILE`/`ENFILE`) without exiting the worker or spinning at 100% CPU, and must recover once
//! descriptors return.

use super::*;
use crate::stats::StatsListener;
use std::io::Read;
use std::os::fd::FromRawFd;
use std::process::{Command, Stdio};

const CHILD_ENV: &str = "GH_TEST_VIRGL_EMFILE_MODE";

fn process_cpu_time() -> Duration {
    // SAFETY: zeroed `rusage` is a valid out-parameter for `getrusage(RUSAGE_SELF)`.
    let mut ru: libc::rusage = unsafe { std::mem::zeroed() };
    assert_eq!(unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut ru) }, 0);
    let tv = |t: libc::timeval| Duration::new(t.tv_sec.max(0) as u64, (t.tv_usec.max(0) as u32) * 1000);
    tv(ru.ru_utime) + tv(ru.ru_stime)
}

struct UnboundUnixSocket(OwnedFd);

impl UnboundUnixSocket {
    fn new(ty: libc::c_int) -> Self {
        // SAFETY: creating an unbound AF_UNIX socket with CLOEXEC.
        let fd = unsafe { libc::socket(libc::AF_UNIX, ty | libc::SOCK_CLOEXEC, 0) };
        assert!(fd >= 0, "socket() failed: {}", io::Error::last_os_error());
        // SAFETY: `fd` is a newly created descriptor owned exclusively here.
        Self(unsafe { OwnedFd::from_raw_fd(fd) })
    }

    /// Connects a pre-allocated socket without freeing or allocating any file descriptor, so the
    /// process stays strictly at `EMFILE` throughout the connect sequence.
    fn connect(&self, path: &Path) {
        let bytes = path.as_os_str().as_encoded_bytes();
        // SAFETY: zeroed `sockaddr_un` is valid.
        let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
        addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
        assert!(bytes.len() < addr.sun_path.len(), "socket path too long: {}", path.display());
        for (dst, &src) in addr.sun_path.iter_mut().zip(bytes.iter()) {
            *dst = src as libc::c_char;
        }
        let len = (std::mem::offset_of!(libc::sockaddr_un, sun_path) + bytes.len() + 1) as libc::socklen_t;
        // SAFETY: `self.0` is a live AF_UNIX socket and `addr` is valid for `len` bytes.
        let rc = unsafe { libc::connect(self.0.as_raw_fd(), (&raw const addr).cast(), len) };
        assert_eq!(rc, 0, "connect({}) failed: {}", path.display(), io::Error::last_os_error());
    }
}

struct NofileExhaustion {
    orig: libc::rlimit,
    _anchor: File,
    held: Vec<OwnedFd>,
}

impl NofileExhaustion {
    fn exhaust() -> Self {
        let mut orig = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
        // SAFETY: `orig` is a valid writable `rlimit`.
        assert_eq!(unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut orig) }, 0);
        let anchor = File::open("/dev/null").unwrap();
        let base_fd = anchor.as_raw_fd() as libc::rlim_t;
        let low = (base_fd + 64).min(orig.rlim_cur);
        let target = libc::rlimit { rlim_cur: low, rlim_max: orig.rlim_max };
        // SAFETY: lowering only `rlim_cur` within `rlim_max` is reversible by the same process.
        assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &target) }, 0);

        let mut held = Vec::new();
        loop {
            // SAFETY: duplicating our live `/dev/null` descriptor with `CLOEXEC`.
            let raw = unsafe { libc::fcntl(anchor.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) };
            if raw < 0 {
                let err = io::Error::last_os_error();
                assert_eq!(err.raw_os_error(), Some(libc::EMFILE), "expected EMFILE, got {err}");
                break;
            }
            // SAFETY: `raw` is a newly created descriptor owned exclusively here.
            held.push(unsafe { OwnedFd::from_raw_fd(raw) });
        }
        assert!(held.len() >= 2, "need spare descriptors to queue test peers");
        Self { orig, _anchor: anchor, held }
    }

    fn release_all(&mut self) {
        self.held.clear();
    }
}

impl Drop for NofileExhaustion {
    fn drop(&mut self) {
        self.held.clear();
        // SAFETY: restoring the process's original soft limit within `rlim_max`.
        let _ = unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &self.orig) };
    }
}

fn assert_no_emfile_spin(label: &str) {
    thread::sleep(Duration::from_millis(30));
    let before = process_cpu_time();
    thread::sleep(Duration::from_millis(200));
    let used = process_cpu_time().saturating_sub(before);
    assert!(
        used < Duration::from_millis(60),
        "{label} burned {used:?} CPU in 200 ms while accept hit EMFILE"
    );
}

fn run_isolated(mode: &str, test_name: &str) {
    let exe = std::env::current_exe().unwrap();
    let out = Command::new(exe)
        .env(CHILD_ENV, mode)
        .args(["--exact", test_name, "--test-threads=1", "--nocapture"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{mode} failed ({}):\nstdout:\n{}\nstderr:\n{}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn publisher_and_stats_back_off_on_emfile_without_exiting_or_spinning() {
    if std::env::var(CHILD_ENV).as_deref() != Ok("both") {
        run_isolated(
            "both",
            "tests::emfile::publisher_and_stats_back_off_on_emfile_without_exiting_or_spinning",
        );
        return;
    }

    let dir = tempfile::tempdir().unwrap();
    let frame_path = dir.path().join("frames.sock");
    let stats_path = dir.path().join("stats.sock");
    let publisher = Publisher::new(jail::bind(&frame_path, FrameListener::bind).unwrap()).unwrap();
    let stats =
        StatsListener::new(jail::bind(&stats_path, |p| UnixListener::bind(p)).unwrap(), None).unwrap();

    let (client, worker) = UnixStream::pair().unwrap();
    client.set_read_timeout(Some(WAIT)).unwrap();
    client.set_write_timeout(Some(WAIT)).unwrap();
    let cfg = Config { hostmem: hello().hostmem_size, ..config(&["--sock", "unused"]).unwrap() };
    let handle = thread::spawn(move || {
        server::serve(worker, &cfg, Box::<SoftwareVirglBackend>::default(), Some(publisher), Some(stats))
    });

    let file = File::from(ram());
    send(&client, VIRGL_OP_HELLO, &hello().encode(), Some(file.as_fd())).unwrap();
    let _ = packet(&client, VIRGL_OP_READY);

    // Pre-allocate client sockets before exhausting descriptors so connecting never temporarily
    // frees a descriptor slot that the worker thread could race to accept.
    let queued_viewer = UnboundUnixSocket::new(libc::SOCK_SEQPACKET);
    let queued_stats = UnboundUnixSocket::new(libc::SOCK_STREAM);
    let mut ex = NofileExhaustion::exhaust();
    queued_viewer.connect(&frame_path);
    queued_stats.connect(&stats_path);
    assert_no_emfile_spin("virgl publisher+stats");
    assert!(!handle.is_finished(), "worker exited on EMFILE instead of backing off");
    drop(queued_viewer);
    drop(queued_stats);
    ex.release_all();
    drop(ex);

    // Wait past the 100 ms backoff and confirm both listeners recover and serve cleanly.
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let mut stats_conn = UnixStream::connect(&stats_path).unwrap();
        stats_conn.set_read_timeout(Some(Duration::from_millis(500))).unwrap();
        let mut buf = Vec::new();
        if stats_conn.read_to_end(&mut buf).is_ok() {
            break;
        }
        assert!(Instant::now() < deadline, "stats listener did not recover after EMFILE");
        thread::sleep(Duration::from_millis(25));
    }

    // Flush a 2D scanout and confirm a fresh viewer connects and receives a frame after recovery.
    let s = Session {
        socket: client,
        worker: handle,
        file,
        ready: VirglReady {
            features: VIRTIO_GPU_F_EDID,
            num_scanouts: 1,
            num_capsets: 0,
            width: 1280,
            height: 720,
        },
    };
    let view = viewer(&frame_path);
    s.ok(VIRTIO_GPU_CMD_RESOURCE_CREATE_2D, &[7, 2, 1, 1]);
    s.file.write_all_at(&[1, 2, 3, 4], PAGE.into()).unwrap();
    s.ok(VIRTIO_GPU_CMD_RESOURCE_ATTACH_BACKING, &[7, 1, GPA, 0, 4, 0]);
    s.ok(VIRTIO_GPU_CMD_TRANSFER_TO_HOST_2D, &[0, 0, 1, 1, 0, 0, 7, 0]);
    s.ok(VIRTIO_GPU_CMD_SET_SCANOUT, &[0, 0, 1, 1, 0, 7]);
    s.ok(VIRTIO_GPU_CMD_RESOURCE_FLUSH, &[0, 0, 1, 1, 7, 0]);
    let slots = ring(&view);
    let _ = frame(&view, &slots, &[1, 2, 3, 4]);
    s.shutdown();
}

#[test]
fn stats_only_listener_backs_off_on_emfile_without_spinning() {
    if std::env::var(CHILD_ENV).as_deref() != Ok("stats_only") {
        run_isolated("stats_only", "tests::emfile::stats_only_listener_backs_off_on_emfile_without_spinning");
        return;
    }

    let dir = tempfile::tempdir().unwrap();
    let stats_path = dir.path().join("stats.sock");
    let stats =
        StatsListener::new(jail::bind(&stats_path, |p| UnixListener::bind(p)).unwrap(), None).unwrap();

    let (client, worker) = UnixStream::pair().unwrap();
    client.set_read_timeout(Some(WAIT)).unwrap();
    client.set_write_timeout(Some(WAIT)).unwrap();
    let cfg = Config { hostmem: hello().hostmem_size, ..config(&["--sock", "unused"]).unwrap() };
    let handle = thread::spawn(move || {
        server::serve(worker, &cfg, Box::<SoftwareVirglBackend>::default(), None, Some(stats))
    });

    let file = File::from(ram());
    send(&client, VIRGL_OP_HELLO, &hello().encode(), Some(file.as_fd())).unwrap();
    let _ = packet(&client, VIRGL_OP_READY);

    let queued_stats = UnboundUnixSocket::new(libc::SOCK_STREAM);
    let mut ex = NofileExhaustion::exhaust();
    queued_stats.connect(&stats_path);
    assert_no_emfile_spin("virgl stats-only");
    assert!(!handle.is_finished(), "worker exited on EMFILE in stats-only mode");
    drop(queued_stats);
    ex.release_all();
    drop(ex);

    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let mut stats_conn = UnixStream::connect(&stats_path).unwrap();
        stats_conn.set_read_timeout(Some(Duration::from_millis(500))).unwrap();
        let mut buf = Vec::new();
        if stats_conn.read_to_end(&mut buf).is_ok() {
            break;
        }
        assert!(Instant::now() < deadline, "stats-only listener did not recover after EMFILE");
        thread::sleep(Duration::from_millis(25));
    }

    send(&client, VIRGL_OP_SHUTDOWN, &[], None).unwrap();
    handle.join().unwrap().unwrap();
}

#[test]
fn initial_vmm_accept_backs_off_on_emfile_and_recovers() {
    if std::env::var(CHILD_ENV).as_deref() != Ok("vmm_accept") {
        run_isolated("vmm_accept", "tests::emfile::initial_vmm_accept_backs_off_on_emfile_and_recovers");
        return;
    }

    let dir = tempfile::tempdir().unwrap();
    let sock_path = dir.path().join("vmm.sock");
    let listener = jail::bind(&sock_path, |p| UnixListener::bind(p)).unwrap();

    // Queue the peer and exhaust descriptors BEFORE entering blocking `accept4(2)`, since Linux
    // reserves the target fd at `accept4` entry before sleeping for a connection.
    let queued = UnixStream::connect(&sock_path).unwrap();
    let mut ex = NofileExhaustion::exhaust();
    let handle = thread::spawn(move || crate::accept_vmm(&listener));

    assert_no_emfile_spin("virgl initial accept");
    if handle.is_finished() {
        panic!("initial VMM accept exited on EMFILE instead of backing off: {:?}", handle.join());
    }
    ex.release_all();
    drop(ex);

    let accepted = handle.join().unwrap().expect("initial VMM accept must recover after EMFILE");
    drop(accepted);
    drop(queued);
}
