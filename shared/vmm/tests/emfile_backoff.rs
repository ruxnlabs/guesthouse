// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! VMM Unix socket listeners must back off on descriptor exhaustion (`EMFILE`) instead of
//! spinning at 100% CPU, recover once descriptors are available, and `RamFb::start_publisher`
//! must never panic when OS resources run out.

#![cfg(unix)]

use std::fs::File;
use std::io::{BufReader, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use guesthouse_vmm::arch::x86_64::Com1Serial;
#[cfg(target_os = "linux")]
use guesthouse_vmm::control::qmp_input::BoundInputSocket;
#[cfg(target_os = "linux")]
use guesthouse_vmm::devices::ramfb::{
    DRM_FORMAT_XRGB8888, FrameSocketRamFbSink, RAMFB_CFG_SIZE, RAMFB_FW_CFG_FILE, RamFbConfig,
};
use guesthouse_vmm::devices::ramfb::{RamFb, RamFbFrameSink};
use guesthouse_vmm::layout::host_page_size;
use guesthouse_vmm::traits::{AccelStats, BlockStats, VmControlTarget, VmStatus};
use guesthouse_vmm::{ControlServer, FakeIrqSink, FwCfg, GuestMemory, IrqChip, MsiMessage, Pl011, VmmError};

static NOFILE_LOCK: Mutex<()> = Mutex::new(());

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
    anchor: File,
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

        let mut ex = Self { orig, anchor, held: Vec::new() };
        ex.refill();
        assert!(ex.held.len() >= 2, "need spare descriptors to queue a test client");
        ex
    }

    fn refill(&mut self) {
        loop {
            // SAFETY: duplicating our live `/dev/null` descriptor with `CLOEXEC`.
            let raw = unsafe { libc::fcntl(self.anchor.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) };
            if raw < 0 {
                let err = std::io::Error::last_os_error();
                assert_eq!(err.raw_os_error(), Some(libc::EMFILE), "expected EMFILE, got {err}");
                break;
            }
            // SAFETY: `raw` is a newly created descriptor owned exclusively here.
            self.held.push(unsafe { OwnedFd::from_raw_fd(raw) });
        }
    }

    fn connect_with_retry<T>(&mut self, label: &str, mut connect: impl FnMut() -> std::io::Result<T>) -> T {
        let mut last_err = None;
        for _ in 0..16 {
            drop(self.held.pop().expect("held descriptor"));
            match connect() {
                Ok(stream) => {
                    self.refill();
                    return stream;
                }
                Err(err) if err.raw_os_error() == Some(libc::EMFILE) => {
                    last_err = Some(err);
                    thread::sleep(Duration::from_millis(5));
                }
                Err(err) => panic!("connect {label} while exhausted: {err}"),
            }
        }
        panic!("connect {label} still hit EMFILE after retries: {last_err:?}");
    }

    fn connect_while_exhausted(&mut self, path: &Path) -> UnixStream {
        self.connect_with_retry("test peer", || UnixStream::connect(path))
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

fn read_line(stream: &mut UnixStream) -> std::io::Result<String> {
    let mut line = Vec::new();
    for b in BufReader::new(stream).bytes().take(4096) {
        let b = b?;
        line.push(b);
        if b == b'\n' {
            break;
        }
    }
    Ok(String::from_utf8_lossy(&line).into_owned())
}

struct DummyTarget;

impl VmControlTarget for DummyTarget {
    fn status(&self) -> VmStatus {
        VmStatus { running: true, paused: false, online_vcpus: 1, total_vcpus: 1, exit_reason: None }
    }
    fn stop(&self) -> Result<(), String> {
        Ok(())
    }
    fn cont(&self) -> Result<(), String> {
        Ok(())
    }
    fn powerdown(&self) -> Result<(), String> {
        Ok(())
    }
    fn reset(&self) -> Result<(), String> {
        Ok(())
    }
    fn quit(&self) {}
    fn send_key(&self, _qcode: &str) -> Result<(), String> {
        Ok(())
    }
    fn block_stats(&self) -> BlockStats {
        BlockStats::default()
    }
    fn audio_mixer(&self, desired: Option<(u8, bool)>) -> Result<(u8, bool), String> {
        Ok(desired.unwrap_or((128, false)))
    }
    fn accel_stats(&self) -> AccelStats {
        AccelStats::default()
    }
}

struct NoopIrqChip;

impl IrqChip for NoopIrqChip {
    fn set_irq_line(&self, _irq: u32, _level: bool) -> Result<(), VmmError> {
        Ok(())
    }
    fn send_msi_message(&self, _msg: MsiMessage) -> Result<(), VmmError> {
        Ok(())
    }
}

struct NullSink;

impl RamFbFrameSink for NullSink {
    fn publish_frame(&self, _w: u32, _h: u32, _s: u32, _f: u32, _p: &[u8]) {}
}

#[test]
fn control_server_backs_off_on_emfile_and_recovers() {
    let _guard = NOFILE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let sock = dir.path().join("vmm.sock");
    let mut server = ControlServer::start(sock.clone(), Arc::new(DummyTarget)).unwrap();

    let mut ex = NofileExhaustion::exhaust();
    let mut queued = ex.connect_while_exhausted(&sock);
    assert_no_emfile_spin("ControlServer");
    ex.release_all();
    drop(ex);

    queued.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    queued.write_all(b"{\"op\":\"status\"}\n").unwrap();
    let reply = read_line(&mut queued).expect("status reply after EMFILE recovery");
    assert!(reply.contains("\"ok\":true"), "unexpected reply: {reply}");
    drop(queued);
    server.shutdown();
}

#[cfg(target_os = "linux")]
#[test]
fn qmp_input_backs_off_on_emfile_and_recovers() {
    let _guard = NOFILE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let sock = dir.path().join("input.sock");
    let input = BoundInputSocket::bind(&sock).unwrap().start(Arc::new(DummyTarget)).unwrap();

    let mut ex = NofileExhaustion::exhaust();
    let mut queued = ex.connect_while_exhausted(&sock);
    assert_no_emfile_spin("InputSocket");
    ex.release_all();
    drop(ex);

    queued.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let greeting = read_line(&mut queued).expect("QMP greeting after EMFILE recovery");
    assert!(greeting.contains("\"QMP\""), "unexpected greeting: {greeting}");
    drop(queued);
    drop(input);
}

#[test]
fn com1_serial_backs_off_on_emfile_and_recovers() {
    let _guard = NOFILE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let sock = dir.path().join("com1.sock");
    let serial = Arc::new(Com1Serial::new(Arc::new(NoopIrqChip), None).unwrap());
    let mut attached = serial.attach_socket(&sock).unwrap();

    let mut ex = NofileExhaustion::exhaust();
    let queued = ex.connect_while_exhausted(&sock);
    assert_no_emfile_spin("Com1SerialSocket");
    ex.release_all();
    drop(ex);

    let deadline = Instant::now() + Duration::from_secs(5);
    while attached.client_count() == 0 {
        assert!(Instant::now() < deadline, "Com1SerialSocket did not accept client after EMFILE recovery");
        thread::sleep(Duration::from_millis(10));
    }
    drop(queued);
    attached.shutdown();
}

#[test]
fn pl011_serial_backs_off_on_emfile_and_recovers() {
    let _guard = NOFILE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let sock = dir.path().join("pl011.sock");
    let pl011 = Arc::new(Pl011::new(Arc::new(FakeIrqSink::new()), None).unwrap());
    let mut attached = pl011.attach_socket(&sock).unwrap();

    let mut ex = NofileExhaustion::exhaust();
    let queued = ex.connect_while_exhausted(&sock);
    assert_no_emfile_spin("Pl011SerialSocket");
    ex.release_all();
    drop(ex);

    let deadline = Instant::now() + Duration::from_secs(5);
    while attached.client_count() == 0 {
        assert!(Instant::now() < deadline, "Pl011SerialSocket did not accept client after EMFILE recovery");
        thread::sleep(Duration::from_millis(10));
    }
    drop(queued);
    attached.shutdown();
}

#[cfg(target_os = "linux")]
#[test]
fn ramfb_frame_socket_backs_off_on_emfile_and_recovers() {
    use guesthouse_frame_socket::{Format, FrameSocket, Hello, Message};
    use guesthouse_vmm::MmioDevice;

    let _guard = NOFILE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let mem = Arc::new(GuestMemory::new_shm(0, 64 * host_page_size()).unwrap());
    let fw = Arc::new(FwCfg::new(2, Arc::clone(&mem)));
    let sink = Arc::new(FrameSocketRamFbSink::bind_in_dir(dir.path()).unwrap());
    let ramfb = RamFb::install(&fw, Arc::clone(&mem), Arc::clone(&sink) as Arc<dyn RamFbFrameSink>);

    // Configure a tiny 2x2 framebuffer so a greeting viewer gets Ring + Frame on recovery.
    let fb_gpa = 0x10000u64;
    mem.write_bytes(fb_gpa, &[0x22u8; 16]).unwrap();
    let cfg =
        RamFbConfig { addr: fb_gpa, fourcc: DRM_FORMAT_XRGB8888, flags: 0, width: 2, height: 2, stride: 8 };
    assert!(RAMFB_FW_CFG_FILE == "etc/ramfb" && RAMFB_CFG_SIZE == 28);
    let sel_dir_ctrl = (0x0019u32 << 16) | 0x08 | 0x02;
    let mut req = [0u8; 16];
    req[0..4].copy_from_slice(&sel_dir_ctrl.to_be_bytes());
    req[4..8].copy_from_slice(&4u32.to_be_bytes());
    req[8..16].copy_from_slice(&0x2000u64.to_be_bytes());
    mem.write_bytes(0x1000, &req).unwrap();
    fw.write(0x10, 8, 0x1000u64.swap_bytes());
    let mut cnt = [0u8; 4];
    mem.read_bytes(0x2000, &mut cnt).unwrap();
    let count = u32::from_be_bytes(cnt) as usize;
    let total = (4 + count * 64) as u32;
    req[4..8].copy_from_slice(&total.to_be_bytes());
    mem.write_bytes(0x1000, &req).unwrap();
    fw.write(0x10, 8, 0x1000u64.swap_bytes());
    let mut raw = vec![0u8; total as usize];
    mem.read_bytes(0x2000, &mut raw).unwrap();
    let sel = (0..count)
        .find_map(|i| {
            let e = &raw[4 + i * 64..4 + (i + 1) * 64];
            let end = e[8..].iter().position(|&b| b == 0)?;
            (std::str::from_utf8(&e[8..8 + end]).ok()? == RAMFB_FW_CFG_FILE)
                .then(|| u16::from_be_bytes(e[4..6].try_into().unwrap()))
        })
        .expect("etc/ramfb selector");
    mem.write_bytes(0x3000, &cfg.encode()).unwrap();
    let wr_ctrl = (u32::from(sel) << 16) | 0x08 | 0x10;
    req[0..4].copy_from_slice(&wr_ctrl.to_be_bytes());
    req[4..8].copy_from_slice(&(RAMFB_CFG_SIZE as u32).to_be_bytes());
    req[8..16].copy_from_slice(&0x3000u64.to_be_bytes());
    mem.write_bytes(0x1000, &req).unwrap();
    fw.write(0x10, 8, 0x1000u64.swap_bytes());

    let mut publisher = ramfb.start_publisher(60);

    let mut ex = NofileExhaustion::exhaust();
    let viewer = ex.connect_with_retry("viewer", || FrameSocket::connect(sink.socket_path()));
    assert_no_emfile_spin("FrameSocketRamFbSink");
    ex.release_all();
    drop(ex);

    let hello = Hello {
        formats: vec![Format { fourcc: DRM_FORMAT_XRGB8888, modifier: 0 }],
        refresh_millihertz: 60_000,
        peak_nits: 0,
        wants_memory: true,
    };
    viewer.send(&Message::Hello(hello), &[]).unwrap();
    let ring = viewer.receive().unwrap().expect("Ring after EMFILE recovery");
    assert!(matches!(ring.message, Message::Ring(_)));
    drop(viewer);
    publisher.stop();
}

#[test]
fn ramfb_start_publisher_does_not_panic_on_emfile() {
    let _guard = NOFILE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mem = Arc::new(GuestMemory::new_shm(0, 8 * host_page_size()).unwrap());
    let fw = FwCfg::new(2, Arc::clone(&mem));
    let ramfb = RamFb::install(&fw, Arc::clone(&mem), Arc::new(NullSink));

    let ex = NofileExhaustion::exhaust();
    let err = ramfb.try_start_publisher(60).err().expect("try_start_publisher must report EMFILE");
    assert_eq!(err.raw_os_error(), Some(libc::EMFILE));
    let mut publisher = ramfb.start_publisher(60);
    drop(ex);
    publisher.set_paused(true);
    publisher.stop();
}
