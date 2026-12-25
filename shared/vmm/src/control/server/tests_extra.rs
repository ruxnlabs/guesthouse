// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
use super::*;

#[cfg(target_os = "macos")]
const PROC_PIDLISTFDS: libc::c_int = 1;
#[cfg(target_os = "macos")]
const PROX_FDTYPE_VNODE: u32 = 1;

#[cfg(target_os = "macos")]
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct ProcFdInfo {
    proc_fd: i32,
    proc_fdtype: u32,
}

#[cfg(target_os = "macos")]
unsafe extern "C" {
    fn proc_pidinfo(
        pid: libc::c_int,
        flavor: libc::c_int,
        arg: u64,
        buffer: *mut libc::c_void,
        buffersize: libc::c_int,
    ) -> libc::c_int;
}

#[cfg(target_os = "macos")]
fn count_open_fds_for_inode(dev: libc::dev_t, ino: libc::ino_t) -> usize {
    // SAFETY: `getpid()` has no preconditions and cannot fail.
    let pid = unsafe { libc::getpid() };
    // SAFETY: null buffer queries required byte count for `PROC_PIDLISTFDS`.
    let needed = unsafe { proc_pidinfo(pid, PROC_PIDLISTFDS, 0, core::ptr::null_mut(), 0) };
    assert!(needed > 0, "proc_pidinfo(PROC_PIDLISTFDS) size probe failed: {needed}");
    let cap = (needed as usize / std::mem::size_of::<ProcFdInfo>()) + 128;
    let mut infos = vec![ProcFdInfo::default(); cap];
    // SAFETY: `infos` is writable for `infos.len() * size_of::<ProcFdInfo>()` bytes.
    let bytes = unsafe {
        proc_pidinfo(
            pid,
            PROC_PIDLISTFDS,
            0,
            infos.as_mut_ptr().cast(),
            (infos.len() * std::mem::size_of::<ProcFdInfo>()) as libc::c_int,
        )
    };
    assert!(bytes > 0, "proc_pidinfo(PROC_PIDLISTFDS) enumeration failed: {bytes}");
    let count = bytes as usize / std::mem::size_of::<ProcFdInfo>();
    let mut matches = 0usize;
    for info in &infos[..count] {
        if info.proc_fdtype != PROX_FDTYPE_VNODE {
            continue;
        }
        // SAFETY: `libc::stat` is a plain C struct; `fstat` safely returns EBADF if a concurrent
        // test thread closed `info.proc_fd` between enumeration and `fstat`.
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(info.proc_fd, &raw mut st) } == 0 && st.st_dev == dev && st.st_ino == ino {
            matches += 1;
        }
    }
    matches
}

#[cfg(target_os = "linux")]
fn count_open_fds_for_inode(dev: libc::dev_t, ino: libc::ino_t) -> usize {
    let entries = fs::read_dir("/proc/self/fd").expect("failed to read /proc/self/fd");
    let mut matches = 0usize;
    for entry in entries.flatten() {
        let Some(fd) = entry.file_name().to_str().and_then(|name| name.parse::<RawFd>().ok()) else {
            continue;
        };
        // SAFETY: `libc::stat` is a plain C struct; `fstat` safely returns EBADF if a concurrent
        // test thread closed `fd` between enumeration and `fstat`.
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(fd, &raw mut st) } == 0 && st.st_dev == dev && st.st_ino == ino {
            matches += 1;
        }
    }
    matches
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn scm_rights_burst_of_96_fds_is_rejected_and_leaks_zero_descriptors() {
    const BURST_FDS: usize = 96;

    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let sock = dir.path().join("vmm.sock");
    let sentinel_path = dir.path().join("scm-burst-sentinel.bin");
    fs::write(&sentinel_path, b"scm-96-fd-burst-sentinel").unwrap();

    let target = Arc::new(FakeTarget::new());
    let mut server = ControlServer::start(sock.clone(), target).unwrap();

    let files: Vec<fs::File> = (0..BURST_FDS).map(|_| fs::File::open(&sentinel_path).unwrap()).collect();
    // SAFETY: `libc::stat` is a plain C struct and `files[0]` is a valid open descriptor.
    let mut base_st: libc::stat = unsafe { std::mem::zeroed() };
    assert_eq!(unsafe { libc::fstat(files[0].as_raw_fd(), &raw mut base_st) }, 0);
    let (dev, ino) = (base_st.st_dev, base_st.st_ino);

    // Positive control: OS FD enumeration sees all 96 open descriptors before send.
    assert_eq!(count_open_fds_for_inode(dev, ino), BURST_FDS);

    let raw_fds: Vec<RawFd> = files.iter().map(AsRawFd::as_raw_fd).collect();
    let s = UnixStream::connect(&sock).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    let line = format!("{}\n", json!({"op": "disc_change", "use_fd": true, "force": false}));
    scm::send_with_fds(s.as_raw_fd(), line.as_bytes(), &raw_fds).unwrap();
    // Close all 96 sender-side descriptors immediately after `sendmsg`.
    drop(files);

    let mut reader = BufReader::new(s);
    let reply: Value = serde_json::from_str(&read_capped_reply(&mut reader)).unwrap();
    assert_eq!(reply["ok"], false, "96-FD burst must be rejected: {reply}");
    assert!(
        reply["error"].as_str().unwrap_or("").contains("multiple SCM_RIGHTS"),
        "96-FD burst should be received cleanly without MSG_CTRUNC: {reply}"
    );
    drop(reader);

    // Server remains healthy and responsive after rejecting the 96-FD burst.
    let st = rpc(&sock, json!({"op": "status"}));
    assert_eq!((&st["ok"], &st["running"]), (&json!(true), &json!(true)));

    // OS FD enumeration must show ZERO leaked descriptors.
    assert_eq!(
        count_open_fds_for_inode(dev, ino),
        0,
        "leaked file descriptors detected after 96-FD SCM_RIGHTS burst"
    );

    server.shutdown();
}

#[test]
fn half_closed_client_with_in_flight_offloaded_op_receives_reply_without_starving_server() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let sock = dir.path().join("vmm.sock");
    let mut ft = FakeTarget::new();
    ft.stop_delay = Duration::from_millis(400);
    let target = Arc::new(ft);
    let mut server = ControlServer::start(sock.clone(), target).unwrap();

    let mut s = UnixStream::connect(&sock).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    s.write_all(b"{\"op\":\"stop\"}\n").unwrap();
    // Half-close write direction immediately while `stop` is still executing on the op worker.
    s.shutdown(std::net::Shutdown::Write).unwrap();

    // Another client must remain responsive (no busy-spin starving the control loop).
    thread::sleep(Duration::from_millis(15));
    let t0 = Instant::now();
    let st = rpc(&sock, json!({"op": "status"}));
    assert_eq!(st["ok"], true);
    assert!(t0.elapsed() < Duration::from_millis(200), "status slowed by half-closed offloaded client");

    // The half-closed client still receives its full offloaded reply cleanly.
    let mut reader = BufReader::new(s);
    let reply: Value = serde_json::from_str(&read_capped_reply(&mut reader)).unwrap();
    assert_eq!(reply["ok"], true, "expected ok reply for half-closed offloaded stop: {reply}");

    server.shutdown();
}
