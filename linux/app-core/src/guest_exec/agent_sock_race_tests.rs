use super::agent_sock::{AgentSockConnector, leads_to_agent};
use super::connect::{GuestConnector, GuestPathStyle};
use super::tests::{command, quick};
use super::v2_client_tests::MockV2BrokerEnd;
use super::{ExecOptions, Output, run_exec};
use crate::agent_broker::AwayNote;
use crate::context::Context;
use crate::machine::{Kind, Machine};
use crate::own_socket::{self, Full};
use crate::paths::notes_beside;
use crate::process_stat::stand_in::write_stat;
use crate::processes::stand_in::fake_process;
use crate::slots;
use crate::testing::{Scratch, scratch_context};
use crate::vmm_backend::NATIVE_VMM_BINARY;
use guesthouse_guest_exec::v2::AGENT_SOCKET_NAME;
use guesthouse_guest_exec::{ExecError, ExecOpen, ExecResult, FrameType};
use rustix::net::{AddressFamily, SocketAddrUnix, SocketFlags, SocketType, bind, listen, socket_with};
use rustix::process::geteuid;
use std::fs;
use std::io::{ErrorKind, Read};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

pub(super) fn make_machine(context: &Context, id: &str, kind: Kind) -> Machine {
    let machine = Machine { kind, ..Machine::new(id, id, &format!("/d/{id}.qcow2"), "/v") };
    fs::create_dir_all(machine.folder(context)).unwrap();
    machine.save(context).unwrap();
    machine
}

pub(super) fn mark_running(context: &Context, machine: &Machine, pid: u32, slot: Option<u8>) {
    let slot_obj = slot.map(slots::number);
    let qemu = context.paths.qemu.display().to_string();
    let monitor = format!("unix:{}/qmp.sock,server=on", context.run_folder(slot_obj).display());
    let disk = format!("file={},format=qcow2", machine.disk);
    fake_process(context, pid, &[&qemu, "-qmp", &monitor, &disk], &[], "");
}

fn mark_native_vmm_running(context: &Context, machine: &Machine, pid: u32, slot: Option<u8>) {
    let slot_obj = slot.map(slots::number);
    let bin = format!("/usr/libexec/guesthouse/{NATIVE_VMM_BINARY}");
    let run_dir = context.run_folder(slot_obj).display().to_string();
    fake_process(context, pid, &[&bin, "--run-dir", &run_dir, "--disk", &machine.disk], &[], "");
}

pub(super) fn remove_fake_process(context: &Context, pid: u32) {
    let _ = fs::remove_dir_all(context.processes.join(pid.to_string()));
}

fn assert_peer_closed(listener: &UnixListener) {
    let (mut peer, _) = listener.accept().unwrap();
    peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    let mut byte = [0u8; 1];
    assert_eq!(peer.read(&mut byte).unwrap(), 0, "rejected connection must be shut down immediately");
}

fn bind_small_backlog_listener(path: &Path) -> UnixListener {
    let fd = socket_with(
        AddressFamily::UNIX,
        SocketType::STREAM,
        SocketFlags::CLOEXEC | SocketFlags::NONBLOCK,
        None,
    )
    .unwrap();
    let addr = SocketAddrUnix::new(path).unwrap();
    bind(&fd, &addr).unwrap();
    listen(&fd, 1).unwrap();
    UnixListener::from(fd)
}

fn fill_backlog(path: &Path) -> Vec<UnixStream> {
    let mut held = Vec::new();
    for _ in 0..64 {
        match own_socket::connect_as(path, Full::Refuse, geteuid()) {
            Ok((stream, _)) => held.push(stream),
            Err(error) if error.kind() == ErrorKind::WouldBlock => {
                assert!(!held.is_empty(), "expected at least one queued connection before WouldBlock");
                return held;
            }
            Err(error) => panic!("unexpected error while filling UnixListener backlog: {error}"),
        }
    }
    panic!("UnixListener backlog did not saturate within 64 connections");
}

#[test]
fn slot_reuse_to_different_vm_rejects_and_shuts_down_socket() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let vm_a = make_machine(&context, "vm-a", Kind::Linux);
    let vm_b = make_machine(&context, "vm-b", Kind::Linux);
    context.make_run_folder(None).unwrap();
    let sock = context.run_folder(None).join(AGENT_SOCKET_NAME);
    let listener = UnixListener::bind(&sock).unwrap();
    mark_running(&context, &vm_a, 40, None);

    // Between initial status_looking() and post-connect verification, vm-a stops and vm-b takes
    // the exact same slot 0 (with the same `<run-0>/agent.sock` path).
    let hook_ctx = context.clone();
    let hook_b = vm_b;
    let err = AgentSockConnector::new(context, vm_a)
        .with_after_connect_hook(Arc::new(move || {
            remove_fake_process(&hook_ctx, 40);
            mark_running(&hook_ctx, &hook_b, 41, None);
        }))
        .connect()
        .err()
        .unwrap();
    assert_eq!(err.error, ExecError::VmNotRunning, "{err:?}");
    assert_peer_closed(&listener);
}

#[test]
fn slot_reuse_same_vm_restarted_moved_or_native_vmm_changed_rejects_and_shuts_down() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let vm_a = make_machine(&context, "vm-a", Kind::Linux);
    let vm_b = make_machine(&context, "vm-b", Kind::Linux);
    context.make_run_folder(None).unwrap();
    context.make_run_folder(Some(slots::number(1))).unwrap();
    let sock = context.run_folder(None).join(AGENT_SOCKET_NAME);
    let listener = UnixListener::bind(&sock).unwrap();

    // 1. Same VM restarted in the same slot with a new pid.
    mark_running(&context, &vm_a, 40, None);
    let hook_ctx = context.clone();
    let hook_a = vm_a.clone();
    let err = AgentSockConnector::new(context.clone(), vm_a.clone())
        .with_after_connect_hook(Arc::new(move || {
            remove_fake_process(&hook_ctx, 40);
            mark_running(&hook_ctx, &hook_a, 45, None);
        }))
        .connect()
        .err()
        .unwrap();
    assert_eq!(err.error, ExecError::VmNotRunning, "{err:?}");
    assert!(err.message.contains("after it was asked"), "{err:?}");
    assert_peer_closed(&listener);

    // 2. Same VM, same slot, same pid, different process start tick (`Seen.started`).
    let hook_ctx = context.clone();
    let err = AgentSockConnector::new(context.clone(), vm_a.clone())
        .with_after_connect_hook(Arc::new(move || {
            write_stat(&hook_ctx, 45, 'S', 9999);
        }))
        .connect()
        .err()
        .unwrap();
    assert_eq!(err.error, ExecError::VmNotRunning, "{err:?}");
    assert!(err.message.contains("after it was asked"), "{err:?}");
    assert_peer_closed(&listener);

    // 3. Same VM moved to slot 1 while another VM took slot 0.
    remove_fake_process(&context, 45);
    mark_running(&context, &vm_a, 50, None);
    let hook_ctx = context.clone();
    let hook_a = vm_a.clone();
    let hook_b = vm_b;
    let err = AgentSockConnector::new(context.clone(), vm_a.clone())
        .with_after_connect_hook(Arc::new(move || {
            remove_fake_process(&hook_ctx, 50);
            mark_running(&hook_ctx, &hook_b, 51, None);
            mark_running(&hook_ctx, &hook_a, 52, Some(1));
        }))
        .connect()
        .err()
        .unwrap();
    assert_eq!(err.error, ExecError::VmNotRunning, "{err:?}");
    assert!(err.message.contains("after it was asked"), "{err:?}");
    assert_peer_closed(&listener);

    // 4. Native VMM (`guesthouse-vmm`) populates `found.qemu`: connects unchanged, rejects changed.
    remove_fake_process(&context, 51);
    remove_fake_process(&context, 52);
    mark_native_vmm_running(&context, &vm_a, 60, None);
    let _ok_stream = AgentSockConnector::new(context.clone(), vm_a.clone()).connect().unwrap();
    let (_ok_peer, _) = listener.accept().unwrap();
    drop((_ok_stream, _ok_peer));

    let hook_ctx = context.clone();
    let hook_a = vm_a.clone();
    let err = AgentSockConnector::new(context, vm_a)
        .with_after_connect_hook(Arc::new(move || {
            remove_fake_process(&hook_ctx, 60);
            mark_native_vmm_running(&hook_ctx, &hook_a, 61, None);
        }))
        .connect()
        .err()
        .unwrap();
    assert_eq!(err.error, ExecError::VmNotRunning, "{err:?}");
    assert!(err.message.contains("after it was asked"), "{err:?}");
    assert_peer_closed(&listener);
}

#[test]
fn full_socket_backlog_honors_cancellation_timeout_and_retry_recovery() {
    let scratch = Scratch::new();
    let sock = scratch.path("full-backlog.sock");
    let listener = bind_small_backlog_listener(&sock);
    let held = fill_backlog(&sock);

    // 1. Full backlog + background cancel after 30 ms returns Cancelled in < 250 ms.
    let cancel = Arc::new(AtomicBool::new(false));
    let cancel_bg = cancel.clone();
    let canceller = thread::spawn(move || {
        thread::sleep(Duration::from_millis(30));
        cancel_bg.store(true, Ordering::Release);
    });
    let started = Instant::now();
    let err = AgentSockConnector::for_socket(sock.clone(), GuestPathStyle::Posix)
        .with_cancel(cancel)
        .connect()
        .err()
        .unwrap();
    let elapsed = started.elapsed();
    canceller.join().unwrap();
    assert_eq!(err.error, ExecError::Cancelled, "{err:?}");
    assert_eq!(err.message, "Nothing was started.");
    assert!(elapsed < Duration::from_millis(250), "cancel on full backlog took too long: {elapsed:?}");

    // 2. Full backlog without cancel expires at connect_timeout with AgentUnreachable.
    let started = Instant::now();
    let err = AgentSockConnector::for_socket(sock.clone(), GuestPathStyle::Posix)
        .with_connect_timeout(Duration::from_millis(45))
        .connect()
        .err()
        .unwrap();
    let elapsed = started.elapsed();
    assert_eq!(err.error, ExecError::AgentUnreachable, "{err:?}");
    assert!(err.message.contains("Timed out"), "{err:?}");
    assert!(elapsed >= Duration::from_millis(35), "timed out too early: {elapsed:?}");
    assert!(elapsed < Duration::from_millis(500), "timeout overran: {elapsed:?}");

    // 3. When the listener drains its backlog during the retry window, connect() succeeds.
    let queued = held.len();
    let accepter = thread::spawn(move || {
        thread::sleep(Duration::from_millis(25));
        let mut accepted = Vec::with_capacity(queued);
        for _ in 0..queued {
            accepted.push(listener.accept().unwrap().0);
        }
        (listener, accepted)
    });
    let stream = AgentSockConnector::for_socket(sock, GuestPathStyle::Posix).connect().unwrap();
    let (listener, accepted) = accepter.join().unwrap();
    listener.set_nonblocking(false).unwrap();
    let (_peer, _) = listener.accept().unwrap();
    drop((stream, accepted, held));
}

#[test]
fn backlog_retry_does_not_connect_after_deadline_expires() {
    let scratch = Scratch::new();
    let sock = scratch.path("expired-retry.sock");
    let listener = Arc::new(bind_small_backlog_listener(&sock));
    let held = fill_backlog(&sock);
    let queued = held.len();
    let listener_hook = listener.clone();
    let drained = Arc::new(std::sync::Mutex::new(Some(held)));
    let drained_hook = drained.clone();
    let accepted = Arc::new(std::sync::Mutex::new(Vec::with_capacity(queued)));
    let accepted_hook = accepted.clone();
    let fired = Arc::new(AtomicBool::new(false));
    let fired_hook = fired.clone();

    let err = AgentSockConnector::for_socket(sock.clone(), GuestPathStyle::Posix)
        .with_connect_timeout(Duration::from_millis(20))
        .with_before_retry_sleep_hook(Arc::new(move || {
            if !fired_hook.swap(true, Ordering::SeqCst) {
                thread::sleep(Duration::from_millis(35));
                if let Some(held) = drained_hook.lock().unwrap().take() {
                    let mut peers = accepted_hook.lock().unwrap();
                    for _ in 0..queued {
                        peers.push(listener_hook.accept().unwrap().0);
                    }
                    drop(held);
                }
            }
        }))
        .connect()
        .err()
        .unwrap();
    assert!(fired.load(Ordering::SeqCst));
    assert_eq!(err.error, ExecError::AgentUnreachable, "{err:?}");
    assert!(err.message.contains("Timed out"), "{err:?}");
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        ErrorKind::WouldBlock,
        "late retry must not connect after deadline"
    );
    let probe = UnixStream::connect(&sock).unwrap();
    let (_probe_peer, _) = listener.accept().unwrap();
    drop((probe, _probe_peer, accepted));
}

/// What a command came to and how long that took, as `run_exec` takes it.
fn run(
    connector: &AgentSockConnector,
    options: &ExecOptions,
    timeout_ms: Option<u64>,
) -> (ExecResult, Duration) {
    let started = Instant::now();
    let command = ExecOpen { timeout_ms, ..command("make", &[]) };
    let result = run_exec(connector, command, Output::Kept { limit: 1024 }, options);
    (result, started.elapsed())
}

#[test]
fn a_machine_between_two_agents_is_waited_for_and_nothing_is_started_meanwhile() {
    for kind in [Kind::Windows, Kind::Linux, Kind::Plain] {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let vm = make_machine(&context, "vm", kind);
        mark_running(&context, &vm, 40, None);
        context.make_run_folder(None).unwrap();
        let run_folder = context.run_folder(None);
        let sock = run_folder.join(AGENT_SOCKET_NAME);
        let connector = || AgentSockConnector::new(context.clone(), vm.clone());

        // 1. It never had one, or that isn't there yet.
        assert!(!leads_to_agent(&context, &vm));
        let (result, took) = run(&connector(), &quick(), None);
        assert_eq!(result.error(), Some(ExecError::AgentUnreachable), "{result:?}");
        assert!(took < Duration::from_millis(200), "{took:?}");

        // 2. The next one comes while the client waits.
        AwayNote::beside(&run_folder).leave();
        assert!(leads_to_agent(&context, &vm), "it would go another way");
        let there = sock.clone();
        let broker = thread::spawn(move || {
            thread::sleep(Duration::from_millis(150));
            let listener = UnixListener::bind(&there).unwrap();
            let mut client = MockV2BrokerEnd::from_stream(listener.accept().unwrap().0);
            client.read_open();
            client.send(FrameType::Result, br#"{"exit_code":0}"#);
        });
        let (result, _) = run(&connector(), &quick(), None);
        assert_eq!((result.error(), result.exit_code()), (None, Some(0)), "{result:?}");
        broker.join().unwrap();
        fs::remove_file(&sock).unwrap();

        // 3. None comes in the command's own time.
        let (result, took) = run(&connector(), &quick(), Some(300));
        assert_eq!(result.error(), Some(ExecError::Timeout), "{result:?}");
        assert_eq!(result.message.as_deref(), Some("The time was up. Nothing was started."));
        assert!(took >= Duration::from_millis(300) && took < Duration::from_secs(1), "{took:?}");

        // 4. The user gives up first, whether the connector knows of that or not.
        for knows in [true, false] {
            let options = quick();
            let mut connector = connector();
            if knows {
                connector = connector.with_cancel(options.cancel.clone());
            }
            let cancel = options.cancel.clone();
            let canceller = thread::spawn(move || {
                thread::sleep(Duration::from_millis(100));
                cancel.store(true, Ordering::Release);
            });
            let (result, took) = run(&connector, &options, None);
            canceller.join().unwrap();
            assert_eq!(result.error(), Some(ExecError::Cancelled), "{result:?}");
            assert_eq!(result.message.as_deref(), Some("Nothing was started."));
            assert!(took < Duration::from_secs(1), "{took:?}");
        }

        // 5. The machine is turned off meanwhile.
        let hook_ctx = context.clone();
        let off = connector().with_after_status_hook(Arc::new(move || remove_fake_process(&hook_ctx, 40)));
        let (result, _) = run(&off, &quick(), None);
        assert_eq!(result.error(), Some(ExecError::VmNotRunning), "{result:?}");
    }
}

#[test]
fn a_socket_is_waited_at_until_the_note_says_more_and_not_much_longer() {
    let scratch = Scratch::new();
    let run_folder = scratch.path("run");
    fs::create_dir_all(&run_folder).unwrap();
    fs::create_dir_all(notes_beside(&run_folder)).unwrap();
    let sock = run_folder.join(AGENT_SOCKET_NAME);
    let connector = || AgentSockConnector::for_socket(sock.clone(), GuestPathStyle::Posix);

    // A broker that was killed leaves its socket, and no other comes.
    drop(UnixListener::bind(&sock).unwrap());
    let (result, took) = run(&connector(), &quick(), None);
    assert_eq!(result.error(), Some(ExecError::AgentUnreachable), "{result:?}");
    assert!(took >= Duration::from_secs(1) && took < Duration::from_secs(3), "{took:?}");

    // One whose session just ended is about to leave its note, and then takes the socket away.
    let (there, note) = (sock.clone(), AwayNote::beside(&run_folder));
    let ends = thread::spawn(move || {
        thread::sleep(Duration::from_millis(100));
        note.leave();
        fs::remove_file(&there).unwrap();
    });
    let (result, took) = run(&connector(), &quick(), Some(1500));
    ends.join().unwrap();
    assert_eq!(result.error(), Some(ExecError::Timeout), "{result:?}");
    assert!(took >= Duration::from_millis(1500), "{took:?}");
}
