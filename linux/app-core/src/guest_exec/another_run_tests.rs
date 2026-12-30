//! What was asked of one machine while it ran, and what becomes of it if that machine ends, or another one has its
//! place, before its agent took it.

use super::agent_sock::AgentSockConnector;
use super::agent_sock_race_tests::{make_machine, mark_running, remove_fake_process};
use super::tests::{command, quick};
use super::v2_client_tests::{MockV2BrokerEnd, fail_all_json};
use super::{CpOptions, ExecOptions, Output, run_cp_get, run_cp_put, run_exec};
use crate::context::Context;
use crate::machine::{Kind, Machine, load};
use crate::process_stat::stand_in::write_stat;
use crate::testing::{Scratch, scratch_context};
use guesthouse_guest_exec::v2::AGENT_SOCKET_NAME;
use guesthouse_guest_exec::{ExecError, ExecOpen, FrameType};
use std::fs;
use std::io::ErrorKind;
use std::os::unix::net::UnixListener;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

const ID: &str = "vm";
const PID: u32 = 40;

/// What asks the guest for something.
#[derive(Debug, Clone, Copy)]
enum Ask {
    Command,
    CopyIn,
    CopyOut,
}

/// Cancels what would wait for the wrong machine's answer, which is far longer than any of it takes.
pub(crate) fn given_up_soon() -> Arc<AtomicBool> {
    let cancel: Arc<AtomicBool> = Arc::default();
    let given_up = cancel.clone();
    thread::spawn(move || {
        thread::sleep(Duration::from_secs(3));
        given_up.store(true, Ordering::Release);
    });
    cancel
}

struct Pc {
    scratch: Scratch,
    context: Context,
    socket: UnixListener,
}

impl Pc {
    /// With one machine, which runs and whose broker listens.
    fn new() -> Self {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        make_machine(&context, ID, Kind::Linux);
        mark_running(&context, &load(&context, ID).unwrap(), PID, None);
        context.make_run_folder(None).unwrap();
        let socket = UnixListener::bind(context.run_folder(None).join(AGENT_SOCKET_NAME)).unwrap();
        Self { scratch, context, socket }
    }

    fn machine(&self) -> Machine {
        load(&self.context, ID).unwrap()
    }

    fn connector(&self) -> AgentSockConnector {
        AgentSockConnector::new(self.context.clone(), self.machine())
    }

    /// Asks for it as an administrator, and gives the error and what is said of it.
    fn ask(&self, ask: Ask, connector: &AgentSockConnector) -> (Option<ExecError>, String) {
        let options = CpOptions { timing: quick().timing, cancel: given_up_soon(), ..CpOptions::default() };
        let (error, message) = match ask {
            Ask::Command => {
                let command_options =
                    ExecOptions { timing: options.timing, cancel: options.cancel, ..ExecOptions::default() };
                let open = ExecOpen { admin: true, ..command("a", &[]) };
                let ran = run_exec(connector, open, Output::Kept { limit: 1024 }, &command_options);
                (ran.error(), ran.message)
            }
            Ask::CopyIn => {
                let file = self.scratch.write("in", "secret");
                let copied = run_cp_put(connector, file.to_str().unwrap(), "/in", &options);
                (copied.error, copied.message)
            }
            Ask::CopyOut => {
                let file = self.scratch.path("out");
                let copied = run_cp_get(connector, "/out", file.to_str().unwrap(), &options);
                (copied.error, copied.message)
            }
        };
        (error, message.unwrap_or_default())
    }

    /// The next client's OPEN, to which its agent, on its way out, says that nothing was started.
    fn refuse_one(&self) {
        let mut client = MockV2BrokerEnd::from_stream(self.socket.accept().unwrap().0);
        client.read_open();
        client.send(FrameType::Result, &fail_all_json());
        client.close_immediately();
    }

    fn assert_nobody_came(&self) {
        self.socket.set_nonblocking(true).unwrap();
        assert_eq!(
            self.socket.accept().unwrap_err().kind(),
            ErrorKind::WouldBlock,
            "it reached the other one"
        );
        self.socket.set_nonblocking(false).unwrap();
    }

    /// Turns the machine off, deletes it and makes another one, whose id, disk and slot are the same.
    fn replace_machine(&self, pid: u32) {
        remove_fake_process(&self.context, PID);
        fs::remove_dir_all(self.machine().folder(&self.context)).unwrap();
        make_machine(&self.context, ID, Kind::Linux);
        mark_running(&self.context, &self.machine(), pid, None);
    }

    fn start_anew(&self) {
        remove_fake_process(&self.context, PID);
        mark_running(&self.context, &self.machine(), PID + 1, None);
    }

    /// Its pid was free again, and the next one got it.
    fn start_anew_with_the_same_pid(&self) {
        write_stat(&self.context, PID, 'S', 777_777);
    }
}

const ALL: [Ask; 3] = [Ask::Command, Ask::CopyIn, Ask::CopyOut];

#[test]
fn a_try_after_the_first_never_reaches_another_machine_or_another_run() {
    type Change = fn(&Pc);
    let changes: [(&str, Change); 4] = [
        ("another machine", |pc| pc.replace_machine(PID + 1)),
        // Nothing else tells them apart then.
        ("another machine in the same process", |pc| pc.replace_machine(PID)),
        ("another run", Pc::start_anew),
        ("another run with the same pid", Pc::start_anew_with_the_same_pid),
    ];
    for (what, change) in changes {
        for ask in ALL {
            let pc = Pc::new();
            let connector = pc.connector();
            let (error, message) = thread::scope(|scope| {
                let asked = scope.spawn(|| pc.ask(ask, &connector));
                pc.refuse_one();
                // Before the next try, which is a quarter of a second later.
                change(&pc);
                asked.join().unwrap()
            });
            assert_eq!(error, Some(ExecError::VmNotRunning), "{what}, {ask:?}: {message}");
            assert!(message.contains("Nothing was started"), "{what}, {ask:?}: {message}");
            pc.assert_nobody_came();
        }
    }
}

#[test]
fn the_first_try_doesnt_reach_a_machine_that_was_made_since_either() {
    for ask in ALL {
        let pc = Pc::new();
        let connector = pc.connector();
        pc.replace_machine(PID + 1);
        let (error, message) = pc.ask(ask, &connector);
        assert_eq!(error, Some(ExecError::VmNotRunning), "{ask:?}: {message}");
        pc.assert_nobody_came();
    }
}

/// Its settings are another file then, and it is the same machine all the same.
#[test]
fn a_machine_whose_settings_are_saved_meanwhile_is_still_the_one() {
    let pc = Pc::new();
    let connector = pc.connector();
    let (error, message) = thread::scope(|scope| {
        let asked = scope.spawn(|| pc.ask(Ask::Command, &connector));
        pc.refuse_one();
        let mut machine = pc.machine();
        machine.name = "Another name".into();
        machine.save(&pc.context).unwrap();
        let mut client = MockV2BrokerEnd::from_stream(pc.socket.accept().unwrap().0);
        client.read_open();
        client.send(FrameType::Result, br#"{"exit_code":0}"#);
        asked.join().unwrap()
    });
    assert_eq!(error, None, "{message}");
}
