//! The host's own broker at one end of a serial port, and one agent after another at the other. The port outlives
//! all of them, as a VM's does.

use super::link::Ticket;
use super::listen::{LOOK_AGAIN_AFTER, Port, Served, listen};
use super::test_host::{PATIENCE, exec_open};
use super::test_host_v2::{End, PretendPort};
use guesthouse_agent_broker::{Broker, BrokerConfig};
use guesthouse_guest_exec::start::HELLO_WITHIN;
use guesthouse_guest_exec::v2::{V2FrameDecoder, decode_exec_result_v2, encode_open_v2};
use guesthouse_guest_exec::{
    ExecError, ExecOpen, ExecResultPayload, FrameType, MAX_PAYLOAD_LEN, OpenKind, ResultPayload, encode_frame,
};
use std::collections::BTreeMap;
use std::io::{ErrorKind, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const LOOK: Duration = Duration::from_millis(2);
/// From one agent's end to a session with the next, on a PC that is busy with other tests.
const SOON: Duration = Duration::from_millis(2500);

/// The number of a command that goes on until it is ended.
const ENDLESS: usize = usize::MAX;

/// How often each command was started, by its number.
type Started = Arc<Mutex<BTreeMap<usize, usize>>>;

/// An agent that notes what it starts.
struct Agent {
    served: Arc<Served>,
    stop: Arc<AtomicBool>,
    listening: thread::JoinHandle<()>,
}

impl Agent {
    fn start(port: &PretendPort, started: &Started) -> Self {
        let port = port.for_next_agent();
        let (stop, served, started) = (port.stop.clone(), Arc::new(Served::default()), started.clone());
        let (serving, stopped) = (served.clone(), stop.clone());
        let run = move |ticket: Ticket, open: OpenKind| {
            let OpenKind::Exec(ExecOpen { args, .. }) = open else { panic!("only commands are asked for") };
            let number = args[0].parse().unwrap();
            *started.lock().unwrap().entry(number).or_default() += 1;
            thread::sleep(LOOK);
            while number == ENDLESS && ticket.control().stopped().is_none() {
                thread::sleep(LOOK);
            }
            let stopped = ticket.control().stopped().map(|stop| stop.error());
            let exit_code = stopped.is_none().then_some(0);
            let result = ExecResultPayload { exit_code, error: stopped, ..Default::default() };
            ticket.finish(&ResultPayload::Exec(result));
        };
        let listening = thread::spawn(move || listen(&stopped, &serving, move || port.again(), 32, run));
        Self { served, stop, listening }
    }

    /// As for a hand-over that waits for a quiet moment and finds none.
    fn give_way(self) {
        self.served.refuse_new(true);
        wait_until("it never is idle", || self.served.end_if_idle());
        let until = Instant::now() + HELLO_WITHIN;
        while !self.listening.is_finished() && Instant::now() < until {
            thread::sleep(LOOK);
        }
        self.stop();
    }

    fn stop(self) {
        self.stop.store(true, Ordering::SeqCst);
        self.listening.join().unwrap();
    }
}

/// Ends the other threads of a test with it, also when it fails.
struct EndsWithTest<'a>(&'a [&'a AtomicBool]);

impl Drop for EndsWithTest<'_> {
    fn drop(&mut self) {
        self.0.iter().for_each(|ends| ends.store(true, Ordering::SeqCst));
    }
}

fn wait_until(what: &str, mut is_so: impl FnMut() -> bool) {
    let until = Instant::now() + PATIENCE;
    while !is_so() {
        assert!(Instant::now() < until, "{what}");
        thread::sleep(LOOK);
    }
}

/// The host: a broker for each connection to the port, one after the other, as the host's bridge has them, and
/// the VM between the two, which drops what is for nobody.
struct Host {
    clients: PathBuf,
    sessions: AtomicUsize,
    stop: AtomicBool,
}

impl Host {
    fn new(name: &str) -> Self {
        let clients = std::env::temp_dir().join(format!("gh-listen-{name}-{}.sock", std::process::id()));
        Self { clients, sessions: AtomicUsize::new(0), stop: AtomicBool::new(false) }
    }

    fn run(&self, port: &PretendPort) {
        while !self.stop.load(Ordering::SeqCst) {
            let (vm, broker) = UnixStream::pair().unwrap();
            let is_over = AtomicBool::new(false);
            thread::scope(|scope| {
                scope.spawn(|| {
                    let (mut out, mut port) = (vm.try_clone().unwrap(), port.clone());
                    let mut piece = [0; 4096];
                    while !is_over.load(Ordering::SeqCst) {
                        if let Some(read) = port.read_by(&mut piece, Instant::now() + LOOK).unwrap() {
                            let _ = out.write_all(&piece[..read]);
                        }
                    }
                });
                scope.spawn(|| {
                    let (mut from, mut into) = (vm.try_clone().unwrap(), port.clone());
                    let mut piece = [0; 4096];
                    while let Ok(read @ 1..) = from.read(&mut piece) {
                        End::write(&mut into, &piece[..read]);
                    }
                    into.hang_up();
                });
                let config = BrokerConfig::new(&self.clients);
                if let Ok(session) = Broker::start_unix_unless(config, broker, &self.stop) {
                    self.sessions.fetch_add(1, Ordering::SeqCst);
                    while session.is_alive() && !self.stop.load(Ordering::SeqCst) {
                        thread::sleep(LOOK);
                    }
                    session.shutdown();
                }
                is_over.store(true, Ordering::SeqCst);
            });
        }
    }

    fn sessions(&self) -> usize {
        self.sessions.load(Ordering::SeqCst)
    }

    fn wait_for_session(&self, number: usize) {
        wait_until("no session", || self.sessions() >= number);
    }
}

/// How a command ended. `None` if the broker wasn't there to be asked.
fn ask(clients: &Path, number: usize) -> Option<ExecResultPayload> {
    let mut broker = UnixStream::connect(clients).ok()?;
    broker.set_read_timeout(Some(PATIENCE)).unwrap();
    let open = OpenKind::Exec(exec_open("note", &[&number.to_string()]));
    let open = encode_frame(FrameType::Open, 1, &encode_open_v2(&open).unwrap()).unwrap();
    // A broker that turns everybody away has said why already.
    let _ = broker.write_all(&open);
    let (mut decoder, mut piece) = (V2FrameDecoder::new(), vec![0; MAX_PAYLOAD_LEN]);
    loop {
        let read = match broker.read(&mut piece) {
            Ok(0) => return None,
            Err(error) if error.kind() == ErrorKind::ConnectionReset => return None,
            read => read.unwrap(),
        };
        if let Some(frame) = decoder.next_frame(&mut &piece[..read]).unwrap() {
            assert_eq!(frame.kind, FrameType::Result);
            return Some(decode_exec_result_v2(&frame.payload).unwrap().payload);
        }
    }
}

#[test]
fn while_agents_give_way_to_each_other_every_command_is_done_once_or_was_never_started() {
    let (port, started, host) = (PretendPort::default(), Started::default(), Host::new("give-way"));
    let (numbers, is_over) = (AtomicUsize::new(0), AtomicBool::new(false));
    let ended = thread::scope(|scope| {
        let ends = [&is_over, &host.stop];
        let _guard = EndsWithTest(&ends);
        scope.spawn(|| host.run(&port));
        let asking: Vec<_> = (0..4)
            .map(|_| {
                scope.spawn(|| {
                    let mut ended = Vec::new();
                    while !is_over.load(Ordering::SeqCst) {
                        let number = numbers.fetch_add(1, Ordering::SeqCst);
                        ended.push((number, ask(&host.clients, number)));
                        thread::sleep(LOOK / 2);
                    }
                    ended
                })
            })
            .collect();
        for number in 1..=8 {
            let agent = Agent::start(&port, &started);
            let begun = Instant::now();
            host.wait_for_session(number);
            assert!(begun.elapsed() < SOON, "after {:?}", begun.elapsed());
            let had = started.lock().unwrap().len();
            wait_until("nothing is started", || started.lock().unwrap().len() > had + 20);
            agent.give_way();
        }
        is_over.store(true, Ordering::SeqCst);
        asking.into_iter().flat_map(|asking| asking.join().unwrap()).collect::<Vec<_>>()
    });
    let started = started.lock().unwrap();
    assert!(started.values().all(|times| *times == 1));
    for (number, result) in ended {
        let (exit_code, error) = result.map_or((None, None), |result| (result.exit_code, result.error));
        let was_started = started.contains_key(&number);
        match (exit_code, error) {
            (Some(0), None) => assert!(was_started),
            (None, None | Some(ExecError::AgentUnreachable)) => assert!(!was_started, "{number} was started"),
            uncertain => panic!("{number} ended with {uncertain:?}, started: {was_started}"),
        }
    }
    assert_eq!(host.sessions(), 8);
}

/// As when Windows shuts down. The next agent only comes after the start, and nobody waits that long to hear what
/// became of a command.
#[test]
fn an_agent_that_the_service_ends_leaves_no_command_in_doubt_that_it_did_not_start() {
    for quiet_within in [0, 5, 50].map(Duration::from_millis) {
        let (port, started, host) = (PretendPort::default(), Started::default(), Host::new("service-ends"));
        let (numbers, is_over) = (AtomicUsize::new(0), AtomicBool::new(false));
        let agent = Agent::start(&port, &started);
        let (endless, ended) = thread::scope(|scope| {
            let ends = [&is_over, &host.stop];
            let _guard = EndsWithTest(&ends);
            scope.spawn(|| host.run(&port));
            host.wait_for_session(1);
            let endless = scope.spawn(|| ask(&host.clients, ENDLESS));
            let asking: Vec<_> = (0..4)
                .map(|_| {
                    scope.spawn(|| {
                        let mut ended = Vec::new();
                        while !is_over.load(Ordering::SeqCst) {
                            let number = numbers.fetch_add(1, Ordering::SeqCst);
                            ended.push((number, ask(&host.clients, number)));
                        }
                        ended
                    })
                })
                .collect();
            wait_until("nothing is started", || {
                let started = started.lock().unwrap();
                started.contains_key(&ENDLESS) && started.len() > 20
            });
            agent.served.leave(quiet_within, PATIENCE);
            // No other agent is there to end the session.
            let endless = endless.join().unwrap();
            let had = numbers.load(Ordering::SeqCst);
            // Some have to ask once nobody is left to answer.
            wait_until("nobody asks", || numbers.load(Ordering::SeqCst) > had + 4);
            is_over.store(true, Ordering::SeqCst);
            (endless, asking.into_iter().flat_map(|asking| asking.join().unwrap()).collect::<Vec<_>>())
        });
        agent.stop();
        assert_eq!(endless.unwrap().error, Some(ExecError::ConnectionLost));
        let started = started.lock().unwrap();
        assert!(started.values().all(|times| *times == 1));
        let mut refused = 0;
        for (number, result) in ended {
            let (exit_code, error) = result.map_or((None, None), |result| (result.exit_code, result.error));
            match (exit_code, error) {
                (Some(0), None) | (None, Some(ExecError::ConnectionLost)) => {
                    assert!(started.contains_key(&number), "{number} wasn't started, and nobody says so");
                }
                (None, None | Some(ExecError::AgentUnreachable)) => {
                    assert!(!started.contains_key(&number), "{number} was started");
                    refused += 1;
                }
                other => panic!("{number} ended with {other:?}"),
            }
        }
        assert!(refused > 0, "nobody asked at the end");
    }
}

/// Its successor finds no HELLO in the port then, and has to ask.
#[test]
fn an_agent_that_gives_way_before_its_host_has_a_session_leaves_that_to_the_next_one() {
    let (port, started, host) = (PretendPort::default(), Started::default(), Host::new("too-early"));
    thread::scope(|scope| {
        let ends = [&host.stop];
        let _guard = EndsWithTest(&ends);
        scope.spawn(|| host.run(&port));
        for _ in 0..5 {
            // Before the HELLO, right behind it, or as it is answered.
            for pause in [0, 40, 55, 100, 110] {
                let agent = Agent::start(&port, &started);
                thread::sleep(Duration::from_millis(pause));
                agent.give_way();
            }
        }
        let (agent, had) = (Agent::start(&port, &started), host.sessions());
        thread::sleep(HELLO_WITHIN * 2 + LOOK_AGAIN_AFTER);
        let sessions = host.sessions();
        assert!(sessions <= had + 1, "they go on beginning anew");
        assert_eq!(ask(&host.clients, 1).unwrap().exit_code, Some(0));
        assert_eq!(host.sessions(), sessions);
        agent.stop();
    });
}
