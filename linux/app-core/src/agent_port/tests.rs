use super::*;
use crate::context::Context;
use crate::machine::Machine;
use crate::testing::{ActingQemu, Scratch, act_as_qemu, scratch_context};
use std::io::BufRead;
use std::net::{Ipv4Addr, TcpListener};
use std::os::unix::net::UnixListener;
use std::process::{Child, Stdio};
use std::sync::mpsc;

const AGENT: u16 = crate::network::GUEST_AGENT_PORT;
const TOKEN: &str = "0123456789abcdef0123456789abcdef";

/// A machine whose QEMU is this test, with the agent's TCP forward to a listener that says what it
/// heard, if anything.
struct RunningMachine {
    _scratch: Scratch,
    context: Context,
    vm: Machine,
    qemu: ActingQemu,
    network: TcpListener,
}

impl RunningMachine {
    fn new() -> Self {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let vm = Machine::new("vm", "vm", &scratch.path("vm.qcow2").display().to_string(), "/v");
        vm.save(&context).unwrap();
        let network = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        network.set_nonblocking(true).unwrap();
        let qemu = act_as_qemu(&context, &vm, None, &[(AGENT, network.local_addr().unwrap().port())]);
        Self { _scratch: scratch, context, vm, qemu, network }
    }

    fn end(&self) -> GuestEnd {
        GuestEnd::agent(&self.context, &self.vm, None)
    }

    fn socket(&self) -> std::path::PathBuf {
        self.context.run_folder(None).join(AGENT_SOCKET)
    }

    fn ask(&self, script: &str, seconds: u64) -> String {
        PortAgent.ask(&self.end(), TOKEN, script, seconds)
    }

    /// The guest's agent on the port, doing what `serve` does with each connection, which says what
    /// it heard.
    fn guest(
        &self,
        serve: fn(&mut dyn BufRead, &mut UnixStream) -> Vec<String>,
    ) -> mpsc::Receiver<Vec<String>> {
        self.qemu.agent_port_open(true);
        let listener = UnixListener::bind(self.socket()).unwrap();
        let (heard, hearing) = mpsc::channel();
        thread::spawn(move || {
            for mut stream in listener.incoming().map_while(Result::ok) {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let _ = heard.send(serve(&mut reader, &mut stream));
            }
        });
        hearing
    }

    fn network_heard_nothing(&self) -> bool {
        self.network.accept().is_err()
    }
}

/// The next line that has something in it, as the agent passes over empty ones.
fn line(reader: &mut dyn BufRead) -> Option<String> {
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).ok()? == 0 {
            return None;
        }
        if !line.trim_end().is_empty() {
            return Some(line.trim_end().to_owned());
        }
    }
}

fn id_of(line: &str) -> String {
    line.split(' ').nth(1).unwrap_or_default().to_owned()
}

/// Says hello, and answers the request with what its script was.
fn answers_the_script(reader: &mut dyn BufRead, stream: &mut UnixStream) -> Vec<String> {
    let hello = line(reader).unwrap();
    writeln!(stream, "hello {}", id_of(&hello)).unwrap();
    let ask = line(reader).unwrap();
    let words: Vec<&str> = ask.split(' ').collect();
    let script = base64_decode(words[3]).unwrap();
    let said = if words[2] == TOKEN {
        format!("answer {} {}", words[1], base64_encode(&script))
    } else {
        format!("refused {}", words[1])
    };
    writeln!(stream, "{said}").unwrap();
    vec![hello, ask]
}

#[test]
fn a_guest_without_the_port_open_is_asked_on_the_network() {
    let machine = RunningMachine::new();
    let (got, getting) = mpsc::channel();
    let network = machine.network.try_clone().unwrap();
    thread::spawn(move || {
        network.set_nonblocking(false).unwrap();
        let (mut stream, _) = network.accept().unwrap();
        let mut line = String::new();
        BufReader::new(stream.try_clone().unwrap()).read_line(&mut line).unwrap();
        stream.write_all(b"on the network").unwrap();
        got.send(line).unwrap();
    });
    assert_eq!(machine.ask("Get-Date", 5), "on the network");
    let line = getting.recv().unwrap();
    assert!(line.starts_with(&format!("{TOKEN} ")), "{line}");
}

#[test]
fn a_guest_with_the_port_open_is_asked_on_it_and_not_on_the_network() {
    let machine = RunningMachine::new();
    let heard = machine.guest(answers_the_script);
    assert_eq!(machine.ask("Write-Output 'ünï'", 5), "Write-Output 'ünï'");
    let heard = heard.recv().unwrap();
    assert!(heard[0].starts_with("hello "), "{heard:?}");
    let id = id_of(&heard[0]);
    assert_eq!(id.len(), ID_BYTES * 2);
    assert!(heard[1].starts_with(&format!("ask {id} {TOKEN} ")), "{heard:?}");
    assert!(machine.network_heard_nothing());
}

#[test]
fn each_request_has_an_id_of_its_own() {
    let machine = RunningMachine::new();
    let heard = machine.guest(answers_the_script);
    machine.ask("one", 5);
    machine.ask("two", 5);
    assert_ne!(id_of(&heard.recv().unwrap()[0]), id_of(&heard.recv().unwrap()[0]));
}

#[test]
fn a_late_answer_to_an_earlier_request_is_dropped() {
    let machine = RunningMachine::new();
    let _heard = machine.guest(|reader, stream| {
        writeln!(stream, "answer 00000000deadbeef {}", base64_encode(b"Stale")).unwrap();
        writeln!(stream, "hello 00000000deadbeef").unwrap();
        let hello = line(reader).unwrap();
        let id = id_of(&hello);
        writeln!(stream, "hello {id}").unwrap();
        let ask = line(reader).unwrap();
        writeln!(stream, "answer 00000000deadbeef {}", base64_encode(b"Stale too")).unwrap();
        writeln!(stream, "answer {id} {}", base64_encode(b"fresh")).unwrap();
        vec![hello, ask]
    });
    assert_eq!(machine.ask("x", 5), "fresh");
}

/// The agent ends a line it had to cut short with `!` before its next, which isn't Base64: the rest
/// of an earlier answer is no line of this conversation's, and an answer cut short is no answer.
#[test]
fn a_line_the_agent_cut_short_is_no_answer() {
    let machine = RunningMachine::new();
    let heard = machine.guest(|reader, stream| {
        let hello = line(reader).unwrap();
        writeln!(stream, "QUFBQUFB!\nhello {}", id_of(&hello)).unwrap();
        let ask = line(reader).unwrap();
        writeln!(stream, "answer {} QUFB!", id_of(&ask)).unwrap();
        vec![hello, ask]
    });
    assert_eq!(machine.ask("x", 5), "");
    assert_eq!(heard.recv().unwrap().len(), 2, "it got past the earlier cut line and asked");
}

/// A hello comes after an empty line, which ends whatever an earlier host left half sent, so the
/// agent doesn't read the hello as the rest of that line.
#[test]
fn a_hello_ends_what_an_earlier_host_left_half_sent() {
    let machine = RunningMachine::new();
    let heard = machine.guest(|reader, stream| {
        let mut first = String::new();
        reader.read_line(&mut first).unwrap();
        let hello = line(reader).unwrap();
        writeln!(stream, "hello {}", id_of(&hello)).unwrap();
        let ask = line(reader).unwrap();
        writeln!(stream, "answer {} {}", id_of(&ask), base64_encode(b"fresh")).unwrap();
        vec![first, hello, ask]
    });
    assert_eq!(machine.ask("x", 5), "fresh");
    let heard = heard.recv().unwrap();
    assert_eq!(heard[0], "\n", "the hello's line is ended before it: {heard:?}");
    assert!(heard[1].starts_with("hello "), "{heard:?}");
}

#[test]
fn a_token_the_guest_refuses_is_no_answer() {
    let machine = RunningMachine::new();
    let heard = machine.guest(answers_the_script);
    assert_eq!(PortAgent.ask(&machine.end(), "ffffffffffffffffffffffffffffffff", "x", 5), "");
    assert_eq!(heard.recv().unwrap().len(), 2, "it was asked");
    assert!(machine.network_heard_nothing(), "and not asked again on the network");
}

#[test]
fn no_request_goes_before_the_agent_says_hello() {
    let machine = RunningMachine::new();
    let heard = machine.guest(|reader, _| {
        let mut heard = Vec::new();
        while let Some(line) = line(reader) {
            heard.push(line);
        }
        heard
    });
    let start = Instant::now();
    assert_eq!(machine.ask("Stop-Computer", 1), "");
    assert!(start.elapsed() < Duration::from_secs(3), "it took {:?}", start.elapsed());
    let heard = heard.recv().unwrap();
    assert_eq!(heard.len(), 1, "{heard:?}");
    assert!(heard[0].starts_with("hello "));
    assert!(machine.network_heard_nothing(), "an agent with the port open has it");
}

#[test]
fn an_answer_that_keeps_trickling_ends_on_time() {
    let machine = RunningMachine::new();
    let _heard = machine.guest(|reader, stream| {
        let hello = line(reader).unwrap();
        writeln!(stream, "hello {}", id_of(&hello)).unwrap();
        let ask = line(reader).unwrap();
        write!(stream, "answer {} ", id_of(&ask)).unwrap();
        while stream.write_all(b"QUFB").is_ok() {
            thread::sleep(Duration::from_millis(100));
        }
        Vec::new()
    });
    let start = Instant::now();
    assert_eq!(machine.ask("x", 1), "");
    assert!(start.elapsed() < Duration::from_secs(3), "it took {:?}", start.elapsed());
}

#[test]
fn the_biggest_answer_comes_back_whole() {
    let machine = RunningMachine::new();
    let _heard = machine.guest(|reader, stream| {
        let hello = line(reader).unwrap();
        writeln!(stream, "hello {}", id_of(&hello)).unwrap();
        let ask = line(reader).unwrap();
        writeln!(stream, "answer {} {}", id_of(&ask), base64_encode(&vec![b'x'; MOST_ANSWER])).unwrap();
        Vec::new()
    });
    assert_eq!(machine.ask("x", 20).len(), MOST_ANSWER);
}

#[test]
fn one_process_at_a_time_talks_on_the_port() {
    let machine = RunningMachine::new();
    let heard = machine.guest(answers_the_script);
    let lock = take_lock(&machine.context.run_folder(None), Instant::now()).unwrap();
    let start = Instant::now();
    assert_eq!(machine.ask("x", 1), "");
    assert!(start.elapsed() >= Duration::from_millis(900), "it didn't wait for the lock");
    assert!(heard.try_recv().is_err(), "it talked while another held the lock");
    drop(lock);
    assert_eq!(machine.ask("x", 5), "x");
}

#[test]
fn a_way_to_another_port_of_the_guest_is_not_taken_on_the_agents_port() {
    let machine = RunningMachine::new();
    let heard = machine.guest(answers_the_script);
    let files = GuestEnd::new(&machine.context, &machine.vm, None, crate::network::GUEST_FILES_PORT);
    assert_eq!(PortAgent.ask(&files, TOKEN, "x", 1), "");
    assert!(heard.try_recv().is_err(), "the agent's port was asked");
}

#[test]
fn qemu_saying_the_port_is_open_is_read_from_its_list() {
    let list = |open: bool| {
        serde_json::json!({"return": [
            {"label": "gpg", "filename": "unix:/r/global.sock", "frontend-open": true},
            {"label": AGENT_CHARDEV, "filename": "unix:/r/agent.sock,server=on", "frontend-open": open},
        ]})
    };
    assert!(held_by_guest(&list(true)));
    assert!(!held_by_guest(&list(false)));
    assert!(!held_by_guest(&serde_json::json!({"return": [{"label": "gpg", "frontend-open": true}]})));
    assert!(!held_by_guest(&serde_json::json!({"error": {"class": "GenericError"}})));
}

const LISTENER_VARIABLE: &str = "AGENT_PORT_LISTENER";

/// Run by [`a_socket_not_of_qemus_own_is_not_told_the_token`] in a process of its own: listens at the
/// path the variable names, says when it does, and then says what it was sent.
#[test]
#[ignore = "a part of another test"]
fn port_listener_in_another_process() {
    let Some(path) = std::env::var_os(LISTENER_VARIABLE) else { return };
    let listener = UnixListener::bind(path).unwrap();
    println!("listening");
    let (mut stream, _) = listener.accept().unwrap();
    stream.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    let mut heard = Vec::new();
    let _ = stream.read_to_end(&mut heard);
    println!("heard {}", heard.len());
}

#[test]
fn a_socket_not_of_qemus_own_is_not_told_the_token() {
    let machine = RunningMachine::new();
    machine.qemu.agent_port_open(true);
    let mut other: Child = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--ignored", "--exact", "agent_port::tests::port_listener_in_another_process", "--nocapture"])
        .env(LISTENER_VARIABLE, machine.socket())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut out = BufReader::new(other.stdout.take().unwrap());
    let mut said = String::new();
    while !said.contains("listening") {
        assert!(out.read_line(&mut said).unwrap() > 0, "the listener never started");
    }
    assert_eq!(machine.ask("Get-Date", 1), "");
    let mut rest = String::new();
    let _ = out.read_to_string(&mut rest);
    other.wait().unwrap();
    assert!(rest.contains("heard 0\n"), "it heard something: {rest}");
}
