// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Real-process checks that a non-dumpable jailed worker blocks `/proc/<pid>/fdinfo`
//! from sibling processes while still serving its own stats over `--stats-sock`.

#![cfg(target_os = "linux")]

#[path = "../../../shared/vmm/src/skipped.rs"]
mod skipped;

use guesthouse_frame_socket::sized_buffer;
use guesthouse_gpu_worker_proto::virgl::{
    VIRGL_OP_HELLO, VIRGL_OP_READY, VIRGL_OP_SHUTDOWN, VIRGL_PROXY_MAGIC, VIRGL_PROXY_VERSION, VirglHello,
    VirglReady,
};
use guesthouse_gpu_worker_proto::{WorkerFrameHeader, WorkerRamSpan};
use std::io::{self, ErrorKind, Read, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const WORKER: &str = env!("CARGO_BIN_EXE_guesthouse-virgl-worker");
const CHILD_SOCK_ENV: &str = "GUESTHOUSE_TEST_JAILED_FDINFO_SOCK";

fn send_frame(stream: &UnixStream, op: u16, data: &[u8], fd: Option<RawFd>) -> io::Result<()> {
    let header = WorkerFrameHeader::new(op, 0, data.len() as u32).to_bytes();
    let mut iov = [
        libc::iovec { iov_base: header.as_ptr().cast_mut().cast(), iov_len: header.len() },
        libc::iovec { iov_base: data.as_ptr().cast_mut().cast(), iov_len: data.len() },
    ];
    // SAFETY: zeroed msghdr disables unused fields.
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = iov.as_mut_ptr();
    msg.msg_iovlen = iov.len();
    let mut control = [0usize; 4];
    if let Some(fd) = fd {
        // SAFETY: aligned buffer large enough for one SCM_RIGHTS fd.
        unsafe {
            msg.msg_control = control.as_mut_ptr().cast();
            msg.msg_controllen = libc::CMSG_SPACE(size_of::<RawFd>() as _) as _;
            let c = libc::CMSG_FIRSTHDR(&raw const msg);
            (*c).cmsg_level = libc::SOL_SOCKET;
            (*c).cmsg_type = libc::SCM_RIGHTS;
            (*c).cmsg_len = libc::CMSG_LEN(size_of::<RawFd>() as _) as _;
            libc::CMSG_DATA(c).cast::<RawFd>().write_unaligned(fd);
        }
    }
    // SAFETY: valid socket fd and initialized msghdr.
    let n = unsafe { libc::sendmsg(stream.as_raw_fd(), &raw const msg, libc::MSG_NOSIGNAL) };
    assert_eq!(n as usize, header.len() + data.len());
    Ok(())
}

fn wait_for_path(path: &Path, timeout: Duration) {
    let end = Instant::now() + timeout;
    while !path.exists() {
        assert!(Instant::now() < end, "{} did not appear in time", path.display());
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn real_software_worker_stays_non_dumpable_and_answers_stats_socket() {
    let dir = tempfile::tempdir().unwrap();
    let sock = dir.path().join("virgl.sock");
    let stats = dir.path().join("virgl-stats.sock");
    let require = if guesthouse_jail::landlock::abi() > 0 {
        "1"
    } else {
        skipped::skipped("kernel lacks Landlock");
        "0"
    };

    let mut child = Command::new(WORKER)
        .args([
            "--mode",
            "software",
            "--sock",
            sock.to_str().unwrap(),
            "--stats-sock",
            stats.to_str().unwrap(),
            "--hostmem-mb",
            "1",
            "--require-sandbox",
            require,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let wait_end = Instant::now() + Duration::from_secs(5);
    while !sock.exists() || !stats.exists() {
        if let Some(status) = child.try_wait().unwrap() {
            let mut err = String::new();
            let _ = child.stderr.take().unwrap().read_to_string(&mut err);
            panic!("worker exited early ({status}): {err}");
        }
        assert!(Instant::now() < wait_end, "worker sockets did not appear");
        std::thread::sleep(Duration::from_millis(10));
    }

    let mut vmm = UnixStream::connect(&sock).unwrap();
    vmm.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    let page = 4096u64;
    let ram = sized_buffer("test-virgl-stats-ram", page * 2).unwrap();
    let hello = VirglHello {
        magic: VIRGL_PROXY_MAGIC,
        version: VIRGL_PROXY_VERSION,
        hostmem_size: 1 << 20,
        width: 1280,
        height: 720,
        ram_spans: vec![WorkerRamSpan { gpa: 0x20_000, mem_offset: 0, size: page }],
    };
    send_frame(&vmm, VIRGL_OP_HELLO, &hello.encode(), Some(ram.as_raw_fd())).unwrap();
    let mut hdr_bytes = [0u8; WorkerFrameHeader::SIZE];
    vmm.read_exact(&mut hdr_bytes).unwrap();
    let hdr = WorkerFrameHeader::from_bytes(&hdr_bytes).unwrap();
    assert_eq!(hdr.opcode, VIRGL_OP_READY);
    let mut ready_bytes = vec![0u8; hdr.payload_len as usize];
    vmm.read_exact(&mut ready_bytes).unwrap();
    let _ready = VirglReady::decode(&ready_bytes).unwrap();

    // Real kernel check: sibling process with same UID cannot read the non-dumpable worker's fdinfo.
    let proc_err = std::fs::read_dir(format!("/proc/{}/fdinfo", child.id())).unwrap_err();
    assert_eq!(proc_err.kind(), ErrorKind::PermissionDenied, "worker must remain non-dumpable");

    // Connecting to `--stats-sock` succeeds cleanly inside the jailed worker (empty in software mode).
    let mut stat_conn = UnixStream::connect(&stats).unwrap();
    stat_conn.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    let mut reply = Vec::new();
    stat_conn.read_to_end(&mut reply).unwrap();
    assert!(reply.is_empty(), "software mode holds no DRM clients: {:?}", String::from_utf8_lossy(&reply));

    send_frame(&vmm, VIRGL_OP_SHUTDOWN, &[], None).unwrap();
    assert!(child.wait().unwrap().success());
}

#[test]
fn non_dumpable_landlock_and_virgl_seccomp_child_reads_its_own_proc_fdinfo() {
    if let Ok(sock_path) = std::env::var(CHILD_SOCK_ENV) {
        // Single-threaded child process: apply the exact native-worker jail rules for own fdinfo.
        let pid = std::process::id();
        let own_fdinfo = format!("/proc/{pid}/fdinfo");
        let listener = UnixListener::bind(&sock_path).unwrap();
        guesthouse_jail::disable_dumpable().unwrap();
        let mut plan = guesthouse_jail::Plan::default();
        plan.grant(guesthouse_jail::Grant::Read, &own_fdinfo);
        if guesthouse_jail::landlock::abi() > 0 {
            guesthouse_jail::landlock::apply(&plan).unwrap();
        } else {
            skipped::skipped("kernel lacks Landlock");
        }
        let filter = guesthouse_jail::filters::virgl_worker(false);
        guesthouse_jail::seccomp::install(&filter, guesthouse_jail::seccomp::Threads::All).unwrap();

        // Open a fresh descriptor AFTER entering Landlock + seccomp + non-dumpable.
        let fresh = sized_buffer("after-jail-fd", 4096).unwrap();
        let fresh_fd = fresh.as_raw_fd().to_string();

        // Confirm Landlock still blocks unrelated paths and other processes' fdinfo.
        if guesthouse_jail::landlock::abi() > 0 {
            assert_eq!(std::fs::read("/etc/hostname").unwrap_err().kind(), ErrorKind::PermissionDenied);
            assert_eq!(std::fs::read_dir("/proc/1/fdinfo").unwrap_err().kind(), ErrorKind::PermissionDenied);
        }

        let (mut conn, _) = listener.accept().unwrap();
        let fresh_info = std::fs::read_to_string(format!("{own_fdinfo}/{fresh_fd}")).unwrap();
        let count = std::fs::read_dir(&own_fdinfo).unwrap().count();
        conn.write_all(format!("count={count}\n{fresh_info}").as_bytes()).unwrap();
        // Wait for parent to finish its external `/proc/<pid>/fdinfo` denial check before exiting.
        let _ = conn.read(&mut [0u8; 1]);
        return;
    }

    let dir = tempfile::tempdir().unwrap();
    let sock = dir.path().join("child-fdinfo.sock");
    let exe = std::env::current_exe().unwrap();
    let child = Command::new(exe)
        .env(CHILD_SOCK_ENV, &sock)
        .args([
            "--exact",
            "non_dumpable_landlock_and_virgl_seccomp_child_reads_its_own_proc_fdinfo",
            "--test-threads=1",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    wait_for_path(&sock, Duration::from_secs(5));
    let mut conn = UnixStream::connect(&sock).unwrap();
    conn.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    let mut buf = [0u8; 4096];
    let n = conn.read(&mut buf).unwrap();
    let received = String::from_utf8_lossy(&buf[..n]).into_owned();
    // While child is still alive inside the jail (blocked on our closing byte), verify the kernel
    // refuses our same-UID read of its `/proc/<pid>/fdinfo`.
    let proc_err = std::fs::read_dir(format!("/proc/{}/fdinfo", child.id())).unwrap_err();
    assert_eq!(proc_err.kind(), ErrorKind::PermissionDenied, "jailed child must be non-dumpable");
    let _ = conn.write_all(&[0]);
    drop(conn);
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "jailed child failed ({}):\nstdout: {}\nstderr: {}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(received.contains("count="), "{received}");
    assert!(received.contains("pos:\t0") && received.contains("flags:"), "{received}");
}
