// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Early per-slot cleanup before startup checks so leftover helpers from an interrupted start do
//! not hold forwarded ports or block the next start on the same slot.

use super::Task;
use crate::context::Context;
use crate::failure::Result;
use std::time::Duration;

/// Bounded wait at start so a dying VM wrapper or exiting VMM from an immediately preceding install
/// or restart finishes releasing the slot before leftover helpers and ports are checked. A slot held
/// by another live VM waits up to this cap before the start check refuses it as busy.
const START_SLOT_CLEAR_WAIT: Duration = Duration::from_secs(2);

/// Cleans up interrupted state and verified leftover helpers for `task`'s slot before room, port,
/// and start checks run.
pub(super) fn prepare_start(task: &Task) -> Result<()> {
    let _ = crate::processes::wait_slot_clear(task.context, None, START_SLOT_CLEAR_WAIT);
    crate::qcow2::close_leftovers(task.context, &task.machine)?;
    super::clear_interrupted_setup(task.context, &task.machine)?;
    clear_leftover_helpers(task.context);
    Ok(())
}

/// Terminates only verified leftover companion helpers in this slot when no live VM (of any
/// install) uses the run folder and no other VM holds this slot's shared memory.
pub(super) fn clear_leftover_helpers(context: &Context) {
    if !crate::processes::has_leftover_helpers(context, None) {
        return;
    }
    if !context.second_instance() && crate::processes::memory_taken(context, None) {
        return;
    }
    crate::vm_host::end_helpers(context);
}

/// Once a VM has ended, its logs are copied where a reboot leaves them. A run that ended unseen is
/// kept at the next start in its slot instead.
pub(super) fn keep_ended_run(context: &Context, action: &str) {
    let ending = matches!(action, "stop" | "force" | "clean_up");
    if ending
        && crate::processes::qemu_pid(context, None).is_none()
        && let Err(error) = crate::kept_logs::keep_run(context, &context.run_folder(None))
    {
        let _ =
            crate::log::write_log(context, &format!("{action}: the run's logs could not be kept: {error}"));
    }
}

#[cfg(test)]
mod tests {
    use crate::actions::run_task;
    use crate::actions::tests::plain_task_context;
    use crate::machine::{Kind, Machine};
    use crate::native_vmm::BUS_NET_PID_FILE;
    use crate::network::{Forward, Protocol};
    use crate::start_checks::start_problems;
    use crate::testing::Scratch;
    use crate::vm_host::stand_in::RecordingHost;
    use crate::vmm_backend::VmmBackend;
    use guesthouse_jail::launch::start_time;
    use std::fs;
    use std::net::TcpListener;
    use std::os::fd::OwnedFd;
    use std::os::unix::process::CommandExt;
    use std::process::{Child, Command, Stdio};
    use std::thread;
    use std::time::{Duration, Instant};

    fn proc_started(pid: u32) -> u64 {
        let stat = fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
        start_time(&stat).unwrap()
    }

    fn spawn_holding_port() -> (Child, u16) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let child = Command::new("sleep")
            .arg("30")
            .stdin(Stdio::from(OwnedFd::from(listener)))
            .process_group(0)
            .spawn()
            .unwrap();
        (child, port)
    }

    fn kill_and_reap(child: &mut Child) {
        let _ = child.kill();
        let _ = child.wait();
    }

    fn wait_exited(child: &mut Child) -> bool {
        let end = Instant::now() + Duration::from_secs(2);
        while Instant::now() < end {
            if child.try_wait().unwrap().is_some() {
                return true;
            }
            thread::sleep(Duration::from_millis(10));
        }
        false
    }

    #[test]
    fn start_clears_leftover_helper_holding_forwarded_port_for_qemu_and_native() {
        for backend in [VmmBackend::Qemu, VmmBackend::Native] {
            let scratch = Scratch::new();
            let mut context = plain_task_context(&scratch);
            context.processes = "/proc".into();
            context.memory_holders = "/proc".into();
            context.make_run_folder(None).unwrap();

            let (mut helper, port) = spawn_holding_port();
            let notes = context.notes_folder(None);
            fs::create_dir_all(&notes).unwrap();
            let note_path = notes.join(BUS_NET_PID_FILE);
            fs::write(&note_path, format!("{} {}\n", helper.id(), proc_started(helper.id()))).unwrap();

            let disk = scratch.write("p.raw", "").display().to_string();
            let vars = scratch.write("p.fd", "").display().to_string();
            let vm = Machine {
                kind: Kind::Plain,
                vmm_backend: backend,
                cores: 1,
                ram_gib: 1,
                forwards: vec![Forward { protocol: Protocol::Tcp, host: u32::from(port), guest: 22 }],
                ..Machine::new("port-vm", "Port VM", &disk, &vars)
            };
            vm.save(&context).unwrap();

            let before = start_problems(&context, &vm).unwrap();
            assert!(
                before.iter().any(|p| p.contains("is in use by another program")),
                "{backend:?}: port should be busy before start: {before:?}"
            );

            let host = RecordingHost::default();
            let result = run_task(&context, &host, "start", &vm.id, &[]);
            let ended = wait_exited(&mut helper);
            kill_and_reap(&mut helper);

            assert_eq!(result, Ok(()), "{backend:?}: start must clear leftover helper before port check");
            assert!(ended, "{backend:?}: leftover helper holding port must be terminated");
            assert!(!note_path.exists(), "{backend:?}: stale helper note should be removed");
            assert!(
                host.said().iter().any(|call| call == "start plain"),
                "{backend:?}: start should reach host.start()"
            );
        }
    }

    #[test]
    fn start_does_not_kill_unrelated_program_or_other_install_vm_helper_holding_port() {
        // Case A: unrelated program (not a verified slot helper) holding the forwarded port.
        let scratch = Scratch::new();
        let mut context = plain_task_context(&scratch);
        context.clock = std::sync::Arc::new(crate::clock::RealClock::default());
        context.processes = "/proc".into();
        context.memory_holders = "/proc".into();
        context.make_run_folder(None).unwrap();

        let (mut unrelated, port) = spawn_holding_port();
        let disk = scratch.write("a.raw", "").display().to_string();
        let vars = scratch.write("a.fd", "").display().to_string();
        let vm = Machine {
            kind: Kind::Plain,
            cores: 1,
            ram_gib: 1,
            forwards: vec![Forward { protocol: Protocol::Tcp, host: u32::from(port), guest: 22 }],
            ..Machine::new("busy-a", "Busy A", &disk, &vars)
        };
        vm.save(&context).unwrap();

        let host = RecordingHost::default();
        let started = Instant::now();
        let err = run_task(&context, &host, "start", &vm.id, &[]).unwrap_err();
        let elapsed = started.elapsed();
        let unrelated_alive = unrelated.try_wait().unwrap().is_none();
        kill_and_reap(&mut unrelated);
        assert!(err.0.contains("is in use by another program"), "{err}");
        assert!(unrelated_alive, "start must never terminate an unrelated program holding a port");
        assert!(
            elapsed < super::START_SLOT_CLEAR_WAIT,
            "an unrelated busy port must be reported promptly, took {elapsed:?}"
        );

        // Case B: helper belongs to another install's live VM in the same slot.
        let scratch = Scratch::new();
        let mut context = plain_task_context(&scratch);
        context.processes = "/proc".into();
        context.memory_holders = "/proc".into();
        context.make_run_folder(None).unwrap();
        let run = context.run_folder(None);

        let (mut helper, port) = spawn_holding_port();
        let notes = context.notes_folder(None);
        fs::create_dir_all(&notes).unwrap();
        fs::write(notes.join(BUS_NET_PID_FILE), format!("{} {}\n", helper.id(), proc_started(helper.id())))
            .unwrap();

        let mut other_vm = Command::new("/bin/bash")
            .arg0(scratch.path("other/qemu-system-x86_64"))
            .args([
                "-c",
                "read x; exit 0",
                "--",
                "-qmp",
                &format!("unix:{}/qmp.sock,server=on,wait=off", run.display()),
            ])
            .stdin(Stdio::piped())
            .process_group(0)
            .spawn()
            .unwrap();
        thread::sleep(Duration::from_millis(50));
        assert!(crate::processes::any_vm_in_slot(&context, None), "other install's VM must be visible");

        let disk = scratch.write("b.raw", "").display().to_string();
        let vars = scratch.write("b.fd", "").display().to_string();
        let vm = Machine {
            kind: Kind::Plain,
            cores: 1,
            ram_gib: 1,
            forwards: vec![Forward { protocol: Protocol::Tcp, host: u32::from(port), guest: 22 }],
            ..Machine::new("busy-b", "Busy B", &disk, &vars)
        };
        vm.save(&context).unwrap();

        let host = RecordingHost::default();
        let err = run_task(&context, &host, "start", &vm.id, &[]).unwrap_err();
        let helper_alive = helper.try_wait().unwrap().is_none();
        let other_vm_alive = other_vm.try_wait().unwrap().is_none();
        kill_and_reap(&mut helper);
        kill_and_reap(&mut other_vm);
        assert!(err.0.contains("is in use by another program"), "{err}");
        assert!(helper_alive, "helper of another install's live VM must stay alive");
        assert!(other_vm_alive, "other install's VM must stay alive");
    }

    #[test]
    fn start_waits_briefly_for_an_exiting_vm_in_the_slot_then_clears_its_leftover_helper() {
        let scratch = Scratch::new();
        let mut context = plain_task_context(&scratch);
        context.clock = std::sync::Arc::new(crate::clock::RealClock::default());
        context.processes = "/proc".into();
        context.memory_holders = "/proc".into();
        context.make_run_folder(None).unwrap();
        let run = context.run_folder(None);

        let (mut helper, port) = spawn_holding_port();
        let notes = context.notes_folder(None);
        fs::create_dir_all(&notes).unwrap();
        let note_path = notes.join(BUS_NET_PID_FILE);
        fs::write(&note_path, format!("{} {}\n", helper.id(), proc_started(helper.id()))).unwrap();

        // A dying VM process still holding the slot briefly after an install or restart.
        // `; exit 0` keeps bash from exec-replacing itself with `sleep`, preserving argv.
        let mut exiting_vm = Command::new("/bin/bash")
            .arg0(scratch.path("dying/guesthouse-vmm"))
            .args(["-c", "sleep 0.25; exit 0", "--", "--run-dir", &run.display().to_string()])
            .process_group(0)
            .spawn()
            .unwrap();
        thread::sleep(Duration::from_millis(30));
        assert!(crate::processes::any_vm_in_slot(&context, None), "exiting VM should be visible first");

        let disk = scratch.write("c.raw", "").display().to_string();
        let vars = scratch.write("c.fd", "").display().to_string();
        let vm = Machine {
            kind: Kind::Plain,
            vmm_backend: VmmBackend::Native,
            cores: 1,
            ram_gib: 1,
            forwards: vec![Forward { protocol: Protocol::Tcp, host: u32::from(port), guest: 22 }],
            ..Machine::new("clearing", "Clearing VM", &disk, &vars)
        };
        vm.save(&context).unwrap();

        let host = RecordingHost::default();
        let result = run_task(&context, &host, "start", &vm.id, &[]);
        let helper_ended = wait_exited(&mut helper);
        kill_and_reap(&mut helper);
        let _ = exiting_vm.wait();

        assert_eq!(result, Ok(()), "start should wait for the exiting VM and clear the leftover helper");
        assert!(helper_ended, "leftover helper holding the port should be terminated once the VM exits");
        assert!(!note_path.exists(), "stale helper note should be removed");
        assert!(host.said().iter().any(|call| call == "start plain"));
    }
}
