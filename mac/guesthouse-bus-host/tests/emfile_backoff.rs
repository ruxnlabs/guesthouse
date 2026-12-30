// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Helper socket accept loops must back off instead of spinning at 100% CPU or exiting
//! when file descriptors run out (`EMFILE`), and must accept new clients once descriptors return.

#![cfg(any(target_os = "macos", target_os = "linux"))]

use std::fs::File;
use std::net::{Ipv4Addr, TcpStream};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use guesthouse_bus_host::net::NetHelperFrameBridge;
use guesthouse_bus_host::{
    AudioConfig, AudioHelperConfig, AudioHelperServer, ClockOffsetHandler, FsConfig, FsdSupervisor,
    FsdSupervisorConfig, GH_BUS_HOST_SVC_AUDIO, GH_BUS_HOST_SVC_FS, GuesthouseBusHost, HostCallbacks,
    HostConfig, NetConfig, NetHelperConfig, NetHelperServer, NetHostFwd, RaiseMsixHandler, UsbControlReply,
    UsbDeviceSpeed, UsbHelperClient, UsbHelperConfig, UsbHelperServer, UsbHostBackend, UsbTransferReply,
};

static NOFILE_LOCK: Mutex<()> = Mutex::new(());

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let dir = PathBuf::from(format!(
            "/tmp/kbh_emfile_{}_{}_{}",
            tag,
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn process_cpu_time() -> Duration {
    // SAFETY: zeroed `rusage` is a valid out-parameter for `getrusage(RUSAGE_SELF)`.
    let mut ru: libc::rusage = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut ru) };
    assert_eq!(rc, 0, "getrusage(RUSAGE_SELF) failed");
    let tv = |t: libc::timeval| Duration::new(t.tv_sec.max(0) as u64, (t.tv_usec.max(0) as u32) * 1000);
    tv(ru.ru_utime) + tv(ru.ru_stime)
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
        assert_eq!(unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut orig) }, 0, "getrlimit failed");
        let anchor = File::open("/dev/null").expect("open /dev/null");
        let base_fd = anchor.as_raw_fd() as libc::rlim_t;
        let low = (base_fd + 64).min(orig.rlim_cur);
        let target = libc::rlimit { rlim_cur: low, rlim_max: orig.rlim_max };
        // SAFETY: lowering only `rlim_cur` within `rlim_max` is reversible by the same process.
        assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &target) }, 0, "setrlimit lower failed");

        let mut held = Vec::new();
        loop {
            // SAFETY: duplicating our live `/dev/null` descriptor with `CLOEXEC`.
            let raw = unsafe { libc::fcntl(anchor.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) };
            if raw < 0 {
                let err = std::io::Error::last_os_error();
                assert_eq!(err.raw_os_error(), Some(libc::EMFILE), "expected EMFILE, got {err}");
                break;
            }
            // SAFETY: `raw` is a newly created descriptor owned exclusively here.
            held.push(unsafe { OwnedFd::from_raw_fd(raw) });
        }
        assert!(held.len() >= 2, "need spare descriptors to queue a test client");
        Self { orig, _anchor: anchor, held }
    }

    /// Releases one held descriptor and uses it immediately to connect to `path`, leaving the
    /// process at `EMFILE` while one peer sits in the listener's accept backlog.
    fn connect_while_exhausted(&mut self, path: &Path) -> UnixStream {
        drop(self.held.pop().expect("held descriptor"));
        UnixStream::connect(path).expect("connect test peer while exhausted")
    }

    fn connect_tcp_while_exhausted(&mut self, port: u16) -> TcpStream {
        drop(self.held.pop().expect("held descriptor"));
        TcpStream::connect((Ipv4Addr::LOCALHOST, port)).expect("connect TCP peer while exhausted")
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

struct DummyUsbBackend;

impl UsbHostBackend for DummyUsbBackend {
    fn open(&self, _id: &str, _vid: u16, _pid: u16) -> Result<(u32, UsbDeviceSpeed), String> {
        Ok((7, UsbDeviceSpeed::High))
    }

    fn close(&self, _handle: u32) {}

    fn reset(&self, _handle: u32) -> Result<(), String> {
        Ok(())
    }

    fn control(&self, _handle: u32, _setup: [u8; 8], _data_out: &[u8]) -> Result<UsbControlReply, String> {
        Ok(UsbControlReply::Ack)
    }

    fn transfer(
        &self,
        _handle: u32,
        _ep_addr: u8,
        _data_out: &[u8],
        _max_in_len: usize,
    ) -> Result<UsbTransferReply, String> {
        Ok(UsbTransferReply::Nak)
    }
}

fn wait_until<T, E: std::fmt::Display>(label: &str, mut f: impl FnMut() -> Result<T, E>) -> T {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match f() {
            Ok(v) => return v,
            Err(err) => {
                assert!(Instant::now() < deadline, "{label} did not recover after EMFILE: {err}");
                thread::sleep(Duration::from_millis(25));
            }
        }
    }
}

#[test]
fn net_helper_backs_off_on_emfile_and_recovers() {
    let _guard = NOFILE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = TempDir::new("net");
    let sock = dir.path().join("net-sup.sock");
    let server = NetHelperServer::start(NetHelperConfig {
        socket_path: sock.clone(),
        net: NetConfig { num_queues: 1, ..NetConfig::default() },
        bridge_interface: None,
    })
    .expect("start net helper");

    let mut ex = NofileExhaustion::exhaust();
    let queued = ex.connect_while_exhausted(&sock);
    assert_no_emfile_spin("net-helper");
    drop(queued);
    ex.release_all();
    drop(ex);

    let bridge = wait_until("net-helper", || {
        NetHelperFrameBridge::connect_unwatched(
            dir.path(),
            &sock,
            [0x52, 0x54, 0x00, 0x12, 0x34, 0x56],
            1500,
            false,
        )
    });
    drop(bridge);
    drop(server);
}

#[test]
fn fs_supervisor_backs_off_on_emfile_and_recovers() {
    let _guard = NOFILE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = TempDir::new("fs");
    let sock = dir.path().join("fsd-sup.sock");
    let sup =
        FsdSupervisor::start(FsdSupervisorConfig { socket_path: sock.clone(), fs: FsConfig::default() })
            .expect("start fs supervisor");

    let mut ex = NofileExhaustion::exhaust();
    let queued = ex.connect_while_exhausted(&sock);
    assert_no_emfile_spin("fs-supervisor");
    drop(queued);
    ex.release_all();
    drop(ex);

    let host = wait_until("fs-supervisor", || {
        GuesthouseBusHost::create(HostConfig {
            run_dir: dir.path().to_path_buf(),
            service_mask: GH_BUS_HOST_SVC_FS,
            fs: Some(FsConfig { fs_supervisor_socket: Some(sock.clone()), ..FsConfig::default() }),
            net: None,
            audio: None,
            callbacks: HostCallbacks {
                raise_msix: RaiseMsixHandler::None,
                clock_offset: ClockOffsetHandler::None,
            },
        })
    });
    drop(host);
    drop(sup);
}

#[test]
fn audio_helper_backs_off_on_emfile_and_recovers() {
    let _guard = NOFILE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = TempDir::new("audio");
    let sock = dir.path().join("audio-sup.sock");
    let server = AudioHelperServer::start(AudioHelperConfig {
        socket_path: sock.clone(),
        mic_socket_path: None,
        sample_rate: 48_000,
        channels: 2,
        initial_volume: 200,
        initial_muted: false,
        enable_capture: false,
    })
    .expect("start audio helper");

    let mut ex = NofileExhaustion::exhaust();
    let queued = ex.connect_while_exhausted(&sock);
    assert_no_emfile_spin("audio-helper");
    drop(queued);
    ex.release_all();
    drop(ex);

    let host = wait_until("audio-helper", || {
        GuesthouseBusHost::create_with_helpers(
            HostConfig {
                run_dir: dir.path().to_path_buf(),
                service_mask: GH_BUS_HOST_SVC_AUDIO,
                fs: None,
                net: None,
                audio: Some(AudioConfig::default()),
                callbacks: HostCallbacks {
                    raise_msix: RaiseMsixHandler::None,
                    clock_offset: ClockOffsetHandler::None,
                },
            },
            None,
            Some(&sock),
        )
    });
    drop(host);
    drop(server);
}

#[test]
fn usb_helper_backs_off_on_emfile_and_recovers() {
    let _guard = NOFILE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = TempDir::new("usb");
    let sock = dir.path().join("usb.sock");
    let server = UsbHelperServer::start(UsbHelperConfig {
        socket_path: sock.clone(),
        backend: Arc::new(DummyUsbBackend),
    })
    .expect("start usb helper");

    let mut ex = NofileExhaustion::exhaust();
    let queued = ex.connect_while_exhausted(&sock);
    assert_no_emfile_spin("usb-helper");
    drop(queued);
    ex.release_all();
    drop(ex);

    let client = wait_until("usb-helper", || UsbHelperClient::connect(&sock));
    let (handle, speed) = client.open("dev0", 0x1234, 0x5678).expect("usb helper open after recovery");
    assert_eq!((handle, speed), (7, UsbDeviceSpeed::High));
    client.close(handle);
    drop(client);
    drop(server);
}

#[test]
fn hostfwd_tcp_backs_off_on_emfile_and_recovers() {
    let _guard = NOFILE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = TempDir::new("hostfwd");
    let sock = dir.path().join("net-fwd.sock");
    let server = NetHelperServer::start(NetHelperConfig {
        socket_path: sock.clone(),
        net: NetConfig {
            num_queues: 1,
            host_fwds: vec![NetHostFwd { host_port: 0, guest_port: 80, udp: false }],
            ..NetConfig::default()
        },
        bridge_interface: None,
    })
    .expect("start net helper with hostfwd");
    let port = server.bound_hostfwd_ports()[0].0;
    let bridge = NetHelperFrameBridge::connect_unwatched(
        dir.path(),
        &sock,
        [0x52, 0x54, 0x00, 0x12, 0x34, 0x56],
        1500,
        false,
    )
    .expect("connect net bridge");

    let mut ex = NofileExhaustion::exhaust();
    let queued = ex.connect_tcp_while_exhausted(port);
    assert_no_emfile_spin("net-hostfwd-tcp");
    ex.release_all();
    drop(ex);

    // On macOS, XNU dequeues and closes the pending backlog peer when `accept(2)` fails with
    // `EMFILE`, so open a fresh client after descriptors return to prove the listener recovers.
    let recovered =
        TcpStream::connect((Ipv4Addr::LOCALHOST, port)).expect("connect TCP peer after EMFILE recovery");

    // After descriptors return and the backoff expires, the post-recovery forward must be accepted
    // and trigger an outbound TCP SYN to guest port 80.
    let mut frame = Vec::new();
    wait_until("net-hostfwd-tcp", || {
        while bridge.recv_frame(&mut frame) {
            // Ethernet (14) + IPv4 (20, proto=6) + TCP dst port (bytes 36..38) == 80.
            if frame.len() >= 54
                && frame[12..14] == [0x08, 0x00]
                && frame[23] == 6
                && u16::from_be_bytes([frame[36], frame[37]]) == 80
            {
                return Ok(());
            }
        }
        Err("no SYN for forwarded port 80 yet")
    });
    drop(recovered);
    drop(queued);
    drop(bridge);
    drop(server);
}
