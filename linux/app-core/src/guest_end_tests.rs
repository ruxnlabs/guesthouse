use super::*;
use crate::testing::{Scratch, act_as_qemu, scratch_context};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::process::{Child, Command, Stdio};

const AGENT: u16 = crate::network::GUEST_AGENT_PORT;

fn machine(context: &Context, id: &str) -> Machine {
    let machine = Machine::new(id, id, &format!("/disks/{id}.qcow2"), "/v");
    machine.save(context).unwrap();
    machine
}

const LISTENER_VARIABLE: &str = "GUEST_END_LISTENER";
/// Has the listener keep its open files from this user's other programs, as the jailed helper does.
const CLOSED_VARIABLE: &str = "GUEST_END_LISTENER_CLOSED";

/// Run by [`other_listener`] in a process of its own: listens on a loopback port, says which, and
/// then says what it was sent.
#[test]
#[ignore = "a part of another test"]
fn listener_in_another_process() {
    if std::env::var_os(LISTENER_VARIABLE).is_none() {
        return;
    }
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    if std::env::var_os(CLOSED_VARIABLE).is_some() {
        guesthouse_jail::disable_dumpable().unwrap();
    }
    println!("port {}", listener.local_addr().unwrap().port());
    let mut stream = listener.accept().unwrap().0;
    stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let mut heard = Vec::new();
    let _ = stream.read_to_end(&mut heard);
    println!("heard {}", String::from_utf8_lossy(&heard).len());
}

fn other_listener() -> (Child, u16) {
    listener_with(&[])
}

/// The caller waits for the process, once it has connected to it.
#[expect(clippy::zombie_processes, reason = "the caller waits for it")]
fn listener_with(variables: &[(&str, &str)]) -> (Child, u16) {
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["--ignored", "--exact", "guest_end::tests::listener_in_another_process", "--nocapture"])
        .env(LISTENER_VARIABLE, "1")
        .envs(variables.iter().copied())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let out = child.stdout.as_mut().unwrap();
    let (mut line, mut byte) = (String::new(), [0; 1]);
    loop {
        line.clear();
        while out.read(&mut byte).unwrap() == 1 && byte[0] != b'\n' {
            line.push(byte[0] as char);
        }
        if let Some(port) = line.strip_prefix("port ") {
            return (child, port.trim().parse().unwrap());
        }
    }
}

#[test]
fn the_far_end_is_read_from_the_kernels_table() {
    let table = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n\
        0: 0100007F:494D 0100007F:A001 01 00000000:00000000 00:00000000 00000000  1000        0 0 1 0000\n\
        1: 0100007F:494D 0100007F:A002 01 00000000:00000000 00:00000000 00000000  1000        0 4242 1 0000\n";
    if cfg!(target_endian = "little") {
        assert_eq!(far_end(table, 18765, 0xA001), Some(FarEnd { uid: 1000, inode: 0 }), "not taken yet");
        assert_eq!(far_end(table, 18765, 0xA002), Some(FarEnd { uid: 1000, inode: 4242 }));
        assert_eq!(far_end(table, 18765, 0xA003), None);
    }
}

#[test]
fn listeners_on_reads_only_loopback_listen_sockets_with_inode() {
    let table = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n\
        0: 0100007F:494D 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 0 1 0000\n\
        1: 0100007F:494D 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 4242 1 0000\n\
        2: 0100007F:494D 0100007F:A002 01 00000000:00000000 00:00000000 00000000  1000        0 5555 1 0000\n\
        3: 00000000:494D 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 6666 1 0000\n";
    if cfg!(target_endian = "little") {
        assert_eq!(listeners_on(table, 18765), vec![FarEnd { uid: 1000, inode: 4242 }]);
        assert!(listeners_on(table, 18766).is_empty());
    }
}

#[test]
fn verified_forwarded_from_checks_listener_owner_without_connecting() {
    use crate::testing::UnheardPort;

    // 1. QEMU (this process) owns the listening socket: verified with zero TCP connections.
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let vm = machine(&context, "vm");
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    listener.set_nonblocking(true).unwrap();
    let port = listener.local_addr().unwrap().port();
    let _qemu = act_as_qemu(&context, &vm, None, &[(AGENT, port)]);
    assert_eq!(GuestEnd::agent(&context, &vm, None).verified_forwarded_from().unwrap(), Some(port));
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        ErrorKind::WouldBlock,
        "verification must not connect to the forwarded port"
    );

    // 2. A guest port with no forward returns Ok(None).
    assert_eq!(GuestEnd::new(&context, &vm, None, AGENT + 1).verified_forwarded_from().unwrap(), None);

    // 3. Another process listens on the reported port: refused.
    let scratch_other = Scratch::new();
    let context_other = scratch_context(&scratch_other);
    let vm_other = machine(&context_other, "vm");
    let (mut other, other_port) = other_listener();
    let _qemu_other = act_as_qemu(&context_other, &vm_other, None, &[(AGENT, other_port)]);
    assert!(GuestEnd::agent(&context_other, &vm_other, None).verified_forwarded_from().is_err());
    let _ = other.kill();
    let _ = other.wait();

    // 4. Nobody listens on the reported port: refused.
    let scratch_unheard = Scratch::new();
    let context_unheard = scratch_context(&scratch_unheard);
    let vm_unheard = machine(&context_unheard, "vm");
    let unheard = UnheardPort::take();
    let _qemu_unheard = act_as_qemu(&context_unheard, &vm_unheard, None, &[(AGENT, unheard.port)]);
    assert!(GuestEnd::agent(&context_unheard, &vm_unheard, None).verified_forwarded_from().is_err());
}

#[test]
fn the_port_qemu_picked_is_read_from_its_table_of_connections() {
    // As QEMU's monitor gives it, around libslirp's own table for three forwards from port 0.
    let table = "Hub -1 (#net125):\n\
        \x20 Protocol[State]    FD  Source Address  Port   Dest. Address  Port RecvQ SendQ\n\
        \x20 TCP[HOST_FORWARD]   5       127.0.0.1 45339       10.0.2.15  8769     0     0\n\
        \x20 TCP[HOST_FORWARD]   4       127.0.0.1 39763       10.0.2.15  8767     0     0\n\
        \x20 TCP[HOST_FORWARD]   3       127.0.0.1 42837       10.0.2.15  8765     0     0\n\
        \x20 TCP[ESTABLISHED]   20       10.0.2.15 49800        10.0.2.2   443     0     0\n\
        \x20 UDP[HOST_FORWARD]   6       127.0.0.1 57822       10.0.2.15  7791     0     0\n";
    assert_eq!(forwarded_port(table, 8765), Some(42837));
    assert_eq!(forwarded_port(table, 8767), Some(39763));
    assert_eq!(forwarded_port(table, 8769), Some(45339));
    assert_eq!(forwarded_port(table, 7791), None, "a UDP forward is not one");
    assert_eq!(forwarded("UDP[HOST_FORWARD]", table, 7791), Some(57822));
    assert_eq!(forwarded_port(table, 443), None);
}
#[test]
fn a_port_of_the_slots_qemu_is_reached() {
    let scratch = Scratch::new();
    let mut context = scratch_context(&scratch);
    context.slot = crate::slots::number(2);
    let vm = machine(&context, "vm");
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let _qemu = act_as_qemu(&context, &vm, None, &[(AGENT, port)]);
    let guest = thread::spawn(move || {
        let mut line = String::new();
        listener.accept().unwrap().0.read_to_string(&mut line).unwrap();
        line
    });
    let mut stream = GuestEnd::agent(&context, &vm, None).connect(Duration::from_secs(1)).unwrap();
    stream.write_all(b"hello").unwrap();
    drop(stream);
    assert_eq!(guest.join().unwrap(), "hello");
}

/// As when the kernel is held up between the two.
#[test]
fn a_socket_that_was_just_taken_may_come_to_the_open_files_a_moment_later() {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::symlink;

    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let vm = machine(&context, "vm");
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let _qemu = act_as_qemu(&context, &vm, None, &[(AGENT, port)]);
    let files = context.processes.join(format!("{}/fd", std::process::id()));
    fs::remove_file(&files).unwrap();
    fs::create_dir(&files).unwrap();
    let guest = thread::spawn(move || {
        let taken = listener.accept().unwrap().0;
        thread::sleep(Duration::from_millis(50));
        let socket = fs::read_link(format!("/proc/self/fd/{}", taken.as_raw_fd())).unwrap();
        symlink(socket, files.join("9")).unwrap();
        taken
    });
    assert!(GuestEnd::agent(&context, &vm, None).connect(Duration::from_secs(1)).is_ok());
    guest.join().unwrap();
}

#[test]
fn nothing_connects_with_no_qemu_in_the_slot() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let vm = machine(&context, "vm");
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    listener.set_nonblocking(true).unwrap();
    let port = listener.local_addr().unwrap().port();
    assert!(GuestEnd::agent(&context, &vm, None).connect(Duration::from_secs(1)).is_err());
    // A monitor left by a QEMU that has gone refuses too.
    drop(act_as_qemu(&context, &vm, None, &[(AGENT, port)]));
    assert!(GuestEnd::agent(&context, &vm, None).connect(Duration::from_secs(1)).is_err());
    assert!(listener.accept().is_err(), "no connection was made");
}

#[test]
fn the_slots_qemu_of_another_machine_is_not_connected_to() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let (vm, other) = (machine(&context, "vm"), machine(&context, "other"));
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    listener.set_nonblocking(true).unwrap();
    let port = listener.local_addr().unwrap().port();
    let _qemu = act_as_qemu(&context, &other, None, &[(AGENT, port)]);
    assert!(GuestEnd::agent(&context, &vm, None).connect(Duration::from_secs(1)).is_err());
    assert!(listener.accept().is_err(), "no connection was made");
}

#[test]
fn a_machine_that_has_this_ones_disk_as_an_extra_one_is_not_connected_to() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let (vm, other) = (machine(&context, "vm"), machine(&context, "other"));
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    listener.set_nonblocking(true).unwrap();
    let port = listener.local_addr().unwrap().port();
    let _qemu = act_as_qemu(&context, &other, None, &[(AGENT, port)]);
    let disk = |name: &str, disk: &str| {
        json!({"node-name": name, "file": {"driver": "file", "filename": disk}}).to_string()
    };
    let words = ["qemu", "-blockdev", &disk("hd0", &other.disk), "-blockdev", &disk("extra1", &vm.disk)];
    let cmdline = context.processes.join(format!("{}/cmdline", std::process::id()));
    fs::write(cmdline, words.join("\0")).unwrap();
    assert!(GuestEnd::agent(&context, &vm, None).connect(Duration::from_secs(1)).is_err());
    assert!(listener.accept().is_err(), "no connection was made");
}

#[test]
fn only_a_socket_of_qemus_own_is_handed_out() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let vm = machine(&context, "vm");
    let (other, port) = other_listener();
    let _qemu = act_as_qemu(&context, &vm, None, &[(AGENT, port)]);
    let end = GuestEnd::agent(&context, &vm, None);
    assert!(end.connect(Duration::from_secs(1)).is_err());
    let said = String::from_utf8(other.wait_with_output().unwrap().stdout).unwrap();
    assert!(said.contains("heard 0\n"), "it heard something: {said}");
}

/// The agent asked the way the app asks it, through the real connection.
fn asking(scratch: &Scratch) -> (Context, Machine) {
    let mut context = scratch_context(scratch);
    context.agent = std::sync::Arc::new(crate::agent::TcpAgent);
    let vm = machine(&context, "vm");
    crate::agent::make_token(&context, &vm).unwrap();
    (context, vm)
}

#[test]
fn the_agent_is_not_asked_once_qemu_has_gone() {
    let scratch = Scratch::new();
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let (context, vm) = asking(&scratch);
    // A token change waiting to be taken, which an ask that got no answer tries next.
    let waiting = vm.token_file(&context).with_extension("token.next");
    fs::write(&waiting, format!("{}\n", "ab".repeat(16))).unwrap();
    drop(act_as_qemu(&context, &vm, None, &[(AGENT, port)]));
    let heard = thread::spawn(move || {
        listener.set_nonblocking(true).unwrap();
        let mut heard = Vec::new();
        let end = Instant::now() + Duration::from_secs(3);
        while Instant::now() < end {
            if let Ok((mut stream, _)) = listener.accept() {
                stream.set_nonblocking(false).unwrap();
                stream.set_read_timeout(Some(Duration::from_millis(500))).unwrap();
                let _ = stream.read_to_end(&mut heard);
            }
            thread::sleep(Duration::from_millis(10));
        }
        heard
    });
    assert_eq!(context.ask_guest(&vm, "Stop-Computer", 1, None), "");
    let heard = heard.join().unwrap();
    assert!(heard.is_empty(), "the port was sent {:?}", String::from_utf8_lossy(&heard));
}

#[test]
fn the_agent_is_asked_only_through_a_socket_of_qemus_own() {
    let scratch = Scratch::new();
    let (other, port) = other_listener();
    let (context, vm) = asking(&scratch);
    let _qemu = act_as_qemu(&context, &vm, None, &[(AGENT, port)]);
    assert_eq!(context.ask_guest(&vm, "Get-Date", 1, None), "");
    let said = String::from_utf8(other.wait_with_output().unwrap().stdout).unwrap();
    assert!(said.contains("heard 0\n"), "it heard something: {said}");
}

#[test]
fn a_monitor_that_takes_no_connection_is_not_waited_on_for_long() {
    use rustix::net::{AddressFamily, SocketAddrUnix, SocketFlags, SocketType, socket_with};
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let vm = machine(&context, "vm");
    context.make_run_folder(None).unwrap();
    let monitor = context.run_folder(None).join(MAIN_SOCKET);
    // A queue of one, so it fills after a few connections whatever the system's limit on queues.
    let address = SocketAddrUnix::new(&monitor).unwrap();
    let listener = socket_with(AddressFamily::UNIX, SocketType::STREAM, SocketFlags::CLOEXEC, None).unwrap();
    rustix::net::bind(&listener, &address).unwrap();
    rustix::net::listen(&listener, 1).unwrap();
    // Its queue full of connections it never took, as a QEMU that has stopped answering leaves it.
    let mut waiting = Vec::new();
    loop {
        let flags = SocketFlags::CLOEXEC | SocketFlags::NONBLOCK;
        let fd = socket_with(AddressFamily::UNIX, SocketType::STREAM, flags, None).unwrap();
        if rustix::net::connect(&fd, &address).is_err() {
            break;
        }
        waiting.push(fd);
        assert!(waiting.len() < 64, "the queue never filled");
    }
    let (done, finished) = std::sync::mpsc::channel();
    let end = GuestEnd::agent(&context, &vm, None);
    thread::spawn(move || done.send(end.connect(Duration::from_secs(1)).is_err()));
    assert_eq!(finished.recv_timeout(Duration::from_secs(5)), Ok(true), "it waited on the monitor");
    drop(waiting);
}

/// Starts a minimal native `vmm.sock` server replying `ok` to `status` and sets up fake `/proc`
/// for the VMM listener (with NO open TCP sockets of its own) and a separate child process
/// playing `guesthouse-bus-helper net-helper`.
#[test]
fn native_vmm_discovers_port_via_vmm_sock_and_authenticates_verified_net_helper_pid() {
    use crate::native_vmm::{NATIVE_FORWARDS_FILE, NativeForward, NativeForwardsNote};
    use crate::network::Protocol;
    use crate::vmm_control::VMM_CONTROL_SOCKET;
    use std::io::{BufRead, BufReader};
    use std::os::unix::fs::symlink;
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    context.make_run_folder(None).unwrap();
    let vm = Machine::new("native-vm", "Native VM", "/disks/native.raw", "/v");
    vm.save(&context).unwrap();

    let run = context.run_folder(None);
    let notes = context.notes_folder(None);
    let vmm_sock = run.join(VMM_CONTROL_SOCKET);
    let listener = UnixListener::bind(&vmm_sock).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_t = stop.clone();
    let vmm_server = thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            if stop_t.load(Ordering::SeqCst) {
                break;
            }
            let mut writer = stream.try_clone().unwrap();
            let mut reader = BufReader::new(stream);
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap_or(0) > 0 {
                let _ = writer.write_all(
                    b"{\"ok\":true,\"running\":true,\"paused\":false,\"online_vcpus\":2,\"total_vcpus\":2}\n",
                );
            }
        }
    });

    // Fake `/proc/net` -> real `/proc/net`, and VMM pid (this test process) with EMPTY `fd/`
    // so `pid_holds(vmm_pid, inode)` is guaranteed false.
    let _ = symlink("/proc/net", context.processes.join("net"));
    let vmm_pid = std::process::id();
    let vmm_proc = context.processes.join(vmm_pid.to_string());
    fs::create_dir_all(vmm_proc.join("fd")).unwrap();
    fs::write(
        vmm_proc.join("cmdline"),
        format!(
            "/usr/libexec/guesthouse/guesthouse-vmm\0--run-dir\0{}\0--disk\0{}\0",
            run.display(),
            vm.disk
        ),
    )
    .unwrap();

    // Spawn a separate process holding the forwarded loopback TCP port, acting as `net-helper`.
    let setup_helper = |helper_pid: u32, sock_arg: &Path, forward: &str| -> u64 {
        let real_stat = fs::read_to_string(format!("/proc/{helper_pid}/stat")).unwrap();
        let started = guesthouse_jail::launch::start_time(&real_stat).unwrap();
        let dir = context.processes.join(helper_pid.to_string());
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("stat"), &real_stat).unwrap();
        fs::write(
            dir.join("cmdline"),
            format!(
                "/usr/libexec/guesthouse/guesthouse-bus-helper\0net-helper\0--detached\0--socket\0{}\0\
                 --hostfwd\0{forward}\0",
                sock_arg.display()
            ),
        )
        .unwrap();
        let _ = fs::remove_file(dir.join("fd"));
        let _ = symlink(format!("/proc/{helper_pid}/fd"), dir.join("fd"));
        started
    };
    let setup_helper_proc = |helper_pid: u32, sock_arg: &Path| setup_helper(helper_pid, sock_arg, "");

    let write_fwds = |port: u16, helper_pid: u32, started: u64| {
        let note = NativeForwardsNote {
            net_helper_pid: Some(helper_pid),
            net_helper_start_time: Some(started),
            forwards: vec![NativeForward { protocol: Protocol::Tcp, host_port: port, guest_port: AGENT }],
        };
        fs::write(run.join(NATIVE_FORWARDS_FILE), serde_json::to_vec(&note).unwrap()).unwrap();
    };

    // 1. Happy path: verified `(pid, start_time)` in `<notes>/bus-net.pid` + matching `<run>/bus-net.sock`.
    let (helper, port) = other_listener();
    let helper_pid = helper.id();
    let started = setup_helper_proc(helper_pid, &run.join(NET_HELPER_SOCKET));
    write_fwds(port, helper_pid, started);
    fs::write(notes.join(BUS_NET_PID_FILE), format!("{helper_pid} {started}\n")).unwrap();

    assert_eq!(GuestEnd::agent(&context, &vm, None).verified_forwarded_from().unwrap(), Some(port));
    let mut stream = GuestEnd::agent(&context, &vm, None).connect(Duration::from_secs(2)).unwrap();
    stream.write_all(b"native-ok").unwrap();
    drop(stream);
    let said = String::from_utf8(helper.wait_with_output().unwrap().stdout).unwrap();
    assert!(said.contains("heard 9\n"), "verified net-helper should receive payload: {said}");

    // 2. Mismatched `start_time` (recycled PID) fails closed and sends 0 bytes.
    let (helper2, port2) = other_listener();
    let helper2_pid = helper2.id();
    let started2 = setup_helper_proc(helper2_pid, &run.join(NET_HELPER_SOCKET));
    write_fwds(port2, helper2_pid, started2);
    fs::write(notes.join(BUS_NET_PID_FILE), format!("{helper2_pid} {}\n", started2 + 1)).unwrap();
    assert!(GuestEnd::agent(&context, &vm, None).verified_forwarded_from().is_err());
    assert!(GuestEnd::agent(&context, &vm, None).connect(Duration::from_secs(2)).is_err());
    let said2 = String::from_utf8(helper2.wait_with_output().unwrap().stdout).unwrap();
    assert!(said2.contains("heard 0\n"), "mismatched start_time must send nothing: {said2}");

    // 3. Wrong `--socket` path in cmdline (different slot) fails closed and sends 0 bytes.
    let (helper3, port3) = other_listener();
    let helper3_pid = helper3.id();
    let started3 = setup_helper_proc(helper3_pid, &scratch.path("other-slot/bus-net.sock"));
    write_fwds(port3, helper3_pid, started3);
    fs::write(notes.join(BUS_NET_PID_FILE), format!("{helper3_pid} {started3}\n")).unwrap();
    assert!(GuestEnd::agent(&context, &vm, None).verified_forwarded_from().is_err());
    assert!(GuestEnd::agent(&context, &vm, None).connect(Duration::from_secs(2)).is_err());
    let said3 = String::from_utf8(helper3.wait_with_output().unwrap().stdout).unwrap();
    assert!(said3.contains("heard 0\n"), "wrong socket path must send nothing: {said3}");

    // 4. Rogue `bus-net.pid` dropped inside `<run>/` (not `<notes>/`) is ignored.
    let (helper4, port4) = other_listener();
    let helper4_pid = helper4.id();
    let started4 = setup_helper_proc(helper4_pid, &run.join(NET_HELPER_SOCKET));
    write_fwds(port4, helper4_pid, started4);
    let _ = fs::remove_file(notes.join(BUS_NET_PID_FILE));
    fs::write(run.join(BUS_NET_PID_FILE), format!("{helper4_pid} {started4}\n")).unwrap();
    assert!(GuestEnd::agent(&context, &vm, None).verified_forwarded_from().is_err());
    assert!(GuestEnd::agent(&context, &vm, None).connect(Duration::from_secs(2)).is_err());
    let said4 = String::from_utf8(helper4.wait_with_output().unwrap().stdout).unwrap();
    assert!(said4.contains("heard 0\n"), "run-folder pid note must never be trusted: {said4}");

    // 5. A jailed helper's open files can't be read. Its own words name the forward it listens on, and
    // one that names another port, or this port for another of the guest's, gets nothing.
    for (forward, reached) in [(AGENT, true), (AGENT + 2, false), (0, false)] {
        let (helper, port) = listener_with(&[(CLOSED_VARIABLE, "1")]);
        let pid = helper.id();
        assert!(fs::read_dir(format!("/proc/{pid}/fd")).is_err(), "its files are open to this test");
        let word = if forward == 0 { format!("tcp:1:{AGENT}") } else { format!("tcp:{port}:{forward}") };
        let started = setup_helper(pid, &run.join(NET_HELPER_SOCKET), &word);
        write_fwds(port, pid, started);
        fs::write(notes.join(BUS_NET_PID_FILE), format!("{pid} {started}\n")).unwrap();
        let verified = GuestEnd::agent(&context, &vm, None).verified_forwarded_from();
        assert_eq!(verified.is_ok(), reached, "verified {word}: {verified:?}");
        let connected = GuestEnd::agent(&context, &vm, None).connect(Duration::from_secs(2));
        assert_eq!(connected.is_ok(), reached, "{word}: {connected:?}");
        if let Ok(mut stream) = connected {
            stream.write_all(b"native-ok").unwrap();
        }
        let said = String::from_utf8(helper.wait_with_output().unwrap().stdout).unwrap();
        assert!(said.contains(if reached { "heard 9\n" } else { "heard 0\n" }), "{word}: {said}");
    }

    stop.store(true, Ordering::SeqCst);
    let _ = UnixStream::connect(&vmm_sock);
    let _ = vmm_server.join();
}

#[test]
fn native_qcow2_nbd_vmm_is_recognized_only_by_its_own_slots_machine_note() {
    use crate::disk_image::format::DiskFormat;
    use crate::native_vmm::{NATIVE_FORWARDS_FILE, NativeForward, NativeForwardsNote};
    use crate::network::Protocol;
    use crate::qcow2::FIRST_FD;
    use crate::vm_host::MACHINE_NOTE;
    use crate::vmm_backend::VmmBackend;
    use crate::vmm_control::VMM_CONTROL_SOCKET;
    use std::io::{BufRead, BufReader};
    use std::os::unix::fs::symlink;
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    context.make_run_folder(None).unwrap();
    let vm = Machine {
        vmm_backend: VmmBackend::Native,
        disk_format: Some(DiskFormat::Qcow2),
        ..Machine::new("qcow-vm", "Qcow VM", "/disks/qcow.qcow2", "/v")
    };
    vm.save(&context).unwrap();

    let run = context.run_folder(None);
    let notes = context.notes_folder(None);
    let vmm_sock = run.join(VMM_CONTROL_SOCKET);
    let listener = UnixListener::bind(&vmm_sock).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_t = stop.clone();
    let vmm_server = thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            if stop_t.load(Ordering::SeqCst) {
                break;
            }
            let mut writer = stream.try_clone().unwrap();
            let mut reader = BufReader::new(stream);
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap_or(0) > 0 {
                let _ = writer.write_all(
                    b"{\"ok\":true,\"running\":true,\"paused\":false,\"online_vcpus\":2,\"total_vcpus\":2}\n",
                );
            }
        }
    });

    let _ = symlink("/proc/net", context.processes.join("net"));
    let vmm_pid = std::process::id();
    let vmm_proc = context.processes.join(vmm_pid.to_string());
    fs::create_dir_all(vmm_proc.join("fd")).unwrap();
    let write_vmm_cmdline = |run_arg: &Path, disk_flag: &str, disk_arg: &str| {
        fs::write(
            vmm_proc.join("cmdline"),
            format!(
                "/usr/libexec/guesthouse/guesthouse-vmm\0--run-dir\0{}\0{disk_flag}\0{disk_arg}\0",
                run_arg.display()
            ),
        )
        .unwrap();
    };
    let nbd_spec = format!(r#"{{"controller":"virtio","fd":{FIRST_FD},"kind":"nbd-image"}}"#);
    write_vmm_cmdline(&run, "--disk-spec", &nbd_spec);

    let setup_helper = |helper_pid: u32, port: u16| {
        let real_stat = fs::read_to_string(format!("/proc/{helper_pid}/stat")).unwrap();
        let started = guesthouse_jail::launch::start_time(&real_stat).unwrap();
        let dir = context.processes.join(helper_pid.to_string());
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("stat"), &real_stat).unwrap();
        fs::write(
            dir.join("cmdline"),
            format!(
                "/usr/libexec/guesthouse/guesthouse-bus-helper\0net-helper\0--detached\0--socket\0{}\0",
                run.join(NET_HELPER_SOCKET).display()
            ),
        )
        .unwrap();
        let _ = fs::remove_file(dir.join("fd"));
        let _ = symlink(format!("/proc/{helper_pid}/fd"), dir.join("fd"));
        let note = NativeForwardsNote {
            net_helper_pid: Some(helper_pid),
            net_helper_start_time: Some(started),
            forwards: vec![NativeForward { protocol: Protocol::Tcp, host_port: port, guest_port: AGENT }],
        };
        fs::write(run.join(NATIVE_FORWARDS_FILE), serde_json::to_vec(&note).unwrap()).unwrap();
        fs::write(notes.join(BUS_NET_PID_FILE), format!("{helper_pid} {started}\n")).unwrap();
    };

    // 1. Happy path: native qcow2 VMM has no disk path in cmdline, identified by app-owned note.
    let (helper, port) = other_listener();
    setup_helper(helper.id(), port);
    fs::write(notes.join(MACHINE_NOTE), &vm.id).unwrap();
    let end = GuestEnd::agent(&context, &vm, None);
    assert_eq!(end.vm_pid().unwrap(), vmm_pid);
    let mut stream = end.connect(Duration::from_secs(2)).unwrap();
    stream.write_all(b"qcow2-ok!").unwrap();
    drop(stream);
    let said = String::from_utf8(helper.wait_with_output().unwrap().stdout).unwrap();
    assert!(said.contains("heard 9\n"), "qcow2 VMM should connect cleanly: {said}");

    // A machine of the same name whose own disk is raw is not this one.
    let raw = Machine { disk_format: Some(DiskFormat::Raw), disk: "/disks/qcow.raw".into(), ..vm.clone() };
    assert!(GuestEnd::agent(&context, &raw, None).vm_pid().is_err());

    // 2. Another machine running in the same slot must be refused before any TCP connection is made.
    let other_port_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    other_port_listener.set_nonblocking(true).unwrap();
    let other_port = other_port_listener.local_addr().unwrap().port();
    let note = NativeForwardsNote {
        net_helper_pid: Some(vmm_pid),
        net_helper_start_time: None,
        forwards: vec![NativeForward { protocol: Protocol::Tcp, host_port: other_port, guest_port: AGENT }],
    };
    fs::write(run.join(NATIVE_FORWARDS_FILE), serde_json::to_vec(&note).unwrap()).unwrap();
    fs::write(notes.join(MACHINE_NOTE), "other-vm").unwrap();
    assert!(end.vm_pid().is_err());
    assert!(end.connect(Duration::from_secs(2)).is_err());
    assert!(other_port_listener.accept().is_err(), "no connection should be made to another machine");

    // 3. A note planted inside the writable run folder is never trusted.
    let _ = fs::remove_file(notes.join(MACHINE_NOTE));
    fs::write(run.join(MACHINE_NOTE), &vm.id).unwrap();
    assert!(end.vm_pid().is_err());
    let _ = fs::remove_file(run.join(MACHINE_NOTE));

    // 4. A symlinked note in the notes folder is refused (O_NOFOLLOW).
    let target = scratch.write("outside-note", &vm.id);
    symlink(&target, notes.join(MACHINE_NOTE)).unwrap();
    assert!(end.vm_pid().is_err());
    let _ = fs::remove_file(notes.join(MACHINE_NOTE));

    // 5. VMM cmdline naming a different slot's run folder is refused even if this slot's note matches.
    fs::write(notes.join(MACHINE_NOTE), &vm.id).unwrap();
    let other_run = scratch.path("other-run");
    write_vmm_cmdline(&other_run, "--disk-spec", &nbd_spec);
    assert!(end.vm_pid().is_err());

    // 6. Non-nbd-image VMM for another disk is refused even if the slot's note still names `vm`.
    write_vmm_cmdline(&run, "--disk", "/disks/other.raw");
    assert!(end.vm_pid().is_err());

    // 7. Extra-disk NBD fd (not FIRST_FD) does not authorize the main disk.
    let extra_spec = format!(r#"{{"controller":"virtio","fd":{},"kind":"nbd-image"}}"#, FIRST_FD + 1);
    write_vmm_cmdline(&run, "--disk-spec", &extra_spec);
    assert!(end.vm_pid().is_err());

    stop.store(true, Ordering::SeqCst);
    let _ = UnixStream::connect(&vmm_sock);
    let _ = vmm_server.join();
}
