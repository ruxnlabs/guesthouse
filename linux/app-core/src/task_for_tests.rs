use super::*;
use crate::actions::run_task_for;
use crate::machine::Kind;
use crate::processes::stand_in::fake_process;
use crate::tasks::read_task;
use crate::testing::{Scratch, scratch_context};
use crate::vm_host::stand_in::RecordingHost;
use std::fs;
use std::time::Duration;

fn lab(context: &Context) -> Machine {
    Machine { kind: Kind::Plain, ..Machine::new("lab", "Lab", "/d", "/v") }.save(context).unwrap();
    load(context, "lab").unwrap()
}

fn with_vm(context: &Context, pid: u32, started: u64) -> Seen {
    let qemu = context.paths.qemu.display().to_string();
    let socket = format!("unix:{}/qmp.sock,server=on", context.run_folder(None).display());
    fake_process(context, pid, &[&qemu, "-qmp", &socket], &[], "");
    crate::process_stat::stand_in::write_stat(context, pid, 'S', started);
    Seen { pid, started }
}

#[test]
fn a_task_for_a_machine_that_is_gone_does_nothing_to_the_next_of_its_name() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let first = lab(&context);
    fs::rename(first.folder(&context), scratch.path("deleted")).unwrap();
    lab(&context);
    let host = RecordingHost::default();
    for action in ["start", "force"] {
        let meant = TaskFor::new(&first, None);
        let refused = run_task_for(&context, &host, meant, action, "lab", &[]).unwrap_err().0;
        assert!(refused.contains("another machine by now"), "{refused}");
        let said = read_task(&context, None);
        assert!(said.failed && said.error == refused);
    }
    assert!(host.said().is_empty());
}

#[test]
fn a_task_for_a_vm_that_has_gone_ends_without_a_word() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let machine = lab(&context);
    let host = RecordingHost::default();
    let run = |vm: Seen| {
        // One that would fail, if it got that far.
        run_task_for(&context, &host, TaskFor::new(&machine, Some(vm)), "no-such-action", "lab", &[])
    };
    let first = with_vm(&context, 40, 700);
    assert!(run(first).is_err());
    fs::remove_dir_all(context.processes.join("40")).unwrap();
    run(first).unwrap();
    with_vm(&context, 41, 800);
    run(first).unwrap();
    // The pid came round again.
    let again = with_vm(&context, 40, 900);
    fs::remove_dir_all(context.processes.join("41")).unwrap();
    run(first).unwrap();
    assert!(!read_task(&context, None).failed);
    assert!(run(again).is_err());
}

/// Whoever deletes or changes a machine that is off holds its settings, and looked for a task before this one
/// was there to see.
#[test]
fn a_task_waits_for_whoever_has_the_settings_before_it_reads_them() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let machine = lab(&context);
    let mut held = Held::of(&context, &machine.which()).unwrap();
    std::thread::scope(|scope| {
        let task = scope.spawn(|| TaskFor::new(&machine, None).machine(&context, "start", "lab"));
        std::thread::sleep(Duration::from_millis(100));
        assert!(!task.is_finished());
        held.machine.cores = 3;
        held.save().unwrap();
        drop(held);
        assert_eq!(task.join().unwrap().unwrap().cores, 3);
    });
}

#[test]
fn what_a_task_is_told_reaches_it_and_nothing_said_is_nothing_asked() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let meant = TaskFor::new(&lab(&context), Some(Seen { pid: 40, started: 700 }));
    let mut task = Command::new("task");
    meant.tell(&mut task).unwrap();
    let (name, said) = task.get_envs().next().unwrap();
    assert_eq!(name, VARIABLE);
    assert_eq!(serde_json::from_str::<TaskFor>(said.unwrap().to_str().unwrap()).unwrap(), meant);
    assert_eq!(serde_json::from_str::<TaskFor>("{}").unwrap(), TaskFor::default());
    assert!(TaskFor::default().has_its_vm(&context, None));
}
