// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Starter cleanup of runtime files (`vmm.pid`, `frames.sock`, etc.) that a strictly jailed
//! `guesthouse-vmm` cannot unlink itself on exit, gated strictly by `(dev, ino)` and own run.

use super::VmHost;
use super::local::LocalHost;
use crate::input::INPUT_SOCKET;
use crate::machine::{Kind, Machine};
use crate::native_vmm::{FRAME_SOCKET, SERIAL_SOCKET, VMM_PID_FILE};
use crate::processes::all_leftovers;
use crate::slots;
use crate::testing::{Scratch, scratch_context};
use crate::vm_args::{Boot, OUTPUT_FILE, VmPlan};
use crate::vmm_backend::{NativeVmmBinaries, VmmBackend};
use crate::vmm_control::VMM_CONTROL_SOCKET;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixListener;
use std::path::Path;
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

fn kill_pid_file(path: &Path) {
    if let Ok(text) = fs::read_to_string(path)
        && let Ok(pid) = text.trim().parse::<u32>()
    {
        let _ = Command::new("kill").args(["-KILL", &pid.to_string()]).status();
        let end = Instant::now() + Duration::from_secs(2);
        while Instant::now() < end {
            let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok();
            if crate::process_stat::has_ended(stat.as_deref()) {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
    }
}

#[test]
fn failed_native_start_cleans_up_vmm_pid_and_frames_sock_left_by_strict_sandbox() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    context.make_run_folder(None).unwrap();

    let machine = Machine {
        kind: Kind::Plain,
        vmm_backend: VmmBackend::Native,
        sound: false,
        network_mode: crate::network::Mode::None,
        ..Machine::new("d13-fail", "D13 Fail", "/vm/d.raw", "/vm/v.fd")
    };
    let plan = VmPlan::new(&context, &machine, Boot::Plain { iso: String::new() }, slots::first(), 0);
    let run = &plan.run_folder;

    // Pretend VMM creates `vmm.pid` and `frames.sock` before entering strict confinement, then
    // fails to start without being able to unlink either path.
    let vmm_script = format!(
        "#!/bin/sh\n\
         echo $$ > {pid}\n\
         touch {frames}\n\
         echo 'strict sandbox start failure' >&2\n\
         exit 1\n",
        pid = run.join(VMM_PID_FILE).display(),
        frames = run.join(FRAME_SOCKET).display(),
    );
    let vmm_bin = scratch.program("bin/guesthouse-vmm", &vmm_script);
    let bins = NativeVmmBinaries { vmm: vmm_bin, bus_helper: None, nvfwd_worker: None, virgl_worker: None };

    let err = LocalHost::new(&context).start_with_resolution(&plan, &machine, None, Some(bins)).unwrap_err();
    assert!(err.0.contains("strict sandbox start failure"), "{err}");
    assert!(!run.join(VMM_PID_FILE).exists(), "failed start left vmm.pid behind");
    assert!(!run.join(FRAME_SOCKET).exists(), "failed start left frames.sock behind");
    assert!(run.join(OUTPUT_FILE).exists(), "diagnostic output.log must be preserved");
}

#[test]
fn stop_and_release_clean_strict_vmm_runtime_files_only_when_inode_matches() {
    let scratch = Scratch::new();
    let mut context = scratch_context(&scratch);
    context.processes = "/proc".into();
    context.make_run_folder(None).unwrap();

    let machine = Machine {
        kind: Kind::Plain,
        vmm_backend: VmmBackend::Native,
        sound: false,
        network_mode: crate::network::Mode::None,
        ..Machine::new("d13-stop", "D13 Stop", "/vm/d.raw", "/vm/v.fd")
    };
    let plan = VmPlan::new(&context, &machine, Boot::Plain { iso: String::new() }, slots::first(), 0);
    let run = &plan.run_folder;
    let vmm_pid_record = scratch.path("vmm-running.pid");
    let ready_flag = scratch.path("vmm-ready");

    let vmm_script = format!(
        "#!/bin/sh\n\
         echo $$ > {pid_file}\n\
         touch {frames} {serial} {input}\n\
         echo $$ > {rec}\n\
         touch {ready}\n\
         exec sleep 60\n",
        pid_file = run.join(VMM_PID_FILE).display(),
        frames = run.join(FRAME_SOCKET).display(),
        serial = run.join(SERIAL_SOCKET).display(),
        input = run.join(INPUT_SOCKET).display(),
        rec = vmm_pid_record.display(),
        ready = ready_flag.display(),
    );
    let vmm_bin = scratch.program("bin/guesthouse-vmm", &vmm_script);
    let bins = NativeVmmBinaries { vmm: vmm_bin, bus_helper: None, nvfwd_worker: None, virgl_worker: None };

    let start_once = || {
        let _ = fs::remove_file(&ready_flag);
        let _ = fs::remove_file(&vmm_pid_record);
        let vmm_sock = run.join(VMM_CONTROL_SOCKET);
        let ready_clone = ready_flag.clone();
        let responder = thread::spawn(move || {
            while !ready_clone.exists() {
                thread::sleep(Duration::from_millis(5));
            }
            let listener = UnixListener::bind(&vmm_sock).unwrap();
            if let Ok((mut stream, _)) = listener.accept() {
                let mut line = String::new();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let _ = reader.read_line(&mut line);
                let _ = stream.write_all(
                    b"{\"ok\":true,\"running\":true,\"paused\":false,\"online_vcpus\":1,\"total_vcpus\":1}\n",
                );
            }
        });
        let started =
            LocalHost::new(&context).start_with_resolution(&plan, &machine, None, Some(bins.clone()));
        let _ = responder.join();
        assert_eq!(started, Ok(()));
    };

    // Part A: `stop` removes matching-inode `vmm.pid` & `frames.sock`, leaves a replaced inode
    // (`serial.sock`) untouched, and never follows a planted symlink (`input.sock`).
    start_once();
    kill_pid_file(&vmm_pid_record);

    // Replace `serial.sock` with a brand-new inode (simulating a newer run's file).
    // Rename over the old file so the filesystem cannot reuse the just-freed inode.
    let newer_serial = run.join("serial.sock.new");
    fs::write(&newer_serial, "newer-run").unwrap();
    fs::rename(&newer_serial, run.join(SERIAL_SOCKET)).unwrap();

    // Replace `input.sock` with a symlink to an external victim file.
    let victim = scratch.write("victim.txt", "keep-victim");
    fs::remove_file(run.join(INPUT_SOCKET)).unwrap();
    std::os::unix::fs::symlink(&victim, run.join(INPUT_SOCKET)).unwrap();

    LocalHost::new(&context).stop(&machine, 1).unwrap();
    assert!(!run.join(VMM_PID_FILE).exists(), "stop must remove own-inode vmm.pid");
    assert!(!run.join(FRAME_SOCKET).exists(), "stop must remove own-inode frames.sock");
    assert!(!run.join(VMM_CONTROL_SOCKET).exists(), "stop must remove own-inode vmm.sock");
    assert_eq!(
        fs::read_to_string(run.join(SERIAL_SOCKET)).unwrap(),
        "newer-run",
        "file replaced with a new inode must not be removed"
    );
    assert!(run.join(INPUT_SOCKET).is_symlink(), "planted symlink must not be removed");
    assert_eq!(fs::read_to_string(&victim).unwrap(), "keep-victim", "symlink victim must be untouched");

    // Part B: clean guest self-shutdown leaves `vmm.pid`/`frames.sock`; `all_leftovers` must NOT
    // trigger `clean_up` for files alone (preserving unsaved-writes notes and Proxmox slots),
    // while explicit `release()` still cleans them up once the VMM has exited.
    start_once();
    assert!(!all_leftovers(&context).contains_key(&0), "running VMM must not appear in all_leftovers");
    assert!(
        LocalHost::new(&context).release().is_err(),
        "release must report an error while a VMM is still running"
    );
    assert!(run.join(VMM_PID_FILE).exists(), "release must not delete a running VMM's vmm.pid");

    kill_pid_file(&vmm_pid_record);
    assert!(
        !all_leftovers(&context).contains_key(&0),
        "strict-sandbox files alone must not appear in all_leftovers"
    );
    LocalHost::new(&context).release().unwrap();
    assert!(!run.join(VMM_PID_FILE).exists(), "release must remove own-inode vmm.pid");
    assert!(!run.join(FRAME_SOCKET).exists(), "release must remove own-inode frames.sock");

    // Part C: `clean_recorded_native_files` (called by `force()`) removes matching-inode files
    // for non-GPU machines after the VMM is gone.
    start_once();
    kill_pid_file(&vmm_pid_record);
    assert!(run.join(VMM_PID_FILE).exists());
    super::clean_recorded_native_files(&context);
    assert!(!run.join(VMM_PID_FILE).exists(), "force cleanup must remove own-inode vmm.pid");
    assert!(!run.join(FRAME_SOCKET).exists(), "force cleanup must remove own-inode frames.sock");
}

fn plant_stale_manifest(context: &crate::context::Context, slot: guesthouse_daemon::slot::Slot) {
    use std::os::unix::fs::MetadataExt;

    context.make_run_folder(Some(slot)).unwrap();
    let run = context.run_folder(Some(slot));
    let pid_file = run.join(VMM_PID_FILE);
    fs::write(&pid_file, "1\n").unwrap();
    let meta = fs::metadata(&pid_file).unwrap();
    let manifest = serde_json::json!({
        "run_dir": run,
        "vmm_pid": 999_999u32,
        "vmm_started": 5u64,
        "files": [{"name": VMM_PID_FILE, "dev": meta.dev(), "ino": meta.ino()}],
    });
    let notes = context.notes_folder(Some(slot));
    fs::create_dir_all(&notes).unwrap();
    fs::write(notes.join("vmm-files.json"), manifest.to_string()).unwrap();
}

#[test]
fn unsaved_native_writes_warning_survives_after_strict_sandbox_shutdown() {
    for same_first_machine in [false, true] {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        context.make_run_folder(None).unwrap();
        let mk = |id: &str| {
            let machine =
                Machine { kind: Kind::Plain, ..Machine::new(id, id, &format!("/vm/{id}.raw"), "/vm/v.fd") };
            machine.save(&context).unwrap();
            machine
        };
        let first = mk("aaa");
        let vm = mk("bbb");
        plant_stale_manifest(&context, slots::first());
        fs::write(
            crate::tasks::task_path(&context, None),
            r#"{"action":"start","machine":"bbb","pid":0,"step":"","error":""}"#,
        )
        .unwrap();
        fs::write(
            context.run_folder(None).join(OUTPUT_FILE),
            "guesthouse-vmm: gave up on NVMe disk 0 15 s after the end was asked for. \
             What the guest wrote there last may be missing\n",
        )
        .unwrap();
        crate::stopped::note_if_stopped_by_itself(&context, &vm, 0);
        let before = crate::tasks::status(&context, &vm).error;
        assert!(before.contains("not everything could be saved"), "{before}");

        let left = all_leftovers(&context);
        assert!(left.is_empty(), "stale strict-sandbox files must not trigger all_leftovers: {left:?}");
        if !left.is_empty() {
            let target = if same_first_machine { &vm } else { &first };
            let host = LocalHost::new(&context);
            let _ = crate::actions::run_task(&context, &host, "clean_up", &target.id, &[]);
        }
        let after = crate::tasks::status(&context, &vm).error;
        assert_eq!(after, before, "unsaved-writes warning must remain on the machine row");
    }
}

#[test]
fn stale_native_manifest_does_not_trigger_cleanup_on_proxmox_daemon_slot() {
    use std::os::unix::process::CommandExt;

    let scratch = Scratch::new();
    let mut context = scratch_context(&scratch);
    context.processes = "/proc".into();
    context.memory_holders = "/proc".into();
    let slot1 = slots::number(1);
    context.slot = slot1;
    plant_stale_manifest(&context, slot1);

    let mut daemon_cmd = Command::new("find");
    daemon_cmd
        .arg0(context.paths.binary("guesthouse-daemon"))
        .arg(&context.paths.runtime)
        .args(["-maxdepth", "0", "-exec", "sleep", "30", ";"])
        .env("GUESTHOUSE_SLOT", "1")
        .process_group(0);
    let mut daemon = daemon_cmd.spawn().unwrap();
    thread::sleep(Duration::from_millis(150));

    let own = crate::daemon::is_own_daemon(&context, &daemon.id().to_string(), slot1);
    let left = all_leftovers(&context);

    let _ = Command::new("kill").args(["-KILL", &format!("-{}", daemon.id())]).status();
    let _ = daemon.wait();

    assert!(own, "stand-in Proxmox daemon should match own-daemon check");
    assert!(
        !left.contains_key(&1),
        "stale native files in slot 1 must not trigger all_leftovers on a Proxmox daemon slot: {left:?}"
    );
}
