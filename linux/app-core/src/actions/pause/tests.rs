//! Pause and continue against a pretend QEMU that remembers each command, and whether the note was
//! there when it came.

use super::super::tests::{machine, plain_task_context};
use super::super::{CONTINUE_TASK, PAUSE_TASK};
use super::*;
use crate::agent::stand_in::ScriptedAgent;
use crate::context::Context;
use crate::gpu_maker::GpuMaker;
use crate::machine::Machine;
use crate::monitor::{Command, Monitor};
use crate::processes::stand_in::fake_process;
use crate::tasks::{State, status};
use crate::testing::Scratch;
use crate::vm_host::stand_in::RecordingHost;
use serde_json::{Value, json};
use std::os::fd::BorrowedFd;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// For a QEMU that holds the guest at a stop and whose answer never comes.
const LOSE_STOP_ANSWER: &str = "lose the stop's answer";

/// A QEMU that holds and lets go as asked, and refuses the command named in `refuse`.
struct Qemu {
    note: PathBuf,
    state: Mutex<&'static str>,
    refuse: &'static str,
    heard: Mutex<Vec<(String, bool)>>,
}

impl Qemu {
    fn new(context: &Context, state: &'static str, refuse: &'static str) -> Arc<Self> {
        let note = context.notes_folder(None).join(crate::pause::NOTE_FILE);
        Arc::new(Self { note, state: Mutex::new(state), refuse, heard: Mutex::default() })
    }

    fn heard(&self) -> Vec<(String, bool)> {
        std::mem::take(&mut *self.heard.lock().unwrap())
    }

    fn names(&self) -> Vec<String> {
        self.heard().into_iter().map(|(name, _)| name).collect()
    }
}

impl Monitor for Qemu {
    fn ask(&self, _socket: &Path, command: &Command) -> Option<Value> {
        self.heard.lock().unwrap().push((command.name.clone(), self.note.exists()));
        let mut state = self.state.lock().unwrap();
        Some(match command.name.as_str() {
            "stop" if self.refuse == LOSE_STOP_ANSWER => {
                *state = "paused";
                return None;
            }
            name if name == self.refuse => json!({"error": {"class": "GenericError", "desc": "no"}}),
            "stop" => {
                *state = "paused";
                json!({"return": {}})
            }
            "cont" => {
                *state = "running";
                json!({"return": {}})
            }
            "query-status" => json!({"return": {"status": *state, "running": *state == "running"}}),
            _ => json!({"return": {}}),
        })
    }

    fn ask_handing(&self, _socket: &Path, _file: BorrowedFd<'_>, _commands: &[Command]) -> Vec<Value> {
        Vec::new()
    }
}

/// A context with pause on, its machine's QEMU running in the first slot, and that QEMU's monitor.
fn running(
    scratch: &Scratch,
    vm: impl Fn(&Context) -> Machine,
    state: &'static str,
    refuse: &'static str,
) -> (Context, Machine, Arc<Qemu>) {
    let mut context = plain_task_context(scratch);
    context.pause = true;
    let vm = vm(&context);
    context.make_run_folder(None).unwrap();
    let qemu = context.paths.qemu.display().to_string();
    let socket = format!("unix:{}/qmp.sock,server=on", context.run_folder(None).display());
    let disk = format!("file={},format=qcow2", vm.disk);
    fake_process(&context, 40, &[&qemu, "-qmp", &socket, &disk], &[], "");
    let monitor = Qemu::new(&context, state, refuse);
    context.monitor = monitor.clone();
    (context, vm, monitor)
}

fn plain(context: &Context) -> Machine {
    Machine { kind: Kind::Plain, ..machine(context) }
}

fn windows_on(maker: GpuMaker) -> impl Fn(&Context) -> Machine {
    move |context| Machine { kind: Kind::Windows, gpu_maker: Some(maker), ..machine(context) }
}

fn paused_on_purpose(context: &Context, vm: &Machine) -> bool {
    crate::pause::on_purpose(context, vm, None)
}

#[test]
fn pause_writes_its_note_before_stop_and_the_machine_is_paused() {
    let scratch = Scratch::new();
    let (context, vm, qemu) = running(&scratch, plain, "running", "");
    let host = RecordingHost::default();
    let mut task = Task::new(&context, &host, PAUSE_TASK, vm.clone());
    pause(&mut task).unwrap();
    assert_eq!(qemu.heard(), [("stop".to_owned(), true), ("query-status".to_owned(), true)]);
    assert!(paused_on_purpose(&context, &vm));
    assert_eq!(status(&context, &vm).state, State::Paused);
    // A second pause changes nothing and sends nothing.
    pause(&mut task).unwrap();
    assert!(qemu.heard().is_empty());
}

#[test]
fn a_stop_qemu_refuses_leaves_no_note_and_the_machine_running() {
    let scratch = Scratch::new();
    let (context, vm, qemu) = running(&scratch, plain, "running", "stop");
    let host = RecordingHost::default();
    let mut task = Task::new(&context, &host, PAUSE_TASK, vm.clone());
    assert_eq!(pause(&mut task).unwrap_err().0, STOP_REFUSED);
    assert_eq!(qemu.heard()[0], ("stop".to_owned(), true), "the note was there for the stop");
    assert!(!paused_on_purpose(&context, &vm));
    assert_eq!(status(&context, &vm).state, State::Running);
}

#[test]
fn a_stop_whose_answer_is_lost_is_checked_before_the_note_goes() {
    let scratch = Scratch::new();
    let (context, vm, qemu) = running(&scratch, plain, "running", LOSE_STOP_ANSWER);
    let host = RecordingHost::default();
    pause(&mut Task::new(&context, &host, PAUSE_TASK, vm.clone())).unwrap();
    assert_eq!(qemu.names(), ["stop", "query-status"]);
    assert!(paused_on_purpose(&context, &vm));
}

#[test]
fn continue_sends_cont_takes_the_note_away_and_asks_no_guest_of_a_plain_machine() {
    let scratch = Scratch::new();
    let (mut context, vm, qemu) = running(&scratch, plain, "running", "");
    let agent = Arc::new(ScriptedAgent::answering(&[]));
    context.agent = agent.clone();
    let host = RecordingHost::default();
    pause(&mut Task::new(&context, &host, PAUSE_TASK, vm.clone())).unwrap();
    qemu.heard();
    let mut task = Task::new(&context, &host, CONTINUE_TASK, vm.clone());
    go_on(&mut task).unwrap();
    assert_eq!(qemu.heard(), [("cont".to_owned(), true), ("query-status".to_owned(), true)]);
    assert!(!paused_on_purpose(&context, &vm));
    assert_eq!(status(&context, &vm).state, State::Running);
    assert!(agent.requests.lock().unwrap().is_empty());
    assert_eq!(task.error, "");
    // A continue of a running machine changes nothing.
    go_on(&mut task).unwrap();
    assert!(qemu.heard().is_empty());
}

#[test]
fn a_cont_qemu_refuses_leaves_the_machine_paused() {
    let scratch = Scratch::new();
    let (context, vm, qemu) = running(&scratch, plain, "paused", "cont");
    crate::pause::write_note(&context, &vm).unwrap();
    let host = RecordingHost::default();
    let mut task = Task::new(&context, &host, CONTINUE_TASK, vm.clone());
    assert_eq!(go_on(&mut task).unwrap_err().0, CONT_REFUSED);
    assert_eq!(qemu.names(), ["cont", "query-status"]);
    assert_eq!(status(&context, &vm).state, State::Paused);
}

#[test]
fn a_windows_guest_has_its_clock_set_and_one_that_is_not_is_a_line_on_its_row() {
    for (answer, error) in [("clock set\r\n", ""), ("", CLOCK_NOT_SET)] {
        let scratch = Scratch::new();
        let (mut context, vm, qemu) = running(&scratch, windows_on(GpuMaker::Amd), "paused", "");
        let agent = Arc::new(ScriptedAgent::answering(&[answer]));
        context.agent = agent.clone();
        crate::agent::make_token(&context, &vm).unwrap();
        crate::pause::write_note(&context, &vm).unwrap();
        let host = RecordingHost::default();
        let mut task = Task::new(&context, &host, CONTINUE_TASK, vm.clone());
        go_on(&mut task).unwrap();
        assert_eq!(qemu.names(), ["cont", "query-status"]);
        assert_eq!(task.error, error);
        let requests = agent.requests.lock().unwrap();
        assert!(requests[0].2.contains("Set-Date -Adjust"), "{:?}", requests[0].2);
        assert!(!paused_on_purpose(&context, &vm));
    }
}

#[test]
fn shut_down_of_a_paused_machine_continues_it_first() {
    let scratch = Scratch::new();
    let (context, vm, qemu) = running(&scratch, plain, "paused", "");
    crate::pause::write_note(&context, &vm).unwrap();
    let host = RecordingHost::default();
    let mut task = Task::new(&context, &host, "stop", vm.clone());
    super::super::stop(&mut task).unwrap();
    assert_eq!(qemu.names(), ["cont", "query-status"]);
    assert_eq!(host.said()[0], format!("stop {}", super::super::STOP_WAIT_SECONDS));
    assert!(!paused_on_purpose(&context, &vm));
}

#[test]
fn a_paused_machine_that_will_not_go_on_is_not_asked_to_shut_down() {
    let scratch = Scratch::new();
    let (context, vm, _qemu) = running(&scratch, plain, "paused", "cont");
    crate::pause::write_note(&context, &vm).unwrap();
    let host = RecordingHost::default();
    let mut task = Task::new(&context, &host, "stop", vm);
    assert_eq!(super::super::stop(&mut task).unwrap_err().0, NOT_SHUT_DOWN);
    assert!(host.said().is_empty());
}

#[test]
fn a_shutdown_of_a_running_machine_sends_qemu_nothing_more() {
    let scratch = Scratch::new();
    let (context, vm, qemu) = running(&scratch, plain, "running", "");
    let host = RecordingHost::default();
    super::super::stop(&mut Task::new(&context, &host, "stop", vm)).unwrap();
    assert!(qemu.heard().is_empty());
}

#[test]
fn a_gpu_machine_on_a_card_pause_was_not_tried_on_is_refused_in_a_sentence() {
    for maker in [GpuMaker::Nvidia, GpuMaker::Intel] {
        let scratch = Scratch::new();
        let (context, vm, qemu) = running(&scratch, windows_on(maker), "running", "");
        let host = RecordingHost::default();
        let refused = pause(&mut Task::new(&context, &host, PAUSE_TASK, vm)).unwrap_err();
        assert_eq!(refused.0, format!("Pause has not been tested on {} cards yet.", maker.name()));
        assert!(qemu.heard().is_empty());
    }
    let scratch = Scratch::new();
    let (context, vm, qemu) = running(&scratch, windows_on(GpuMaker::Amd), "running", "");
    let host = RecordingHost::default();
    pause(&mut Task::new(&context, &host, PAUSE_TASK, vm)).unwrap();
    assert_eq!(qemu.names(), ["stop", "query-status"]);
}

#[test]
fn a_machine_being_installed_is_not_paused() {
    let scratch = Scratch::new();
    let installing = |context: &Context| Machine { installing: true, ..plain(context) };
    let (context, vm, qemu) = running(&scratch, installing, "running", "");
    let host = RecordingHost::default();
    let refused = pause(&mut Task::new(&context, &host, PAUSE_TASK, vm)).unwrap_err();
    assert_eq!(refused.0, "The machine is being installed, so it can't be paused.");
    assert!(qemu.heard().is_empty());
}

#[test]
fn pause_is_refused_where_it_is_turned_off() {
    let scratch = Scratch::new();
    let (mut context, vm, qemu) = running(&scratch, plain, "running", "");
    context.pause = false;
    let host = RecordingHost::default();
    let refused = pause(&mut Task::new(&context, &host, PAUSE_TASK, vm)).unwrap_err();
    assert_eq!(refused.0, crate::pause::TURNED_OFF);
    assert!(qemu.heard().is_empty());
}

#[test]
fn a_machine_that_is_not_running_is_not_paused() {
    let scratch = Scratch::new();
    let mut context = plain_task_context(&scratch);
    context.pause = true;
    let qemu = Qemu::new(&context, "running", "");
    context.monitor = qemu.clone();
    let host = RecordingHost::default();
    let vm = plain(&context);
    let refused = pause(&mut Task::new(&context, &host, PAUSE_TASK, vm)).unwrap_err();
    assert_eq!(refused.0, NOT_RUNNING);
    assert!(qemu.heard().is_empty());
}

#[test]
fn what_needs_the_guest_is_refused_while_it_is_paused_and_shutdown_is_not() {
    let scratch = Scratch::new();
    let (context, vm, qemu) = running(&scratch, plain, "paused", "");
    crate::pause::write_note(&context, &vm).unwrap();
    let host = RecordingHost::default();
    for action in ["apply_display", "resume", "force_restart", "take_snapshot", "dxdiag", "recipe"] {
        let mut task = Task::new(&context, &host, action, vm.clone());
        let refused = super::super::run_action(&mut task, &[]).unwrap_err();
        assert_eq!(refused.0, crate::pause::PAUSED, "{action}");
    }
    assert!(qemu.heard().is_empty() && host.said().is_empty());
    let mut task = Task::new(&context, &host, "stop", vm);
    super::super::run_action(&mut task, &[]).unwrap();
    assert_eq!(qemu.names(), ["cont", "query-status"]);
}
