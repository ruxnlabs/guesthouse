//! What a start leaves when it fails after its VM is up.

use super::*;
use crate::vm_host::{Stopped, VmHost};

#[test]
fn a_gpu_start_that_fails_after_the_vm_is_up_turns_it_off() {
    let scratch = Scratch::new();
    let mut context = plain_task_context(&scratch);
    context.clock = Arc::new(FakeClock::default());
    with_vm_running(&context);
    let vm = machine(&context);
    let host = RecordingHost::default();
    let mut task = Task::new(&context, &host, "start", vm);
    let booted = boot(&mut task);
    assert!(booted.unwrap_err().0.contains("desktop never came up"));
    assert_eq!(host.said(), ["start gpu", "stop 30"]);
}

#[test]
fn a_vm_that_will_not_stop_after_a_failed_start_is_forced_and_keeps_the_first_reason() {
    let scratch = Scratch::new();
    let mut context = plain_task_context(&scratch);
    context.clock = Arc::new(FakeClock::default());
    with_vm_running(&context);
    let vm = machine(&context);
    let recording = RecordingHost::default();
    let host = GoesWithoutAWord { host: &recording, context: &context };
    let mut task = Task::new(&context, &host, "start", vm);
    let booted = boot(&mut task);
    assert!(booted.unwrap_err().0.contains("desktop never came up"));
    assert_eq!(recording.said(), ["start gpu", "stop 30", "release"]);
}

/// A host whose VM says it won't stop, and is gone by the time it is forced off.
struct GoesWithoutAWord<'a> {
    host: &'a RecordingHost,
    context: &'a Context,
}

impl VmHost for GoesWithoutAWord<'_> {
    fn start(&self, plan: &VmPlan, machine: &Machine) -> Result<()> {
        self.host.start(plan, machine)
    }

    fn stop(&self, machine: &Machine, seconds: u64) -> Result<Stopped> {
        self.host.stop(machine, seconds)?;
        fs::remove_dir_all(&self.context.processes)?;
        Err(Failure::new("it would not go"))
    }

    fn release(&self) -> Result<()> {
        self.host.release()
    }
}

/// A host whose start fails, and whose daemon then doesn't end.
struct DaemonStays(&'static str);

impl VmHost for DaemonStays {
    fn start(&self, _plan: &VmPlan, _machine: &Machine) -> Result<()> {
        Err(Failure::new("The daemon was not ready."))
    }

    fn stop(&self, _machine: &Machine, _seconds: u64) -> Result<Stopped> {
        Ok(Stopped::Cleanly)
    }

    fn release(&self) -> Result<()> {
        Err(Failure::new(self.0))
    }
}

#[test]
fn a_daemon_that_stays_does_not_hide_why_the_start_failed_and_nothing_is_said_twice() {
    let scratch = Scratch::new();
    let context = plain_task_context(&scratch);
    let vm = machine(&context);
    for (stays, said) in [
        ("It has not ended.", "The daemon was not ready. It has not ended."),
        ("The daemon was not ready.", "The daemon was not ready."),
    ] {
        let host = DaemonStays(stays);
        let mut task = Task::new(&context, &host, "start", vm.clone());
        assert_eq!(start_gpu_vm_once(&mut task).unwrap_err().0, said);
    }
}
