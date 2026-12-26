use super::*;
use crate::process_stat::stand_in;
use crate::processes::stand_in::fake_process;
use crate::testing::{Scratch, scratch_context};
use guesthouse_daemon::gpu_note::write_note;
use guesthouse_daemon::slot::SLOTS;

fn machine() -> Machine {
    Machine::new("sample", "Sample", "/d", "/v")
}

/// A context whose tasks are real processes that run this script, and are looked for as such.
fn with_real_tasks(scratch: &Scratch, script: &str) -> Context {
    let mut context = scratch_context(scratch);
    context.processes = "/proc".into();
    context.paths.binaries = scratch.root().to_owned();
    scratch.program(TASK_PROGRAM, script);
    fs::create_dir_all(context.paths.log_file().parent().unwrap()).unwrap();
    context
}

#[test]
fn tasks_launched_at_the_same_moment_get_a_slot_each() {
    let scratch = Scratch::new();
    let context = with_real_tasks(&scratch, "#!/bin/sh\nwhile :; do sleep 0.1; done\n");
    let mut ids: Vec<String> = (0..SLOTS).map(|number| format!("machine-{number}")).collect();
    ids.sort();
    let together = std::sync::Barrier::new(ids.len());
    let start_one = |id: &String| {
        let machine = Machine::new(id, id, "/d", "/v");
        together.wait();
        launch(&context, "start", &machine, &[], None)
    };
    let start = &start_one;
    let launched: Vec<Result<Child>> = std::thread::scope(|scope| {
        let threads: Vec<_> = ids.iter().map(|id| scope.spawn(move || start(id))).collect();
        threads.into_iter().map(|thread| thread.join().unwrap()).collect()
    });
    let mut recorded: Vec<String> =
        slots::all().map(|slot| read_task(&context, Some(slot)).machine).collect();
    recorded.sort();
    let failures: Vec<String> =
        launched.iter().filter_map(|made| Some(made.as_ref().err()?.0.clone())).collect();
    for mut task in launched.into_iter().flatten() {
        let _ = task.kill();
        let _ = task.wait();
    }
    assert_eq!((recorded, failures), (ids, Vec::new()));
}

/// A task's name can't be seen at first, while the kernel is loading it. The tasks here go on as
/// `sleep`, so theirs is gone for good.
#[test]
fn a_task_has_its_slot_while_its_name_cannot_be_seen() {
    let scratch = Scratch::new();
    let context = with_real_tasks(&scratch, "#!/bin/sh\nexec sleep 60\n");
    let start = |id: &str| launch(&context, "start", &Machine::new(id, id, "/d", "/v"), &[], None);
    let mut ids: Vec<String> = (0..SLOTS).map(|number| format!("machine-{number}")).collect();
    ids.sort();
    let mut started = Vec::new();
    for id in &ids {
        let task = start(id).unwrap();
        let words = context.processes.join(task.id().to_string()).join("cmdline");
        let end = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while fs::read(&words).unwrap() != b"sleep\x0060\0" {
            assert!(std::time::Instant::now() < end, "the task did not go on as sleep");
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        started.push(task);
    }
    let recorded: Vec<String> = slots::all().map(|slot| read_task(&context, Some(slot)).machine).collect();
    let again: Vec<Option<String>> = ids.iter().map(|id| start(id).err().map(|why| why.0)).collect();
    for task in &mut started {
        let _ = task.kill();
        let _ = task.wait();
    }
    assert_eq!(recorded, ids);
    assert_eq!(again, vec![Some(STILL_BUSY.to_owned()); ids.len()], "one task at a time for a machine");
    assert_eq!(free_slot(&context), Some(slots::first()), "tasks that were killed hold no slot");
}

#[test]
fn a_task_that_ends_at_once_or_never_starts_holds_no_slot() {
    let scratch = Scratch::new();
    let mut context = with_real_tasks(&scratch, "#!/bin/sh\nexit 0\n");
    launch(&context, "start", &machine(), &[], None).unwrap().wait().unwrap();
    assert_eq!(free_slot(&context), Some(slots::first()));
    context.paths.binaries = scratch.root().join("none");
    launch(&context, "start", &machine(), &[], Some(slots::number(1))).unwrap_err();
    assert_eq!(read_task(&context, Some(slots::number(1))), TaskRecord::default());
    assert_eq!(slot_of(&context, &machine()), None);
}

/// The launch is as far as having started the task, and has not written its record yet.
#[test]
fn a_task_that_ends_at_once_has_the_last_word_on_itself() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let host = crate::vm_host::stand_in::RecordingHost::default();
    let launching = one_launch_at_a_time(&context).unwrap();
    std::thread::scope(|scope| {
        let task = scope.spawn(|| crate::actions::run_task(&context, &host, "start", "gone", &[]));
        std::thread::sleep(std::time::Duration::from_millis(200));
        assert!(!task_path(&context, None).exists(), "it waits");
        write_task(&context, None, &record("gone", 4242, "")).unwrap();
        drop(launching);
        task.join().unwrap().unwrap_err();
    });
    let said = read_task(&context, None);
    assert!(said.pid == 0 && !said.error.is_empty(), "{said:?}");
}

/// QEMU and the daemon may write anything in the run folder, so a record there is not the task's.
#[test]
fn a_task_record_in_the_run_folder_is_not_read() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    context.make_run_folder(None).unwrap();
    fake_process(&context, 4242, &["/p/guesthouse-task", "start", "sample"], &[], "");
    let in_run_folder = record("sample", 4242, "");
    fs::write(context.run_folder(None).join(TASK_FILE), serde_json::to_string(&in_run_folder).unwrap())
        .unwrap();
    let read = read_task(&context, None);
    assert_eq!(read.pid, 0);
    assert!(!task_alive(&context, &read));
}

fn record(machine: &str, pid: u32, error: &str) -> TaskRecord {
    TaskRecord {
        action: "start".into(),
        machine: machine.into(),
        pid,
        started: None,
        step: "x".into(),
        error: error.into(),
        failed: false,
    }
}

fn running_vm(context: &Context, vm: &Machine) {
    let qemu = context.paths.qemu.display().to_string();
    let monitor = format!("unix:{}/qmp.sock,server=on", context.run_folder(None).display());
    let disk = format!("file={},format=qcow2", vm.disk);
    fake_process(context, 40, &[&qemu, "-qmp", &monitor, &disk], &[], "");
}

#[test]
fn the_card_note_names_the_card_by_its_maker_and_still_says_so_when_the_card_is_gone() {
    use crate::linux::amd::stand_in::fake_render_node;
    let scratch = Scratch::new();
    let mut context = scratch_context(&scratch);
    context.drm_class = scratch.path("drm");
    const NAMES: &str = "1001  Other\n8086  Intel Corporation\n\t64a0  Lunar Lake [Intel Arc 140V]\n";
    context.pci_names = scratch.write("pci.ids", NAMES);
    fake_render_node(&scratch, 128, "0000:00:02.0", "0x8086", 0x64a0);
    assert_eq!(
        card_note(&context, GpuMaker::Intel, "0000:00:02.0"),
        "Runs on the Intel Arc 140V at 0000:00:02.0."
    );
    assert_eq!(
        card_note(&context, GpuMaker::Amd, "0000:00:02.0"),
        "Runs on the AMD card at 0000:00:02.0.",
        "an Intel card is not found as an AMD one"
    );
}

#[test]
fn a_vm_whose_gpu_has_stopped_says_so_on_its_row() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    context.make_run_folder(None).unwrap();
    let vm = machine();
    running_vm(&context, &vm);
    assert_eq!(status(&context, &vm).error, "");
    write_note(&context.run_folder(None), true).unwrap();
    let found = status(&context, &vm);
    assert_eq!(found.state, State::Running);
    assert!(found.error.contains("GPU has stopped"), "{found:?}");
    assert!(!found.failed);

    // A task failure on that running VM stays alongside the GPU-stopped note.
    let failed = TaskRecord { failed: true, ..record("sample", 0, "The recipe stopped.") };
    write_task(&context, None, &failed).unwrap();
    let found = status(&context, &vm);
    assert!(found.failed);
    assert!(
        found.error.contains("GPU has stopped") && found.error.contains("The recipe stopped."),
        "{found:?}"
    );
}

#[test]
fn a_persistent_flush_warning_keeps_a_succeeded_task_from_looking_failed() {
    use crate::vmm_control::{VMM_CONTROL_SOCKET, stand_in::MockVmmServer};
    use std::sync::atomic::Ordering;

    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    context.make_run_folder(None).unwrap();
    let vm = machine();
    let sock = context.run_folder(None).join(VMM_CONTROL_SOCKET);
    let server = MockVmmServer::start(sock.clone());
    server.failed_flush.store(true, Ordering::SeqCst);
    fake_process(
        &context,
        std::process::id(),
        &[
            "/bin/guesthouse-vmm",
            "--vmm-sock",
            &sock.display().to_string(),
            "--disk",
            &vm.disk,
            "--on-disk-full",
            "pause",
        ],
        &[],
        "",
    );

    let ok = record("sample", 0, "");
    write_task(&context, None, &ok).unwrap();
    let found = status(&context, &vm);
    assert_eq!(found.state, State::Running);
    assert!(!found.failed);
    assert!(found.error.contains("Earlier writes may be lost"), "{found:?}");

    let failed = TaskRecord { failed: true, ..record("sample", 0, "Step failed.") };
    write_task(&context, None, &failed).unwrap();
    let found = status(&context, &vm);
    assert!(found.failed);
    assert!(
        found.error.contains("Earlier writes may be lost") && found.error.contains("Step failed."),
        "{found:?}"
    );
}

#[test]
fn a_linux_guest_on_its_own_plain_screen_says_so_on_its_row() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    context.make_run_folder(None).unwrap();
    let vm = Machine { kind: crate::machine::Kind::Plain, linux_gpu: true, ..machine() };
    running_vm(&context, &vm);
    let serial = context.run_folder(None).join(guest_says::SERIAL_LOG);
    fs::write(&serial, "nvfwd-gpu on 615.78.08\nnvfwd-desktop gpu\n").unwrap();
    assert!(!status(&context, &vm).plain_desktop);
    fs::write(&serial, "nvfwd-gpu on 615.78.08\nnvfwd-desktop plain it never lit\n").unwrap();
    let found = status(&context, &vm);
    assert!(found.plain_desktop);
    assert!(found.guest_gpu.ends_with("plain screen: it never lit"), "{found:?}");
    assert!(!status(&context, &machine()).plain_desktop, "only a Linux machine's guest is heard");
}

#[test]
fn a_guest_on_an_amd_card_is_heard_and_a_failure_is_kept_for_its_next_start() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    context.make_run_folder(None).unwrap();
    let vm = Machine { kind: crate::machine::Kind::Linux, amd_gpu: "0000:7c:00.0".into(), ..machine() };
    fs::create_dir_all(vm.folder(&context)).unwrap();
    running_vm(&context, &vm);
    let serial = context.run_folder(None).join(guest_says::SERIAL_LOG);
    fs::write(&serial, "guesthouse-amd building 5 10\n").unwrap();
    let found = status(&context, &vm);
    assert!(found.plain_desktop && found.guest_gpu.contains("5 of 10"), "{found:?}");
    fs::write(&serial, "guesthouse-amd failed eglinfo found llvmpipe\n").unwrap();
    assert!(status(&context, &vm).guest_gpu.ends_with("uses Venus."));
    assert_eq!(amd_mode(&context, &vm), crate::linux::amd::AmdMode::Venus);
    fs::write(&serial, "").unwrap();
    assert!(status(&context, &vm).guest_gpu.ends_with("failed: eglinfo found llvmpipe"));
}

#[test]
fn a_vm_seen_running_stays_running_until_its_qemu_ends() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let vm = machine();
    running_vm(&context, &vm);
    let seen = status(&context, &vm);
    assert_eq!((seen.state, seen.slot), (State::Running, Some(0)));
    let before = seen.slot.zip(seen.qemu);
    fs::write(context.processes.join("40/cmdline"), "misread\0").unwrap();
    assert_eq!(status(&context, &vm).state, State::Off, "with nothing known, the words decide");
    let found = status_since(&context, &vm, before);
    assert_eq!((found.state, found.slot), (State::Running, Some(0)));
    stand_in::write_stat(&context, 40, 'Z', 40);
    assert_eq!(status_since(&context, &vm, before).state, State::Off);
}

#[test]
fn a_vm_whose_qemu_is_ending_is_off_at_the_first_look() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let vm = machine();
    running_vm(&context, &vm);
    let seen = status(&context, &vm);
    // QEMU gives its words back first, and can take a while over the VM's memory after that.
    fs::write(context.processes.join("40/cmdline"), "").unwrap();
    assert_eq!(status_since(&context, &vm, seen.slot.zip(seen.qemu)).state, State::Off);
}

#[test]
fn a_note_left_by_a_vm_that_has_gone_is_not_shown() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    context.make_run_folder(None).unwrap();
    write_note(&context.run_folder(None), true).unwrap();
    assert_eq!(status(&context, &machine()).error, "");
}

#[test]
fn a_task_is_working_until_it_clears_its_pid() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    context.make_run_folder(Some(slots::number(2))).unwrap();
    write_task(&context, Some(slots::number(2)), &record("sample", 79, "")).unwrap();
    assert!(still_working(&context, 79));
    assert!(!still_working(&context, 78));
    write_task(&context, Some(slots::number(2)), &record("sample", 0, "")).unwrap();
    assert!(!still_working(&context, 79), "done, whatever its process does after");
}

#[test]
fn a_window_with_a_slot_named_keeps_to_it() {
    let scratch = Scratch::new();
    let mut context = scratch_context(&scratch);
    assert_eq!(free_slot(&context).map(Slot::number), Some(0));
    context.slot = slots::number(3);
    assert_eq!(free_slot(&context).map(Slot::number), Some(3));
}

#[test]
fn a_finished_task_leaves_its_error_for_its_own_machine() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    assert_eq!(status(&context, &machine()).error, "");
    write_task(&context, None, &record("sample", 0, "It broke.")).unwrap();
    let found = status(&context, &machine());
    assert!(found.error == "It broke." && !found.busy);
    let other = Machine { id: "other".into(), ..machine() };
    assert_eq!(status(&context, &other).error, "", "an error belongs to its own machine");
}

#[test]
fn only_a_task_process_counts_as_a_task() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    fake_process(&context, 77, &["/bin/something"], &[], "");
    write_task(&context, None, &record("sample", 77, "")).unwrap();
    assert!(!status(&context, &machine()).busy);
}

#[test]
fn a_task_that_dies_without_a_word_does_not_look_finished() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    write_task(&context, None, &record("sample", (1 << 22) + 1, "")).unwrap();
    let found = status(&context, &machine());
    assert!(!found.busy && found.error.contains("before it finished"));
    write_task(&context, None, &record("sample", 0, "")).unwrap();
    assert_eq!(status(&context, &machine()).error, "", "one that finished said all it had to");
}

#[test]
fn a_task_still_being_loaded_has_not_died() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    write_task(&context, None, &record("sample", 79, "")).unwrap();
    for words in [&["/usr/bin/guesthouse"][..], &[""][..]] {
        fake_process(&context, 79, words, &[], "");
        fs::write(context.processes.join("79/stat"), "79 (a) b) R 1 79").unwrap();
        assert_eq!(status(&context, &machine()).error, "", "{words:?}");
    }
}

#[test]
fn a_task_is_known_by_when_it_started() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let task = TaskRecord { started: Some(500), ..record("sample", 79, "") };
    write_task(&context, None, &task).unwrap();
    fake_process(&context, 79, &[""], &[], "");
    stand_in::write_stat(&context, 79, 'R', 500);
    assert!(status(&context, &machine()).busy, "it has no name yet");
    assert_eq!(slot_of(&context, &machine()), Some(slots::first()));
    assert_eq!(free_slot(&context), Some(slots::number(1)));
    stand_in::write_stat(&context, 79, 'Z', 500);
    assert_eq!(free_slot(&context), Some(slots::first()), "it has ended");
    fake_process(&context, 79, &["guesthouse-task", "start", "other"], &[], "");
    stand_in::write_stat(&context, 79, 'S', 600);
    let found = status(&context, &machine());
    assert!(!found.busy, "a later task got the same pid");
    assert_eq!(found.error, TASK_DIED);
    assert_eq!(free_slot(&context), Some(slots::first()));
}

#[test]
fn a_task_killed_and_not_yet_collected_has_died() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    write_task(&context, None, &record("sample", 79, "")).unwrap();
    fake_process(&context, 79, &[""], &[], "");
    fs::write(context.processes.join("79/stat"), "79 (guesthouse-task) Z 1 79").unwrap();
    assert_eq!(status(&context, &machine()).error, TASK_DIED);
}

#[test]
fn a_task_that_finishes_just_after_its_record_is_read_has_not_died() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let read_while_running = record("sample", (1 << 22) + 1, "");
    write_task(&context, None, &record("sample", 0, "")).unwrap();
    assert!(!task_died(&context, 0, &read_while_running));
}

#[test]
fn a_live_task_says_what_it_is_doing() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    fake_process(&context, 78, &["/usr/libexec/guesthouse/guesthouse-task", "install", "sample"], &[], "");
    let install = TaskRecord { action: "install".into(), ..record("sample", 78, "") };
    write_task(&context, Some(slots::number(1)), &install).unwrap();
    let found = status(&context, &machine());
    assert_eq!((found.state, found.busy, found.slot), (State::Installing, true, Some(1)));
    assert_eq!(found.step, "x");
    assert!(found.sets_screen, "an install ends with a start");
    assert_eq!(slot_of(&context, &machine()), Some(slots::number(1)));
}

#[test]
fn a_task_says_whether_it_sets_the_screen() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    fake_process(&context, 78, &["/usr/libexec/guesthouse/guesthouse-task", "x", "sample"], &[], "");
    for (action, sets) in
        [("start", true), ("after_reboot", true), ("apply_display", true), ("resume", false)]
    {
        let task = TaskRecord { action: action.into(), ..record("sample", 78, "") };
        write_task(&context, None, &task).unwrap();
        let found = status(&context, &machine());
        assert_eq!((found.busy, found.sets_screen), (true, sets), "{action}");
    }
    write_task(&context, None, &record("sample", 0, "")).unwrap();
    assert!(!status(&context, &machine()).sets_screen, "a finished task sets nothing");
}

#[test]
fn a_running_machine_is_found_in_its_slot() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let qemu = context.paths.qemu.display().to_string();
    let socket = format!("unix:{}/qmp.sock,server=on", context.paths.run_folder(slots::number(1)).display());
    fake_process(&context, 90, &[&qemu, "-qmp", &socket, "-drive", "file=/d,format=qcow2"], &[], "");
    assert_eq!(slot_of(&context, &machine()), Some(slots::number(1)));
    let found = status(&context, &machine());
    assert_eq!((found.state, found.slot), (State::Running, Some(1)));
    assert_eq!(free_slot(&context), Some(slots::first()), "the lowest one that is free");
}

#[test]
fn a_slot_held_by_another_vm_is_not_free() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    assert_eq!(free_slot(&context), Some(slots::first()));
    let memory = context.paths.shared_file("ram", slots::first());
    fs::write(&memory, "").unwrap();
    fake_process(&context, 201, &["/other/guesthouse-daemon", "/other"], &[], &memory.display().to_string());
    assert_eq!(free_slot(&context), Some(slots::number(1)));
}

#[test]
fn a_busy_slot_refuses_a_second_task() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    fake_process(&context, 79, &["guesthouse-task", "start", "sample"], &[], "");
    write_task(&context, None, &record("sample", 79, "")).unwrap();
    let error = launch(&context, "start", &machine(), &[], Some(slots::first())).unwrap_err();
    assert_eq!(error.0, STILL_BUSY);
}

#[test]
fn launch_returns_only_once_the_task_is_visible_or_has_ended() {
    let scratch = Scratch::new();
    let mut context = scratch_context(&scratch);
    context.processes = "/proc".into();
    context.paths.binaries = scratch.root().to_owned();
    scratch.program(TASK_PROGRAM, "#!/bin/sh\nwhile :; do sleep 0.1; done\n");
    fs::create_dir_all(context.paths.log_file().parent().unwrap()).unwrap();
    let vm = machine();
    for attempt in 0..50 {
        let mut child = launch(&context, "start", &vm, &[], Some(slots::first())).unwrap();
        let written = read_task(&context, Some(slots::first()));
        let alive = task_alive(&context, &written);
        let _ = child.kill();
        let _ = child.wait();
        assert!(
            alive,
            "attempt {attempt}: launch returned before /proc/{}/cmdline named {TASK_PROGRAM}",
            written.pid
        );
    }

    scratch.program(TASK_PROGRAM, "#!/bin/sh\nexit 0\n");
    let started = std::time::Instant::now();
    let mut quick = launch(&context, "start", &vm, &[], Some(slots::first())).unwrap();
    let took = started.elapsed();
    let _ = quick.wait();
    assert!(took < Duration::from_secs(1), "a task that exited at once stalled for {took:?}");
}

#[test]
fn launch_wait_stops_when_visible_when_ended_or_at_the_deadline() {
    use crate::clock::Clock;
    use crate::clock::stand_in::Ticking;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct AfterSleeps {
        ticks: Ticking,
        sleeps: AtomicUsize,
        trigger_at: usize,
        action: Box<dyn Fn() + Send + Sync>,
    }

    impl Clock for AfterSleeps {
        fn now(&self) -> Duration {
            self.ticks.now()
        }

        fn sleep(&self, time: Duration) {
            self.ticks.sleep(time);
            if self.sleeps.fetch_add(1, Ordering::Relaxed) + 1 == self.trigger_at {
                (self.action)();
            }
        }
    }

    let rec = record("sample", 79, "");

    // 1. Waits until `/proc/79/cmdline` carries the task's name.
    let scratch = Scratch::new();
    let mut context = scratch_context(&scratch);
    fake_process(&context, 79, &[""], &[], "");
    stand_in::write_stat(&context, 79, 'R', 79);
    let cmdline = context.processes.join("79/cmdline");
    let clock = Arc::new(AfterSleeps {
        ticks: Ticking::default(),
        sleeps: AtomicUsize::new(0),
        trigger_at: 3,
        action: Box::new(move || {
            fs::write(&cmdline, format!("/bin/{TASK_PROGRAM}\0start\0sample\0")).unwrap();
        }),
    });
    context.clock = clock.clone();
    wait_until_visible(&context, &rec);
    assert_eq!(clock.sleeps.load(Ordering::Relaxed), 3);
    assert!(task_alive(&context, &rec));

    // 2. Stops early when the process ends without ever showing the task's name.
    let scratch = Scratch::new();
    let mut context = scratch_context(&scratch);
    fake_process(&context, 79, &[""], &[], "");
    stand_in::write_stat(&context, 79, 'R', 79);
    let stat = context.processes.join("79/stat");
    let clock = Arc::new(AfterSleeps {
        ticks: Ticking::default(),
        sleeps: AtomicUsize::new(0),
        trigger_at: 2,
        action: Box::new(move || {
            fs::write(&stat, "79 (sh) Z 1 79 79 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 79 1 2").unwrap();
        }),
    });
    context.clock = clock.clone();
    wait_until_visible(&context, &rec);
    assert_eq!(clock.sleeps.load(Ordering::Relaxed), 2);
    assert!(task_ended(&context, &rec));

    // 3. Gives up at the deadline if the process stays alive with an unrelated cmdline.
    let scratch = Scratch::new();
    let mut context = scratch_context(&scratch);
    fake_process(&context, 79, &[""], &[], "");
    stand_in::write_stat(&context, 79, 'R', 79);
    let clock = Arc::new(Ticking::default());
    context.clock = clock.clone();
    wait_until_visible(&context, &rec);
    assert_eq!(clock.now(), LAUNCH_VISIBLE_WAIT);
}

/// Writes how a task of the sample machine ended in this slot, `ago` seconds before now.
fn ended(context: &Context, slot: u8, error: &str, ago: u64) {
    let slot = Some(slots::number(slot));
    let record = TaskRecord { failed: !error.is_empty(), ..record("sample", 0, error) };
    write_task(context, slot, &record).unwrap();
    let at = std::time::SystemTime::now() - Duration::from_secs(ago);
    fs::File::options().write(true).open(task_path(context, slot)).unwrap().set_modified(at).unwrap();
}

#[test]
fn a_machine_that_is_off_says_how_its_last_task_ended_whichever_slot_that_had() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    ended(&context, 0, "", 100);
    ended(&context, 1, "It did not end.", 50);
    let found = status(&context, &machine());
    assert_eq!((found.error.as_str(), found.failed), ("It did not end.", true));
    ended(&context, 0, "", 10);
    let found = status(&context, &machine());
    assert_eq!((found.error.as_str(), found.failed), ("", false));
}

/// A snapshot is taken in one slot while what a shutdown left still has the other.
#[test]
fn whoever_asks_after_a_slot_hears_of_its_failure_while_another_task_is_at_work() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    ended(&context, 1, "It did not end.", 50);
    fake_process(&context, 4242, &["/p/guesthouse-task", "take_snapshot", "sample"], &[], "");
    let working = TaskRecord { action: "take_snapshot".into(), ..record("sample", 4242, "") };
    write_task(&context, Some(slots::number(0)), &working).unwrap();
    let found = status_after(&context, &machine(), slots::number(1));
    assert_eq!((found.error.as_str(), found.failed, found.busy), ("It did not end.", true, true));
    assert!(!status(&context, &machine()).failed, "what is at work now has not failed");
}

/// The log is on a drive that takes its time, and by then the task is no longer wanted.
#[test]
fn what_a_task_is_for_is_asked_again_right_before_it_starts() {
    let scratch = Scratch::new();
    let started = scratch.path("started");
    let context = with_real_tasks(&scratch, &format!("#!/bin/sh\necho x >> {}\n", started.display()));
    let looks = std::cell::Cell::new(0);
    let once = || looks.replace(looks.get() + 1) == 0;
    let refused = launch_if(&context, "pause", &machine(), &[], None, None, once).unwrap_err();
    assert_eq!((refused.0.as_str(), looks.get()), (TOO_LATE, 2));
    assert!(!started.exists());
    assert_eq!(read_task(&context, Some(slots::first())), TaskRecord::default(), "it holds no slot");
    let (_, mut task) = launch_if(&context, "pause", &machine(), &[], None, None, || true).unwrap();
    task.wait().unwrap();
    assert!(started.exists());
}
