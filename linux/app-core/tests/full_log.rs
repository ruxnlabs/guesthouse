//! The log a task writes to is on the host's disk, which can be full. A machine can be turned off all the same.

#![cfg(target_os = "linux")]

use std::fs::{self, OpenOptions};
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};

#[test]
fn a_machine_is_turned_off_with_the_log_on_a_full_disk() {
    let root = std::env::temp_dir().join(format!("guesthouse-full-log-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    let folder = |name: &str| {
        let folder = root.join(name);
        fs::create_dir_all(&folder).unwrap();
        folder
    };
    let (home, runtime, machine) = (folder("home"), folder("run"), folder("store/machines/lab"));
    let disk = machine.join("disk.qcow2");
    fs::write(&disk, "").unwrap();
    let settings = format!(r#"{{"name":"Lab","kind":"plain","disk":"{}","vars":""}}"#, disk.display());
    fs::write(machine.join("machine.json"), settings).unwrap();

    // As the machine's QEMU is seen: by its program, and by the run folder and the disk it is given.
    let qemu = root.join("qemu-system-x86_64");
    let socket = guesthouse_app_core::slots::first().run_folder(&runtime.join("guesthouse")).join("qmp.sock");
    let mut vm = Command::new("/bin/sh")
        .arg0(&qemu)
        .args(["-c", "while :; do sleep 0.05; done", "qemu", "-qmp"])
        .arg(format!("unix:{},server=on,wait=off", socket.display()))
        .args(["-drive", &format!("file={},format=qcow2", disk.display())])
        .spawn()
        .unwrap();
    let full = || Stdio::from(OpenOptions::new().write(true).open("/dev/full").unwrap());
    let task = |action: &str| {
        Command::new(env!("CARGO_BIN_EXE_guesthouse-task"))
            .args([action, "lab"])
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", &home)
            .env("XDG_RUNTIME_DIR", &runtime)
            .env("GUESTHOUSE_STORE", root.join("store"))
            .env("GUESTHOUSE_SHARED_MEMORY", folder("shm"))
            .env("QEMU", &qemu)
            .stdin(Stdio::null())
            .stdout(full())
            .stderr(full())
            .status()
            .unwrap()
    };
    let turned_off = task("force");
    let ended = vm.try_wait().unwrap();
    let _ = vm.kill();
    let _ = vm.wait();
    // One that fails says so by its status, with nowhere to say why.
    let refused = task("no-such-action");
    fs::remove_dir_all(&root).unwrap();
    assert!(ended.is_some(), "the machine still runs: {turned_off}");
    assert!(turned_off.success(), "{turned_off}");
    assert_eq!(refused.code(), Some(1));
}
