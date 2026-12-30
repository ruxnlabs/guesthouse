//! When the way beside a dead `agent.sock` is taken, and when it is not: while a broker lives, once something was
//! sent, and for another run of the machine.

use super::*;

/// Spawns a live dummy process whose cmdline matches `guesthouse-agent-broker` for `run_folder`,
/// and records its `(pid, start_time)` in `notes_beside(run_folder)/agent-broker.pid`.
fn spawn_noted_broker(scratch: &Scratch, run_folder: &Path) -> NotedBroker {
    let started = scratch.path("broker-started");
    let _ = fs::remove_file(&started);
    let script = format!("#!/bin/sh\n: > {}\nwhile :; do sleep 0.05; done\n", started.display());
    let program = scratch.program(PROGRAM, &script);
    fs::create_dir_all(run_folder).unwrap();
    fs::create_dir_all(notes_beside(run_folder)).unwrap();
    let guest_sock = run_folder.join(AGENT_V2_SOCKET);
    let client_sock = run_folder.join(CLIENT_SOCKET);
    let mut cmd = Command::new(program);
    cmd.arg("--guest-socket").arg(&guest_sock).arg("--client-socket").arg(&client_sock);
    let broker = NotedBroker(detached(&mut cmd).spawn().unwrap());
    let child = &broker.0;
    while !started.exists() {
        thread::sleep(Duration::from_millis(5));
    }
    let stat = fs::read_to_string(format!("/proc/{}/stat", child.id())).unwrap();
    let note = format!("{} {}", child.id(), start_time(&stat).unwrap());
    fs::write(notes_beside(run_folder).join(PID_FILE), note).unwrap();
    broker
}

/// Serves one v2 exec request on an accepted `agent.sock` connection and replies with `stdout`.
fn serve_one_v2_exec(mut stream: UnixStream, stdout: &[u8]) {
    let mut decoder = V2FrameDecoder::new();
    let mut pending = Vec::new();
    let mut buf = [0u8; 4096];
    let frame = loop {
        let mut left = &pending[..];
        if let Some(frame) = decoder.next_frame(&mut left).unwrap() {
            break frame;
        }
        let n = stream.read(&mut buf).unwrap();
        assert!(n > 0, "expected OPEN frame");
        pending.extend_from_slice(&buf[..n]);
    };
    assert_eq!(frame.kind, FrameType::Open);
    let _ = decode_open_v2(&frame.payload).unwrap();
    stream.write_all(&encode_frame(FrameType::Stdout, CLIENT_STREAM_ID, stdout).unwrap()).unwrap();
    stream
        .write_all(&encode_frame(FrameType::Result, CLIENT_STREAM_ID, br#"{"exit_code":0}"#).unwrap())
        .unwrap();
}

/// Counters and observed fields shared with [`CountingV1Fallback`].
struct FallbackSpy {
    connect_calls: Arc<AtomicUsize>,
    open_calls: Arc<AtomicUsize>,
    desktop_seen: Arc<Mutex<Option<bool>>>,
}

/// Counts calls and optionally speaks v1 `HELLO`/`OPEN` for verifying fallback invariants.
struct CountingV1Fallback {
    connect_calls: Arc<AtomicUsize>,
    open_calls: Arc<AtomicUsize>,
    knows_desktop: bool,
    desktop_seen: Arc<Mutex<Option<bool>>>,
}

impl CountingV1Fallback {
    fn new(knows_desktop: bool) -> (Self, FallbackSpy) {
        let connect_calls = Arc::new(AtomicUsize::new(0));
        let open_calls = Arc::new(AtomicUsize::new(0));
        let desktop_seen = Arc::new(Mutex::new(None));
        (
            Self {
                connect_calls: connect_calls.clone(),
                open_calls: open_calls.clone(),
                knows_desktop,
                desktop_seen: desktop_seen.clone(),
            },
            FallbackSpy { connect_calls, open_calls, desktop_seen },
        )
    }
}

impl GuestConnector for CountingV1Fallback {
    fn connect(&self) -> std::result::Result<Box<dyn GuestStream>, ConnectError> {
        self.connect_calls.fetch_add(1, Ordering::AcqRel);
        let (ours, mut theirs) = UnixStream::pair()?;
        let opens = self.open_calls.clone();
        let desktop_seen = self.desktop_seen.clone();
        thread::spawn(move || {
            let mut decoder = FrameDecoder::new();
            let mut pending = Vec::new();
            let mut buf = [0u8; 4096];
            let mut next_frame = |stream: &mut UnixStream| loop {
                let mut left = &pending[..];
                if let Some(frame) = decoder.next_frame(&mut left).ok()? {
                    pending = left.to_vec();
                    return Some(frame);
                }
                pending = left.to_vec();
                match stream.read(&mut buf) {
                    Ok(0) | Err(_) => return None,
                    Ok(n) => pending.extend_from_slice(&buf[..n]),
                }
            };
            let Some(hello_frame) = next_frame(&mut theirs) else { return };
            let hello = Hello::decode(&hello_frame.payload).unwrap();
            let _ = theirs.write_all(&encode_hello(&hello.echo(32)));
            let Some(open_frame) = next_frame(&mut theirs) else { return };
            opens.fetch_add(1, Ordering::AcqRel);
            if let Ok(OpenKind::Exec(open)) =
                guesthouse_guest_exec::messages::decode_open(&open_frame.payload)
            {
                *desktop_seen.lock().unwrap() = Some(open.desktop);
            }
            let sid = open_frame.stream_id;
            let _ = theirs.write_all(&encode_frame(FrameType::Stdout, sid, b"v1-ok\n").unwrap());
            let payload = ResultPayload::Exec(ExecResultPayload { exit_code: Some(0), ..Default::default() })
                .encode()
                .unwrap();
            let _ = theirs.write_all(&encode_frame(FrameType::Result, sid, &payload).unwrap());
        });
        Ok(Box::new(ours))
    }

    fn knows_desktop(&self) -> bool {
        self.knows_desktop
    }
}

fn plain_open(cmd: &str, desktop: bool) -> ExecOpen {
    ExecOpen {
        command: cmd.into(),
        args: Vec::new(),
        cwd: None,
        env: Vec::new(),
        admin: false,
        unprivileged: false,
        desktop,
        stdin: false,
        timeout_ms: Some(10_000),
    }
}

#[test]
fn live_broker_startup_and_away_transition_never_fall_back_until_broker_is_dead() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let vm = make(&context, "vm", "VM", Kind::Linux);
    running(&context, &vm, 40);
    let run_folder = context.run_folder(None);
    let sock = create_dead_agent_sock(&context);

    // 1. Live broker noted in agent-broker.pid: ECONNREFUSED during startup (bind->listen) waits
    //    and succeeds over agent.sock without touching the fallback.
    let mut broker = spawn_noted_broker(&scratch, &run_folder);
    let (fallback, spy) = CountingV1Fallback::new(true);
    let swapped = Arc::new(AtomicBool::new(false));
    let server_handle: Arc<Mutex<Option<thread::JoinHandle<()>>>> = Arc::new(Mutex::new(None));
    let hook_sock = sock.clone();
    let hook_swapped = swapped.clone();
    let hook_handle = server_handle.clone();
    let primary =
        AgentSockConnector::new(context.clone(), vm.clone()).with_after_connect_hook(Arc::new(move || {
            if !hook_swapped.swap(true, Ordering::AcqRel) {
                let _ = fs::remove_file(&hook_sock);
                let listener = UnixListener::bind(&hook_sock).unwrap();
                let handle = thread::spawn(move || serve_one_v2_exec(accept_soon(&listener), b"v2-start\n"));
                *hook_handle.lock().unwrap() = Some(handle);
            }
        }));
    let connector = AgentOrFallback::new(primary, Box::new(fallback));
    let res =
        run_exec(&connector, plain_open("id", false), Output::Kept { limit: 1024 }, &ExecOptions::default());
    server_handle.lock().unwrap().take().unwrap().join().unwrap();
    assert_eq!((res.error(), res.exit_code(), res.stdout.as_str()), (None, Some(0), "v2-start\n"), "{res:?}");
    assert_eq!(spy.connect_calls.load(Ordering::Acquire), 0, "live broker must not fall back during startup");

    // 2. Live broker shutting down a session (ECONNREFUSED -> AwayNote -> next session): stays on
    //    agent.sock and preserves AWAY_FILE / AGENT_BACK_WITHIN without falling back.
    let _ = fs::remove_file(&sock);
    drop(UnixListener::bind(&sock).unwrap());
    let (fallback, spy) = CountingV1Fallback::new(true);
    let hook_step = Arc::new(AtomicUsize::new(0));
    let server_handle: Arc<Mutex<Option<thread::JoinHandle<()>>>> = Arc::new(Mutex::new(None));
    let hook_sock = sock.clone();
    let hook_run = run_folder.clone();
    let hook_handle = server_handle.clone();
    let primary =
        AgentSockConnector::new(context.clone(), vm.clone()).with_after_connect_hook(Arc::new(move || {
            if hook_step.fetch_add(1, Ordering::AcqRel) == 0 {
                // Broker leaves AwayNote and unlinks old socket, then next session binds agent.sock.
                AwayNote::beside(&hook_run).leave();
                let _ = fs::remove_file(&hook_sock);
                let listener = UnixListener::bind(&hook_sock).unwrap();
                let handle = thread::spawn(move || serve_one_v2_exec(accept_soon(&listener), b"v2-next\n"));
                *hook_handle.lock().unwrap() = Some(handle);
            }
        }));
    let connector = AgentOrFallback::new(primary, Box::new(fallback));
    let res =
        run_exec(&connector, plain_open("id", false), Output::Kept { limit: 1024 }, &ExecOptions::default());
    server_handle.lock().unwrap().take().unwrap().join().unwrap();
    let _ = fs::remove_file(notes_beside(&run_folder).join("agent-away"));
    assert_eq!((res.error(), res.exit_code(), res.stdout.as_str()), (None, Some(0), "v2-next\n"), "{res:?}");
    assert_eq!(spy.connect_calls.load(Ordering::Acquire), 0, "away transition must not fall back");

    // 3. Kill the noted broker with SIGKILL, leaving a dead agent.sock: now fallback runs immediately.
    broker.kill();
    // 3a. Even without a noted broker PID, an active AwayNote prevents treating a binding socket as dead.
    let _ = fs::remove_file(&sock);
    drop(UnixListener::bind(&sock).unwrap());
    AwayNote::beside(&run_folder).leave();
    let (fallback, spy) = CountingV1Fallback::new(true);
    let swapped = Arc::new(AtomicBool::new(false));
    let server_handle: Arc<Mutex<Option<thread::JoinHandle<()>>>> = Arc::new(Mutex::new(None));
    let hook_sock = sock.clone();
    let hook_swapped = swapped.clone();
    let hook_handle = server_handle.clone();
    let primary =
        AgentSockConnector::new(context.clone(), vm.clone()).with_after_connect_hook(Arc::new(move || {
            if !hook_swapped.swap(true, Ordering::AcqRel) {
                let _ = fs::remove_file(&hook_sock);
                let listener = UnixListener::bind(&hook_sock).unwrap();
                let handle = thread::spawn(move || serve_one_v2_exec(accept_soon(&listener), b"v2-away\n"));
                *hook_handle.lock().unwrap() = Some(handle);
            }
        }));
    let connector = AgentOrFallback::new(primary, Box::new(fallback));
    let res =
        run_exec(&connector, plain_open("id", false), Output::Kept { limit: 1024 }, &ExecOptions::default());
    server_handle.lock().unwrap().take().unwrap().join().unwrap();
    let _ = fs::remove_file(notes_beside(&run_folder).join("agent-away"));
    assert_eq!((res.error(), res.exit_code(), res.stdout.as_str()), (None, Some(0), "v2-away\n"), "{res:?}");
    assert_eq!(spy.connect_calls.load(Ordering::Acquire), 0, "active AwayNote must not fall back");

    // 3b. With dead broker and no AwayNote, dead agent.sock falls back immediately.
    let _ = fs::remove_file(&sock);
    drop(UnixListener::bind(&sock).unwrap());
    let (fallback, spy) = CountingV1Fallback::new(true);
    let connector = AgentOrFallback::new(AgentSockConnector::new(context, vm), Box::new(fallback));
    let res =
        run_exec(&connector, plain_open("id", false), Output::Kept { limit: 1024 }, &ExecOptions::default());
    assert_eq!((res.error(), res.exit_code(), res.stdout.as_str()), (None, Some(0), "v1-ok\n"), "{res:?}");
    assert_eq!(spy.connect_calls.load(Ordering::Acquire), 1, "killed broker must fall back");
    assert!(sock.exists(), "dead socket must remain on disk");
}

#[test]
fn never_falls_back_after_open_on_live_socket_full_backlog_or_vm_change() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let vm = make(&context, "vm", "VM", Kind::Linux);
    running(&context, &vm, 40);
    context.make_run_folder(None).unwrap();
    let sock = context.run_folder(None).join(AGENT_SOCKET_NAME);

    // 1. Live broker accepts and reads OPEN, then drops (EOF -> ConnectionLost): never falls back,
    //    for exec or cp, with or without --wait.
    for wait in [None, Some(Duration::from_secs(5))] {
        let _ = fs::remove_file(&sock);
        let listener = UnixListener::bind(&sock).unwrap();
        let drop_after_open = thread::spawn(move || {
            let mut peer = accept_soon(&listener);
            let mut buf = [0u8; 4096];
            let _ = peer.read(&mut buf);
            drop(peer);
        });
        let (fallback, spy) = CountingV1Fallback::new(true);
        let connector =
            AgentOrFallback::new(AgentSockConnector::new(context.clone(), vm.clone()), Box::new(fallback));
        let opts = ExecOptions { wait, ..ExecOptions::default() };
        let res = run_exec(&connector, plain_open("id", false), Output::Kept { limit: 1024 }, &opts);
        drop_after_open.join().unwrap();
        assert_eq!(res.error(), Some(ExecError::ConnectionLost), "exec wait={wait:?}: {res:?}");
        assert_eq!(spy.connect_calls.load(Ordering::Acquire), 0, "must never fall back after OPEN");

        let _ = fs::remove_file(&sock);
        let listener = UnixListener::bind(&sock).unwrap();
        let drop_after_open = thread::spawn(move || {
            let mut peer = accept_soon(&listener);
            let mut buf = [0u8; 4096];
            let _ = peer.read(&mut buf);
            drop(peer);
        });
        let (fallback, spy) = CountingV1Fallback::new(true);
        let connector =
            AgentOrFallback::new(AgentSockConnector::new(context.clone(), vm.clone()), Box::new(fallback));
        let cp_opts = CpOptions { wait, ..CpOptions::default() };
        let dst = scratch.path("lost.bin");
        let cp_res = run_cp_get(&connector, "/f", dst.to_str().unwrap(), &cp_opts);
        drop_after_open.join().unwrap();
        assert_eq!(cp_res.error, Some(ExecError::ConnectionLost), "cp_get wait={wait:?}: {cp_res:?}");
        assert_eq!(spy.connect_calls.load(Ordering::Acquire), 0, "cp_get must never fall back after OPEN");

        let _ = fs::remove_file(&sock);
        let listener = UnixListener::bind(&sock).unwrap();
        let drop_after_open = thread::spawn(move || {
            let mut peer = accept_soon(&listener);
            let mut buf = [0u8; 4096];
            let _ = peer.read(&mut buf);
            drop(peer);
        });
        let (fallback, spy) = CountingV1Fallback::new(true);
        let connector =
            AgentOrFallback::new(AgentSockConnector::new(context.clone(), vm.clone()), Box::new(fallback));
        let src = scratch.write("put-lost.bin", b"data");
        let cp_res = run_cp_put(&connector, src.to_str().unwrap(), "/f", &cp_opts);
        drop_after_open.join().unwrap();
        assert_eq!(cp_res.error, Some(ExecError::ConnectionLost), "cp_put wait={wait:?}: {cp_res:?}");
        assert_eq!(spy.connect_calls.load(Ordering::Acquire), 0, "cp_put must never fall back after OPEN");
    }

    // 2. Full listen backlog timing out (WouldBlock, not ConnectionRefused): never falls back.
    {
        let _ = fs::remove_file(&sock);
        let fd = socket_with(
            AddressFamily::UNIX,
            SocketType::STREAM,
            SocketFlags::CLOEXEC | SocketFlags::NONBLOCK,
            None,
        )
        .unwrap();
        bind(&fd, &SocketAddrUnix::new(&sock).unwrap()).unwrap();
        listen(&fd, 1).unwrap();
        let _listener = UnixListener::from(fd);
        let mut held = Vec::new();
        for _ in 0..64 {
            match crate::own_socket::connect_as(&sock, crate::own_socket::Full::Refuse, geteuid()) {
                Ok((stream, _)) => held.push(stream),
                Err(error) if error.kind() == ErrorKind::WouldBlock => break,
                Err(error) => panic!("unexpected backlog fill error: {error}"),
            }
        }
        let (fallback, spy) = CountingV1Fallback::new(true);
        let primary = AgentSockConnector::for_socket(sock.clone(), GuestPathStyle::Posix)
            .with_connect_timeout(Duration::from_millis(25));
        let connector = AgentOrFallback::new(primary, Box::new(fallback));
        let err = connector.connect().err().unwrap();
        assert_eq!(err.error, ExecError::AgentUnreachable, "{err:?}");
        assert!(err.message.contains("Timed out"), "{err:?}");
        assert_eq!(spy.connect_calls.load(Ordering::Acquire), 0, "full backlog must not fall back");
        drop(held);
    }

    // 3. VM run changed while agent.sock was dead: returns VmNotRunning, never falls back.
    {
        let _ = fs::remove_file(&sock);
        drop(UnixListener::bind(&sock).unwrap());
        let (fallback, spy) = CountingV1Fallback::new(true);
        let hook_ctx = context.clone();
        let primary = AgentSockConnector::new(context.clone(), vm.clone())
            .with_after_connect_hook(Arc::new(move || write_stat(&hook_ctx, 40, 'S', 999_999)));
        let connector = AgentOrFallback::new(primary, Box::new(fallback));
        let err = connector.connect().err().unwrap();
        assert_eq!(err.error, ExecError::VmNotRunning, "{err:?}");
        assert!(err.message.contains("after it was asked"), "{err:?}");
        assert_eq!(spy.connect_calls.load(Ordering::Acquire), 0, "changed VM run must not fall back");
    }
}

/// The fallback looks for the machine by itself, and finds the one that runs then. It ends with `fails` if there is one.
struct ConnectsMeanwhile<F: Fn()> {
    fallback: CountingV1Fallback,
    meanwhile: F,
    fails: Option<ExecError>,
}

impl<F: Fn()> GuestConnector for ConnectsMeanwhile<F> {
    fn connect(&self) -> std::result::Result<Box<dyn GuestStream>, ConnectError> {
        (self.meanwhile)();
        match self.fails {
            Some(error) => Err(ConnectError { error, message: "nobody answered".into() }),
            None => self.fallback.connect(),
        }
    }

    fn connect_unprivileged(&self) -> std::result::Result<Box<dyn GuestStream>, ConnectError> {
        self.connect()
    }
}

#[test]
fn a_fallback_that_came_to_a_later_run_of_the_machine_is_asked_for_nothing() {
    for unprivileged in [false, true] {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let vm = make(&context, "vm", "VM", Kind::Linux);
        running(&context, &vm, 40);
        create_dead_agent_sock(&context);
        let (fallback, spy) = CountingV1Fallback::new(true);
        let again = context.clone();
        let meanwhile = move || write_stat(&again, 40, 'S', 999_999);
        let primary = AgentSockConnector::new(context, vm);
        let connector =
            AgentOrFallback::new(primary, Box::new(ConnectsMeanwhile { fallback, meanwhile, fails: None }));
        let open = ExecOpen { unprivileged, ..plain_open("id", false) };
        let res = run_exec(&connector, open, Output::Kept { limit: 1024 }, &ExecOptions::default());
        assert_eq!(res.error(), Some(ExecError::VmNotRunning), "{res:?}");
        assert_eq!(spy.connect_calls.load(Ordering::Acquire), 1);
        assert_eq!(spy.open_calls.load(Ordering::Acquire), 0, "it was asked");
    }
}

/// It would seem that the machine is still there and only its agent isn't.
#[test]
fn a_fallback_that_nobody_answers_says_that_the_machine_is_off_or_another_by_then() {
    let changes: [(fn(&Context), _); 3] = [
        (|context| fs::remove_dir_all(context.processes.join("40")).unwrap(), ExecError::VmNotRunning),
        (|context| write_stat(context, 40, 'S', 999_999), ExecError::VmNotRunning),
        (|_| {}, ExecError::AgentUnreachable),
    ];
    for (change, expected) in changes {
        for (is_cancelled, fails) in [
            (false, ExecError::AgentUnreachable),
            (true, ExecError::AgentUnreachable),
            (false, ExecError::Cancelled),
        ] {
            let scratch = Scratch::new();
            let context = scratch_context(&scratch);
            let vm = make(&context, "vm", "VM", Kind::Linux);
            running(&context, &vm, 40);
            create_dead_agent_sock(&context);
            let (fallback, _) = CountingV1Fallback::new(true);
            let cancel = Arc::new(AtomicBool::new(false));
            let primary = AgentSockConnector::new(context.clone(), vm).with_cancel(cancel.clone());
            let meanwhile = move || {
                change(&context);
                cancel.store(is_cancelled, Ordering::Release);
            };
            let fallback = ConnectsMeanwhile { fallback, meanwhile, fails: Some(fails) };
            let connector = AgentOrFallback::new(primary, Box::new(fallback));
            let error = connector.connect().err().unwrap().error;
            // Ctrl+C counts before anything else.
            let was_cancelled =
                fails == ExecError::Cancelled || is_cancelled && expected == ExecError::VmNotRunning;
            assert_eq!(error, if was_cancelled { ExecError::Cancelled } else { expected });
        }
    }
}

#[test]
fn dead_agent_sock_desktop_follows_fallback_promise() {
    let scratch = Scratch::new();
    let sock = scratch.path("agent.sock");
    drop(UnixListener::bind(&sock).unwrap());

    // 1. Fallback that does not promise --desktop refuses with StartFailed and sends no OPEN.
    let (fallback, spy) = CountingV1Fallback::new(false);
    let connector = AgentOrFallback::new(
        AgentSockConnector::for_socket(sock.clone(), GuestPathStyle::Posix),
        Box::new(fallback),
    );
    let res = run_exec(
        &connector,
        plain_open("konsole", true),
        Output::Kept { limit: 1024 },
        &ExecOptions::default(),
    );
    assert_eq!(res.error(), Some(ExecError::StartFailed), "{res:?}");
    assert_eq!(res.message.as_deref(), Some(NO_DESKTOP), "{res:?}");
    assert_eq!(spy.connect_calls.load(Ordering::Acquire), 1);
    assert_eq!(spy.open_calls.load(Ordering::Acquire), 0, "must not send OPEN when fallback lacks desktop");

    // 2. Fallback that promises --desktop (like SshExecConnector) sends desktop=true and succeeds.
    let (fallback, spy) = CountingV1Fallback::new(true);
    let connector =
        AgentOrFallback::new(AgentSockConnector::for_socket(sock, GuestPathStyle::Posix), Box::new(fallback));
    let res = run_exec(
        &connector,
        plain_open("konsole", true),
        Output::Kept { limit: 1024 },
        &ExecOptions::default(),
    );
    assert_eq!((res.error(), res.exit_code(), res.stdout.as_str()), (None, Some(0), "v1-ok\n"), "{res:?}");
    assert_eq!(spy.connect_calls.load(Ordering::Acquire), 1);
    assert_eq!(spy.open_calls.load(Ordering::Acquire), 1);
    assert_eq!(*spy.desktop_seen.lock().unwrap(), Some(true));
}

#[test]
fn dead_agent_sock_refuses_exec_stdin_without_touching_fallback() {
    use crate::guest_exec::promise::NO_STDIN_SOCKET;
    use crate::guest_exec::{StdinSource, run_exec_with_stdin};

    struct TouchReader(Arc<AtomicBool>);
    impl Read for TouchReader {
        fn read(&mut self, _buf: &mut [u8]) -> std::io::Result<usize> {
            self.0.store(true, Ordering::Release);
            Ok(0)
        }
    }

    let scratch = Scratch::new();
    let sock = scratch.path("agent.sock");
    drop(UnixListener::bind(&sock).unwrap());

    // 1. Both without and with --wait, a dead agent.sock falling back to a v1 connector refuses
    //    --stdin immediately with StartFailed(NO_STDIN_SOCKET) without opening the fallback or reading stdin.
    for wait in [None, Some(Duration::from_secs(2))] {
        let (fallback, spy) = CountingV1Fallback::new(true);
        let connector = AgentOrFallback::new(
            AgentSockConnector::for_socket(sock.clone(), GuestPathStyle::Posix),
            Box::new(fallback),
        );
        let touched = Arc::new(AtomicBool::new(false));
        let opts = ExecOptions { wait, ..ExecOptions::default() };
        let res = run_exec_with_stdin(
            &connector,
            plain_open("cat", false),
            StdinSource::Stream(Box::new(TouchReader(touched.clone()))),
            Output::Kept { limit: 1024 },
            &opts,
        );
        assert_eq!(res.error(), Some(ExecError::StartFailed), "wait={wait:?}: {res:?}");
        assert_eq!(res.message.as_deref(), Some(NO_STDIN_SOCKET), "wait={wait:?}: {res:?}");
        assert_eq!(spy.connect_calls.load(Ordering::Acquire), 0, "v1 fallback must not be connected");
        assert_eq!(spy.open_calls.load(Ordering::Acquire), 0, "v1 fallback must receive no OPEN");
        assert!(!touched.load(Ordering::Acquire), "stdin must not be read when refused");
    }

    // 2. unprivileged + stdin on dead agent.sock preserves PermissionDenied(NO_SOCKET) without connecting.
    let (fallback, spy) = CountingV1Fallback::new(true);
    let connector =
        AgentOrFallback::new(AgentSockConnector::for_socket(sock, GuestPathStyle::Posix), Box::new(fallback));
    let touched = Arc::new(AtomicBool::new(false));
    let open = ExecOpen { unprivileged: true, ..plain_open("cat", false) };
    let res = run_exec_with_stdin(
        &connector,
        open,
        StdinSource::Stream(Box::new(TouchReader(touched.clone()))),
        Output::Kept { limit: 1024 },
        &ExecOptions::default(),
    );
    assert_eq!(res.error(), Some(ExecError::PermissionDenied), "{res:?}");
    assert_eq!(res.message.as_deref(), Some(NO_SOCKET), "{res:?}");
    assert_eq!(spy.connect_calls.load(Ordering::Acquire), 0);
    assert_eq!(spy.open_calls.load(Ordering::Acquire), 0);
    assert!(!touched.load(Ordering::Acquire));
}

#[test]
fn dead_agent_sock_refuses_recursive_cp_without_touching_fallback() {
    use crate::guest_exec::promise::NO_CP_DIR_V1;
    use crate::guest_exec::{run_cp_get_dir, run_cp_put_dir};

    let scratch = Scratch::new();
    let sock = scratch.path("agent.sock");
    drop(UnixListener::bind(&sock).unwrap());
    let local_dir = scratch.path("src-dir");
    fs::create_dir_all(&local_dir).unwrap();
    fs::write(local_dir.join("a.txt"), b"hello").unwrap();

    for wait in [None, Some(Duration::from_secs(2))] {
        let (fallback, spy) = CountingV1Fallback::new(true);
        let connector = AgentOrFallback::new(
            AgentSockConnector::for_socket(sock.clone(), GuestPathStyle::Posix),
            Box::new(fallback),
        );
        let opts = CpOptions { wait, ..CpOptions::default() };

        let dst = scratch.path(&format!("out-{wait:?}"));
        let get_res = run_cp_get_dir(&connector, "/guest/dir", dst.to_str().unwrap(), &opts);
        assert_eq!(get_res.error, Some(ExecError::StartFailed), "get wait={wait:?}: {get_res:?}");
        assert_eq!(get_res.message.as_deref(), Some(NO_CP_DIR_V1), "get wait={wait:?}: {get_res:?}");
        assert!(!dst.exists());

        let put_res = run_cp_put_dir(&connector, local_dir.to_str().unwrap(), "/guest/out", &opts);
        assert_eq!(put_res.error, Some(ExecError::StartFailed), "put wait={wait:?}: {put_res:?}");
        assert_eq!(put_res.message.as_deref(), Some(NO_CP_DIR_V1), "put wait={wait:?}: {put_res:?}");

        assert_eq!(spy.connect_calls.load(Ordering::Acquire), 0, "v1 fallback must not be connected");
        assert_eq!(spy.open_calls.load(Ordering::Acquire), 0, "v1 fallback must receive no OPEN");
    }
}
