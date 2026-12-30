use super::agent_sock::AgentSockConnector;
use super::agent_sock_tests::{wait_for_pid_exit, wait_for_pid_file};
use super::connect::GuestPathStyle;
use super::tests::command;
use super::{Output, StdinSource, Timing, run_exec, run_exec_with_stdin};
use crate::testing::Scratch;
use guesthouse_guest_exec::{ExecError, map_cli_exit_code};
use std::io::{self, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

#[derive(Clone, Default)]
struct SharedOut(Arc<std::sync::Mutex<Vec<u8>>>);

impl SharedOut {
    fn bytes(&self) -> Vec<u8> {
        self.0.lock().unwrap().clone()
    }
}

impl Write for SharedOut {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Local end-to-end proof wiring the real host client (`AgentSockConnector` + `run_exec_with_stdin`,
/// including the unprivileged multi-frame `StdinSource::Bytes` path used by `mcp-agent`), real
/// `Broker` (`guesthouse-agent-broker`), and real compiled `guesthouse-exec-agent` binary (with real
/// Linux cgroups and child processes).
///
/// Run on a Linux host with writable user cgroup v2:
/// `GUESTHOUSE_TEST_EXEC_AGENT_BIN=/path/to/guesthouse-exec-agent cargo test -p guesthouse-app-core --lib local_e2e_exec_stdin_through_real_broker_and_exec_agent -- --ignored`
#[test]
#[ignore = "requires GUESTHOUSE_TEST_EXEC_AGENT_BIN and writable cgroup v2 on host"]
fn local_e2e_exec_stdin_through_real_broker_and_exec_agent() {
    use guesthouse_agent_broker::{Broker, BrokerConfig};
    use std::process::{Command, Stdio};

    let agent_bin = PathBuf::from(
        std::env::var_os("GUESTHOUSE_TEST_EXEC_AGENT_BIN")
            .expect("set GUESTHOUSE_TEST_EXEC_AGENT_BIN to the compiled guesthouse-exec-agent binary"),
    );
    let scratch = Scratch::new();
    let agent_sock = scratch.path("agent.sock");

    let (broker_end, guest_end) = UnixStream::pair().unwrap();
    let guest_in: std::os::fd::OwnedFd = guest_end.try_clone().unwrap().into();
    let guest_out: std::os::fd::OwnedFd = guest_end.into();
    let mut agent_child = Command::new(&agent_bin)
        .args(["--protocol", "v2"])
        .stdin(Stdio::from(guest_in))
        .stdout(Stdio::from(guest_out))
        .stderr(Stdio::inherit())
        .spawn()
        .expect("spawn guesthouse-exec-agent");

    let broker = Broker::start_unix(BrokerConfig::new(&agent_sock), broker_end).unwrap();
    let connector = AgentSockConnector::for_socket(agent_sock.clone(), GuestPathStyle::Posix);
    let exec_opts = |cancel: Arc<AtomicBool>| super::ExecOptions {
        cancel,
        timing: Timing {
            hello: Duration::from_secs(5),
            late: Duration::from_secs(2),
            after_cancel: Duration::from_secs(3),
            look: Duration::from_millis(10),
            write: Duration::from_secs(5),
        },
        wait: None,
        begun: None,
        stdin_frame_wait: None,
    };

    // Wait briefly for broker <-> agent HELLO handshake to complete.
    let wait_opts = super::ExecOptions { wait: Some(Duration::from_secs(5)), ..exec_opts(Arc::default()) };
    let ready = run_exec(&connector, command("/bin/true", &[]), Output::Kept { limit: 1024 }, &wait_opts);
    assert_eq!((ready.exit_code(), ready.error()), (Some(0), None), "agent failed to come up: {ready:?}");

    // 1. Default without `--stdin`: `cat` gets immediate EOF and exits 0 with empty stdout.
    let default_cat = run_exec(
        &connector,
        command("/bin/cat", &[]),
        Output::Kept { limit: 1024 },
        &exec_opts(Arc::default()),
    );
    assert_eq!((default_cat.exit_code(), default_cat.error()), (Some(0), None), "{default_cat:?}");
    assert!(default_cat.stdout.is_empty());

    // 2. Large binary streaming (512 KiB + 37 bytes with NULs & 0xFF) + concurrent 200 KiB stderr.
    let payload: Vec<u8> = (0..(512 * 1024 + 37)).map(|i| ((i * 37 + 11) & 0xFF) as u8).collect();
    let live_out = SharedOut::default();
    let live_err = SharedOut::default();
    let duplex = run_exec_with_stdin(
        &connector,
        command("/bin/sh", &["-c", "head -c 200000 /dev/zero </dev/null >&2 & cat; wait"]),
        StdinSource::Stream(Box::new(io::Cursor::new(payload.clone()))),
        Output::Live { stdout: Box::new(live_out.clone()), stderr: Box::new(live_err.clone()) },
        &exec_opts(Arc::default()),
    );
    assert_eq!((duplex.exit_code(), duplex.error()), (Some(0), None), "{duplex:?}");
    assert_eq!(live_out.bytes(), payload);
    assert_eq!(live_err.bytes().len(), 200_000);
    assert!(live_err.bytes().iter().all(|&b| b == 0));

    // 3. Explicit empty stdin: `wc -c` receives immediate 0-byte EOF.
    let empty = run_exec_with_stdin(
        &connector,
        command("/bin/sh", &["-c", "wc -c"]),
        StdinSource::Bytes(Arc::from([])),
        Output::Kept { limit: 1024 },
        &exec_opts(Arc::default()),
    );
    assert_eq!((empty.exit_code(), empty.error()), (Some(0), None), "{empty:?}");
    assert_eq!(empty.stdout.trim(), "0");

    // 4. Early-exiting program (`head -c 16`) while host stdin pipe stays open indefinitely.
    let (pipe_rx, mut pipe_tx) = io::pipe().unwrap();
    pipe_tx.write_all(b"0123456789abcdef-never-read-rest").unwrap();
    let started = Instant::now();
    let early = run_exec_with_stdin(
        &connector,
        command("/bin/sh", &["-c", "head -c 16"]),
        StdinSource::Stream(Box::new(pipe_rx)),
        Output::Kept { limit: 1024 },
        &exec_opts(Arc::default()),
    );
    drop(pipe_tx);
    assert_eq!((early.exit_code(), early.error()), (Some(0), None), "{early:?}");
    assert_eq!(early.stdout, "0123456789abcdef");
    assert!(started.elapsed() < Duration::from_secs(3), "early exit hung: {:?}", started.elapsed());

    // 5. Slow consumer sleeping > timing.write (80ms) before reading 300 KiB stdin (no false write timeout).
    let mut slow_opts = exec_opts(Arc::default());
    slow_opts.timing.write = Duration::from_millis(80);
    let slow_data = vec![0x7Au8; 300 * 1024];
    let slow = run_exec_with_stdin(
        &connector,
        command("/bin/sh", &["-c", "sleep 0.35; wc -c"]),
        StdinSource::Bytes(Arc::from(slow_data)),
        Output::Kept { limit: 1024 },
        &slow_opts,
    );
    assert_eq!((slow.exit_code(), slow.error()), (Some(0), None), "{slow:?}");
    assert_eq!(slow.stdout.trim(), "307200");

    // 6. Cancel while `cat` waits for stdin with no EOF -> Cancelled (130) and cgroup child killed.
    let cancel_pid_file = scratch.path("e2e-cancel.pid");
    let (cancel_rx, _cancel_tx_open) = io::pipe().unwrap();
    let cancel_flag = Arc::new(AtomicBool::new(false));
    let c_sock = agent_sock.clone();
    let c_flag = cancel_flag.clone();
    let c_pid_path = cancel_pid_file.clone();
    let handle = thread::spawn(move || {
        let c = AgentSockConnector::for_socket(c_sock, GuestPathStyle::Posix).with_cancel(c_flag.clone());
        run_exec_with_stdin(
            &c,
            command(
                "/bin/sh",
                &["-c", &format!("sleep 60 & echo $! > '{}'; exec cat", c_pid_path.display())],
            ),
            StdinSource::Stream(Box::new(cancel_rx)),
            Output::Kept { limit: 1024 },
            &exec_opts(c_flag),
        )
    });
    let child_pid = wait_for_pid_file(&cancel_pid_file);
    cancel_flag.store(true, Ordering::Release);
    let cancelled = handle.join().unwrap();
    assert_eq!(cancelled.error(), Some(ExecError::Cancelled), "{cancelled:?}");
    assert_eq!(map_cli_exit_code(&cancelled), (130, None));
    wait_for_pid_exit(child_pid);

    // 7. Timeout while `cat` waits for stdin with no EOF -> Timeout (124) and cgroup child killed.
    let timeout_pid_file = scratch.path("e2e-timeout.pid");
    let (timeout_rx, _timeout_tx_open) = io::pipe().unwrap();
    let mut timeout_cmd = command(
        "/bin/sh",
        &["-c", &format!("sleep 60 & echo $! > '{}'; exec cat", timeout_pid_file.display())],
    );
    timeout_cmd.timeout_ms = Some(350);
    let timed_out = run_exec_with_stdin(
        &connector,
        timeout_cmd,
        StdinSource::Stream(Box::new(timeout_rx)),
        Output::Kept { limit: 1024 },
        &exec_opts(Arc::default()),
    );
    assert_eq!(timed_out.error(), Some(ExecError::Timeout), "{timed_out:?}");
    assert_eq!(map_cli_exit_code(&timed_out), (124, None));
    wait_for_pid_exit(wait_for_pid_file(&timeout_pid_file));

    // 8. Unprivileged multi-frame `StdinSource::Bytes` (100 KiB, MCP path) through real Broker + agent.
    {
        let raw = vec![0x41u8; 100 * 1024];
        let mut unpriv = command("/bin/sh", &["-c", "wc -c"]);
        unpriv.unprivileged = true;
        let res = run_exec_with_stdin(
            &connector,
            unpriv,
            StdinSource::Bytes(Arc::from(raw)),
            Output::Kept { limit: guesthouse_guest_exec::result::MCP_STREAM_LIMIT },
            &exec_opts(Arc::default()),
        );
        assert_eq!((res.exit_code(), res.error()), (Some(0), None), "{res:?}");
        assert_eq!(res.stdout.trim(), "102400", "{res:?}");
    }

    broker.shutdown();
    let _ = agent_child.wait();
}

/// Cancelling `exec --stdin` in the middle of a `DATA` frame finishes the partial frame once credit
/// opens, sends `CANCEL`, and hears the guest's `RESULT` through the real broker without reporting a
/// lost connection.
#[test]
fn stdin_cancelled_mid_frame_finishes_frame_and_hears_guest_result_over_real_broker() {
    use guesthouse_agent_broker::{Broker, BrokerConfig};
    use guesthouse_guest_exec::frame::HEADER_LEN;
    use guesthouse_guest_exec::v2::{DEFAULT_INITIAL_WINDOW, FEATURE_EXEC_STDIN, HelloV2, V2FrameDecoder};
    use guesthouse_guest_exec::{CreditPayload, Frame, FrameType, MAX_PAYLOAD_LEN, encode_frame};
    use std::io::Read;

    let scratch = Scratch::new();
    let client_sock = scratch.path("agent.sock");
    let (host_port, mut guest_port) = UnixStream::pair().unwrap();
    guest_port.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
    guest_port.set_write_timeout(Some(Duration::from_secs(15))).unwrap();

    let mut decoder = V2FrameDecoder::new();
    let mut pending = Vec::new();
    let mut read_buf = vec![0u8; MAX_PAYLOAD_LEN + HEADER_LEN];
    let mut read_frame = |stream: &mut UnixStream| -> Frame {
        loop {
            let mut slice = &pending[..];
            let frame = decoder.next_frame(&mut slice).unwrap();
            let consumed = pending.len() - slice.len();
            pending.drain(..consumed);
            if let Some(frame) = frame {
                return frame;
            }
            let n = stream.read(&mut read_buf).unwrap();
            assert!(n > 0, "unexpected EOF from broker");
            pending.extend_from_slice(&read_buf[..n]);
        }
    };

    let sock_for_broker = client_sock.clone();
    let broker_start =
        thread::spawn(move || Broker::start_unix(BrokerConfig::new(sock_for_broker), host_port).unwrap());
    let hello = read_frame(&mut guest_port);
    assert_eq!(hello.kind, FrameType::Hello);
    let asked = HelloV2::decode(&hello.payload).unwrap();
    let mut reply = HelloV2::new(asked.max_streams, asked.initial_window);
    reply.session = asked.session;
    reply.features = vec!["exec".into(), FEATURE_EXEC_STDIN.into()];
    guest_port.write_all(&encode_frame(FrameType::Hello, 0, &reply.encode().unwrap()).unwrap()).unwrap();
    let broker = broker_start.join().unwrap();

    // 40 full DATA frames exceed the initial 256 KiB window plus Unix socket buffers, stalling mid-frame.
    let payload = vec![b's'; 40 * MAX_PAYLOAD_LEN];
    let options = super::ExecOptions {
        timing: Timing { after_cancel: Duration::from_secs(10), ..Timing::default() },
        stdin_frame_wait: Some(Duration::from_secs(10)),
        ..super::ExecOptions::default()
    };
    let cancel = options.cancel.clone();
    let connector = AgentSockConnector::for_socket(client_sock, GuestPathStyle::Posix);
    let running = thread::spawn(move || {
        run_exec_with_stdin(
            &connector,
            command("cat", &[]),
            StdinSource::Bytes(Arc::from(payload)),
            Output::Kept { limit: 1024 },
            &options,
        )
    });

    let open = read_frame(&mut guest_port);
    assert_eq!(open.kind, FrameType::Open);
    let sid = open.stream_id;
    for _ in 0..(DEFAULT_INITIAL_WINDOW as usize / MAX_PAYLOAD_LEN) {
        let data = read_frame(&mut guest_port);
        assert_eq!((data.kind, data.stream_id), (FrameType::Data, sid));
    }
    thread::sleep(Duration::from_millis(250));
    cancel.store(true, Ordering::Release);
    thread::sleep(Duration::from_millis(250));
    let more = CreditPayload(DEFAULT_INITIAL_WINDOW).encode();
    let _ = guest_port.write_all(&encode_frame(FrameType::Credit, sid, &more).unwrap());
    while read_frame(&mut guest_port).kind != FrameType::Cancel {}
    let cancelled = br#"{"exit_code":null,"error":"start_failed","reason":"cancelled","duration_ms":9}"#;
    guest_port.write_all(&encode_frame(FrameType::Result, sid, cancelled).unwrap()).unwrap();

    let result = running.join().unwrap();
    broker.shutdown();
    assert_eq!(result.error(), Some(ExecError::Cancelled), "{result:?}");
    assert_eq!(map_cli_exit_code(&result), (130, None));
    assert_eq!(result.message.as_deref(), Some("It was cancelled."));
}
