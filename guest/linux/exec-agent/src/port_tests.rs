//! The agent on real devices, pipes and sockets, with pretend commands.

use super::*;
use crate::sys::tests::Device;
use crate::test_host::{PATIENCE, exec_open};
use crate::test_host_v2::HostV2;
use guesthouse_guest_exec::frame::encode_hello;
use guesthouse_guest_exec::start::HELLO_WITHIN;
use guesthouse_guest_exec::v2::{DEFAULT_MAX_STREAMS, HelloV2, NO_SESSION, decode_exec_result_v2};
use guesthouse_guest_exec::{
    CreditPayload, ExecError, ExecResultPayload, FrameType, Hello, ResultPayload, encode_frame,
};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::fs::symlink;
use std::os::unix::net::{UnixDatagram, UnixListener, UnixStream};
use std::path::PathBuf;
use std::process::{Child, Command};
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::thread;

const WINDOW: u32 = 256 * 1024;

/// A folder of the test's own.
pub struct Scratch(pub PathBuf);

impl Scratch {
    pub fn new() -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let number = NEXT.fetch_add(1, Ordering::Relaxed);
        let folder = std::env::temp_dir().join(format!("exec-agent-{}-port-{number}", std::process::id()));
        fs::create_dir(&folder).unwrap();
        Self(folder)
    }

    /// The port's path, which leads to `device` from now on, as udev's names for ports do.
    pub fn lead_to(&self, device: &Path) -> PathBuf {
        let (new, path) = (self.0.join("new"), self.0.join("port"));
        symlink(device, &new).unwrap();
        fs::rename(new, &path).unwrap();
        path
    }

    fn fifo(&self) -> PathBuf {
        let path = self.0.join("fifo");
        assert!(Command::new("mkfifo").arg(&path).status().unwrap().success());
        path
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// How long the command `a while` takes.
pub const A_WHILE: Duration = Duration::from_millis(700);
/// What the program ends with that [`start_program`] starts, if it gave way.
pub const GAVE_WAY: i32 = 9;

/// An agent whose command says its name, and stays for a while or until it is stopped if that is its name.
struct Agent {
    asked: Asked,
    running: Arc<AtomicUsize>,
    ended: Receiver<io::Result<()>>,
}

impl Agent {
    fn run(running: &AtomicUsize, ticket: Ticket, open: OpenKind) {
        let OpenKind::Exec(open) = open else { return };
        running.fetch_add(1, Ordering::SeqCst);
        ticket.send(FrameType::Stdout, open.command.as_bytes());
        let until = match open.command.as_str() {
            "stay" => None,
            "a while" => Some(Instant::now() + A_WHILE),
            _ => Some(Instant::now()),
        };
        while until.is_none_or(|until| Instant::now() < until) && ticket.control().stopped().is_none() {
            sys::wait(&[ticket.control().wake.as_fd()], until);
        }
        running.fetch_sub(1, Ordering::SeqCst);
        ticket.finish(&ResultPayload::Exec(ExecResultPayload { exit_code: Some(0), ..Default::default() }));
    }

    fn start(serve: impl FnOnce(&Asked, Arc<AtomicUsize>) -> io::Result<()> + Send + 'static) -> Self {
        let (asked, running) = (Asked::new().unwrap(), Arc::new(AtomicUsize::new(0)));
        let (say, ended) = mpsc::channel();
        let (to_end, counted) = (asked.clone(), running.clone());
        thread::spawn(move || say.send(serve(&to_end, counted)));
        Self { asked, running, ended }
    }

    fn at(path: PathBuf) -> Self {
        Self::start(move |asked, running| {
            serve(&path, Protocol::V2, 4, asked, move |ticket, open| Self::run(&running, ticket, open))
        })
    }

    /// On what is open already.
    fn on(port: impl Into<OwnedFd> + Send + 'static, protocol: Protocol) -> Self {
        Self::start(move |asked, running| {
            let port = File::from(port.into());
            sys::set_nonblocking(port.as_fd()).unwrap();
            let path = PathBuf::from(format!("/proc/self/fd/{}", port.as_raw_fd()));
            let run = move |ticket: Ticket, open| Self::run(&running, ticket, open);
            let (run, log) = (Arc::new(run), Log::default());
            Server { path: &path, protocol, max_streams: 4, asked, run, log }.serve_on(port)
        })
    }

    fn end(&self) -> io::Result<()> {
        self.ended.recv_timeout(PATIENCE).expect("the agent goes on")
    }

    /// It ends soon and well, with nothing running.
    fn stop(&self) {
        assert!(self.ended.try_recv().is_err(), "it ended before");
        self.asked.stop.raise();
        let begun = Instant::now();
        self.end().unwrap();
        assert!(begun.elapsed() < Duration::from_secs(2), "{:?}", begun.elapsed());
        assert_eq!(self.running.load(Ordering::SeqCst), 0);
    }
}

pub fn exec(command: &str) -> OpenKind {
    OpenKind::Exec(exec_open(command, &[]))
}

fn assert_serves(host: &mut HostV2) {
    host.connect(32, WINDOW);
    host.open(1, &exec("hello"));
    assert_eq!(host.finish(1).stdout, b"hello");
}

/// Leaves a command running.
fn begin(host: &mut HostV2) {
    host.connect(32, WINDOW);
    host.open(1, &exec("stay"));
    while host.streams[&1].stdout != b"stay" {
        host.step();
    }
}

#[test]
fn a_port_that_is_there_later_is_served_and_so_is_the_next_one() {
    let scratch = Scratch::new();
    let agent = Agent::at(scratch.0.join("port"));
    thread::sleep(Duration::from_millis(100));
    let first = Device::new();
    scratch.lead_to(&first.path);
    let mut host = HostV2::on(first.host);
    host.assert_silent_for(HELLO_WITHIN / 2);
    assert_serves(&mut host);
    begin(&mut host);
    // The old command is over before the next host is answered, and that one is told nothing of it.
    let second = Device::new();
    drop(host);
    scratch.lead_to(&second.path);
    let mut host = HostV2::on(second.host);
    assert_serves(&mut host);
    assert_eq!(agent.running.load(Ordering::SeqCst), 0);
    begin(&mut host);
    agent.stop();
}

#[test]
fn a_host_that_breaks_the_rules_can_connect_again_at_the_same_port() {
    let (scratch, device) = (Scratch::new(), Device::new());
    let agent = Agent::at(scratch.lead_to(&device.path));
    let mut host = HostV2::on(device.host);
    begin(&mut host);
    host.write(&[0xFF; 9]);
    let until = Instant::now() + PATIENCE;
    while agent.running.load(Ordering::SeqCst) > 0 {
        assert!(Instant::now() < until);
        thread::sleep(Duration::from_millis(5));
    }
    // What is on its way in the port when it is opened again is lost, so a host asks until it is answered.
    thread::sleep(LOOK_AGAIN_AFTER * 2);
    assert_serves(&mut host);
    agent.stop();
}

/// Twice, for a broker that takes the first for the answer to a HELLO that was lost.
fn assert_asks_for_a_session(host: &mut HostV2) {
    for _ in 0..2 {
        let told = host.next();
        assert_eq!((told.kind, told.stream_id), (FrameType::Hello, 0));
        assert_eq!(HelloV2::decode(&told.payload).unwrap().session, Some(NO_SESSION));
    }
}

#[test]
fn an_agent_that_ends_refuses_as_many_commands_as_may_be_on_their_way() {
    let (scratch, device) = (Scratch::new(), Device::new());
    let agent = Agent::at(scratch.lead_to(&device.path));
    let mut host = HostV2::on(device.host);
    assert_serves(&mut host);
    agent.stop();
    for stream_id in 2..2 + DEFAULT_MAX_STREAMS {
        let told = host.next();
        assert_eq!((told.kind, told.stream_id), (FrameType::Result, stream_id));
        let refused = decode_exec_result_v2(&told.payload).unwrap().payload;
        assert_eq!((refused.error, refused.duration_ms), (Some(ExecError::AgentUnreachable), 0));
    }
    let told = std::iter::repeat_with(|| host.next()).find(|told| told.kind != FrameType::Result).unwrap();
    assert_eq!((told.kind, told.stream_id), (FrameType::Hello, 0));
    assert_eq!(HelloV2::decode(&told.payload).unwrap().session, Some(NO_SESSION));
}

/// The first times may be the rest of a frame that an earlier agent left half written.
#[test]
fn a_host_that_says_nothing_is_asked_until_it_does() {
    let (scratch, device) = (Scratch::new(), Device::new());
    let agent = Agent::at(scratch.lead_to(&device.path));
    let mut host = HostV2::on(device.host);
    for _ in 0..3 {
        assert_asks_for_a_session(&mut host);
    }
    assert_serves(&mut host);
    host.assert_silent_for(HELLO_WITHIN * 2);
    agent.stop();
}

/// The broker only sees that the guest's end is gone when it is told, and a frame of its old session may have
/// been cut in two when that went. Whatever is left of it, this asks and then takes the next HELLO.
#[test]
fn a_broker_that_goes_on_with_an_old_session_is_told_to_begin_a_new_one() {
    let credit = encode_frame(FrameType::Credit, 1, &CreditPayload(4096).encode()).unwrap();
    let data = encode_frame(FrameType::Data, 1, &[b'x'; MAX_PAYLOAD_LEN]).unwrap();
    let open = encode_frame(FrameType::Open, 7, b"{}").unwrap();
    // It seems to be a HELLO's, and goes on for longer than there will ever be anything.
    let mut endless = encode_frame(FrameType::Hello, 0, &[b'{'; MAX_PAYLOAD_LEN]).unwrap();
    endless.truncate(100);
    let mut left: Vec<Vec<u8>> =
        (1..=credit.len()).map(|left| credit[credit.len() - left..].to_vec()).collect();
    left.extend([4096, 32 * 1024, data.len() - 1, data.len()].map(|left| data[data.len() - left..].to_vec()));
    left.extend([open, endless]);
    thread::scope(|scope| {
        for left in left {
            scope.spawn(move || {
                let (scratch, device) = (Scratch::new(), Device::new());
                let agent = Agent::at(scratch.lead_to(&device.path));
                let mut host = HostV2::on(device.host);
                host.write(&left);
                // Its clients still ask for something now and then, which all goes nowhere.
                host.open(9, &exec("hello"));
                assert_asks_for_a_session(&mut host);
                assert_serves(&mut host);
                agent.stop();
            });
        }
    });
}

/// A port that stays open while its hosts go. The end of what one said is an empty message here, as a port
/// has nothing to read once its host is gone, and then something again.
#[test]
fn one_host_after_another_is_served_on_a_port_that_stays_open() {
    let (host, port) = UnixDatagram::pair().unwrap();
    let agent = Agent::on(port, Protocol::V2);
    let hang_up = |host: &HostV2| {
        let end = UnixDatagram::from(host.end.as_fd().try_clone_to_owned().unwrap());
        assert_eq!(end.send(&[]).unwrap(), 0);
    };
    let mut host = HostV2::on(host);
    // Nobody was there for a while.
    (0..2).for_each(|_| hang_up(&host));
    for _ in 0..3 {
        begin(&mut host);
        hang_up(&host);
        // At once, and so before the old command is over: nothing of this may be lost.
        let mut next = HostV2::on(host.end.try_clone().unwrap());
        assert_serves(&mut next);
        assert_eq!(agent.running.load(Ordering::SeqCst), 0);
        hang_up(&next);
    }
    agent.stop();
}

/// It has no broker behind it that waits for an answer, so nothing here stands between it and its host.
#[test]
fn version_1_has_its_own_start_on_a_port() {
    let (mut host, port) = UnixStream::pair().unwrap();
    let agent = Agent::on(port, Protocol::V1);
    let hello = Hello::new(7, 32);
    host.set_read_timeout(Some(PATIENCE)).unwrap();
    host.write_all(&encode_hello(&hello)).unwrap();
    let echo = encode_hello(&hello.echo(4));
    let mut said = echo;
    host.read_exact(&mut said).unwrap();
    if said != echo {
        // That was the agent's own, which it only says if it comes to that before the host does.
        host.read_exact(&mut said).unwrap();
    }
    assert_eq!(said, echo);
    agent.stop();
}

#[test]
fn a_socket_and_a_pipe_are_ports_too() {
    let (host, port) = UnixStream::pair().unwrap();
    let agent = Agent::on(port, Protocol::V2);
    let mut host = HostV2::on(host);
    begin(&mut host);
    // Its end is all there will ever be, and the agent waits without a hurry.
    drop(host);
    thread::sleep(Duration::from_millis(300));
    agent.stop();

    let scratch = Scratch::new();
    let path = scratch.fifo();
    assert!(open(&path).is_ok());
    let agent = Agent::at(path.clone());
    thread::sleep(Duration::from_millis(300));
    agent.stop();
}

#[test]
fn what_is_no_port_is_refused_and_stays_as_it_is() {
    let scratch = Scratch::new();
    let file = scratch.0.join("file");
    fs::write(&file, b"precious").unwrap();
    for path in [&file, &scratch.0, &scratch.lead_to(&file)] {
        let agent = Agent::at(path.clone());
        assert!(agent.end().unwrap_err().to_string().contains("no port"));
    }
    assert_eq!(fs::read(&file).unwrap(), b"precious");
    // A socket's path can't be opened, which isn't a reason to give up. Neither is that nothing is there.
    let _listener = UnixListener::bind(scratch.0.join("socket")).unwrap();
    for name in ["socket", "nothing"] {
        assert!(matches!(open(&scratch.0.join(name)), Err(NoPort::NotNow(_))));
        let agent = Agent::at(scratch.0.join(name));
        thread::sleep(Duration::from_millis(300));
        agent.stop();
    }
}

#[test]
fn an_agent_whose_host_doesnt_read_can_still_be_stopped() {
    let (scratch, device) = (Scratch::new(), Device::new());
    let agent = Agent::at(scratch.lead_to(&device.path));
    let mut host = HostV2::on(device.host);
    begin(&mut host);
    // The answers to these fill the device, so the agent waits to write more.
    for stream_id in 2..600 {
        host.open(stream_id, &exec("more"));
    }
    thread::sleep(Duration::from_millis(100));
    agent.stop();
}

/// Set for that program.
const PORT: &str = "GUESTHOUSE_TEST_PORT";

/// The agent as a program of its own on the port at `path`.
pub fn start_program(path: &Path) -> Child {
    Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "port::tests::plays_an_agent"])
        .env(PORT, path)
        .spawn()
        .unwrap()
}

pub fn send(signal: &str, program: &Child) {
    assert!(Command::new("kill").args([signal, &program.id().to_string()]).status().unwrap().success());
}

/// Not a test by itself: the program that [`start_program`] starts.
#[test]
fn plays_an_agent() {
    let Some(path) = std::env::var_os(PORT) else { return };
    let (asked, running) = (Asked::by_signals().unwrap(), AtomicUsize::new(0));
    let run = move |ticket: Ticket, open| Agent::run(&running, ticket, open);
    std::process::exit(match serve(Path::new(&path), Protocol::V2, 4, &asked, run) {
        Ok(()) if asked.stop.is_raised() => 7,
        Ok(()) => GAVE_WAY,
        Err(_) => 8,
    });
}

#[test]
fn a_signal_ends_the_program_in_good_order() {
    for signal in ["-TERM", "-INT"] {
        let (scratch, device) = (Scratch::new(), Device::new());
        let mut agent = start_program(&scratch.lead_to(&device.path));
        let mut host = HostV2::on(device.host);
        begin(&mut host);
        send(signal, &agent);
        assert_eq!(agent.wait().unwrap().code(), Some(7));
    }
}
