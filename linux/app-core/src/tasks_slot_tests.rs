use crate::clock::Clock;
use crate::clock::stand_in::Ticking;
use crate::context::Context;
use crate::daemon::DAEMON_PROGRAM;
use crate::headless;
use crate::machine::{Kind, Machine};
use crate::processes::stand_in::fake_process;
use crate::slots;
use crate::start_checks::start_problems;
use crate::tasks::{
    NoSlot, TASK_PROGRAM, TaskRecord, free_slot, launch, launch_if, no_slot_reason, no_slot_text, read_task,
    slot_taken_text, write_task,
};
use crate::testing::{Scratch, scratch_context};
use guesthouse_daemon::handover::Part;
use guesthouse_daemon::slot::{SLOTS, Slot};
use std::fs;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

fn machine(id: &str) -> Machine {
    Machine::new(id, id, &format!("/{id}.qcow2"), &format!("/{id}.vars"))
}

fn task_record(machine: &str, action: &str, pid: u32) -> TaskRecord {
    TaskRecord {
        action: action.to_owned(),
        machine: machine.to_owned(),
        pid,
        started: Some(pid.into()),
        step: "Working".to_owned(),
        error: String::new(),
        failed: false,
    }
}

fn with_fake_task_program(scratch: &Scratch) -> Context {
    let mut context = scratch_context(scratch);
    context.paths.binaries = scratch.root().to_owned();
    scratch.program(TASK_PROGRAM, "#!/bin/sh\nexit 0\n");
    fs::create_dir_all(context.paths.log_file().parent().unwrap()).unwrap();
    context
}

fn put_own_daemon(context: &Context, pid: u32, slot: Slot) {
    let daemon = context.paths.binary(DAEMON_PROGRAM).display().to_string();
    let runtime = context.paths.runtime.display().to_string();
    let env = format!("GUESTHOUSE_SLOT={}", slot.number());
    let mem = Part::Ram.shown_as(slot);
    fake_process(context, pid, &[&daemon, &runtime], &[&env], &mem);
}

fn put_other_install_holder(context: &Context, pid: u32, slot: Slot) {
    let mem = Part::Ram.shown_as(slot);
    fake_process(context, pid, &["/other/guesthouse-daemon", "/other"], &[], &mem);
}

fn put_running_qemu(context: &Context, pid: u32, slot: Slot, disk: &str) {
    let qemu = context.paths.qemu.display().to_string();
    let socket = format!("unix:{}/qmp.sock,server=on", context.paths.run_folder(slot).display());
    let drive = format!("file={disk},format=qcow2");
    fake_process(context, pid, &[&qemu, "-qmp", &socket, "-drive", &drive], &[], "");
}

/// Fake clock that runs a hook on each `sleep`, so tests can simulate a daemon or teardown task
/// exiting after a few polls without sleeping in wall time.
struct HookClock<F: Fn(usize) + Send + Sync> {
    now_ms: AtomicU64,
    sleeps: AtomicUsize,
    on_sleep: F,
}

impl<F: Fn(usize) + Send + Sync> HookClock<F> {
    fn new(on_sleep: F) -> Self {
        Self { now_ms: AtomicU64::new(0), sleeps: AtomicUsize::new(0), on_sleep }
    }

    fn sleeps(&self) -> usize {
        self.sleeps.load(Ordering::SeqCst)
    }
}

impl<F: Fn(usize) + Send + Sync> Clock for HookClock<F> {
    fn now(&self) -> Duration {
        Duration::from_millis(self.now_ms.load(Ordering::SeqCst))
    }

    fn sleep(&self, time: Duration) {
        self.now_ms.fetch_add(time.as_millis() as u64, Ordering::SeqCst);
        let n = self.sleeps.fetch_add(1, Ordering::SeqCst) + 1;
        (self.on_sleep)(n);
    }
}

#[test]
fn fixed_slot_no_slot_text_names_that_slot_and_the_real_reason() {
    let scratch = Scratch::new();
    let mut context = scratch_context(&scratch);
    let slot = slots::number(5);
    context.slot = slot;

    // Fallback when nothing actually holds the slot right now.
    assert_eq!(no_slot_text(&context), "Slot 5 is taken.");

    // 1. Our own leftover daemon winding down after QEMU exited.
    put_own_daemon(&context, 201, slot);
    assert_eq!(free_slot(&context), None);
    assert_eq!(no_slot_text(&context), "Slot 5 is still cleaning up after the last VM.");
    fs::remove_dir_all(context.processes.join("201")).unwrap();

    // 2. Unheld legacy shared-memory file.
    let old_file = context.paths.shared_file("ram", slot);
    fs::write(&old_file, "").unwrap();
    assert_eq!(free_slot(&context), None);
    assert_eq!(no_slot_text(&context), "Slot 5 still has leftover memory from an earlier VM.");
    fs::remove_file(&old_file).unwrap();

    // 3. Another user or install holding this slot's memory.
    put_other_install_holder(&context, 202, slot);
    assert_eq!(free_slot(&context), None);
    assert_eq!(no_slot_text(&context), "Slot 5 is taken by another user or install on this PC.");
    fs::remove_dir_all(context.processes.join("202")).unwrap();

    // 4. A live task of ours in this slot.
    fake_process(&context, 203, &["/usr/libexec/guesthouse/guesthouse-task", "start", "other"], &[], "");
    write_task(&context, Some(slot), &task_record("other", "start", 203)).unwrap();
    assert_eq!(free_slot(&context), None);
    assert_eq!(no_slot_text(&context), "Slot 5 has a task in progress.");
    fs::remove_dir_all(context.processes.join("203")).unwrap();

    // 5. A live VM of ours in this slot.
    put_running_qemu(&context, 204, slot, "/other.qcow2");
    assert_eq!(free_slot(&context), None);
    assert_eq!(no_slot_text(&context), "Slot 5 already has a VM running.");
}

#[test]
fn default_slot_no_slot_text_counts_our_tasks_and_leftovers_and_never_blames_another_user_falsely() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);

    // 14 running VMs + 1 live task + 1 own leftover daemon = all 16 slots are ours.
    for n in 0..(SLOTS - 2) {
        put_running_qemu(&context, 300 + u32::from(n), slots::number(n), &format!("/vm-{n}.qcow2"));
    }
    let task_slot = slots::number(SLOTS - 2);
    fake_process(&context, 390, &["/usr/libexec/guesthouse/guesthouse-task", "start", "m14"], &[], "");
    write_task(&context, Some(task_slot), &task_record("m14", "start", 390)).unwrap();
    put_own_daemon(&context, 391, slots::number(SLOTS - 1));
    assert_eq!(free_slot(&context), None);
    assert_eq!(no_slot_text(&context), format!("All {SLOTS} slots are busy."));

    // Replacing our own daemon with another install's VM reports exactly 1 other-user slot.
    fs::remove_dir_all(context.processes.join("391")).unwrap();
    put_other_install_holder(&context, 392, slots::number(SLOTS - 1));
    assert_eq!(
        no_slot_text(&context),
        format!("All {SLOTS} slots are taken, 1 of them by another user or install on this PC.")
    );
}

#[test]
fn launch_on_fixed_slot_waits_for_own_daemon_to_exit_and_succeeds() {
    let scratch = Scratch::new();
    let mut context = with_fake_task_program(&scratch);
    let slot = slots::number(5);
    context.slot = slot;
    put_own_daemon(&context, 401, slot);

    let daemon_dir = context.processes.join("401");
    let clock = Arc::new(HookClock::new(move |tick| {
        if tick == 3 {
            let _ = fs::remove_dir_all(&daemon_dir);
        }
    }));
    context.clock = clock.clone();

    let mut child = launch(&context, "start", &machine("win"), &[], None).unwrap();
    assert!(child.wait().unwrap().success());
    assert_eq!(clock.sleeps(), 3);
}

#[test]
fn launch_on_fixed_slot_waits_for_exiting_qemu_memory_and_finishing_teardown_task() {
    // 1. Exiting QEMU (empty cmdline while kernel unmaps memfd).
    let scratch = Scratch::new();
    let mut context = with_fake_task_program(&scratch);
    let slot = slots::number(4);
    context.slot = slot;
    let mem = Part::Ram.shown_as(slot);
    fake_process(&context, 410, &[""], &[], &mem);
    fs::write(context.processes.join("410/cmdline"), "").unwrap();

    let dying_dir = context.processes.join("410");
    let clock = Arc::new(HookClock::new(move |tick| {
        if tick == 2 {
            let _ = fs::remove_dir_all(&dying_dir);
        }
    }));
    context.clock = clock.clone();
    let mut child = launch(&context, "start", &machine("lin"), &[], None).unwrap();
    assert!(child.wait().unwrap().success());
    assert_eq!(clock.sleeps(), 2);

    // 2. Finishing stop task (QEMU already gone) in the same fixed slot.
    let scratch = Scratch::new();
    let mut context = with_fake_task_program(&scratch);
    context.slot = slot;
    fake_process(&context, 411, &["/usr/libexec/guesthouse/guesthouse-task", "stop", "other"], &[], "");
    write_task(&context, Some(slot), &task_record("other", "stop", 411)).unwrap();

    let stop_dir = context.processes.join("411");
    let clock = Arc::new(HookClock::new(move |tick| {
        if tick == 2 {
            let _ = fs::remove_dir_all(&stop_dir);
        }
    }));
    context.clock = clock.clone();
    let mut child = launch(&context, "start", &machine("lin"), &[], None).unwrap();
    assert!(child.wait().unwrap().success());
    assert_eq!(clock.sleeps(), 2);
}

#[test]
fn launch_on_fixed_slot_refuses_immediately_for_non_clearing_obstacles() {
    let scratch = Scratch::new();
    let mut context = with_fake_task_program(&scratch);
    let slot = slots::number(5);
    context.slot = slot;

    // 1. Live VM in slot 5 -> fails immediately (0 sleeps) with Slot 5 message.
    let clock = Arc::new(HookClock::new(|_| {}));
    context.clock = clock.clone();
    put_running_qemu(&context, 501, slot, "/other.qcow2");
    let err = launch(&context, "start", &machine("win"), &[], None).unwrap_err();
    assert_eq!(err.0, "Slot 5 already has a VM running.");
    assert_eq!(clock.sleeps(), 0);
    fs::remove_dir_all(context.processes.join("501")).unwrap();

    // 2. Non-teardown task (`start`) in slot 5 -> fails immediately (0 sleeps).
    fake_process(&context, 502, &["/usr/libexec/guesthouse/guesthouse-task", "start", "other"], &[], "");
    write_task(&context, Some(slot), &task_record("other", "start", 502)).unwrap();
    let err = launch(&context, "start", &machine("win"), &[], None).unwrap_err();
    assert_eq!(err.0, "Slot 5 has a task in progress.");
    assert_eq!(clock.sleeps(), 0);
    fs::remove_dir_all(context.processes.join("502")).unwrap();

    // 3. Another install's live daemon in slot 5 -> fails immediately (0 sleeps).
    put_other_install_holder(&context, 503, slot);
    let err = launch(&context, "start", &machine("win"), &[], None).unwrap_err();
    assert_eq!(err.0, "Slot 5 is taken by another user or install on this PC.");
    assert_eq!(clock.sleeps(), 0);
    fs::remove_dir_all(context.processes.join("503")).unwrap();

    // 4. Orphaned pre-memfd file with no daemon -> fails immediately (0 sleeps).
    let old_file = context.paths.shared_file("ram", slot);
    fs::write(&old_file, "").unwrap();
    let err = launch(&context, "start", &machine("win"), &[], None).unwrap_err();
    assert_eq!(err.0, "Slot 5 still has leftover memory from an earlier VM.");
    assert_eq!(clock.sleeps(), 0);
}

#[test]
fn default_slot_with_free_slots_never_blames_another_user_and_slot_taken_names_slot_zero() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);

    // Free slots must never be counted as "another user or install".
    assert_eq!(no_slot_reason(&context), None);
    assert_eq!(no_slot_text(&context), format!("All {SLOTS} slots are busy."));

    put_running_qemu(&context, 550, slots::first(), "/vm0.qcow2");
    assert_eq!(no_slot_reason(&context), None);
    assert_eq!(no_slot_text(&context), format!("All {SLOTS} slots are busy."));
    assert_eq!(slot_taken_text(&context, slots::first()), "Slot 0 already has a VM running.");
}

#[test]
fn launch_on_fixed_slot_waits_when_clean_up_for_same_machine_arrives_mid_wait() {
    let scratch = Scratch::new();
    let mut context = with_fake_task_program(&scratch);
    let slot = slots::number(5);
    context.slot = slot;
    put_own_daemon(&context, 560, slot);

    let hook_context = context.clone();
    let clock = Arc::new(HookClock::new(move |tick| match tick {
        // Desktop app launches clean_up tagged with the same machine ID while daemon is still exiting.
        1 => {
            fake_process(
                &hook_context,
                561,
                &["/usr/libexec/guesthouse/guesthouse-task", "clean_up", "win"],
                &[],
                "",
            );
            write_task(&hook_context, Some(slot), &task_record("win", "clean_up", 561)).unwrap();
        }
        // Daemon exits, clean_up is still finishing.
        2 => {
            let _ = fs::remove_dir_all(hook_context.processes.join("560"));
        }
        // clean_up finishes, slot 5 is now free.
        3 => {
            let _ = fs::remove_dir_all(hook_context.processes.join("561"));
        }
        _ => {}
    }));
    context.clock = clock.clone();

    let mut child = launch(&context, "start", &machine("win"), &[], None).unwrap();
    assert!(child.wait().unwrap().success());
    assert_eq!(clock.sleeps(), 3);
}

#[test]
fn launch_on_fixed_slot_names_the_slot_when_same_machine_clean_up_times_out() {
    let scratch = Scratch::new();
    let mut context = with_fake_task_program(&scratch);
    let slot = slots::number(5);
    context.slot = slot;
    put_own_daemon(&context, 562, slot);

    let hook_context = context.clone();
    let clock = Arc::new(HookClock::new(move |tick| {
        if tick == 1 {
            fake_process(
                &hook_context,
                563,
                &["/usr/libexec/guesthouse/guesthouse-task", "clean_up", "win"],
                &[],
                "",
            );
            write_task(&hook_context, Some(slot), &task_record("win", "clean_up", 563)).unwrap();
        }
    }));
    context.clock = clock;

    let err = launch(&context, "start", &machine("win"), &[], None).unwrap_err();
    assert_eq!(err.0, "Slot 5 has a task in progress.");
    assert!(context.clock.now() >= Duration::from_secs(8));
}

#[test]
fn launch_does_not_reuse_another_slots_finished_teardown_task_over_fixed_slot() {
    let scratch = Scratch::new();
    let mut context = with_fake_task_program(&scratch);
    let fixed = slots::number(5);
    let other = slots::number(2);
    context.slot = fixed;
    put_other_install_holder(&context, 564, fixed);
    fake_process(&context, 565, &["/usr/libexec/guesthouse/guesthouse-task", "clean_up", "win"], &[], "");
    write_task(&context, Some(other), &task_record("win", "clean_up", 565)).unwrap();

    let clean_up_dir = context.processes.join("565");
    let clock = Arc::new(HookClock::new(move |tick| {
        if tick == 1 {
            let _ = fs::remove_dir_all(&clean_up_dir);
        }
    }));
    context.clock = clock.clone();

    let err = launch(&context, "start", &machine("win"), &[], None).unwrap_err();
    assert_eq!(err.0, "Slot 5 is taken by another user or install on this PC.");
    assert_eq!(clock.sleeps(), 1);
}

#[test]
fn headless_start_waits_for_existing_clean_up_without_qemu_but_refuses_live_stop() {
    let scratch = Scratch::new();
    let mut context = with_fake_task_program(&scratch);
    let slot = slots::number(5);
    context.slot = slot;
    let mut vm = machine("win");
    vm.kind = Kind::Plain;
    fs::create_dir_all(vm.folder(&context)).unwrap();
    vm.save(&context).unwrap();

    // 1. clean_up is already running with QEMU gone -> CLI start reaches launch() and waits.
    fake_process(&context, 566, &["/usr/libexec/guesthouse/guesthouse-task", "clean_up", "win"], &[], "");
    write_task(&context, Some(slot), &task_record("win", "clean_up", 566)).unwrap();
    let clean_up_dir = context.processes.join("566");
    let clock = Arc::new(HookClock::new(move |tick| {
        if tick == 2 {
            let _ = fs::remove_dir_all(&clean_up_dir);
        }
    }));
    context.clock = clock.clone();
    let mut out = Vec::new();
    let args: Vec<String> = ["start", "win", "--no-wait"].into_iter().map(str::to_owned).collect();
    headless::run(&context, &args, &mut out).unwrap();
    assert!(String::from_utf8(out).unwrap().contains("Starting win."));
    assert_eq!(clock.sleeps(), 2);

    // 2. Stuck clean_up without QEMU -> times out with the slot message.
    fake_process(&context, 567, &["/usr/libexec/guesthouse/guesthouse-task", "clean_up", "win"], &[], "");
    write_task(&context, Some(slot), &task_record("win", "clean_up", 567)).unwrap();
    context.clock = Arc::new(Ticking::default());
    let mut out = Vec::new();
    let err = headless::run(&context, &args, &mut out).unwrap_err();
    assert_eq!(err.to_string(), "Slot 5 has a task in progress.");
    fs::remove_dir_all(context.processes.join("567")).unwrap();

    // 3. stop with QEMU still running -> rejected immediately as stopping (0 sleeps).
    put_running_qemu(&context, 568, slot, &vm.disk);
    fake_process(&context, 569, &["/usr/libexec/guesthouse/guesthouse-task", "stop", "win"], &[], "");
    write_task(&context, Some(slot), &task_record("win", "stop", 569)).unwrap();
    let clock = Arc::new(HookClock::new(|_| {}));
    context.clock = clock.clone();
    let mut out = Vec::new();
    let err = headless::run(&context, &args, &mut out).unwrap_err();
    assert_eq!(err.to_string(), "win is stopping.");
    assert_eq!(clock.sleeps(), 0);
}

#[test]
fn a_launch_no_longer_wanted_while_its_slot_clears_starts_nothing() {
    let scratch = Scratch::new();
    let mut context = with_fake_task_program(&scratch);
    let slot = slots::number(5);
    context.slot = slot;
    put_own_daemon(&context, 401, slot);

    let daemon_dir = context.processes.join("401");
    let wanted = Arc::new(AtomicBool::new(true));
    let still = wanted.clone();
    let clock = Arc::new(HookClock::new(move |tick| {
        if tick == 2 {
            wanted.store(false, Ordering::SeqCst);
            let _ = fs::remove_dir_all(&daemon_dir);
        }
    }));
    context.clock = clock.clone();

    let still = || still.load(Ordering::SeqCst);
    let error = launch_if(&context, "start", &machine("win"), &[], None, None, still).unwrap_err();
    assert_eq!(error.0, "It was no longer wanted once it could start.");
    assert_eq!(clock.sleeps(), 2);
    assert_eq!(
        read_task(&context, Some(slot)),
        TaskRecord::default(),
        "the slot was free, and nothing took it"
    );
}

/// The old note is in a lower slot, which counted first before.
#[test]
fn headless_start_waits_for_a_clean_up_beside_an_old_note_in_another_slot() {
    let scratch = Scratch::new();
    let mut context = with_fake_task_program(&scratch);
    let slot = slots::number(5);
    context.slot = slot;
    let mut vm = machine("win");
    vm.kind = Kind::Plain;
    fs::create_dir_all(vm.folder(&context)).unwrap();
    vm.save(&context).unwrap();
    write_task(
        &context,
        Some(slots::number(2)),
        &TaskRecord { error: "It broke.".to_owned(), ..task_record("win", "start", 0) },
    )
    .unwrap();
    fake_process(&context, 566, &["/usr/libexec/guesthouse/guesthouse-task", "clean_up", "win"], &[], "");
    write_task(&context, Some(slot), &task_record("win", "clean_up", 566)).unwrap();

    let clean_up_dir = context.processes.join("566");
    let clock = Arc::new(HookClock::new(move |tick| {
        if tick == 2 {
            let _ = fs::remove_dir_all(&clean_up_dir);
        }
    }));
    context.clock = clock.clone();
    let args: Vec<String> = ["start", "win", "--no-wait"].into_iter().map(str::to_owned).collect();
    headless::run(&context, &args, &mut Vec::new()).unwrap();
    assert_eq!(clock.sleeps(), 2);
    assert_eq!(read_task(&context, Some(slot)).action, "start", "in the slot that was named");
}

#[test]
fn no_slot_reason_sets_has_running_vm_only_when_shutting_our_vm_down_frees_a_slot() {
    let scratch = Scratch::new();
    let mut context = scratch_context(&scratch);

    // All 16 slots held only by our own tasks / leftover daemons (zero running VMs).
    for n in 0..SLOTS {
        put_own_daemon(&context, 580 + u32::from(n), slots::number(n));
    }
    assert_eq!(
        no_slot_reason(&context),
        Some(NoSlot { text: format!("All {SLOTS} slots are busy."), has_running_vm: false })
    );

    // Fixed slot 5 held by daemon while slot 4 runs a VM -> shutting slot 4 down does not free slot 5.
    fs::remove_dir_all(context.processes.join("584")).unwrap();
    put_running_qemu(&context, 596, slots::number(4), "/vm4.qcow2");
    context.slot = slots::number(5);
    assert_eq!(
        no_slot_reason(&context),
        Some(NoSlot {
            text: "Slot 5 is still cleaning up after the last VM.".to_owned(),
            has_running_vm: false,
        })
    );

    // Fixed slot 5 actually runs a VM -> shutting it down frees slot 5.
    fs::remove_dir_all(context.processes.join("585")).unwrap();
    put_running_qemu(&context, 597, slots::number(5), "/vm5.qcow2");
    assert_eq!(
        no_slot_reason(&context),
        Some(NoSlot { text: "Slot 5 already has a VM running.".to_owned(), has_running_vm: true })
    );
}

#[test]
fn running_vm_actions_never_wait_for_a_clearing_slot() {
    let scratch = Scratch::new();
    let mut context = with_fake_task_program(&scratch);
    let slot = slots::number(5);
    context.slot = slot;
    put_own_daemon(&context, 570, slot);

    for action in ["stop", "force", "pause", "continue", "resume", "force_restart"] {
        let clock = Arc::new(HookClock::new(|_| {}));
        context.clock = clock.clone();
        let err = launch(&context, action, &machine("win"), &[], None).unwrap_err();
        assert_eq!(err.0, "Slot 5 is still cleaning up after the last VM.", "action {action}");
        assert_eq!(clock.sleeps(), 0, "action {action} must not sleep");
    }
}

#[test]
fn launch_on_fixed_slot_gives_up_with_cleanup_message_if_daemon_stays_stuck() {
    let scratch = Scratch::new();
    let mut context = with_fake_task_program(&scratch);
    let slot = slots::number(5);
    context.slot = slot;
    context.clock = Arc::new(Ticking::default());
    put_own_daemon(&context, 601, slot);

    let err = launch(&context, "start", &machine("win"), &[], None).unwrap_err();
    assert_eq!(err.0, "Slot 5 is still cleaning up after the last VM.");
    assert!(context.clock.now() >= Duration::from_secs(8));
}

#[test]
fn launch_on_default_slot_waits_when_all_slots_are_full_and_one_is_clearing() {
    let scratch = Scratch::new();
    let mut context = with_fake_task_program(&scratch);
    for n in 0..(SLOTS - 1) {
        put_running_qemu(&context, 700 + u32::from(n), slots::number(n), &format!("/vm-{n}.qcow2"));
    }
    let last = slots::number(SLOTS - 1);
    put_own_daemon(&context, 799, last);

    let daemon_dir = context.processes.join("799");
    let clock = Arc::new(HookClock::new(move |tick| {
        if tick == 4 {
            let _ = fs::remove_dir_all(&daemon_dir);
        }
    }));
    context.clock = clock.clone();

    let mut child = launch(&context, "start", &machine("new-vm"), &[], None).unwrap();
    assert!(child.wait().unwrap().success());
    assert_eq!(clock.sleeps(), 4);
}

#[test]
fn start_checks_reports_the_fixed_slot_when_that_slot_already_runs_a_vm() {
    let scratch = Scratch::new();
    let mut context = scratch_context(&scratch);
    let slot = slots::number(5);
    context.slot = slot;
    put_running_qemu(&context, 801, slot, "/other.qcow2");

    let mut vm = machine("wanted");
    vm.disk = scratch.write("wanted.qcow2", "disk").display().to_string();
    vm.vars = scratch.write("wanted.vars", "vars").display().to_string();
    let problems = start_problems(&context, &vm).unwrap();
    assert!(
        problems.iter().any(|text| text == "Slot 5 already has a VM running."),
        "expected fixed-slot message, got {problems:?}"
    );
    assert!(
        !problems.iter().any(|text| text.contains("All 16 slots")),
        "must not claim all slots are taken: {problems:?}"
    );
}

#[test]
fn launch_waiting_for_clearing_slot_releases_launch_lock_for_other_slots() {
    let scratch = Scratch::new();
    let context = with_fake_task_program(&scratch);
    let slot5 = slots::number(5);
    put_own_daemon(&context, 901, slot5);

    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let daemon_dir = context.processes.join("901");
    let release_rx = std::sync::Mutex::new(release_rx);
    let released_in_time = Arc::new(AtomicBool::new(false));
    let released_flag = released_in_time.clone();
    let clock = Arc::new(HookClock::new(move |tick| {
        if tick == 1 {
            let _ = entered_tx.send(());
            if release_rx.lock().unwrap().recv_timeout(Duration::from_secs(5)).is_ok() {
                released_flag.store(true, Ordering::SeqCst);
            }
            let _ = fs::remove_dir_all(&daemon_dir);
        }
    }));

    let mut waiting_ctx = context.clone();
    waiting_ctx.slot = slot5;
    waiting_ctx.clock = clock;

    let mut other_ctx = context.clone();
    other_ctx.slot = slots::number(4);

    std::thread::scope(|scope| {
        let waiter = scope.spawn(|| launch(&waiting_ctx, "start", &machine("win"), &[], None));
        entered_rx.recv_timeout(Duration::from_secs(5)).expect("waiter reached sleep");
        // While slot 5 is sleeping between polls, slot 4 must acquire the launch lock and succeed.
        let other_result = launch(&other_ctx, "start", &machine("lin"), &[], None);
        let _ = release_tx.send(());
        let mut other = other_result.unwrap();
        assert!(other.wait().unwrap().success());
        let mut waited = waiter.join().unwrap().unwrap();
        assert!(waited.wait().unwrap().success());
    });
    assert!(released_in_time.load(Ordering::SeqCst), "other launch blocked until waiter timed out");
}
