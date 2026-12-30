use super::agent_sock::{AgentSockConnector, leads_to_agent, leads_to_agent_for_uid};
use super::connect::{GuestConnector, GuestPathStyle, WireMode};
use super::copy::{CpOptions, run_cp_get, run_cp_get_to_sink, run_cp_put, run_cp_put_from_reader};
use super::copy_fs::{AnchoredDir, AnchoredFileSink, CommitError, CommitGate, CpSink, StagedFileCleanup};
use super::tests::{command, quick};
use super::{Output, Timing, run_exec};
use crate::context::Context;
use crate::linux::amd::{AmdMode, amd_mode, fallback_file};
use crate::linux::guest_says::SERIAL_LOG;
use crate::machine::{Kind, Machine};
use crate::processes::stand_in::fake_process;
use crate::slots;
use crate::tasks::{TaskRecord, write_task};
use crate::testing::{Scratch, scratch_context};
use guesthouse_guest_exec::v2::AGENT_SOCKET_NAME;
use guesthouse_guest_exec::{ExecError, ExecOpen, map_cli_exit_code};
use rustix::process::{Uid, geteuid};
use sha2::{Digest, Sha256};
use std::fs;
use std::io::{self, ErrorKind, Read, Write};
use std::os::unix::fs::symlink;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

fn make_machine(context: &Context, id: &str, kind: Kind) -> Machine {
    let machine = Machine { kind, ..Machine::new(id, id, &format!("/d/{id}.qcow2"), "/v") };
    fs::create_dir_all(machine.folder(context)).unwrap();
    machine.save(context).unwrap();
    machine
}

fn mark_running(context: &Context, machine: &Machine, pid: u32, slot: Option<u8>) {
    let slot_obj = slot.map(slots::number);
    let qemu = context.paths.qemu.display().to_string();
    let monitor = format!("unix:{}/qmp.sock,server=on", context.run_folder(slot_obj).display());
    let disk = format!("file={},format=qcow2", machine.disk);
    fake_process(context, pid, &[&qemu, "-qmp", &monitor, &disk], &[], "");
}

fn other_uid() -> Uid {
    Uid::from_raw(geteuid().as_raw().wrapping_add(1))
}

fn dir_entries(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

#[test]
fn is_ready_and_connect_require_running_machine_and_valid_owned_socket() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let machine = make_machine(&context, "win", Kind::Windows);
    context.make_run_folder(None).unwrap();
    let sock = context.run_folder(None).join(AGENT_SOCKET_NAME);

    // 1. Stopped VM: even with a valid socket on disk, leads_to_agent is false and connect -> VmNotRunning.
    let listener = UnixListener::bind(&sock).unwrap();
    listener.set_nonblocking(true).unwrap();
    assert!(!leads_to_agent(&context, &machine));
    let err = AgentSockConnector::new(context.clone(), machine.clone()).connect().err().unwrap();
    assert_eq!(err.error, ExecError::VmNotRunning);
    assert!(err.message.contains("not running"), "{err:?}");
    assert_eq!(listener.accept().unwrap_err().kind(), ErrorKind::WouldBlock);

    // 2. Starting VM (busy task, not running): leads_to_agent is false and connect -> VmNotRunning.
    let starting = make_machine(&context, "starting-win", Kind::Windows);
    fake_process(&context, 90, &["guesthouse-task", "start", "starting-win"], &[], "");
    write_task(
        &context,
        None,
        &TaskRecord { action: "start".into(), machine: "starting-win".into(), pid: 90, ..Default::default() },
    )
    .unwrap();
    assert!(!leads_to_agent(&context, &starting));
    let err = AgentSockConnector::new(context.clone(), starting).connect().err().unwrap();
    assert_eq!(err.error, ExecError::VmNotRunning);

    // 3. Running VM on slot 0 with owned socket -> ready and connects cleanly.
    mark_running(&context, &machine, 40, None);
    assert!(leads_to_agent(&context, &machine));
    let mut stream = AgentSockConnector::new(context.clone(), machine.clone()).connect().unwrap();
    let (mut peer, _) = listener.accept().unwrap();
    stream.write_all(b"ping").unwrap();
    let mut got = [0u8; 4];
    peer.read_exact(&mut got).unwrap();
    assert_eq!(&got, b"ping");
    drop((stream, peer, listener));

    // 4. Wrong UID rejected by both leads_to_agent_for_uid and connect without dialing listener.
    let listener = UnixListener::bind(scratch.path("uid-sock")).unwrap();
    listener.set_nonblocking(true).unwrap();
    let _ = fs::remove_file(&sock);
    let real_listener = UnixListener::bind(&sock).unwrap();
    real_listener.set_nonblocking(true).unwrap();
    assert!(!leads_to_agent_for_uid(&context, &machine, other_uid()));
    let err = AgentSockConnector::new(context.clone(), machine.clone())
        .with_expected_uid(other_uid())
        .connect()
        .err()
        .unwrap();
    assert_eq!(err.error, ExecError::AgentUnreachable);
    assert!(err.message.contains("another user"), "{err:?}");
    assert_eq!(real_listener.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
    drop((real_listener, listener));

    // 5. Missing socket -> leads_to_agent false and AgentUnreachable.
    let _ = fs::remove_file(&sock);
    assert!(!leads_to_agent(&context, &machine));
    let err = AgentSockConnector::new(context.clone(), machine.clone()).connect().err().unwrap();
    assert_eq!(err.error, ExecError::AgentUnreachable);

    // 6. Regular file -> leads_to_agent false and AgentUnreachable.
    fs::write(&sock, b"not a socket").unwrap();
    assert!(!leads_to_agent(&context, &machine));
    let err = AgentSockConnector::new(context.clone(), machine.clone()).connect().err().unwrap();
    assert_eq!(err.error, ExecError::AgentUnreachable);
    assert!(err.message.contains("not a Unix socket"), "{err:?}");
    let _ = fs::remove_file(&sock);

    // 7. Symlink to a real listening socket -> leads_to_agent false, AgentUnreachable, listener untouched.
    let target = scratch.path("real-elsewhere.sock");
    let target_listener = UnixListener::bind(&target).unwrap();
    target_listener.set_nonblocking(true).unwrap();
    symlink(&target, &sock).unwrap();
    assert!(!leads_to_agent(&context, &machine));
    let err = AgentSockConnector::new(context.clone(), machine.clone()).connect().err().unwrap();
    assert_eq!(err.error, ExecError::AgentUnreachable);
    assert!(err.message.contains("symbolic link"), "{err:?}");
    assert_eq!(target_listener.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
    drop(target_listener);

    // 8. Non-zero slot (slot 2): resolves `<run-2>/agent.sock`, not slot 0's run folder.
    let machine2 = make_machine(&context, "linux-slot2", Kind::Linux);
    mark_running(&context, &machine2, 42, Some(2));
    let slot2 = slots::number(2);
    context.make_run_folder(Some(slot2)).unwrap();
    let sock2 = context.run_folder(Some(slot2)).join(AGENT_SOCKET_NAME);
    assert!(!leads_to_agent(&context, &machine2));
    let listener2 = UnixListener::bind(&sock2).unwrap();
    assert!(leads_to_agent(&context, &machine2));
    let _stream2 = AgentSockConnector::new(context, machine2).connect().unwrap();
    let (_peer2, _) = listener2.accept().unwrap();
}

#[test]
fn is_ready_and_connect_do_not_mutate_amd_fallback_mode() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let machine = Machine {
        kind: Kind::Linux,
        amd_gpu: "0000:7c:00.0".into(),
        ..Machine::new("amd-vm", "amd-vm", "/d/amd-vm.qcow2", "/v")
    };
    fs::create_dir_all(machine.folder(&context)).unwrap();
    machine.save(&context).unwrap();
    mark_running(&context, &machine, 40, None);
    context.make_run_folder(None).unwrap();
    let serial = context.run_folder(None).join(SERIAL_LOG);
    fs::write(&serial, "guesthouse-amd failed eglinfo found llvmpipe\n").unwrap();

    assert_eq!(amd_mode(&context, &machine), AmdMode::Native);
    assert!(!fallback_file(&context, &machine).exists());

    // 1. Missing agent.sock: neither leads_to_agent nor connect may trigger amd_says learning.
    assert!(!leads_to_agent(&context, &machine));
    let err = AgentSockConnector::new(context.clone(), machine.clone()).connect().err().unwrap();
    assert_eq!(err.error, ExecError::AgentUnreachable);
    assert_eq!(amd_mode(&context, &machine), AmdMode::Native);
    assert!(!fallback_file(&context, &machine).exists());

    // 2. Present agent.sock: neither leads_to_agent nor connect may mutate persistent boot mode.
    let sock = context.run_folder(None).join(AGENT_SOCKET_NAME);
    let listener = UnixListener::bind(&sock).unwrap();
    assert!(leads_to_agent(&context, &machine));
    let _stream = AgentSockConnector::new(context.clone(), machine.clone()).connect().unwrap();
    let (_peer, _) = listener.accept().unwrap();
    assert_eq!(amd_mode(&context, &machine), AmdMode::Native);
    assert!(!fallback_file(&context, &machine).exists());

    // 3. Sanity check: learning status() on the exact same fixture DOES switch to Venus.
    let _ = crate::tasks::status(&context, &machine);
    assert_eq!(amd_mode(&context, &machine), AmdMode::Venus);
    assert!(fallback_file(&context, &machine).exists());
}

#[test]
fn for_socket_validates_symlink_non_socket_missing_and_uid() {
    let scratch = Scratch::new();

    // Missing socket -> AgentUnreachable.
    let missing = scratch.path("missing.sock");
    let err = AgentSockConnector::for_socket(missing, GuestPathStyle::Posix).connect().err().unwrap();
    assert_eq!(err.error, ExecError::AgentUnreachable);

    // Regular file -> AgentUnreachable.
    let regular = scratch.write("regular.sock", b"hello");
    let err = AgentSockConnector::for_socket(regular, GuestPathStyle::Posix).connect().err().unwrap();
    assert_eq!(err.error, ExecError::AgentUnreachable);
    assert!(err.message.contains("not a Unix socket"), "{err:?}");

    // Symlink to a real socket -> AgentUnreachable, listener untouched.
    let real = scratch.path("real.sock");
    let listener = UnixListener::bind(&real).unwrap();
    listener.set_nonblocking(true).unwrap();
    let link = scratch.path("link.sock");
    symlink(&real, &link).unwrap();
    let err = AgentSockConnector::for_socket(link, GuestPathStyle::Posix).connect().err().unwrap();
    assert_eq!(err.error, ExecError::AgentUnreachable);
    assert!(err.message.contains("symbolic link"), "{err:?}");
    assert_eq!(listener.accept().unwrap_err().kind(), ErrorKind::WouldBlock);

    // Wrong UID -> AgentUnreachable, listener untouched.
    let err = AgentSockConnector::for_socket(real.clone(), GuestPathStyle::Posix)
        .with_expected_uid(other_uid())
        .connect()
        .err()
        .unwrap();
    assert_eq!(err.error, ExecError::AgentUnreachable);
    assert!(err.message.contains("another user"), "{err:?}");
    assert_eq!(listener.accept().unwrap_err().kind(), ErrorKind::WouldBlock);

    // Valid owned socket -> succeeds.
    let mut stream = AgentSockConnector::for_socket(real, GuestPathStyle::Windows).connect().unwrap();
    let (mut peer, _) = listener.accept().unwrap();
    stream.write_all(b"ok").unwrap();
    let mut buf = [0u8; 2];
    peer.read_exact(&mut buf).unwrap();
    assert_eq!(&buf, b"ok");
}

#[test]
fn path_style_and_wire_mode_follow_machine_kind_and_for_socket() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);

    for (id, kind, expected_style) in [
        ("vm-windows", Kind::Windows, GuestPathStyle::Windows),
        ("vm-linux", Kind::Linux, GuestPathStyle::Posix),
        ("vm-plain", Kind::Plain, GuestPathStyle::Posix),
    ] {
        let machine = make_machine(&context, id, kind);
        let connector = AgentSockConnector::new(context.clone(), machine);
        assert_eq!(connector.path_style(), expected_style);
        assert_eq!(connector.wire_mode(), WireMode::V2Broker);
    }

    let win_sock = AgentSockConnector::for_socket(scratch.path("w.sock"), GuestPathStyle::Windows);
    assert_eq!(win_sock.path_style(), GuestPathStyle::Windows);
    assert_eq!(win_sock.wire_mode(), WireMode::V2Broker);

    let posix_sock = AgentSockConnector::for_socket(scratch.path("p.sock"), GuestPathStyle::Posix);
    assert_eq!(posix_sock.path_style(), GuestPathStyle::Posix);
    assert_eq!(posix_sock.wire_mode(), WireMode::V2Broker);
}

#[test]
fn cancel_before_after_status_and_after_connect_returns_cancelled_and_closes_stream() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let machine = make_machine(&context, "plain", Kind::Plain);
    mark_running(&context, &machine, 40, None);
    context.make_run_folder(None).unwrap();
    let sock = context.run_folder(None).join(AGENT_SOCKET_NAME);
    let listener = UnixListener::bind(&sock).unwrap();
    listener.set_nonblocking(true).unwrap();

    // 1. Pre-cancelled before connect: never dials listener.
    let cancel = Arc::new(AtomicBool::new(true));
    let err = AgentSockConnector::new(context.clone(), machine.clone())
        .with_cancel(cancel)
        .connect()
        .err()
        .unwrap();
    assert_eq!(err.error, ExecError::Cancelled);
    assert_eq!(err.message, "Nothing was started.");
    assert_eq!(listener.accept().unwrap_err().kind(), ErrorKind::WouldBlock);

    // 2. Cancel arrives right after status(): never dials listener.
    let cancel = Arc::new(AtomicBool::new(false));
    let flag = cancel.clone();
    let err = AgentSockConnector::new(context.clone(), machine.clone())
        .with_cancel(cancel)
        .with_after_status_hook(Arc::new(move || flag.store(true, Ordering::Release)))
        .connect()
        .err()
        .unwrap();
    assert_eq!(err.error, ExecError::Cancelled);
    assert_eq!(listener.accept().unwrap_err().kind(), ErrorKind::WouldBlock);

    // 3. Cancel arrives right after UnixStream connect: stream is shut down and Cancelled returned.
    let cancel = Arc::new(AtomicBool::new(false));
    let flag = cancel.clone();
    let err = AgentSockConnector::new(context, machine)
        .with_cancel(cancel)
        .with_after_connect_hook(Arc::new(move || flag.store(true, Ordering::Release)))
        .connect()
        .err()
        .unwrap();
    assert_eq!(err.error, ExecError::Cancelled);
    let (mut peer, _) = listener.accept().unwrap();
    peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    let mut byte = [0u8; 1];
    assert_eq!(peer.read(&mut byte).unwrap(), 0, "cancelled connection must be shut down");
}

struct PausedAfterFirstChunkSink {
    started: Option<mpsc::Sender<()>>,
    release: Option<mpsc::Receiver<()>>,
    bytes: u64,
    all_x: bool,
    committed: bool,
}

impl CpSink for PausedAfterFirstChunkSink {
    fn prepare(&mut self) -> io::Result<()> {
        Ok(())
    }

    fn write_chunk(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.all_x &= bytes.iter().all(|&b| b == b'X');
        self.bytes += bytes.len() as u64;
        if let Some(tx) = self.started.take() {
            let _ = tx.send(());
        }
        if let Some(rx) = self.release.take() {
            rx.recv_timeout(Duration::from_secs(5)).expect("release signal received");
        }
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

pub(super) struct CancelOnFirstWriteSink {
    pub(super) inner: AnchoredFileSink,
    pub(super) cancel: Arc<AtomicBool>,
    pub(super) triggered: bool,
}

impl CpSink for CancelOnFirstWriteSink {
    fn prepare(&mut self) -> io::Result<()> {
        self.inner.prepare()
    }

    fn write_chunk(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.inner.write_chunk(bytes)?;
        if !self.triggered {
            self.triggered = true;
            self.cancel.store(true, Ordering::Release);
        }
        Ok(())
    }

    fn commit(&mut self, is_cancelled: &dyn Fn() -> bool, gate: &CommitGate) -> Result<(), CommitError> {
        self.inner.commit(is_cancelled, gate)
    }

    fn staged_cleanup(&self) -> Option<StagedFileCleanup> {
        self.inner.staged_cleanup()
    }

    fn set_gate(&mut self, gate: CommitGate) {
        self.inner.set_gate(gate);
    }
}

/// Live interoperability test against a running `agent-mock` broker socket.
/// Run with:
/// `GUESTHOUSE_TEST_AGENT_MOCK_SOCK=/path/to/agent.sock cargo test -p guesthouse-app-core --lib live_agent_mock_interop -- --ignored`
#[test]
#[ignore]
fn live_agent_mock_interop() {
    let sock = PathBuf::from(
        std::env::var_os("GUESTHOUSE_TEST_AGENT_MOCK_SOCK")
            .expect("set GUESTHOUSE_TEST_AGENT_MOCK_SOCK to the live agent-mock socket path"),
    );
    let scratch = Scratch::new();
    let connector = AgentSockConnector::for_socket(sock.clone(), GuestPathStyle::Posix);
    let cp_opts = || CpOptions {
        cancel: Arc::new(AtomicBool::new(false)),
        timing: Timing {
            hello: Duration::from_secs(5),
            late: Duration::from_secs(2),
            after_cancel: Duration::from_secs(3),
            look: Duration::from_millis(10),
            write: Duration::from_secs(5),
        },
        wait: None,
        each_try: None,
        put_cancel_wait: Some(Duration::from_secs(3)),
        put_frame_wait: None,
    };

    // 1. exec: `echo hello` -> `"mock exec: echo hello\n"`, exit 0.
    let exec_res =
        run_exec(&connector, command("echo", &["hello"]), Output::Kept { limit: 64 * 1024 }, &quick());
    assert_eq!(exec_res.error(), None, "{exec_res:?}");
    assert_eq!(exec_res.exit_code(), Some(0));
    assert_eq!(exec_res.stdout, "mock exec: echo hello\n");

    // 2. cp_out: 1 KiB, 1 MiB, 10 MiB -> exact `b'X'` bytes, zero staging leftovers.
    for size in [1024usize, 1_048_576, 10_485_760] {
        let dir = scratch.path(&format!("cp-out-{size}"));
        fs::create_dir_all(&dir).unwrap();
        let dst = dir.join("out.bin");
        let res = run_cp_get(&connector, &format!("size:{size}"), dst.to_str().unwrap(), &cp_opts());
        assert_eq!(res.error, None, "cp_out size {size}: {res:?}");
        assert_eq!(res.files, 1);
        assert_eq!(res.bytes, size as u64);
        let got = fs::read(&dst).unwrap();
        assert_eq!(got.len(), size);
        assert!(got.iter().all(|&b| b == b'X'), "cp_out size {size} contained non-X byte");
        assert_eq!(dir_entries(&dir), vec!["out.bin".to_owned()], "staging leftovers in {dir:?}");
    }

    // 3. cp_in: 0 B, 64 KiB, 1 MiB, 10 MiB.
    for size in [0usize, 65_536, 1_048_576, 10_485_760] {
        let src = scratch.write(&format!("in-{size}.bin"), vec![0x5Au8; size]);
        let res = run_cp_put(&connector, src.to_str().unwrap(), &format!("/tmp/in-{size}.bin"), &cp_opts());
        assert_eq!(res.error, None, "cp_in size {size}: {res:?}");
        assert_eq!(res.files, 1);
        assert_eq!(res.bytes, size as u64);
    }

    // 4. Concurrent `exec` completes while a 10 MiB `cp_out` is paused mid-transfer.
    let (started_tx, started_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let cp_connector = AgentSockConnector::for_socket(sock.clone(), GuestPathStyle::Posix);
    let cp_options = cp_opts();
    let cp_thread = thread::spawn(move || {
        let sink = PausedAfterFirstChunkSink {
            started: Some(started_tx),
            release: Some(release_rx),
            bytes: 0,
            all_x: true,
            committed: false,
        };
        run_cp_get_to_sink(&cp_connector, "size:10485760", sink, &cp_options)
    });
    started_rx.recv_timeout(Duration::from_secs(5)).expect("cp_out did not receive first chunk");
    let concurrent_exec =
        run_exec(&connector, command("echo", &["concurrent"]), Output::Kept { limit: 64 * 1024 }, &quick());
    assert_eq!(concurrent_exec.error(), None, "{concurrent_exec:?}");
    assert_eq!(concurrent_exec.exit_code(), Some(0));
    assert_eq!(concurrent_exec.stdout, "mock exec: echo concurrent\n");
    assert!(release_tx.send(()).is_ok(), "cp_out sink should still be paused waiting for release");
    let (cp_res, returned_sink) = cp_thread.join().unwrap();
    assert_eq!(cp_res.error, None, "{cp_res:?}");
    assert_eq!(cp_res.bytes, 10_485_760);
    let sink = returned_sink.expect("sink returned");
    assert!(sink.all_x && sink.committed && sink.bytes == 10_485_760);

    // 5. Mid-cp_out cancel: exit 130, existing destination untouched, zero staging leftovers.
    let cancel_dir = scratch.path("cp-out-cancel");
    fs::create_dir_all(&cancel_dir).unwrap();
    let dst = cancel_dir.join("keep.bin");
    fs::write(&dst, b"original-untouched").unwrap();
    let cancel_opts = cp_opts();
    let anchored = AnchoredDir::open(&cancel_dir).unwrap();
    let sink = CancelOnFirstWriteSink {
        inner: AnchoredFileSink::new(anchored, "keep.bin".into()),
        cancel: cancel_opts.cancel.clone(),
        triggered: false,
    };
    let cancel_connector =
        AgentSockConnector::for_socket(sock, GuestPathStyle::Posix).with_cancel(cancel_opts.cancel.clone());
    let (cancelled_res, _) = run_cp_get_to_sink(&cancel_connector, "size:10485760", sink, &cancel_opts);
    assert_eq!(cancelled_res.error, Some(ExecError::Cancelled), "{cancelled_res:?}");
    assert_eq!(cancelled_res.error.unwrap().cli_exit_code(), 130);
    assert_eq!(fs::read(&dst).unwrap(), b"original-untouched");
    assert_eq!(dir_entries(&cancel_dir), vec!["keep.bin".to_owned()]);
    assert_eq!(map_cli_exit_code(&exec_res), (0, None));
}

struct RemoveDirGuard(PathBuf);

impl Drop for RemoveDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct CancelAfterGuestDataReader {
    remaining: usize,
    total: usize,
    guest_dir: PathBuf,
    cancel: Arc<AtomicBool>,
    observed_guest_staging: Arc<AtomicBool>,
}

impl CancelAfterGuestDataReader {
    fn guest_has_non_empty_staging(&self) -> bool {
        let Ok(entries) = fs::read_dir(&self.guest_dir) else {
            return false;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.starts_with(".gh-cp-")
                && name.ends_with(".tmp")
                && entry.metadata().is_ok_and(|meta| meta.len() > 0)
            {
                return true;
            }
        }
        false
    }
}

impl Read for CancelAfterGuestDataReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.remaining == 0 {
            return Ok(0);
        }
        if self.guest_has_non_empty_staging() {
            self.observed_guest_staging.store(true, Ordering::Release);
            self.cancel.store(true, Ordering::Release);
            // Hold briefly so run_put sees cancel before any more buffers are consumed,
            // and never return EOF so the upload cannot accidentally complete.
            thread::sleep(Duration::from_millis(20));
            let take = buf.len().min(self.remaining);
            buf[..take].fill(0x3C);
            self.remaining -= take;
            return Ok(take);
        }
        // After seeding initial buffers, pace slightly so the guest creates and writes its
        // `.gh-cp-*.tmp` staging file well before the 64 MiB stream approaches EOF.
        if self.total - self.remaining >= 256 * 1024 {
            thread::sleep(Duration::from_millis(5));
        }
        let take = buf.len().min(self.remaining);
        buf[..take].fill(0x3C);
        self.remaining -= take;
        Ok(take)
    }
}

fn wait_for_empty_dir(dir: &Path, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    loop {
        let entries = dir_entries(dir);
        if entries.is_empty() {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "directory {dir:?} still had leftover entries after {timeout:?}: {entries:?}"
        );
        thread::sleep(Duration::from_millis(25));
    }
}

fn sha256_file(path: &Path) -> Vec<u8> {
    let mut file = fs::File::open(path).unwrap();
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf).unwrap();
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    hasher.finalize().to_vec()
}

fn write_patterned_file(path: &Path, size: usize, seed: u8) -> Vec<u8> {
    let mut file = fs::File::create(path).unwrap();
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    let mut written = 0usize;
    let mut block = seed;
    while written < size {
        let take = buf.len().min(size - written);
        for (i, byte) in buf[..take].iter_mut().enumerate() {
            *byte = block.wrapping_add((i as u8).wrapping_mul(31));
        }
        block = block.wrapping_add(17);
        file.write_all(&buf[..take]).unwrap();
        hasher.update(&buf[..take]);
        written += take;
    }
    file.flush().unwrap();
    hasher.finalize().to_vec()
}

pub(super) fn wait_for_pid_file(path: &Path) -> u32 {
    for _ in 0..200 {
        if let Ok(text) = fs::read_to_string(path)
            && let Ok(pid) = text.trim().parse::<u32>()
        {
            return pid;
        }
        thread::sleep(Duration::from_millis(20));
    }
    panic!("pid file {path:?} did not appear");
}

pub(super) fn wait_for_pid_exit(pid: u32) {
    let proc_path = PathBuf::from(format!("/proc/{pid}"));
    for _ in 0..200 {
        if !proc_path.exists() {
            return;
        }
        if let Ok(stat) = fs::read_to_string(proc_path.join("stat"))
            && stat.contains(") Z ")
        {
            return;
        }
        thread::sleep(Duration::from_millis(25));
    }
    panic!("background child pid {pid} still alive after timeout/cancel");
}

#[test]
#[ignore = "requires GUESTHOUSE_TEST_REAL_BROKER_SOCK and GUESTHOUSE_TEST_REAL_BROKER_WORKDIR"]
fn live_real_broker_interop() {
    let sock = PathBuf::from(
        std::env::var("GUESTHOUSE_TEST_REAL_BROKER_SOCK").expect("set GUESTHOUSE_TEST_REAL_BROKER_SOCK"),
    );
    let guest_work_root = PathBuf::from(
        std::env::var("GUESTHOUSE_TEST_REAL_BROKER_WORKDIR")
            .expect("set GUESTHOUSE_TEST_REAL_BROKER_WORKDIR"),
    );
    static LIVE_RUN_COUNTER: AtomicU64 = AtomicU64::new(0);
    let run_id = format!(
        "run-{}-{}-{}",
        std::process::id(),
        LIVE_RUN_COUNTER.fetch_add(1, Ordering::Relaxed),
        crate::random::random_hex::<4>(),
    );
    let guest_work = guest_work_root.join(run_id);
    fs::create_dir_all(&guest_work).unwrap();
    let _guest_work_cleanup = RemoveDirGuard(guest_work.clone());
    let scratch = Scratch::new();
    let host_work = scratch.path("host");
    fs::create_dir_all(&host_work).unwrap();
    let connector = AgentSockConnector::for_socket(sock.clone(), GuestPathStyle::Posix);
    let cp_opts = || CpOptions {
        cancel: Arc::new(AtomicBool::new(false)),
        timing: Timing {
            hello: Duration::from_secs(5),
            late: Duration::from_secs(3),
            after_cancel: Duration::from_secs(4),
            look: Duration::from_millis(10),
            write: Duration::from_secs(10),
        },
        wait: None,
        each_try: None,
        put_cancel_wait: Some(Duration::from_secs(8)),
        put_frame_wait: None,
    };
    let exec_opts = |cancel: Arc<AtomicBool>| super::ExecOptions {
        cancel,
        timing: Timing {
            hello: Duration::from_secs(5),
            late: Duration::from_secs(3),
            after_cancel: Duration::from_secs(4),
            look: Duration::from_millis(10),
            write: Duration::from_secs(10),
        },
        wait: None,
        begun: None,
        stdin_frame_wait: None,
    };

    // 1. exec: stdout/stderr split, cwd, env, and exit codes 0, 7, 122, 123 (guest 200).
    let open = ExecOpen {
        command: "/bin/sh".into(),
        args: vec!["-c".into(), "printf 'out:%s:%s' \"$PWD\" \"$GH_V2_ENV\"; printf 'err:ok' >&2".into()],
        cwd: Some(guest_work.to_str().unwrap().into()),
        env: vec![("GH_V2_ENV".into(), "secret-val".into())],
        admin: false,
        unprivileged: false,
        desktop: false,
        stdin: false,
        timeout_ms: Some(10_000),
        lens: None,
    };
    let res = run_exec(
        &connector,
        open,
        Output::Kept { limit: 64 * 1024 },
        &exec_opts(Arc::new(AtomicBool::new(false))),
    );
    assert_eq!(res.error(), None, "{res:?}");
    assert_eq!(map_cli_exit_code(&res), (0, None));
    assert_eq!(res.stdout, format!("out:{}:secret-val", guest_work.display()));
    assert_eq!(res.stderr, "err:ok");

    for (guest_code, expected) in
        [(0, (0, None)), (7, (7, None)), (122, (122, None)), (200, (123, Some(200)))]
    {
        let mut cmd = command("/bin/sh", &["-c", &format!("exit {guest_code}")]);
        cmd.timeout_ms = Some(10_000);
        let res = run_exec(
            &connector,
            cmd,
            Output::Kept { limit: 16 * 1024 },
            &exec_opts(Arc::new(AtomicBool::new(false))),
        );
        assert_eq!(map_cli_exit_code(&res), expected, "guest exit {guest_code}: {res:?}");
    }

    // 2. exec timeout (124) kills background child in cgroup.
    let timeout_pid_file = guest_work.join("timeout.pid");
    let timeout_cmd = ExecOpen {
        command: "/bin/sh".into(),
        args: vec!["-c".into(), format!("sleep 60 & echo $! > '{}'; wait", timeout_pid_file.display())],
        cwd: None,
        env: Vec::new(),
        admin: false,
        unprivileged: false,
        desktop: false,
        stdin: false,
        timeout_ms: Some(500),
        lens: None,
    };
    let timeout_res = run_exec(
        &connector,
        timeout_cmd,
        Output::Kept { limit: 16 * 1024 },
        &exec_opts(Arc::new(AtomicBool::new(false))),
    );
    assert_eq!(timeout_res.error(), Some(ExecError::Timeout), "{timeout_res:?}");
    assert_eq!(map_cli_exit_code(&timeout_res), (124, None));
    wait_for_pid_exit(wait_for_pid_file(&timeout_pid_file));

    // 3. exec cancel (130) kills background child in cgroup.
    let cancel_pid_file = guest_work.join("cancel.pid");
    let cancel_flag = Arc::new(AtomicBool::new(false));
    let cancel_cmd = ExecOpen {
        command: "/bin/sh".into(),
        args: vec!["-c".into(), format!("sleep 60 & echo $! > '{}'; wait", cancel_pid_file.display())],
        cwd: None,
        env: Vec::new(),
        admin: false,
        unprivileged: false,
        desktop: false,
        stdin: false,
        timeout_ms: Some(30_000),
        lens: None,
    };
    let c_sock = sock.clone();
    let c_flag = cancel_flag.clone();
    let handle = thread::spawn(move || {
        let c = AgentSockConnector::for_socket(c_sock, GuestPathStyle::Posix).with_cancel(c_flag.clone());
        run_exec(&c, cancel_cmd, Output::Kept { limit: 16 * 1024 }, &exec_opts(c_flag))
    });
    let child_pid = wait_for_pid_file(&cancel_pid_file);
    cancel_flag.store(true, Ordering::Release);
    let cancel_res = handle.join().unwrap();
    assert_eq!(cancel_res.error(), Some(ExecError::Cancelled), "{cancel_res:?}");
    assert_eq!(map_cli_exit_code(&cancel_res), (130, None));
    wait_for_pid_exit(child_pid);

    // 4. cp_in: 0 B, 1 MiB, 50 MiB (SHA-256), symlink refusal, mid-transfer cancel.
    for (idx, size) in [0usize, 1_048_576, 52_428_800].into_iter().enumerate() {
        let src = host_work.join(format!("put-{size}.bin"));
        let dst = guest_work.join(format!("put-{size}.bin"));
        let digest = write_patterned_file(&src, size, idx as u8 + 1);
        let res = run_cp_put(&connector, src.to_str().unwrap(), dst.to_str().unwrap(), &cp_opts());
        assert_eq!(res.error, None, "cp_in {size}: {res:?}");
        assert_eq!(res.bytes, size as u64);
        assert_eq!(sha256_file(&dst), digest, "cp_in SHA-256 mismatch for {size}");
    }
    let sym_target = host_work.join("sym-target.bin");
    fs::write(&sym_target, b"real").unwrap();
    let sym_link = host_work.join("sym-link.bin");
    symlink(&sym_target, &sym_link).unwrap();
    let sym_dst = guest_work.join("sym-dst.bin");
    let sym_res = run_cp_put(&connector, sym_link.to_str().unwrap(), sym_dst.to_str().unwrap(), &cp_opts());
    assert_eq!(sym_res.error, Some(ExecError::StartFailed), "{sym_res:?}");
    assert!(!sym_dst.exists());

    let guest_cancel_dir = guest_work.join("put-cancel");
    fs::create_dir_all(&guest_cancel_dir).unwrap();
    let guest_cancel_dst = guest_cancel_dir.join("abort.bin");
    let put_cancel = cp_opts();
    let observed_guest_staging = Arc::new(AtomicBool::new(false));
    let put_cancel_size = 64 * 1024 * 1024;
    let reader = CancelAfterGuestDataReader {
        remaining: put_cancel_size,
        total: put_cancel_size,
        guest_dir: guest_cancel_dir.clone(),
        cancel: put_cancel.cancel.clone(),
        observed_guest_staging: observed_guest_staging.clone(),
    };
    let put_c = AgentSockConnector::for_socket(sock.clone(), GuestPathStyle::Posix)
        .with_cancel(put_cancel.cancel.clone());
    let (put_cancel_res, _) = run_cp_put_from_reader(
        &put_c,
        reader,
        guest_cancel_dst.to_str().unwrap(),
        Some(put_cancel_size as u64),
        &put_cancel,
    );
    assert!(
        observed_guest_staging.load(Ordering::Acquire),
        "guest did not write DATA into a .gh-cp-*.tmp staging file before cancel"
    );
    assert_eq!(put_cancel_res.error, Some(ExecError::Cancelled), "{put_cancel_res:?}");
    assert_eq!(put_cancel_res.error.unwrap().cli_exit_code(), 130);
    wait_for_empty_dir(&guest_cancel_dir, Duration::from_secs(3));
    assert!(!guest_cancel_dst.exists(), "cancelled cp_in must not commit destination file");

    // 5. cp_out: 0 B, 1 MiB, 50 MiB (SHA-256), missing-file refusal, mid-transfer cancel.
    for (idx, size) in [0usize, 1_048_576, 52_428_800].into_iter().enumerate() {
        let src = guest_work.join(format!("get-{size}.bin"));
        let dst_dir = host_work.join(format!("get-dir-{size}"));
        fs::create_dir_all(&dst_dir).unwrap();
        let dst = dst_dir.join("out.bin");
        let digest = write_patterned_file(&src, size, idx as u8 + 9);
        let res = run_cp_get(&connector, src.to_str().unwrap(), dst.to_str().unwrap(), &cp_opts());
        assert_eq!(res.error, None, "cp_out {size}: {res:?}");
        assert_eq!(res.files, 1);
        assert_eq!(res.bytes, size as u64);
        assert_eq!(sha256_file(&dst), digest, "cp_out SHA-256 mismatch for {size}");
        assert_eq!(dir_entries(&dst_dir), vec!["out.bin".to_owned()]);
    }
    let miss_dir = host_work.join("miss");
    fs::create_dir_all(&miss_dir).unwrap();
    let miss_dst = miss_dir.join("keep.bin");
    fs::write(&miss_dst, b"keep-me").unwrap();
    let miss_res = run_cp_get(
        &connector,
        guest_work.join("does-not-exist.bin").to_str().unwrap(),
        miss_dst.to_str().unwrap(),
        &cp_opts(),
    );
    assert!(miss_res.error.is_some(), "{miss_res:?}");
    assert_eq!(fs::read(&miss_dst).unwrap(), b"keep-me");
    assert_eq!(dir_entries(&miss_dir), vec!["keep.bin".to_owned()]);

    let get_cancel_dir = host_work.join("get-cancel");
    fs::create_dir_all(&get_cancel_dir).unwrap();
    let get_cancel_dst = get_cancel_dir.join("keep.bin");
    fs::write(&get_cancel_dst, b"untouched").unwrap();
    let get_cancel = cp_opts();
    let anchored = AnchoredDir::open(&get_cancel_dir).unwrap();
    let sink = CancelOnFirstWriteSink {
        inner: AnchoredFileSink::new(anchored, "keep.bin".into()),
        cancel: get_cancel.cancel.clone(),
        triggered: false,
    };
    let get_c = AgentSockConnector::for_socket(sock.clone(), GuestPathStyle::Posix)
        .with_cancel(get_cancel.cancel.clone());
    let (get_cancel_res, _) =
        run_cp_get_to_sink(&get_c, guest_work.join("get-52428800.bin").to_str().unwrap(), sink, &get_cancel);
    assert_eq!(get_cancel_res.error, Some(ExecError::Cancelled), "{get_cancel_res:?}");
    assert_eq!(fs::read(&get_cancel_dst).unwrap(), b"untouched");
    assert_eq!(dir_entries(&get_cancel_dir), vec!["keep.bin".to_owned()]);

    // 6. Concurrency (4 simultaneous ops) + 3 early disconnects before OPEN.
    let (g1_src, g1_dig) = {
        let p = guest_work.join("conc-get.bin");
        let d = write_patterned_file(&p, 1_048_576, 42);
        (p, d)
    };
    let (p1_src, p1_dig) = {
        let p = host_work.join("conc-put.bin");
        let d = write_patterned_file(&p, 1_048_576, 77);
        (p, d)
    };
    let p1_dst = guest_work.join("conc-put-dst.bin");
    let g1_dst_dir = host_work.join("conc-get-dir");
    fs::create_dir_all(&g1_dst_dir).unwrap();
    let g1_dst = g1_dst_dir.join("out.bin");

    let t1_sock = sock.clone();
    let t1 = thread::spawn(move || {
        let c = AgentSockConnector::for_socket(t1_sock, GuestPathStyle::Posix);
        run_cp_get(&c, g1_src.to_str().unwrap(), g1_dst.to_str().unwrap(), &cp_opts())
    });
    let t2_sock = sock.clone();
    let t2_dst = p1_dst.clone();
    let t2 = thread::spawn(move || {
        let c = AgentSockConnector::for_socket(t2_sock, GuestPathStyle::Posix);
        run_cp_put(&c, p1_src.to_str().unwrap(), t2_dst.to_str().unwrap(), &cp_opts())
    });
    let t3_sock = sock.clone();
    let t3 = thread::spawn(move || {
        let c = AgentSockConnector::for_socket(t3_sock, GuestPathStyle::Posix);
        run_exec(
            &c,
            command("/bin/sh", &["-c", "sleep 0.2; echo t3"]),
            Output::Kept { limit: 16 * 1024 },
            &exec_opts(Arc::new(AtomicBool::new(false))),
        )
    });
    let t4_sock = sock.clone();
    let t4 = thread::spawn(move || {
        let c = AgentSockConnector::for_socket(t4_sock, GuestPathStyle::Posix);
        run_exec(
            &c,
            command("/bin/sh", &["-c", "sleep 0.1; echo t4"]),
            Output::Kept { limit: 16 * 1024 },
            &exec_opts(Arc::new(AtomicBool::new(false))),
        )
    });
    for _ in 0..3 {
        let early = UnixStream::connect(&sock).unwrap();
        drop(early);
    }
    let r1 = t1.join().unwrap();
    let r2 = t2.join().unwrap();
    let r3 = t3.join().unwrap();
    let r4 = t4.join().unwrap();
    assert_eq!(r1.error, None, "concurrent cp_out: {r1:?}");
    assert_eq!(sha256_file(&g1_dst_dir.join("out.bin")), g1_dig);
    assert_eq!(r2.error, None, "concurrent cp_in: {r2:?}");
    assert_eq!(sha256_file(&p1_dst), p1_dig);
    assert_eq!(r3.error(), None, "concurrent exec t3: {r3:?}");
    assert_eq!(r3.stdout, "t3\n");
    assert_eq!(r4.error(), None, "concurrent exec t4: {r4:?}");
    assert_eq!(r4.stdout, "t4\n");

    let after = run_exec(
        &connector,
        command("/bin/sh", &["-c", "echo alive"]),
        Output::Kept { limit: 16 * 1024 },
        &exec_opts(Arc::new(AtomicBool::new(false))),
    );
    assert_eq!(after.error(), None, "{after:?}");
    assert_eq!(after.stdout, "alive\n");
}
