//! A machine that starts from a drive of this PC, with pretend programs and a pretend drive. That the
//! kernel holds a real one takes root and a drive to spare: `drive_tests.rs` has that for the drives
//! beside a disk, which are opened the same way.

use super::*;
use crate::agent::stand_in::ScriptedAgent;
use crate::clock::Clock;
use crate::host_drives::system_drive::tests::{DRIVE, pc_with_windows};
use crate::monitor::{Command as Qmp, stand_in::RecordingMonitor};
use crate::processes::stand_in::fake_process;
use crate::slots;
use crate::system_drive::use_drive;
use crate::testing::Scratch;
use crate::vm_args::Boot;
use std::fs;
use std::process::{Child, Command};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

const TEN_MINUTES: Duration = Duration::from_secs(600);

/// Time that only moves when something sleeps.
#[derive(Default)]
struct SleepClock(AtomicU64);

impl Clock for SleepClock {
    fn now(&self) -> Duration {
        Duration::from_millis(self.0.load(Ordering::Relaxed))
    }

    fn sleep(&self, time: Duration) {
        self.0.fetch_add(time.as_millis() as u64, Ordering::Relaxed);
    }
}

fn on_a_drive(context: &Context) -> Machine {
    let mut machine = Machine { start_without_jail: true, ..Machine::new("win", "Win", "/d.qcow2", "/v") };
    machine.save(context).unwrap();
    use_drive(context, &mut machine, DRIVE).unwrap();
    machine
}

/// Programs that only leave a mark that they ran.
fn marking_programs(scratch: &Scratch, context: &mut Context) -> std::path::PathBuf {
    let marker = scratch.path("ran");
    let program = format!("#!/bin/sh\ntouch {}\n", marker.display());
    context.paths.binaries = scratch.path("bin");
    scratch.program("bin/guesthouse-daemon", &program);
    context.paths.qemu = scratch.program("not-qemu", &program);
    marker
}

#[test]
fn nothing_starts_without_the_drive_in_hand() {
    let scratch = Scratch::new();
    let mut context = pc_with_windows(&scratch);
    let marker = marking_programs(&scratch, &mut context);
    let machine = on_a_drive(&context);
    let plan = VmPlan::new(&context, &machine, Boot::Gpu, slots::first(), 0);
    let host = LocalHost::new(&context);
    // The pretend drive is a file, which is as far as a test without a real one gets.
    assert_eq!(host.start(&plan, &machine).unwrap_err().0, format!("{DRIVE} is not a drive."));
    // The PC mounted it since the plan was made.
    scratch.write("mountinfo", "22 1 259:72 / /mnt/win rw - ntfs3 /dev/nvme7n1p2 rw\n");
    assert!(host.start(&plan, &machine).unwrap_err().0.contains("is mounted at /mnt/win"));
    scratch.write("mountinfo", "");
    // Its sectors aren't what the line says.
    scratch.write("block/nvme7n1/queue/logical_block_size", "4096\n");
    assert!(host.start(&plan, &machine).unwrap_err().0.contains("not the one that was looked at"));
    assert!(!marker.exists(), "neither the daemon nor QEMU may start");
}

#[test]
fn the_image_never_starts_in_place_of_the_drive() {
    let scratch = Scratch::new();
    let mut context = pc_with_windows(&scratch);
    let marker = marking_programs(&scratch, &mut context);
    let machine = on_a_drive(&context);
    let image = Machine { system_drive: None, ..machine.clone() };
    let of_image = VmPlan::new(&context, &image, Boot::Gpu, slots::first(), 0);
    let host = LocalHost::new(&context);
    assert!(host.start(&of_image, &machine).unwrap_err().0.contains("this start was not made for one"));
    let of_drive = VmPlan::new(&context, &machine, Boot::Gpu, slots::first(), 0);
    assert!(host.start(&of_drive, &image).is_err(), "nor the drive in place of the image");
    assert!(!marker.exists());
}

/// A process of this test's as the slot's QEMU, which never ends by itself.
fn stuck_qemu(context: &Context) -> Child {
    let qemu = Command::new("sleep").arg("60").spawn().unwrap();
    let socket = format!("unix:{}/qmp.sock,server=on", context.run_folder(None).display());
    let program = context.paths.qemu.display().to_string();
    fake_process(context, qemu.id(), &[&program, "-qmp", &socket], &[], "");
    qemu
}

fn stopped_after(answer: &str) -> (Duration, Vec<Qmp>, String) {
    let scratch = Scratch::new();
    let mut context = pc_with_windows(&scratch);
    let machine = on_a_drive(&context);
    let agent = Arc::new(ScriptedAgent::answering(&[answer]));
    let monitor = Arc::new(RecordingMonitor::default());
    let clock = Arc::new(SleepClock::default());
    (context.agent, context.monitor, context.clock) = (agent.clone(), monitor.clone(), clock.clone());
    fs::create_dir_all(context.run_folder(None)).unwrap();
    let mut qemu = stuck_qemu(&context);
    let stopped = LocalHost::new(&context).stop(&machine, 30);
    let _ = qemu.kill();
    let _ = qemu.wait();
    // Its folder in the pretend /proc stays, so even the end of its process isn't seen.
    assert!(stopped.is_err());
    let asked = agent.requests.lock().unwrap()[0].2.clone();
    (clock.now(), monitor.asked(), asked)
}

#[test]
fn windows_on_a_drive_has_ten_minutes_to_shut_down_whole_whatever_the_caller_gives_it() {
    let (waited, monitor, script) = stopped_after("shutting down\r\n");
    assert!(waited >= TEN_MINUTES, "{waited:?}");
    assert!(script.contains("shutdown.exe /s /f /t 0") && !script.contains("hybrid"), "{script}");
    assert!(!monitor.contains(&Qmp::bare("system_powerdown")), "the agent took it");
}

#[test]
fn a_silent_agent_gets_the_power_button_and_the_same_time() {
    let (waited, monitor, _) = stopped_after("");
    assert!(waited >= TEN_MINUTES, "{waited:?}");
    assert!(monitor.contains(&Qmp::bare("system_powerdown")));
}
