//! What a machine allows as `mcp-agent` asks its guest again, after an agent that made way for the next one.

use super::mcp_agent_tests::{Guest, Peer, code, machine, result};
use super::*;
use crate::guest_exec::another_run_tests::given_up_soon;
use crate::headless::exec::connector_for;
use crate::headless::mcp_agent::serve;
use crate::machine::{Machine, McpFolder, McpFolderMode, load};
use guesthouse_guest_exec::v2::AGENT_SOCKET_NAME;
use guesthouse_guest_exec::{ExecResultPayload, FrameType};
use serde_json::{Value, json};
use std::io::{BufReader, ErrorKind};
use std::os::unix::net::{UnixListener, UnixStream};
use std::thread;

const PID: u32 = 40;

/// A running machine that allows all there is, and its broker's socket.
struct Pc {
    scratch: Scratch,
    context: Context,
    socket: UnixListener,
}

impl Pc {
    fn new() -> Self {
        let scratch = Scratch::new();
        let folder = scratch.path("home/files");
        fs::create_dir_all(&folder).unwrap();
        fs::write(folder.join("a.txt"), "inside").unwrap();
        let context = machine(&scratch, |machine| {
            let (path, mode) = (folder.display().to_string(), McpFolderMode::ReadWrite);
            (machine.allow_mcp_exec, machine.allow_mcp_admin) = (true, true);
            machine.mcp_folders = vec![McpFolder { name: "files".into(), path, mode, hidden: false }];
        });
        running(&context, &load(&context, "work").unwrap(), PID);
        context.make_run_folder(None).unwrap();
        let socket = UnixListener::bind(context.run_folder(None).join(AGENT_SOCKET_NAME)).unwrap();
        Self { scratch, context, socket }
    }

    /// What `mcp-agent` answers to this if its first try finds an agent on its way out, and `meanwhile` comes
    /// before the next one.
    fn ask(&self, request: &Value, meanwhile: impl FnOnce(&Self)) -> Value {
        thread::scope(|scope| {
            let asked = scope.spawn(|| {
                let (mut ours, theirs) = UnixStream::pair().unwrap();
                writeln!(ours, "{request}").unwrap();
                let mut out = Vec::new();
                let connect = |machine, cancel| connector_for(self.context.clone(), machine, cancel);
                let cancel = given_up_soon();
                serve(&self.context, "work", BufReader::new(theirs), &mut out, &cancel, &connect).unwrap();
                drop(ours);
                serde_json::from_slice(&out).unwrap()
            });
            let refuses = |peer: &mut Peer, _| {
                peer.send(FrameType::Result, br#"{"exit_code":null,"error":"agent_unreachable"}"#);
            };
            Guest::new(refuses).talk(self.socket.accept().unwrap().0);
            meanwhile(self);
            asked.join().unwrap()
        })
    }

    fn change(&self, change: impl FnOnce(&mut Machine)) {
        let mut machine = load(&self.context, "work").unwrap();
        change(&mut machine);
        machine.save(&self.context).unwrap();
    }

    fn assert_nobody_came(&self, what: &str) {
        self.socket.set_nonblocking(true).unwrap();
        assert_eq!(self.socket.accept().unwrap_err().kind(), ErrorKind::WouldBlock, "{what}: it was asked");
    }
}

fn command(admin: bool) -> Value {
    json!({"op": "exec", "command": "id", "admin": admin})
}

fn copy(op: &str) -> Value {
    json!({"op": op, "folder": "files", "host_path": "a.txt", "guest_path": "/guest/file"})
}

#[test]
fn a_permission_taken_back_between_two_tries_counts() {
    type Change = fn(&mut Machine);
    let no_folder: Change = |machine| machine.mcp_folders.clear();
    let elsewhere: Change = |machine| machine.mcp_folders[0].path = "/elsewhere".into();
    let changes: [(&str, Value, Change); 10] = [
        ("mcp", command(false), |machine| machine.allow_mcp = false),
        ("mcp for a copy", copy("cp_in"), |machine| machine.allow_mcp = false),
        ("exec", command(false), |machine| machine.allow_mcp_exec = false),
        ("exec for an administrator", command(true), |machine| machine.allow_mcp_exec = false),
        ("admin", command(true), |machine| machine.allow_mcp_admin = false),
        ("the folder in", copy("cp_in"), no_folder),
        ("the folder out", copy("cp_out"), no_folder),
        ("another folder of that name", copy("cp_in"), elsewhere),
        ("reading", copy("cp_in"), |machine| machine.mcp_folders[0].mode = McpFolderMode::Write),
        ("writing", copy("cp_out"), |machine| machine.mcp_folders[0].mode = McpFolderMode::Read),
    ];
    for (what, request, change) in changes {
        let pc = Pc::new();
        let answer = pc.ask(&request, |pc| pc.change(change));
        assert_eq!(code(&answer), "permission_denied", "{what}: {answer}");
        let root = pc.scratch.path("").display().to_string();
        assert!(!answer.to_string().contains(&root), "no path of this PC's is said: {answer}");
        pc.assert_nobody_came(what);
        assert_eq!(fs::read_to_string(pc.scratch.path("home/files/a.txt")).unwrap(), "inside");
    }
}

/// The next machine of that id may allow the same or more, and nobody has asked for anything of it.
#[test]
fn another_machine_of_the_same_id_is_not_asked() {
    for request in [command(true), command(false), copy("cp_in"), copy("cp_out")] {
        let pc = Pc::new();
        let answer = pc.ask(&request, |pc| {
            let machine = load(&pc.context, "work").unwrap();
            fs::remove_dir_all(machine.folder(&pc.context)).unwrap();
            fs::create_dir_all(machine.folder(&pc.context)).unwrap();
            Machine { read_from: Default::default(), ..machine }.save(&pc.context).unwrap();
        });
        assert_eq!(result(&answer)["error"], "vm_not_running", "{request}: {answer}");
        assert!(result(&answer)["message"].as_str().unwrap().contains("Nothing was started"), "{answer}");
        pc.assert_nobody_came(&request.to_string());
    }
}

#[test]
fn what_is_still_allowed_goes_to_the_next_agent() {
    let pc = Pc::new();
    let answer = pc.ask(&command(true), |pc| {
        pc.change(|machine| machine.mcp_folders.clear());
        let ran = |peer: &mut Peer, _| {
            peer.exited(ExecResultPayload { exit_code: Some(0), ..Default::default() });
        };
        Guest::new(ran).talk(pc.socket.accept().unwrap().0);
    });
    assert_eq!(result(&answer)["exit_code"], 0, "{answer}");
}
