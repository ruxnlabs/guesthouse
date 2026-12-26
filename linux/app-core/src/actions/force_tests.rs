// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Force Off cleanup of native helpers during a native start, scoped to the slot being stopped.

use super::super::tests::{machine, plain_task_context};
use super::force;
use crate::actions::Task;
use crate::clock::Clock;
use crate::context::Context;
use crate::machine::{Kind, Machine};
use crate::native_vmm::{
    BUS_AUDIO_PID_FILE, BUS_FS_PID_FILE, BUS_NET_PID_FILE, BUS_SWTPM_PID_FILE, BUS_USB_PID_FILE,
    VIRGL_PID_FILE,
};
use crate::processes::stand_in::fake_process;
use crate::slots;
use crate::testing::Scratch;
use crate::vm_args::{Boot, VmPlan};
use crate::vm_host::LocalHost;
use crate::vm_host::stand_in::RecordingHost;
use crate::vmm_backend::{NativeVmmBinaries, VmmBackend};
use guesthouse_daemon::slot::Slot;
use guesthouse_jail::launch::start_time;
use std::fs;
use std::process::{Child, Command};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

const WAIT_LIMIT: Duration = Duration::from_secs(2);

#[derive(Default)]
struct FastClock(AtomicU64);

impl Clock for FastClock {
    fn now(&self) -> Duration {
        Duration::from_millis(self.0.load(Ordering::Relaxed))
    }

    fn sleep(&self, time: Duration) {
        self.0.fetch_add(time.as_millis() as u64, Ordering::Relaxed);
        thread::sleep(Duration::from_millis(1));
    }
}

fn note_running_helper(context: &Context, slot: Slot, note_name: &str) -> Child {
    let child = Command::new("sleep").arg("60").spawn().unwrap();
    let stat = fs::read_to_string(format!("/proc/{}/stat", child.id())).unwrap();
    let started = start_time(&stat).unwrap();
    let notes = context.paths.notes_folder(slot);
    fs::create_dir_all(&notes).unwrap();
    fs::write(notes.join(note_name), format!("{} {started}\n", child.id())).unwrap();
    child
}

fn exited_soon(child: &mut Child) -> bool {
    let end = Instant::now() + WAIT_LIMIT;
    while Instant::now() < end {
        if child.try_wait().unwrap().is_some() {
            return true;
        }
        thread::sleep(Duration::from_millis(10));
    }
    false
}

fn clean_children(children: &mut [Child]) {
    for child in children {
        let _ = child.kill();
        let _ = child.wait();
    }
}

#[test]
fn force_off_ends_all_native_helpers_in_its_slot_and_leaves_other_slots_alone() {
    let scratch = Scratch::new();
    let mut context = plain_task_context(&scratch);
    context.processes = "/proc".into();
    context.clock = Arc::new(FastClock::default());
    context.make_run_folder(Some(slots::first())).unwrap();
    context.make_run_folder(Some(slots::number(1))).unwrap();

    let helper_notes = [
        BUS_NET_PID_FILE,
        BUS_SWTPM_PID_FILE,
        VIRGL_PID_FILE,
        BUS_AUDIO_PID_FILE,
        BUS_USB_PID_FILE,
        BUS_FS_PID_FILE,
    ];
    let mut slot0: Vec<Child> =
        helper_notes.iter().map(|name| note_running_helper(&context, slots::first(), name)).collect();
    let mut slot1: Vec<Child> =
        helper_notes.iter().map(|name| note_running_helper(&context, slots::number(1), name)).collect();

    let vm = Machine { kind: Kind::Linux, ..machine(&context) };
    let host = RecordingHost::default();
    let mut task = Task::new(&context, &host, "force", vm);
    force(&mut task, None).unwrap();

    let slot0_ended: Vec<bool> = slot0.iter_mut().map(exited_soon).collect();
    thread::sleep(Duration::from_millis(50));
    let slot1_alive: Vec<bool> = slot1.iter_mut().map(|c| c.try_wait().unwrap().is_none()).collect();

    clean_children(&mut slot0);
    clean_children(&mut slot1);

    for (name, ended) in helper_notes.iter().zip(slot0_ended) {
        assert!(ended, "force off left slot 0 helper {name} running");
        assert!(
            !context.paths.notes_folder(slots::first()).join(name).exists(),
            "stale slot 0 note {name} should be removed"
        );
    }
    for (name, alive) in helper_notes.iter().zip(slot1_alive) {
        assert!(alive, "force off in slot 0 ended slot 1 helper {name}");
        assert!(
            context.paths.notes_folder(slots::number(1)).join(name).exists(),
            "slot 1 note {name} must stay untouched"
        );
    }
}

#[test]
fn force_off_ends_the_share_server_for_its_slot_only() {
    let scratch = Scratch::new();
    let mut context = plain_task_context(&scratch);
    context.clock = Arc::new(FastClock::default());
    context.make_run_folder(Some(slots::first())).unwrap();
    context.make_run_folder(Some(slots::number(1))).unwrap();

    let mut share0 = Command::new("sleep").arg("60").spawn().unwrap();
    let mut share1 = Command::new("sleep").arg("60").spawn().unwrap();

    let sock0 = context.paths.run_folder(slots::first()).join("share.sock").display().to_string();
    let sock1 = context.paths.run_folder(slots::number(1)).join("share.sock").display().to_string();
    fake_process(
        &context,
        share0.id(),
        &["/usr/libexec/guesthouse/guesthouse-share", "--serve", &sock0, "99999"],
        &[],
        "",
    );
    fake_process(
        &context,
        share1.id(),
        &["/usr/libexec/guesthouse/guesthouse-share", "--serve", &sock1, "99999"],
        &[],
        "",
    );

    let vm = Machine { kind: Kind::Plain, ..machine(&context) };
    let host = RecordingHost::default();
    let mut task = Task::new(&context, &host, "force", vm);
    force(&mut task, None).unwrap();

    let share0_ended = exited_soon(&mut share0);
    thread::sleep(Duration::from_millis(50));
    let share1_alive = share1.try_wait().unwrap().is_none();

    clean_children(&mut [share0, share1]);

    assert!(share0_ended, "force off must end guesthouse-share serving slot 0");
    assert!(share1_alive, "force off in slot 0 must leave slot 1's guesthouse-share running");
}

#[test]
fn force_off_during_native_start_ends_helpers_still_waiting_for_their_socket() {
    let scratch = Scratch::new();
    let mut context = plain_task_context(&scratch);
    context.processes = "/proc".into();
    context.clock = Arc::new(crate::clock::RealClock::default());
    context.make_run_folder(None).unwrap();

    let helper_pid_file = scratch.path("slow-helper.pid");
    let helper_script = format!("#!/bin/sh\necho $$ > {}\nexec sleep 60\n", helper_pid_file.display());
    let helper_bin = scratch.program("bin/guesthouse-bus-helper", &helper_script);
    let vmm_bin = scratch.program("bin/guesthouse-vmm", "#!/bin/sh\nexit 1\n");

    let disk = scratch.write("disk.raw", vec![0u8; 64]);
    let vars = scratch.write("vars.fd", vec![0u8; 64]);
    let code = scratch.write("code.fd", vec![0u8; 64]);
    let vm = Machine {
        kind: Kind::Plain,
        vmm_backend: VmmBackend::Native,
        sound: false,
        ..Machine::new("plain-native", "Plain Native", disk.to_str().unwrap(), vars.to_str().unwrap())
    };
    vm.save(&context).unwrap();
    let mut plan = VmPlan::new(&context, &vm, Boot::Plain { iso: String::new() }, slots::first(), 0);
    plan.firmware.code = code;

    let bins = NativeVmmBinaries {
        vmm: vmm_bin,
        bus_helper: Some(helper_bin),
        nvfwd_worker: None,
        virgl_worker: None,
    };

    let start_context = context.clone();
    let start_vm = vm.clone();
    let start_thread = thread::spawn(move || {
        LocalHost::new(&start_context).start_with_resolution(&plan, &start_vm, None, Some(bins))
    });

    // Wait until the helper has started, while it still has not created its socket.
    let wait_end = Instant::now() + WAIT_LIMIT;
    let helper_pid: u32 = loop {
        if let Ok(text) = fs::read_to_string(&helper_pid_file)
            && let Ok(pid) = text.trim().parse::<u32>()
        {
            break pid;
        }
        assert!(Instant::now() < wait_end, "slow helper never started");
        thread::sleep(Duration::from_millis(10));
    };

    let host = RecordingHost::default();
    let mut task = Task::new(&context, &host, "force", vm);
    force(&mut task, None).unwrap();

    // Wait briefly so a killed helper has time to exit; if force off missed it, kill it so start_thread finishes.
    let mut ended = false;
    let check_end = Instant::now() + Duration::from_millis(500);
    while Instant::now() < check_end {
        if crate::process_stat::has_ended(crate::process_stat::read(&context, helper_pid).as_deref()) {
            ended = true;
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    if !ended {
        let _ = Command::new("kill").args(["-KILL", &helper_pid.to_string()]).status();
    }
    let started = start_thread.join().unwrap();
    assert!(started.is_err());
    assert!(ended, "force off must end a helper even before it creates its socket");
}
