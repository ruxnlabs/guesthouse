//! Exercise the real PID, note lock and signals. Only the VMM and /proc view are stand-ins.
use super::*;
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

struct Storage {
    child: Child,
    lease: owner::Owner,
    client: Option<UnixStream>,
}

impl Storage {
    fn new(context: &Context, machine: &Machine, script: &str) -> Self {
        let folder = owner::folder(context, machine).unwrap();
        if !context.processes.join("self/ns").exists() {
            fs::create_dir_all(context.processes.join("self")).unwrap();
            std::os::unix::fs::symlink("/proc/self/ns", context.processes.join("self/ns")).unwrap();
        }
        let (here, there) = UnixStream::pair().unwrap();
        rustix::net::sockopt::set_socket_passcred(&here, true).unwrap();
        here.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let child = Command::new("sh")
            .args(["-c", script])
            .stdin(Stdio::from(OwnedFd::from(there.try_clone().unwrap())))
            .stdout(Stdio::from(OwnedFd::from(there)))
            .spawn()
            .unwrap();
        let pid = child.id();
        let (_listener, client) = server::connected().unwrap();
        let lease = owner::Owner::register(&here, &folder, &client).unwrap();
        let note = fs::read_dir(&folder).unwrap().next().unwrap().unwrap().path();
        let (noted, start) = crate::processes::parse_pid_note(&fs::read_to_string(note).unwrap()).unwrap();
        assert_eq!(noted, pid);
        fake_process(context, pid, &[jail::SERVER], &[], "");
        crate::process_stat::stand_in::write_stat(context, pid, 'S', start);
        Self { child, lease, client: Some(client) }
    }

    fn running(context: &Context, machine: &Machine) -> Self {
        let mut daemon = Self::new(context, machine, r"printf '\001'; exec sleep 15");
        daemon.client = None;
        daemon
    }
}

impl Drop for Storage {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn neither_instance_can_reap_the_other_instances_storage() {
    for second_owns in [false, true] {
        let scratch = Scratch::new();
        let plain = scratch_context(&scratch);
        let mut second = plain.clone();
        second.paths.own_run = Some(scratch.path("other"));
        let (owner, other) = if second_owns { (&second, &plain) } else { (&plain, &second) };
        let machine = native();
        let daemon = Storage::running(owner, &machine);
        daemon.lease.abandon();
        let slot = slots::number(2);
        let run = owner.paths.run_folder(slot);
        let notes = owner.paths.notes_folder(slot);
        fs::create_dir_all(&notes).unwrap();
        fs::write(notes.join(MACHINE_NOTE), &machine.id).unwrap();
        let spec = format!(r#"{{"kind":"nbd-image","fd":{FIRST_FD}}}"#);
        let words = ["guesthouse-vmm", "--run-dir", run.to_str().unwrap(), "--disk-spec", &spec];
        fake_process(owner, 783, &words, &[], "");
        assert!(running_machine(owner, &machine).is_some());
        assert!(running_machine(other, &machine).is_none());
        close_leftovers(other, &machine).unwrap();
        assert!(daemon.lease.alive(), "the other instance cut the guest's disk connection");
        fs::remove_dir_all(owner.processes.join("783")).unwrap();
        close_leftovers(owner, &machine).unwrap();
        assert!(!daemon.lease.alive());
    }
}

#[test]
fn the_last_copy_of_the_nbd_client_protects_the_disk_even_without_a_machine_note() {
    use std::net::Shutdown;
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let machine = native();
    let mut daemon = Storage::new(&context, &machine, r"printf '\001'; exec sleep 15");
    daemon.lease.abandon();
    let last = daemon.client.take().unwrap().try_clone().unwrap();
    let _ = last.shutdown(Shutdown::Both);
    let refused = close_leftovers(&context, &machine);
    assert!(daemon.lease.alive(), "the guest still owns the NBD client");
    assert!(refused.unwrap_err().0.contains("connected"));
    // A concurrent fork may keep a final copy until it finishes exec.
    let release = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(25));
        drop(last);
    });
    let closed = close_leftovers(&context, &machine);
    release.join().unwrap();
    closed.unwrap();
    assert!(!daemon.lease.alive());
}

#[test]
fn a_different_pid_or_network_namespace_must_leave_the_note_and_process_alone() {
    for different in ["pid", "net"] {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let machine = native();
        let daemon = Storage::running(&context, &machine);
        daemon.lease.abandon();
        let mut other = context.clone();
        other.processes = scratch.path("another-proc");
        let ns = other.processes.join("self/ns");
        fs::create_dir_all(&ns).unwrap();
        for kind in ["pid", "net"] {
            if kind == different {
                fs::write(ns.join(kind), []).unwrap();
            } else {
                std::os::unix::fs::symlink(format!("/proc/self/ns/{kind}"), ns.join(kind)).unwrap();
            }
        }
        let refused = close_leftovers(&other, &machine);
        assert!(refused.is_err(), "the other {different} namespace cannot tell if the server is gone");
        assert!(daemon.lease.alive());
        close_leftovers(&context, &machine).unwrap();
        assert!(!daemon.lease.alive(), "the original note must still be there");
    }
}

#[test]
fn the_storage_process_is_left_alone_until_both_supervisor_and_vmm_have_gone() {
    use crate::native_vmm::VMM_NOTE_FILE;
    use std::os::unix::process::ExitStatusExt;

    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let machine = native();
    let mut storage = Storage::running(&context, &machine);
    let lease = &storage.lease;
    let pid = storage.child.id();
    let folder = owner::folder(&context, &machine).unwrap();
    let note = fs::read_dir(&folder).unwrap().next().unwrap().unwrap().path();
    let contents = fs::read_to_string(&note).unwrap();
    let identity = crate::processes::parse_pid_note(&contents).unwrap();
    assert_eq!(identity.0, pid);
    let daemon = |name| {
        fake_process(&context, pid, &[name], &[], "");
        crate::process_stat::stand_in::write_stat(&context, pid, 'S', identity.1);
    };
    daemon(jail::SERVER);
    close_leftovers(&context, &machine).unwrap_err();
    assert!(lease.alive(), "the supervising task still has the note locked");
    lease.abandon();
    let slot = slots::number(2);
    let run = context.paths.run_folder(slot);
    plant_note(&run, MACHINE_NOTE, &machine.id);
    let spec = format!(r#"{{"kind":"nbd-image","fd":{FIRST_FD}}}"#);
    fake_process(
        &context,
        783,
        &["guesthouse-vmm", "--run-dir", run.to_str().unwrap(), "--disk-spec", &spec],
        &[],
        "",
    );
    fs::write(context.paths.notes_folder(slot).join(VMM_NOTE_FILE), "999 999").unwrap();
    close_leftovers(&context, &machine).unwrap_err();
    assert!(lease.alive(), "the VMM still needs its disk");
    fs::remove_dir_all(context.processes.join("783")).unwrap();
    daemon("other");
    close_leftovers(&context, &machine).unwrap_err();
    assert!(lease.alive(), "another program holds that PID");
    daemon(jail::SERVER);
    fs::write(&note, format!("{} {}", pid, identity.1 + 1)).unwrap();
    close_leftovers(&context, &machine).unwrap();
    assert!(lease.alive(), "the birth time no longer matches");
    assert!(!note.exists(), "stale notes are not carried forward");
    fs::write(&note, contents).unwrap();
    close_leftovers(&context, &machine).unwrap();
    assert!(!note.exists());
    assert_eq!(storage.child.wait().unwrap().signal(), Some(rustix::process::Signal::TERM.as_raw()));
}

/// A stopped daemon needs CONT as well as TERM. Its delayed, distinctive exit also proves
/// that the caller waited for the last save instead of just sending the signals.
fn cleanup_by(caller: &str) {
    use crate::actions::{self, Task};
    use crate::vm_host::{LocalHost, VmHost, stand_in::RecordingHost};
    use rustix::process::{Pid, WaitOptions, waitpid};

    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    context.make_run_folder(None).unwrap();
    let machine = Machine {
        kind: crate::machine::Kind::Plain,
        disk: scratch.path("missing.qcow2").display().to_string(),
        vars: String::new(),
        ..native()
    };
    fs::create_dir_all(machine.folder(&context)).unwrap();
    machine.save(&context).unwrap();
    let mut daemon = Storage::new(
        &context,
        &machine,
        r#"trap 'sleep 0.1; exit 23' TERM; printf '\001'; kill -STOP "$$"; exit 91"#,
    );
    let id = Pid::from_raw(daemon.child.id() as i32).unwrap();
    let (_, state) = waitpid(Some(id), WaitOptions::UNTRACED).unwrap().unwrap();
    assert!(state.stopped());
    daemon.lease.abandon();
    daemon.client = None;
    let host = RecordingHost::default();
    let mut task = Task::new(&context, &host, caller, machine.clone());
    match caller {
        // The disk is deliberately missing. Both actions must have cleaned up before trying it.
        "start" => {
            let _ = actions::start(&mut task);
        }
        "switch" => {
            let _ = crate::backend_switch::switch(&mut task, VmmBackend::Qemu);
        }
        "stop" => {
            LocalHost::new(&context).stop(&machine, 1).unwrap();
        }
        "force" => actions::run_task(&context, &host, "force", &machine.id, &[]).unwrap(),
        "off" | "stopped" => {
            let command = if caller == "off" { "off" } else { "stop" };
            let mut out = Vec::new();
            crate::headless::run(&context, &[command.into(), machine.id], &mut out).unwrap();
            assert!(String::from_utf8_lossy(&out).contains("already off"));
        }
        _ => unreachable!(),
    }
    assert!(!daemon.lease.alive(), "{caller} returned while storage was still closing");
    assert_eq!(daemon.child.wait().unwrap().code(), Some(23), "{caller}");
}

#[test]
fn starting_waits_for_orphaned_storage() {
    cleanup_by("start");
}

#[test]
fn switching_waits_for_orphaned_storage() {
    cleanup_by("switch");
}

#[test]
fn stopping_waits_for_orphaned_storage() {
    cleanup_by("stop");
}

#[test]
fn force_off_waits_for_orphaned_storage() {
    cleanup_by("force");
}

#[test]
fn both_stop_commands_wait_for_orphaned_storage_even_when_already_off() {
    cleanup_by("off");
    cleanup_by("stopped");
}

#[test]
fn off_does_not_claim_success_for_a_disk_in_use_in_another_instance() {
    use crate::disk_image::hold::tests::RawDiskUser;
    let scratch = Scratch::new();
    let mut context = scratch_context(&scratch);
    let mut machine = crate::export::tests::exportable(&scratch, &context);
    machine.vmm_backend = VmmBackend::Native;
    machine.disk_format = Some(DiskFormat::Qcow2);
    machine.save(&context).unwrap();
    let _user = RawDiskUser::of_qcow2(std::path::Path::new(&machine.disk));
    context.paths.own_run = Some(scratch.path("another"));
    for action in ["off", "stop"] {
        let mut out = Vec::new();
        let reply = crate::headless::run(&context, &[action.into(), machine.id.clone()], &mut out);
        assert!(reply.is_err(), "{action} must say the disk is still busy");
        assert!(!String::from_utf8_lossy(&out).contains("already off"));
    }
}

fn use_after_shutdown(action: &str) {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let mut machine = crate::export::tests::exportable(&scratch, &context);
    machine.vmm_backend = VmmBackend::Native;
    machine.disk_format = Some(DiskFormat::Qcow2);
    machine.save(&context).unwrap();
    let daemon = Storage::running(&context, &machine);
    daemon.lease.abandon();
    match action {
        "duplicate" => {
            crate::duplicate::plan_duplicate(&context, &machine, "Copy", false).unwrap();
        }
        "export" => {
            crate::export::plan_export(&context, &machine, &scratch.path("store.ghm")).unwrap();
        }
        "remove" => {
            let agreed = crate::library::Removal::of(&context, &machine);
            crate::library::delete(&context, &agreed).unwrap();
        }
        _ => unreachable!(),
    }
    assert!(!daemon.lease.alive(), "{action} left the disk open");
}

#[test]
fn duplicate_closes_abandoned_storage_before_checking_the_disk() {
    use_after_shutdown("duplicate");
}

#[test]
fn export_closes_abandoned_storage_before_checking_the_disk() {
    use_after_shutdown("export");
}

#[test]
fn delete_closes_abandoned_storage_before_removing_the_disk() {
    use_after_shutdown("remove");
}

#[test]
fn the_next_caller_cannot_report_success_until_the_storage_lock_is_released() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let machine = native();
    let daemon = Storage::running(&context, &machine);
    daemon.lease.abandon();
    let folder = owner::folder(&context, &machine).unwrap();
    let note = fs::read_dir(folder).unwrap().next().unwrap().unwrap().path();
    let first = fs::File::open(&note).unwrap();
    first.try_lock().unwrap();
    let refused = close_leftovers(&context, &machine);
    assert!(daemon.lease.alive());
    assert!(refused.unwrap_err().0.contains("busy"));
    first.unlock().unwrap();
    close_leftovers(&context, &machine).unwrap();
    assert!(!daemon.lease.alive());
}

#[test]
fn force_off_reports_a_last_resort_kill_if_storage_ignores_term() {
    use std::os::unix::process::ExitStatusExt;
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let machine = Machine { kind: crate::machine::Kind::Plain, ..native() };
    fs::create_dir_all(machine.folder(&context)).unwrap();
    machine.save(&context).unwrap();
    let mut daemon = Storage::new(&context, &machine, r#"trap '' TERM; printf '\001'; exec sleep 30"#);
    daemon.lease.abandon();
    daemon.client = None;
    let mut out = Vec::new();
    crate::headless::run(&context, &["off".to_owned(), machine.id], &mut out).unwrap();
    assert!(!daemon.lease.alive());
    assert_eq!(daemon.child.wait().unwrap().signal(), Some(rustix::process::Signal::KILL.as_raw()));
    assert!(String::from_utf8_lossy(&out).contains("may be missing"));
}

#[test]
fn a_storage_error_during_force_off_still_releases_the_host() {
    use crate::vm_host::stand_in::RecordingHost;
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    context.make_run_folder(None).unwrap();
    let machine = native();
    assert!(machine.has_gpu());
    fs::create_dir_all(machine.folder(&context)).unwrap();
    machine.save(&context).unwrap();
    let folder = owner::folder(&context, &machine).unwrap();
    fs::create_dir_all(&folder).unwrap();
    std::os::unix::fs::symlink(scratch.path("other"), folder.join("bad")).unwrap();
    let host = RecordingHost::default();
    assert!(crate::actions::run_task(&context, &host, "force", &machine.id, &[]).is_err());
    assert_eq!(host.said(), ["release"]);
}
