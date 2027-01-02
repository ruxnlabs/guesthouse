// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
use super::*;
use crate::network::NetworkMode;
use std::sync::atomic::{AtomicU64, Ordering};

struct Scratch(std::path::PathBuf);
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn scratch() -> Scratch {
    static N: AtomicU64 = AtomicU64::new(0);
    let dir = std::env::temp_dir().join(format!(
        "gh-cli-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    Scratch(dir)
}

fn argv(words: &[&str]) -> Vec<String> {
    words.iter().map(|w| (*w).to_owned()).collect()
}

fn run_str(machines: &Path, words: &[&str]) -> Result<String, Problem> {
    let mut buf = Vec::new();
    run(machines, &argv(words), &mut buf)?;
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

#[test]
fn disk_controller_round_trip_and_rejection() {
    use crate::extra_disks::DiskController;
    let dir = scratch();
    let machines = dir.0.join("Machines");
    let folder = machines.join("test");
    fs::create_dir_all(&folder).unwrap();
    for file in ["disk.img", "code.fd", "vars.fd", "data.img"] {
        fs::write(folder.join(file), b"payload").unwrap();
    }
    let config = folder.join(store::MACHINE_FILE);
    let mut settings = serde_json::json!({
        "name":"Test", "kind":"windows", "cores":2, "memory_mb":2048,
        "disk":"disk.img", "firmware_code":"code.fd", "firmware_vars":"vars.fd",
        "extra_disks":[{"path":"data.img","read_only":true,"label":"Data","future":1}]
    });
    fs::write(&config, settings.to_string()).unwrap();
    let change = |n: &str, name: &str| run_str(&machines, &["disk", "test", "controller", n, name]);
    assert!(change("1", "virtio-blk").is_err());
    settings["kind"] = "linux".into();
    fs::write(&config, settings.to_string()).unwrap();
    assert!(change("0", "virtio-blk").is_err());
    assert!(change("2", "virtio-blk").is_err());
    assert!(change("1", "unknown").is_err());
    assert!(run_str(&machines, &["disk", "test", "list"]).unwrap().contains("(nvme)"));
    // A second settings change waits for one that holds the folder, then goes through.
    let held = fs::File::open(&folder).unwrap();
    held.lock().unwrap();
    let waiting = std::thread::spawn({
        let machines = machines.clone();
        move || run_str(&machines, &["disk", "test", "controller", "1", "virtio-blk"]).is_ok()
    });
    std::thread::sleep(std::time::Duration::from_millis(200));
    assert!(!fs::read_to_string(&config).unwrap().contains("virtio-blk"));
    drop(held);
    assert!(waiting.join().unwrap());
    let written: serde_json::Value = serde_json::from_slice(&fs::read(&config).unwrap()).unwrap();
    assert_eq!(written["extra_disks"][0]["controller"], "virtio-blk");
    change("1", "virtio-blk-iothread").unwrap();
    let copy = crate::duplicate::duplicate(&machines, "test", "Copy", false).unwrap();
    let archive = dir.0.join("test.guesthouse");
    crate::carry::export(&machines, "test", &archive).unwrap();
    let imported = crate::carry::import(&machines, &archive, None, None).unwrap();
    for id in ["test", &copy, &imported] {
        let m = store::find(&machines, id).unwrap();
        let extra = &m.extra_disks[0];
        assert_eq!(extra.controller, DiskController::VirtioBlkIoThread);
        assert!(extra.read_only);
        assert_eq!(extra.label.as_deref(), Some("Data"));
        assert_eq!(fs::read(&extra.path).unwrap(), b"payload");
        let launch = m.launch.unwrap();
        assert_eq!(launch.extra_disks[0].controller, extra.controller);
    }
    // A copy keeps every key of the entry, a newer version's too.
    let copied: serde_json::Value =
        serde_json::from_slice(&fs::read(machines.join(&copy).join(store::MACHINE_FILE)).unwrap()).unwrap();
    assert_eq!(copied["extra_disks"][0]["future"], 1);
    assert_eq!(copied["extra_disks"][0]["path"], "extra-1.img");
    change("1", "nvme").unwrap();
    assert_eq!(serde_json::from_slice::<serde_json::Value>(&fs::read(config).unwrap()).unwrap(), settings);
}

#[test]
fn virtiofs_writes_are_explicit_and_limited_to_the_selected_folder() {
    let dir = scratch();
    let machines = dir.0.join("Support/Machines");
    let vm = machines.join("lin");
    let first = dir.0.join("First");
    let second = dir.0.join("Second");
    for folder in [&vm, &first, &second] {
        fs::create_dir_all(folder).unwrap();
    }
    fs::write(
        vm.join(store::MACHINE_FILE),
        serde_json::json!({
            "name": "lin", "kind": "linux", "cores": 2, "memory_mb": 2048,
            "disk": "disk.img", "firmware_code": "code.fd", "firmware_vars": "vars.fd"
        })
        .to_string(),
    )
    .unwrap();
    let set = |key, value| run_str(&machines, &["set", "lin", key, value]);
    let command = || run_str(&machines, &["command", "lin"]).unwrap();
    let show = || run_str(&machines, &["show", "lin"]).unwrap();
    set("share", first.to_str().unwrap()).unwrap();
    assert!(command().contains("--fs-tag guesthouse-fs") || show().contains("Shared folder:"));
    assert!(set("share-cache-ms", "1000").is_err());
    assert!(set("share-project-files", "on").is_err());
    assert!(set("share-virtiofs", "on").is_err());
    set("share-read-only", "on").unwrap();
    set("share-virtiofs", "on").unwrap();
    assert!(command().contains("guesthouse-vmm") && show().contains("Share VirtIO-FS: on"));
    assert!(show().contains("Share read-only: on"));
    assert!(show().contains("Share cache lifetime: 1000 ms") || set("share-cache-ms", "1000").is_ok());
    assert!(show().contains("Share cache lifetime: 1000 ms"));
    for invalid in ["5001", "-1", "1.5", "abc", "4294967296"] {
        assert!(set("share-cache-ms", invalid).is_err());
    }
    set("share-cache-ms", "5000").unwrap();
    assert!(show().contains("Share cache lifetime: 5000 ms"));
    set("share-cache-ms", "0").unwrap();
    assert!(show().contains("Share cache lifetime: 0 ms"));
    set("share-cache-ms", "1000").unwrap();
    assert!(show().contains("Share cache lifetime: 1000 ms"));
    assert!(show().contains("Share project files: off"));
    assert!(set("share-project-files", "maybe").is_err());
    set("share-project-files", "on").unwrap();
    assert!(show().contains("Share project files: on"));
    assert!(show().contains("Share read-only: on"));
    let run = store::run_folder(&machines, "lin");
    fs::create_dir_all(&run).unwrap();
    let pid = run.join(crate::agent::PID_FILE);
    let me = crate::process::identify(std::process::id() as i32).unwrap();
    crate::process::write_file(&pid, &me).unwrap();
    assert!(set("share-read-only", "off").is_err());
    assert!(set("share-project-files", "off").is_err());
    assert!(set("share-cache-ms", "0").is_err());
    assert!(set("share", second.to_str().unwrap()).is_err());
    assert!(set("share-virtiofs", "off").is_err());
    fs::remove_file(pid).unwrap();

    set("share-read-only", "off").unwrap();
    assert!(show().contains("Share read-only: off"));
    set("share-project-files", "off").unwrap();
    assert!(show().contains("Share project files: off"));
    set("share-project-files", "on").unwrap();
    let previous = store::find(&machines, "lin").unwrap();
    set("share-cache-ms", "0").unwrap();
    set("share", second.to_str().unwrap()).unwrap();
    assert!(store::set_share_read_only(&machines, &previous, false).is_err());
    assert!(store::set_share_project_files(&machines, &previous, true).is_err());
    assert!(show().contains("Share read-only: on"));
    assert!(show().contains("Share project files: off"));
    assert!(show().contains("Share cache lifetime: 1000 ms"));
    assert!(show().contains(&format!("Shared folder:   {}", second.display())));
    set("share-read-only", "off").unwrap();
    assert!(show().contains("Share read-only: off"));
    set("share-read-only", "on").unwrap();
    assert!(show().contains("Share read-only: on"));
    set("share-read-only", "off").unwrap();
    set("share-project-files", "on").unwrap();
    set("share-virtiofs", "off").unwrap();
    assert!(show().contains("Share VirtIO-FS: off"));
    set("share-virtiofs", "on").unwrap();
    assert!(show().contains("Share VirtIO-FS: on"));
}

#[test]
fn set_network_accepts_off_as_alias_for_none() {
    let dir = scratch();
    let machines = dir.0.join("Support/Machines");
    let vm = machines.join("netvm");
    fs::create_dir_all(&vm).unwrap();
    fs::write(
        vm.join(store::MACHINE_FILE),
        serde_json::json!({
            "name": "netvm", "kind": "linux", "cores": 2, "memory_mb": 2048,
            "disk": "disk.img", "firmware_code": "code.fd", "firmware_vars": "vars.fd"
        })
        .to_string(),
    )
    .unwrap();
    run_str(&machines, &["set", "netvm", "network", "off"]).unwrap();
    assert_eq!(store::find(&machines, "netvm").unwrap().network.mode, crate::network::NetworkMode::None);
    let err = run_str(&machines, &["set", "netvm", "network", "bogus"]).unwrap_err();
    assert!(err.to_string().contains("nat, none, off, or bridged"), "{err}");
}

#[test]
fn cli_end_to_end_new_settings_forward_disk_snapshots_duplicate_remove() {
    let dir = scratch();
    let machines = dir.0.join("Machines");
    let assets = dir.0.join("Assets");
    fs::create_dir_all(&assets).unwrap();
    let disk = assets.join("disk.img");
    let code = assets.join("code.fd");
    let vars = assets.join("vars.fd");
    fs::write(&disk, vec![0u8; 64 * 1024]).unwrap();
    fs::write(&code, b"code").unwrap();
    fs::write(&vars, b"vars").unwrap();

    assert!(run_str(&machines, &["list"]).unwrap().contains("No machines yet."));
    assert!(run_str(&machines, &["help"]).unwrap().contains("usage: guesthouse-vm"));

    let created = run_str(
        &machines,
        &[
            "new",
            "TestBox",
            "--disk-image",
            disk.to_str().unwrap(),
            "--code",
            code.to_str().unwrap(),
            "--vars",
            vars.to_str().unwrap(),
            "--cores",
            "2",
            "--ram",
            "4",
            "--kind",
            "linux",
        ],
    )
    .unwrap();
    assert!(created.contains("Created machine `TestBox`"));

    let listed = run_str(&machines, &["list"]).unwrap();
    assert!(listed.contains("TestBox") && listed.contains("off"));

    run_str(&machines, &["set", "testbox", "tpm", "on"]).unwrap();
    run_str(&machines, &["forward", "testbox", "add", "tcp", "2222", "22"]).unwrap();
    run_str(&machines, &["disk", "testbox", "add", "1"]).unwrap();

    let shown = run_str(&machines, &["show", "testbox"]).unwrap();
    assert!(shown.contains("vTPM 2.0:        on"));
    assert!(shown.contains("tcp 127.0.0.1:2222 -> 22"));
    assert!(shown.contains("Extra disks:     1"));

    let cmd_out = run_str(&machines, &["command", "testbox"]).unwrap();
    assert!(cmd_out.contains("guesthouse-vmm") && cmd_out.contains("--tpm-socket"), "{cmd_out}");

    run_str(&machines, &["take-snapshot", "testbox", "clean"]).unwrap();
    let snaps = run_str(&machines, &["snapshots", "testbox"]).unwrap();
    assert!(snaps.contains("clean"));

    run_str(&machines, &["duplicate", "testbox", "--name", "TestCopy"]).unwrap();
    assert!(run_str(&machines, &["status", "TestCopy"]).unwrap().contains("TestCopy"));

    assert!(run_str(&machines, &["remove", "TestCopy"]).is_err());
    run_str(&machines, &["remove", "TestCopy", "--yes"]).unwrap();
    assert!(run_str(&machines, &["status", "TestCopy"]).is_err());

    run_str(&machines, &["forward", "testbox", "remove", "tcp", "2222", "22"]).unwrap();
    run_str(&machines, &["set", "testbox", "bridge", "en0"]).unwrap();
    run_str(&machines, &["set", "testbox", "network", "bridged"]).unwrap();
    let bridged_show = run_str(&machines, &["show", "testbox"]).unwrap();
    assert!(bridged_show.contains("Network mode:    bridged"));
    assert!(bridged_show.contains("Bridge iface:    en0"));

    let shared = scratch();
    run_str(&machines, &["set", "testbox", "network", "nat"]).unwrap();
    run_str(&machines, &["set", "testbox", "share", shared.0.to_str().unwrap()]).unwrap();
    let share_show = run_str(&machines, &["show", "testbox"]).unwrap();
    assert!(share_show.contains(&format!("Shared folder:   {}", shared.0.display())), "{share_show}");
    let share_cmd = run_str(&machines, &["command", "testbox"]).unwrap();
    assert!(share_cmd.contains("guesthouse-vmm"), "{share_cmd}");
}

#[test]
fn duplicate_flags_and_network_off() {
    let dir = scratch();
    let machines = dir.0.join("Machines");
    let folder = machines.join("vm");
    fs::create_dir_all(&folder).unwrap();
    for file in ["disk.img", "code.fd", "vars.fd"] {
        fs::write(folder.join(file), b"x").unwrap();
    }
    let settings = serde_json::json!({
        "name": "vm", "kind": "linux", "cores": 2, "memory_mb": 2048,
        "disk": "disk.img", "firmware_code": "code.fd", "firmware_vars": "vars.fd"
    });
    fs::write(folder.join(store::MACHINE_FILE), settings.to_string()).unwrap();

    let flags: [(&str, &[&str]); 3] =
        [("plain", &[]), ("kept", &["--throwaway"]), ("gone", &["--throwaway", "--delete-when-stopped"])];
    for (name, flags) in flags {
        let words = [&["duplicate", "vm", "--name", name], flags, &["--json"]].concat();
        let said: serde_json::Value = serde_json::from_str(&run_str(&machines, &words).unwrap()).unwrap();
        let copy = store::find(&machines, said["copy_id"].as_str().unwrap()).unwrap();
        assert_eq!((copy.throwaway, copy.delete_when_stopped), (name != "plain", name == "gone"), "{name}");
        assert_eq!(said["throwaway"], copy.throwaway);
        assert_eq!(said["delete_when_stopped"], copy.delete_when_stopped);
    }

    // Duplicating a throwaway machine without --throwaway still inherits throwaway=true and reports it.
    let inherited: serde_json::Value = serde_json::from_str(
        &run_str(&machines, &["duplicate", "kept", "--name", "kept-copy", "--json"]).unwrap(),
    )
    .unwrap();
    let inherited_copy = store::find(&machines, inherited["copy_id"].as_str().unwrap()).unwrap();
    assert!(inherited_copy.throwaway);
    assert!(!inherited_copy.delete_when_stopped);
    assert_eq!(inherited["throwaway"], true);
    assert_eq!(inherited["delete_when_stopped"], false);

    let mode = || store::find(&machines, "vm").unwrap().network.mode;
    for word in ["off", "none"] {
        run_str(&machines, &["set", "vm", "network", "nat"]).unwrap();
        run_str(&machines, &["forward", "vm", "add", "tcp", "48222", "22"]).unwrap();
        // Refuses to silently discard saved NAT forwards; user must remove them explicitly first.
        let blocked = run_str(&machines, &["set", "vm", "network", word]).unwrap_err();
        assert!(matches!(blocked, Problem::Failed(msg) if msg.contains("Port forwarding")));
        assert_eq!(mode(), NetworkMode::Nat);
        assert_eq!(store::find(&machines, "vm").unwrap().network.forwards.len(), 1);

        run_str(&machines, &["forward", "vm", "remove", "tcp", "48222", "22"]).unwrap();
        run_str(&machines, &["set", "vm", "network", word]).unwrap();
        assert_eq!(mode(), NetworkMode::None);
    }
    let refused = run_str(&machines, &["set", "vm", "network", "sideways"]).unwrap_err();
    assert!(matches!(refused, Problem::Usage(said) if said == "network expects nat, none, off, or bridged."));
    assert_eq!(mode(), NetworkMode::None);
}

#[test]
fn on_close_follows_the_app_until_the_machine_has_its_own_choice() {
    let dir = scratch();
    let machines = dir.0.join("Machines");
    let folder = machines.join("vm");
    fs::create_dir_all(&folder).unwrap();
    let file = folder.join(store::MACHINE_FILE);
    fs::write(&file, r#"{"name":"Work","kind":"linux","disk":"main.img","cores":2,"memory_mb":2048,"pause_on_sleep":true}"#).unwrap();
    let show = || run_str(&machines, &["show", "vm"]).unwrap();
    assert!(show().contains("On close:        default"));
    for value in ["keep", "pause", "shutdown", "default"] {
        run_str(&machines, &["set", "vm", "on-close", value]).unwrap();
        assert!(show().contains(&format!("On close:        {value}")));
        assert!(show().contains("Pause on sleep:  on"));
    }
    assert!(run_str(&machines, &["set", "vm", "on-close", "force"]).is_err());
}

#[test]
fn pause_on_sleep_defaults_on_and_keeps_other_settings() {
    let dir = scratch();
    let machines = dir.0.join("Machines");
    let folder = machines.join("vm");
    fs::create_dir_all(&folder).unwrap();
    let file = folder.join(store::MACHINE_FILE);
    fs::write(
        &file,
        r#"{"name":"Work","kind":"windows","disk":"main.img","cores":2,"memory_mb":2048,"future":17}"#,
    )
    .unwrap();
    let set = |value| run_str(&machines, &["set", "vm", "pause-on-sleep", value]);
    let show = || run_str(&machines, &["show", "vm"]).unwrap();
    assert!(show().contains("Pause on sleep:  on"));
    set("off").unwrap();
    assert!(set("sometimes").is_err());
    assert!(show().contains("Pause on sleep:  off"));
    let saved: serde_json::Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    assert_eq!(saved["future"], 17);
    assert_eq!(saved["pause_on_sleep"], false);
    set("on").unwrap();
    assert!(show().contains("Pause on sleep:  on"));
}

#[test]
fn lens_events_are_off_until_they_are_turned_on() {
    let dir = scratch();
    let machines = dir.0.join("Machines");
    let folder = machines.join("vm");
    fs::create_dir_all(&folder).unwrap();
    let file = folder.join(store::MACHINE_FILE);
    fs::write(&file, r#"{"name":"Work","kind":"windows","disk":"main.img","cores":2,"memory_mb":2048}"#)
        .unwrap();
    let set = |value| run_str(&machines, &["set", "vm", "lens-events", value]);
    let show = || run_str(&machines, &["show", "vm"]).unwrap();
    assert!(show().contains("Lens events:     off"));
    set("on").unwrap();
    assert!(set("sometimes").is_err());
    assert!(show().contains("Lens events:     on"));
    assert!(store::find(&machines, "vm").unwrap().lens_events);
    set("off").unwrap();
    assert!(!store::find(&machines, "vm").unwrap().lens_events);
}

#[test]
fn disk_flush_is_saved_per_machine_and_only_applied_to_writable_disks() {
    let dir = scratch();
    let machines = dir.0.join("Machines");
    for kind in ["windows", "linux"] {
        let folder = machines.join(kind);
        fs::create_dir_all(&folder).unwrap();
        let settings = serde_json::json!({
            "name": kind, "kind": kind, "cores": 2, "memory_mb": 2048,
            "disk": "main,disk.img", "firmware_code": "code.fd", "firmware_vars": "vars.fd",
            "stick": "stick.img",
            "extra_disks": [{"path":"data.img"}, {"path":"fixed.img", "read_only":true}]
        });
        fs::write(folder.join(store::MACHINE_FILE), settings.to_string()).unwrap();
    }
    let command = |id| run_str(&machines, &["command", id]).unwrap();
    let original = command("linux");
    assert!(run_str(&machines, &["show", "linux"]).unwrap().contains("Disk flush:      fsync"));
    let set = |mode| run_str(&machines, &["set", "linux", "disk-flush", mode]);
    for (mode, flush_arg) in [("full", "--disk-flush \\\n  full"), ("none", "--disk-flush \\\n  none")] {
        let message = set(mode).unwrap();
        assert_eq!(message.contains("Warning"), mode == "none");
        let args = command("linux");
        assert!(args.contains(&format!("--disk-flush \\\n  {mode}")), "{mode}: {args}");
        let _ = flush_arg;
        assert!(!command("windows").contains(&format!("--disk-flush \\\n  {mode}")));
        assert!(
            run_str(&machines, &["show", "linux"]).unwrap().contains(&format!("Disk flush:      {mode}"))
        );
        assert!(matches!(set("bad"), Err(Problem::Usage(_))));
        assert_eq!(command("linux"), args);
    }
    set("fsync").unwrap();
    assert_eq!(command("linux"), original);
}

#[test]
fn telemetry_puts_guest_ram_first_and_marks_the_process_counters_that_count_it_twice() {
    let mut snapshot = telemetry::TelemetrySnapshot {
        host_total_memory_bytes: 32 << 30,
        host_available_memory_bytes: 12 << 30,
        host_cpu_count: 12,
        total_guest_allocated_mb: 16384,
        total_guest_resident_bytes: 14 << 30,
        machines: vec![telemetry::MachineTelemetry {
            id: "linux".into(),
            name: "Fedora".into(),
            kind: "linux".into(),
            running: true,
            allocated_memory_mb: 16384,
            guest_ram_resident_bytes: Some(7 << 30),
            resident_memory_bytes: Some(14 << 30),
            phys_footprint_bytes: Some(26 << 30),
            graphics_memory_bytes: Some(1 << 30),
            frames_published: None,
        }],
    };
    let render = |snap: &telemetry::TelemetrySnapshot| {
        let mut out = Vec::new();
        write_telemetry(snap, &mut out).unwrap();
        String::from_utf8(out).unwrap()
    };
    let reading = render(&snapshot);
    let lines: Vec<&str> = reading.lines().collect();
    assert_eq!(lines[1], "VMs:  16384 MiB allocated, 7.00 GiB guest RAM resident");
    assert!(lines[2].ends_with("running  16384 MiB  7.00 GiB guest RAM resident"), "{reading}");
    assert_eq!(lines[3].trim(), "process: 14.00 GiB VMM RSS*, 26.00 GiB VMM footprint*");
    assert!(lines[4].starts_with("* macOS can count guest RAM twice"));
    assert_eq!(lines.len(), 5);
    snapshot.machines[0].guest_ram_resident_bytes = None;
    let legacy = render(&snapshot);
    assert!(legacy.contains("VMs:  16384 MiB allocated, guest RAM of 1 not read\n"), "{legacy}");
    assert!(!legacy.contains("guest RAM resident"));
    assert!(legacy.contains("16384 MiB  guest RAM not read"));
    assert!(legacy.contains("process: 14.00 GiB VMM RSS*, 26.00 GiB VMM footprint*"));
    let off = &mut snapshot.machines[0];
    (off.running, off.resident_memory_bytes, off.phys_footprint_bytes) = (false, None, None);
    let off = render(&snapshot);
    assert!(!off.contains("not read") && !off.contains("process:") && !off.contains('*'), "{off}");
}

#[test]
fn system_disk_virtio_round_trip_and_rejection() {
    let dir = scratch();
    let machines = dir.0.join("Machines");
    for kind in ["windows", "linux"] {
        let folder = machines.join(kind);
        fs::create_dir_all(&folder).unwrap();
        for file in ["disk.img", "code.fd", "vars.fd"] {
            fs::write(folder.join(file), b"payload").unwrap();
        }
        let settings = serde_json::json!({
            "name": kind, "kind": kind, "cores": 4, "memory_mb": 2048,
            "disk": "disk.img", "firmware_code": "code.fd", "firmware_vars": "vars.fd"
        });
        fs::write(folder.join(store::MACHINE_FILE), settings.to_string()).unwrap();
    }
    assert!(run_str(&machines, &["set", "windows", "system-disk-virtio", "on"]).is_err());
    assert!(run_str(&machines, &["show", "linux"]).unwrap().contains("System disk:     nvme"));
    let before = run_str(&machines, &["command", "linux"]).unwrap();
    assert!(before.contains("--disk-controller") && before.contains("nvme"), "{before}");

    run_str(&machines, &["set", "linux", "system-disk-virtio", "on"]).unwrap();
    assert!(run_str(&machines, &["show", "linux"]).unwrap().contains("System disk:     virtio-blk-iothread"));
    assert!(run_str(&machines, &["show", "linux"]).unwrap().contains("VMM:             auto"));
    run_str(&machines, &["set", "linux", "vmm", "qemu"]).unwrap();
    assert!(run_str(&machines, &["show", "linux"]).unwrap().contains("VMM:             auto"));
    run_str(&machines, &["set", "linux", "vmm", "guesthouse-vmm"]).unwrap();
    assert!(run_str(&machines, &["show", "linux"]).unwrap().contains("VMM:             guesthouse-vmm"));
    assert!(run_str(&machines, &["set", "linux", "vmm", "invalid"]).is_err());
    run_str(&machines, &["set", "linux", "vmm", "auto"]).unwrap();
    let after = run_str(&machines, &["command", "linux"]).unwrap();
    assert!(after.contains("--disk-controller") && after.contains("virtio"), "{after}");

    // Preserved across duplicate and export/import.
    let copy = crate::duplicate::duplicate(&machines, "linux", "Linux Copy", false).unwrap();
    let archive = dir.0.join("linux.guesthouse");
    crate::carry::export(&machines, "linux", &archive).unwrap();
    let imported = crate::carry::import(&machines, &archive, None, None).unwrap();
    for id in ["linux", &copy, &imported] {
        let m = store::find(&machines, id).unwrap();
        assert!(m.system_disk_virtio, "{id}");
        assert!(m.launch.unwrap().system_disk_virtio, "{id}");
    }

    // Rejected while running.
    let run = store::run_folder(&machines, "linux");
    fs::create_dir_all(&run).unwrap();
    let pid = run.join(crate::agent::PID_FILE);
    let me = crate::process::identify(std::process::id() as i32).unwrap();
    crate::process::write_file(&pid, &me).unwrap();
    assert!(run_str(&machines, &["set", "linux", "system-disk-virtio", "off"]).is_err());
    fs::remove_file(pid).unwrap();

    run_str(&machines, &["set", "linux", "system-disk-virtio", "off"]).unwrap();
    assert_eq!(run_str(&machines, &["command", "linux"]).unwrap(), before);
    let saved: serde_json::Value =
        serde_json::from_slice(&fs::read(machines.join("linux").join(store::MACHINE_FILE)).unwrap()).unwrap();
    assert!(saved.get("system_disk_virtio").is_none());
}

#[test]
fn tso_is_kept_as_chosen_and_the_guest_hears_of_it_only_when_it_is_on() {
    let dir = scratch();
    let machines = dir.0.join("Machines");
    for kind in ["linux", "windows"] {
        let folder = machines.join(kind);
        fs::create_dir_all(&folder).unwrap();
        let settings = serde_json::json!({
            "name": kind, "kind": kind, "cores": 6, "memory_mb": 4096,
            "disk": "main.img", "firmware_code": "code.fd", "firmware_vars": "vars.fd", "future": 17
        });
        fs::write(folder.join(store::MACHINE_FILE), settings.to_string()).unwrap();
        let file = folder.join(store::MACHINE_FILE);
        let set = |value| run_str(&machines, &["set", kind, "tso", value]);
        let check = |mode: &str, saved: Option<bool>| {
            let json: serde_json::Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
            assert_eq!(json["future"], 17);
            assert_eq!(json.get("tso"), saved.map(serde_json::Value::Bool).as_ref());
            let shown = run_str(&machines, &["show", kind]).unwrap();
            assert!(shown.contains(&format!("TSO:             {mode}\n")));
            assert_eq!(shown.contains("System disk:"), kind == "linux");
            let command = run_str(&machines, &["command", kind]).unwrap();
            let enabled = saved == Some(true);
            assert!(command.contains(&format!("--tso \\\n  {}", u8::from(enabled))));
            assert_eq!(command.contains("opt/com.ruxn.guesthouse/tso=1"), kind == "linux" && enabled);
        };
        check("auto (off)", None);
        set("on").unwrap();
        assert!(matches!(set("maybe"), Err(Problem::Usage(_))));
        check("on", Some(true));
        set("off").unwrap();
        check("off", Some(false));
        set("on").unwrap();
        set("auto").unwrap();
        check("auto (off)", None);
    }
}

#[test]
fn nested_setting_round_trips_updates_show_and_command_and_rejects_windows() {
    let dir = scratch();
    let machines = dir.0.join("Machines");
    for kind in ["linux", "windows"] {
        let folder = machines.join(kind);
        fs::create_dir_all(&folder).unwrap();
        let settings = serde_json::json!({
            "name": kind, "kind": kind, "cores": 4, "memory_mb": 4096,
            "disk": "main.img", "firmware_code": "code.fd", "firmware_vars": "vars.fd", "future": 17
        });
        fs::write(folder.join(store::MACHINE_FILE), settings.to_string()).unwrap();
    }
    let file = machines.join("linux").join(store::MACHINE_FILE);
    let set = |value| run_str(&machines, &["set", "linux", "nested", value]);
    let check = |saved: Option<bool>| {
        let json: serde_json::Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
        assert_eq!(json["future"], 17);
        assert_eq!(json.get("nested"), saved.map(serde_json::Value::Bool).as_ref());
        let enabled = saved == Some(true);
        let shown = run_str(&machines, &["show", "linux"]).unwrap();
        assert_eq!(shown.contains("Nested:          on\n"), enabled);
        let command = run_str(&machines, &["command", "linux"]).unwrap();
        assert_eq!(command.contains("--nested \\\n  1"), enabled);
    };
    check(None);
    set("on").unwrap();
    assert!(matches!(set("maybe"), Err(Problem::Usage(_))));
    check(Some(true));
    set("off").unwrap();
    check(Some(false));
    set("on").unwrap();
    set("default").unwrap();
    check(None);

    assert!(!run_str(&machines, &["show", "windows"]).unwrap().contains("Nested:"));
    for mode in ["on", "off", "default"] {
        assert!(matches!(
            run_str(&machines, &["set", "windows", "nested", mode]),
            Err(Problem::Failed(msg)) if msg.contains("Linux")
        ));
    }
}

#[test]
fn cli_recipes_list_new_set_up_for_and_show_work() {
    let dir = scratch();
    let machines = dir.0.join("Machines");
    let yours = crate::recipes::yours_folder(&machines);
    fs::create_dir_all(&machines).unwrap();
    fs::create_dir_all(&yours).unwrap();
    fs::write(
        yours.join("devbox.toml"),
        r#"
name = "Dev Box"
description = "Compilers and shell tools"
guest = "ubuntu"

[settings]
cores = 4
ram_gib = 4

[steps]
packages = ["git"]
"#,
    )
    .unwrap();
    let disk = dir.0.join("base.img");
    let code = dir.0.join("edk2-aarch64-code.fd");
    let vars = dir.0.join("edk2-aarch64-vars.fd");
    fs::write(&disk, b"disk").unwrap();
    fs::write(&code, b"code").unwrap();
    fs::write(&vars, b"vars").unwrap();

    let listed = run_str(&machines, &["recipes"]).unwrap();
    assert!(listed.contains("yours/devbox") && listed.contains("Dev Box"));

    // User-owned recipe requires --yes in CLI.
    let err = run_str(
        &machines,
        &[
            "new",
            "DevVM",
            "--disk-image",
            disk.to_str().unwrap(),
            "--code",
            code.to_str().unwrap(),
            "--vars",
            vars.to_str().unwrap(),
            "--set-up-for",
            "devbox",
        ],
    )
    .unwrap_err();
    assert!(matches!(err, Problem::Usage(msg) if msg.contains("--yes")));

    let created = run_str(
        &machines,
        &[
            "new",
            "DevVM",
            "--disk-image",
            disk.to_str().unwrap(),
            "--code",
            code.to_str().unwrap(),
            "--vars",
            vars.to_str().unwrap(),
            "--set-up-for",
            "devbox",
            "--yes",
        ],
    )
    .unwrap();
    assert!(created.contains("Created machine `DevVM`"));
    let shown = run_str(&machines, &["show", "DevVM"]).unwrap();
    assert!(shown.contains("Recipe:") && shown.contains("Dev Box"));
    let listing = store::list(&machines).unwrap();
    let machine = listing.machines.iter().find(|m| m.name == "DevVM").expect("machine created");
    let chosen = crate::recipes::read_chosen(Path::new(&machine.folder)).expect("recipe.json persisted");
    assert_eq!(chosen.recipe.name, "Dev Box");
}

#[test]
fn legacy_linux_9p_share_command_promotes_to_virtiofs_without_virtio9p() {
    let dir = scratch();
    let machines = dir.0.join("Support/Machines");
    let shared = dir.0.join("Shared");
    fs::create_dir_all(&shared).unwrap();
    let canonical = fs::canonicalize(&shared).unwrap();

    for (id, extra) in [("explicit-false", r#", "shared_folder_virtiofs": false"#), ("omitted", "")] {
        let vm = machines.join(id);
        fs::create_dir_all(&vm).unwrap();
        let raw = format!(
            r#"{{"name": "{id}", "kind": "linux", "cores": 2, "memory_mb": 2048,
                "disk": "disk.img", "firmware_code": "code.fd", "firmware_vars": "vars.fd",
                "shared_folder": "{}", "shared_folder_read_only": true{extra}}}"#,
            shared.display()
        );
        fs::write(vm.join(store::MACHINE_FILE), raw).unwrap();

        let machine = store::find(&machines, id).unwrap();
        assert!(!machine.shared_folder_virtiofs);
        let mut launch = machine.launch.clone().unwrap();
        populate_share_for_command(&machines, &machine, &mut launch).unwrap();
        let sf = launch.shared_folder.as_ref().expect("shared folder populated");
        assert_eq!(sf.path, canonical);
        assert!(sf.read_only);
        assert!(matches!(
            sf.way,
            launch::ShareWay::VirtioFs { cache_ms: store::DEFAULT_VIRTIOFS_CACHE_MS, iothread: true, .. }
        ));
        assert!(launch.bus_services.fs);

        let cmd = run_str(&machines, &["command", id]).unwrap();
        assert!(cmd.contains("guesthouse-vmm"), "{cmd}");
        assert!(cmd.contains("input+stream+fs"), "{cmd}");
        assert!(cmd.contains("--fs-path"), "{cmd}");
        assert!(cmd.contains(&canonical.display().to_string()), "{cmd}");
        assert!(cmd.contains("--fs-tag"), "{cmd}");
        assert!(cmd.contains(launch::VIRTIOFS_TAG), "{cmd}");
        assert!(cmd.contains("--fs-cache-ms \\\n  1000"), "{cmd}");
    }
}

#[test]
fn command_enforces_share_restrictions_and_mandatory_confinement() {
    let dir = scratch();
    let support = dir.0.join("Support");
    let machines = support.join("Machines");
    let shared = dir.0.join("Shared");
    fs::create_dir_all(&shared).unwrap();

    let write_vm = |id: &str, json: serde_json::Value| {
        let vm = machines.join(id);
        fs::create_dir_all(&vm).unwrap();
        fs::write(vm.join(store::MACHINE_FILE), json.to_string()).unwrap();
    };

    // 1. Missing legacy shared folder returns descriptive share_problem error (not bare os error 2).
    let missing = dir.0.join("DoesNotExist");
    write_vm(
        "missing-share",
        serde_json::json!({
            "name": "MissingShare", "kind": "linux", "cores": 2, "memory_mb": 2048,
            "disk": "disk.img", "firmware_code": "code.fd", "firmware_vars": "vars.fd",
            "shared_folder": missing, "shared_folder_virtiofs": false
        }),
    );
    let err = run_str(&machines, &["command", "missing-share"]).unwrap_err();
    assert!(
        matches!(&err, Problem::Failed(msg) if msg.contains("is missing") && msg.contains("DoesNotExist")),
        "expected descriptive missing-folder error, got {err:?}"
    );

    // 2. Symlink redirected to Guesthouse's support directory is rejected identically to agent startup.
    let link = dir.0.join("EvilLink");
    std::os::unix::fs::symlink(&support, &link).unwrap();
    write_vm(
        "evil-link",
        serde_json::json!({
            "name": "EvilLink", "kind": "linux", "cores": 2, "memory_mb": 2048,
            "disk": "disk.img", "firmware_code": "code.fd", "firmware_vars": "vars.fd",
            "shared_folder": link, "shared_folder_virtiofs": false
        }),
    );
    let err = run_str(&machines, &["command", "evil-link"]).unwrap_err();
    assert!(
        matches!(&err, Problem::Failed(msg) if msg.contains("application support")),
        "expected support-folder overlap refusal, got {err:?}"
    );

    // 3. Offline Linux VM with require_confinement=true + shared folder refuses to emit unconfined command.
    write_vm(
        "confined-share",
        serde_json::json!({
            "name": "ConfinedShare", "kind": "linux", "cores": 2, "memory_mb": 2048,
            "disk": "disk.img", "firmware_code": "code.fd", "firmware_vars": "vars.fd",
            "network": { "mode": "none" }, "sound": false,
            "shared_folder": shared, "shared_folder_virtiofs": false,
            "require_confinement": true
        }),
    );
    let err = run_str(&machines, &["command", "confined-share"]).unwrap_err();
    assert!(
        matches!(&err, Problem::Failed(msg) if msg.contains("require_confinement=true")),
        "expected confinement refusal for unsupervised FS, got {err:?}"
    );

    // 4. Offline, muted Linux VM with require_confinement=true and no shared folder still emits --require-sandbox 1.
    write_vm(
        "confined-clean",
        serde_json::json!({
            "name": "ConfinedClean", "kind": "linux", "cores": 2, "memory_mb": 2048,
            "disk": "disk.img", "firmware_code": "code.fd", "firmware_vars": "vars.fd",
            "network": { "mode": "none" }, "sound": false,
            "require_confinement": true
        }),
    );
    let cmd = run_str(&machines, &["command", "confined-clean"]).unwrap();
    assert!(cmd.contains("--require-sandbox \\\n  1"), "{cmd}");
}

#[test]
fn set_network_off_alias_selects_none_mode() {
    let temp = tempfile::tempdir().unwrap();
    let machines = temp.path().join("Machines");
    let vm_dir = machines.join("net-test");
    fs::create_dir_all(&vm_dir).unwrap();
    fs::write(vm_dir.join("disk.img"), b"").unwrap();
    fs::write(vm_dir.join("code.fd"), b"").unwrap();
    fs::write(vm_dir.join("vars.fd"), b"").unwrap();
    fs::write(
        vm_dir.join("machine.json"),
        serde_json::json!({
            "name": "NetTest", "kind": "linux", "cores": 2, "memory_mb": 2048,
            "disk": "disk.img", "firmware_code": "code.fd", "firmware_vars": "vars.fd",
            "network": { "mode": "nat" }
        })
        .to_string(),
    )
    .unwrap();
    let _ = run_str(&machines, &["set", "net-test", "network", "off"]).unwrap();
    let saved: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(vm_dir.join("machine.json")).unwrap()).unwrap();
    assert_eq!(saved["network"]["mode"], "none");
}

#[test]
fn stop_and_off_on_stopped_vm_succeed_with_already_off() {
    let dir = scratch();
    let machines = dir.0.join("Machines");
    let folder = machines.join("stopped");
    fs::create_dir_all(&folder).unwrap();
    fs::write(
        folder.join(store::MACHINE_FILE),
        serde_json::json!({
            "name": "Stopped", "kind": "linux", "cores": 2, "memory_mb": 2048,
            "disk": "disk.img", "firmware_code": "code.fd", "firmware_vars": "vars.fd"
        })
        .to_string(),
    )
    .unwrap();

    for cmd in ["stop", "off"] {
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run_cli_with_io(&machines, &argv(&[cmd, "stopped"]), &mut out, &mut err, false);
        assert_eq!(code, 0, "{cmd} text failed: {}", String::from_utf8_lossy(&err));
        assert!(String::from_utf8_lossy(&out).contains("is already off."), "{cmd}: {:?}", out);

        let mut json_out = Vec::new();
        let mut json_err = Vec::new();
        let code = run_cli_with_io(
            &machines,
            &argv(&[cmd, "stopped", "--json"]),
            &mut json_out,
            &mut json_err,
            false,
        );
        assert_eq!(code, 0, "{cmd} json failed: {}", String::from_utf8_lossy(&json_err));
        let val: serde_json::Value = serde_json::from_slice(&json_out).unwrap();
        assert_eq!(val["id"], "stopped");
        assert_eq!(val["name"], "Stopped");
        assert_eq!(val["state"], "off");
        assert_eq!(val["forced"], cmd == "off");
        assert_eq!(val["already_off"], true);
        assert!(val["note"].is_null());
    }
}

#[test]
fn list_json_remote_view_reports_live_listener_and_null_when_stopped() {
    let dir = scratch();
    let machines = dir.0.join("Machines");
    for (id, rv, port) in [("plain", false, None), ("shared", true, Some(5900))] {
        let folder = machines.join(id);
        fs::create_dir_all(&folder).unwrap();
        let mut cfg = serde_json::json!({
            "name": id, "kind": "linux", "cores": 2, "memory_mb": 2048,
            "disk": "disk.img", "firmware_code": "code.fd", "firmware_vars": "vars.fd",
            "allow_remote_view": rv
        });
        if let Some(p) = port {
            cfg["remote_port"] = p.into();
        }
        fs::write(folder.join(store::MACHINE_FILE), cfg.to_string()).unwrap();
    }

    let list_json = || -> serde_json::Value {
        let text = run_str(&machines, &["list", "--json"]).unwrap();
        serde_json::from_str(&text).unwrap()
    };
    let find_item = |v: &serde_json::Value, id: &str| {
        v.as_array().unwrap().iter().find(|m| m["id"] == id).unwrap().clone()
    };

    let initial = list_json();
    assert!(find_item(&initial, "plain")["remote_view"].is_null());
    assert_eq!(
        find_item(&initial, "shared")["remote_view"],
        serde_json::json!({ "port": 5900, "address": null, "fingerprint": null })
    );

    let run_dir = store::run_folder(&machines, "shared");
    fs::create_dir_all(&run_dir).unwrap();
    let me = crate::process::identify(std::process::id() as i32).unwrap();
    crate::process::write_file(&run_dir.join(crate::remote::PID_FILE), &me).unwrap();
    let fp = "ab".repeat(32);
    fs::write(
        run_dir.join(crate::remote::LOG_FILE),
        format!(
            "rmhost: remoteman host \"shared\" listening: 0.0.0.0:5907\t{fp} (address, fingerprint), pairing off\n"
        ),
    )
    .unwrap();

    let live = list_json();
    let expected_addr = guesthouse_relay::lan_address().map(|ip| ip.to_string());
    assert_eq!(
        find_item(&live, "shared")["remote_view"],
        serde_json::json!({ "port": 5907, "address": expected_addr, "fingerprint": fp })
    );
}

#[test]
fn missing_machines_folder_non_json_exec_returns_125() {
    let mut out = Vec::new();
    let mut err = Vec::new();
    let code = report_missing_machines_folder(&argv(&["exec", "vm", "--", "id"]), &mut out, &mut err);
    assert_eq!(code, 125);
    assert!(out.is_empty());

    let mut json_out = Vec::new();
    let mut json_err = Vec::new();
    let code = report_missing_machines_folder(
        &argv(&["exec", "--json", "vm", "--", "id"]),
        &mut json_out,
        &mut json_err,
    );
    assert_eq!(code, 125);
    let val: serde_json::Value = serde_json::from_slice(&json_out).unwrap();
    assert_eq!(val["error"], "start_failed");
    assert!(val["exit_code"].is_null());
    assert!(val.get("timed_out").is_none());
}
