// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
use super::stand_in::fake_process;
use super::*;
use crate::testing::{Scratch, scratch_context};

fn daemon_words(context: &Context) -> [String; 2] {
    [
        context.paths.binary("guesthouse-daemon").display().to_string(),
        context.paths.runtime.display().to_string(),
    ]
}

fn fake_daemon(context: &Context, pid: u32, slot: u8, mapped: &str) {
    let [program, base] = daemon_words(context);
    fake_process(context, pid, &[&program, &base], &[&format!("GUESTHOUSE_SLOT={slot}")], mapped);
}

#[test]
fn passt_is_found_by_its_pid_and_only_if_it_started_when_noted() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let folder = context.notes_folder(None);
    fs::create_dir_all(&folder).unwrap();
    assert_eq!(passt_pid(&context, None), None);
    fs::write(folder.join(crate::vm_args::PASST_PID_FILE), "4242 987654\n").unwrap();
    assert_eq!(passt_pid(&context, None), None, "no such process");
    fake_process(&context, 4242, &["/usr/bin/passt", "--quiet"], &[], "");
    let stat = |started: u32| {
        format!("4242 (passt.avx2) S 1 4242 4242 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 {started} 1 2")
    };
    let stat_file = context.processes.join("4242/stat");
    fs::write(&stat_file, stat(1_000_000)).unwrap();
    assert_eq!(passt_pid(&context, None), None, "a pid given to something else since");
    fs::write(&stat_file, stat(987_654)).unwrap();
    assert_eq!(passt_pid(&context, None), Some(4242));
    assert_eq!(passt_pid(&context, Some(slots::number(1))), None);
}

#[test]
fn memory_held_by_another_vm_is_not_ours_to_clean_up() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let (first, second) = (slots::first(), slots::number(1));
    let memory = context.paths.shared_file("ram", first);
    let memory_1 = context.paths.shared_file("ram", second);
    assert_eq!(leftovers(&context, Some(first)), None);
    assert!(!memory_taken(&context, Some(first)));
    fs::write(&memory, "").unwrap();
    let inode = fs::metadata(&memory).unwrap().ino();
    assert_eq!(leftovers(&context, Some(first)), Some(inode), "with no one holding it, it is a leftover");
    let text = memory.display().to_string();
    fake_daemon(&context, 100, 0, &text);
    assert_eq!(
        leftovers(&context, Some(first)),
        Some(inode),
        "our own daemon still holds it after a shutdown"
    );
    fake_process(
        &context,
        200,
        &["/mnt/other/guesthouse-daemon", "/mnt/other/run"],
        &["GUESTHOUSE_SLOT=0"],
        &text,
    );
    assert!(memory_taken(&context, Some(first)), "another install's daemon is another VM");
    assert_eq!(leftovers(&context, Some(first)), None);
    fs::remove_dir_all(context.processes.join("200")).unwrap();
    fs::write(&memory_1, "").unwrap();
    fake_daemon(&context, 201, 1, &memory_1.display().to_string());
    assert_eq!(leftovers(&context, Some(second)), Some(fs::metadata(&memory_1).unwrap().ino()));
    assert!(!memory_taken(&context, Some(first)), "slot 1's file must not count for slot 0");
    fake_daemon(&context, 202, 1, &text);
    assert!(memory_taken(&context, Some(first)), "and slot 1's daemon is no business of slot 0's memory");
    fs::remove_dir_all(context.processes.join("202")).unwrap();
    fake_process(&context, 300, &["/else/qemu", "-name", "gpupv"], &[], &format!("{text} (deleted)"));
    assert_eq!(leftovers(&context, Some(first)), None, "deleted or not, the name counts");
    assert!(all_leftovers(&context).is_empty(), "a slot this install never used is left alone");
    let task = task_path(&context, Some(second));
    fs::create_dir_all(task.parent().unwrap()).unwrap();
    fs::write(task, "{}").unwrap();
    let found = all_leftovers(&context);
    assert_eq!(found, BTreeMap::from([(1, fs::metadata(&memory_1).unwrap().ino())]), "each slot for itself");
}

#[test]
fn a_memfd_our_daemon_still_holds_is_a_leftover_and_anyone_elses_a_taken_slot() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let slot = slots::number(1);
    fake_daemon(&context, 100, 1, "/memfd:gpupv-iomem-1 (deleted)");
    assert!(!memory_taken(&context, Some(slot)));
    assert_eq!(leftovers(&context, Some(slot)), Some(42), "nothing else frees it once QEMU has gone");
    assert_eq!(leftovers(&context, Some(slots::first())), None);
    fake_process(&context, 200, &["/other/qemu"], &[], "/memfd:gpupv-ram-1 (deleted)");
    assert!(memory_taken(&context, Some(slot)), "another install's VM is in the slot");
    assert_eq!(leftovers(&context, Some(slot)), None);
}

#[test]
fn a_second_instance_has_no_leftovers() {
    let scratch = Scratch::new();
    let mut context = scratch_context(&scratch);
    fs::write(context.paths.shared_file("ram", slots::first()), "").unwrap();
    context.paths.own_run = Some(scratch.path("second"));
    assert_eq!(leftovers(&context, None), None);
}

#[test]
fn a_vm_is_found_by_program_and_run_folder() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let qemu = context.paths.qemu.display().to_string();
    let socket =
        format!("unix:{}/qmp.sock,server=on,wait=off", context.paths.run_folder(slots::number(2)).display());
    fake_process(
        &context,
        50,
        &[&qemu, "-qmp", &socket, "-drive", "if=none,file=/d,,e,format=qcow2"],
        &[],
        "",
    );
    fake_process(&context, 51, &["/other/qemu", "-qmp", &socket], &[], "");
    assert_eq!(running_slots(&context), BTreeMap::from([(2, 50)]));
    assert_eq!(qemu_pid(&context, Some(slots::number(2))), Some(50));
    assert_eq!(qemu_pid(&context, None), None);
    let machine = Machine::new("x", "x", "/d,e", "/v");
    assert_eq!(running_machine(&context, &machine).map(|(slot, qemu)| (slot, qemu.seen.pid)), Some((2, 50)));
    assert!(running_machine(&context, &Machine::new("y", "y", "/d", "/v")).is_none());
}

#[test]
fn a_macos_guest_on_its_own_qemu_is_found_too() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let qemu = crate::macos_part::file(&context.paths, MACOS_QEMU).display().to_string();
    let socket =
        format!("unix:{}/qmp.sock,server=on,wait=off", context.paths.run_folder(slots::number(1)).display());
    let disk = "id=disk,if=none,file=/m/mac/disk.qcow2,format=qcow2";
    fake_process(&context, 60, &[&qemu, "-drive", disk, "-qmp", &socket], &[], "");
    let mac = Machine::new("mac", "Mac", "/m/mac/disk.qcow2", "/m/mac/OVMF_VARS.fd");
    assert_eq!(running_machine(&context, &mac).map(|(slot, qemu)| (slot, qemu.seen.pid)), Some((1, 60)));
}

#[test]
fn a_child_qemu_has_forked_is_not_taken_for_the_vm() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let qemu = context.paths.qemu.display().to_string();
    let socket = format!("unix:{}/qmp.sock,server=on", context.run_folder(None).display());
    let words = [qemu.as_str(), "-qmp", &socket, "-drive", "file=/d,format=qcow2"];
    fake_process(&context, 500, &words, &[], "");
    // Pids are read as names, so this one comes first, and it started later.
    fake_process(&context, 1000, &words, &[], "");
    fake_process(&context, 9000, &words, &[], "");
    crate::process_stat::stand_in::write_stat(&context, 1000, 'R', 600);
    assert_eq!(running_slots(&context), BTreeMap::from([(0, 500)]));
    assert_eq!(qemu_pid(&context, None), Some(500));
    let machine = Machine::new("x", "x", "/d", "/v");
    assert_eq!(running_machine(&context, &machine).map(|(_, qemu)| qemu.seen.pid), Some(500));
}

#[test]
fn a_qemu_seen_before_runs_until_its_words_go_or_it_ends() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    fake_process(&context, 500, &["anything"], &[], "");
    let seen = Seen::now(&context, 500).unwrap();
    assert!(still_running(&context, seen));
    fs::write(context.processes.join("500/cmdline"), "").unwrap();
    assert!(!still_running(&context, seen), "it's ending, and has given its words back");
    fake_process(&context, 500, &["anything"], &[], "");
    crate::process_stat::stand_in::write_stat(&context, 500, 'S', 900);
    assert!(!still_running(&context, seen), "the pid is another process's now");
}

#[test]
fn a_qemu_that_has_ended_is_not_running() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let qemu = context.paths.qemu.display().to_string();
    let socket = format!("unix:{}/qmp.sock,server=on", context.run_folder(None).display());
    fake_process(&context, 500, &[&qemu, "-qmp", &socket], &[], "");
    crate::process_stat::stand_in::write_stat(&context, 500, 'Z', 500);
    assert!(running_slots(&context).is_empty());
}

#[test]
fn native_guesthouse_vmm_is_detected_with_exe_note_and_max_ram_gib() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let run0 = context.paths.run_folder(slots::first());
    let run1 = context.paths.run_folder(slots::number(1));
    let run2 = context.paths.run_folder(slots::number(2));
    let run3 = context.paths.run_folder(slots::number(3));

    // Slot 0: QEMU VM.
    let qemu = context.paths.qemu.display().to_string();
    let qmp0 = format!("unix:{}/qmp.sock,server=on", run0.display());
    fake_process(
        &context,
        100,
        &[&qemu, "-m", "8G", "-qmp", &qmp0, "-drive", "file=/vm/qemu.qcow2,format=qcow2"],
        &[],
        "",
    );

    // Slot 1: native `guesthouse-vmm` detected by cmdline argv[0] (fake `/proc` without `exe`).
    let vmm_sock1 = run1.join(VMM_CONTROL_SOCKET).display().to_string();
    fake_process(
        &context,
        200,
        &[
            "/usr/libexec/guesthouse/guesthouse-vmm",
            "--run-dir",
            run1.to_str().unwrap(),
            "--vmm-sock",
            &vmm_sock1,
            "--memory-mb",
            "16384",
            "--disk",
            "/vm/native.raw",
        ],
        &[],
        "",
    );

    // Slot 2: native `guesthouse-vmm` verified via `/proc/<pid>/exe` (even with custom argv[0]).
    let vmm_pid2 = run2.join(VMM_PID_FILE).display().to_string();
    fake_process(
        &context,
        300,
        &["/custom/launcher", "--pid-file", &vmm_pid2, "--memory-mb", "8192", "--disk", "/vm/exe.raw"],
        &[],
        "",
    );
    std::os::unix::fs::symlink("/usr/libexec/guesthouse/guesthouse-vmm", context.processes.join("300/exe"))
        .unwrap();

    // Slot 3: spoofed bare `comm == "guesthouse-vmm"` without matching argv[0], exe, or note is REJECTED.
    let vmm_pid3 = run3.join(VMM_PID_FILE).display().to_string();
    fake_process(
        &context,
        301,
        &["/usr/bin/sleep", "--pid-file", &vmm_pid3, "--disk", "/vm/spoof.raw"],
        &[],
        "",
    );
    fs::write(context.processes.join("301/comm"), "guesthouse-vmm\n").unwrap();

    // Spoofed argv[0] == `guesthouse-vmm` whose `/proc/<pid>/exe` is `/usr/bin/sleep` is REJECTED.
    fake_process(
        &context,
        302,
        &["/usr/libexec/guesthouse/guesthouse-vmm", "--pid-file", &vmm_pid3, "--disk", "/vm/spoof2.raw"],
        &[],
        "",
    );
    std::os::unix::fs::symlink("/usr/bin/sleep", context.processes.join("302/exe")).unwrap();

    assert_eq!(running_slots(&context), BTreeMap::from([(0, 100), (1, 200), (2, 300)]));
    assert_eq!(qemu_pid(&context, Some(slots::first())), Some(100));
    assert_eq!(qemu_pid(&context, Some(slots::number(1))), Some(200));
    assert_eq!(qemu_pid(&context, Some(slots::number(2))), Some(300));
    assert_eq!(qemu_pid(&context, Some(slots::number(3))), None);

    let native_machine = Machine::new("native", "Native", "/vm/native.raw", "/v");
    let (slot, found) = running_machine(&context, &native_machine).unwrap();
    assert_eq!((slot, found.seen.pid), (1, 200));
    assert!(found.is_native_vmm());
    assert_eq!(found.boot_ram_gib(), Some(16));
    assert_eq!(found.max_ram_gib(), Some(16), "native max_ram_gib must fall back to --memory-mb");

    // Running native VM must NOT block `startup_ram` sizing for another VM.
    let mut other =
        Machine { automatic_ram: true, ram_gib: 8, ..Machine::new("other", "Other", "/vm/other.raw", "/v") };
    other.kind = crate::machine::Kind::Windows;
    let other_budget = crate::startup_ram::for_start(&context, &other);
    assert!(other_budget.is_ok(), "running native VM must not block startup_ram: {other_budget:?}");

    let exe_machine = Machine::new("exe", "Exe", "/vm/exe.raw", "/v");
    assert_eq!(running_machine(&context, &exe_machine).map(|(s, q)| (s, q.seen.pid)), Some((2, 300)));
}

#[test]
fn a_vmm_in_bubblewrap_is_the_vm_and_bubblewrap_is_only_until_the_vmm_is_there() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let run = context.paths.run_folder(slots::first());
    let sock = run.join(VMM_CONTROL_SOCKET).display().to_string();
    let vmm = ["/usr/libexec/guesthouse/guesthouse-vmm", "--vmm-sock", &sock, "--disk", "/vm/d.raw"];
    let mut wrapped = vec!["/usr/bin/bwrap", "--unshare-user", "--"];
    wrapped.extend(vmm);
    fake_process(&context, 500, &wrapped, &[], "");
    let stat = fs::read_to_string(context.processes.join("500/stat")).unwrap();
    let notes = context.paths.notes_folder(slots::first());
    fs::create_dir_all(&notes).unwrap();
    fs::write(notes.join(VMM_NOTE_FILE), format!("500 {}\n", start_time(&stat).unwrap())).unwrap();
    assert_eq!(qemu_pid(&context, Some(slots::first())), Some(500));

    // Its child, which has the vCPUs' threads and answers on the socket.
    fake_process(&context, 501, &vmm, &[], "");
    assert_eq!(qemu_pid(&context, Some(slots::first())), Some(501));
    let machine = Machine::new("d", "D", "/vm/d.raw", "/v");
    assert_eq!(running_machine(&context, &machine).map(|(_, found)| found.seen.pid), Some(501));
    assert_eq!(qemu_processes(&context).len(), 1);
}

#[test]
fn bus_helper_comm_and_words_recognize_new_and_legacy_names() {
    assert!(is_bus_helper_comm("guesthouse-bus-helper"));
    assert!(is_bus_helper_comm("guesthouse-bus-"));
    assert!(is_bus_helper_comm("guesthouse-bus-\n"));
    assert!(is_bus_helper_comm("guesthouse-kosm-helper"));
    assert!(is_bus_helper_comm("guesthouse-kosm"));
    assert!(is_bus_helper_comm("guesthouse-kosm\n"));
    assert!(!is_bus_helper_comm("guesthouse-vmm"));
    assert!(!is_bus_helper_comm("guesthouse-bus"));
    assert!(!is_bus_helper_comm("sleep"));
    assert!(!is_bus_helper_comm(""));

    let words = |args: &[&str]| args.iter().map(|arg| arg.as_bytes().to_vec()).collect::<Vec<_>>();
    assert!(is_bus_helper_words(&words(&["/usr/libexec/guesthouse/guesthouse-bus-helper", "net-helper"])));
    assert!(is_bus_helper_words(&words(&["guesthouse-bus-helper"])));
    assert!(is_bus_helper_words(&words(&["/usr/libexec/guesthouse/guesthouse-kosm-helper", "net-helper"])));
    assert!(is_bus_helper_words(&words(&["guesthouse-kosm-helper"])));
    assert!(!is_bus_helper_words(&words(&["/usr/libexec/guesthouse/guesthouse-vmm"])));
    assert!(!is_bus_helper_words(&words(&["/usr/bin/sleep"])));
    assert!(!is_bus_helper_words(&[]));
}

#[test]
fn bus_helper_processes_require_verified_note_exe_or_cmdline_never_bare_comm() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let run0 = context.paths.run_folder(slots::first());
    let run1 = context.paths.run_folder(slots::number(1));
    let notes0 = context.paths.notes_folder(slots::first());
    fs::create_dir_all(&notes0).unwrap();

    let net0 = run0.join("bus-net.sock").display().to_string();
    let audio0 = run0.join("bus-audio.sock").display().to_string();
    let fs0 = run0.join("bus-fs.sock").display().to_string();
    let net1 = run1.join("bus-net.sock").display().to_string();
    let legacy_audio0 = run0.join("kosm-audio.sock").display().to_string();

    // 401: fake `/proc` without `exe`, matching `guesthouse-bus-helper` cmdline -> ACCEPTED.
    fake_process(
        &context,
        401,
        &["/usr/libexec/guesthouse/guesthouse-bus-helper", "net-helper", "--socket", &net0],
        &[],
        "",
    );
    // 402: bare truncated `comm == "guesthouse-bus-"` with unrelated argv[0] and no exe/note -> REJECTED.
    fake_process(&context, 402, &["/usr/bin/sleep", "sound-helper", "--sock", &audio0], &[], "");
    fs::write(context.processes.join("402/comm"), "guesthouse-bus-\n").unwrap();

    // 403: slot 1 helper must NOT match slot 0 (`.../run` vs `.../run-1`).
    fake_process(
        &context,
        403,
        &["/usr/libexec/guesthouse/guesthouse-bus-helper", "net-helper", "--socket", &net1],
        &[],
        "",
    );

    // 404: custom argv[0] WITH kernel-verified `/proc/404/exe -> .../guesthouse-bus-helper` -> ACCEPTED.
    fake_process(&context, 404, &["/custom/helper", "sound-helper", "--sock", &audio0], &[], "");
    std::os::unix::fs::symlink(
        "/usr/libexec/guesthouse/guesthouse-bus-helper",
        context.processes.join("404/exe"),
    )
    .unwrap();

    // 405: spoofed argv[0] == `guesthouse-bus-helper` whose `/proc/405/exe` is `/usr/bin/python3` -> REJECTED.
    fake_process(
        &context,
        405,
        &["/usr/libexec/guesthouse/guesthouse-bus-helper", "fs-supervisor", "--socket", &fs0],
        &[],
        "",
    );
    std::os::unix::fs::symlink("/usr/bin/python3", context.processes.join("405/exe")).unwrap();

    // 406: verified via app-owned `(pid, start_time)` note in `<notes>/bus-swtpm.pid` -> ACCEPTED.
    fake_process(&context, 406, &["/usr/bin/swtpm", "socket"], &[], "");
    fs::write(notes0.join(BUS_SWTPM_PID_FILE), "406 406\n").unwrap();

    // 407: stale note whose start_time mismatches `/proc/407/stat` (PID recycled!) -> REJECTED.
    fake_process(&context, 407, &["/usr/bin/unrelated"], &[], "");
    fs::write(notes0.join(BUS_USB_PID_FILE), "407 999999\n").unwrap();

    // 408: legacy `<notes>/kosm-net.pid` note from an earlier release -> ACCEPTED for clean teardown.
    fake_process(&context, 408, &["/usr/libexec/guesthouse/guesthouse-kosm-helper"], &[], "");
    fs::write(notes0.join(LEGACY_KOSM_NET_PID_FILE), "408 408\n").unwrap();

    // 409: legacy `guesthouse-kosm-helper` detected via `/proc/409/exe` -> ACCEPTED.
    fake_process(&context, 409, &["/custom/legacy", "sound-helper", "--sock", &legacy_audio0], &[], "");
    std::os::unix::fs::symlink(
        "/usr/libexec/guesthouse/guesthouse-kosm-helper",
        context.processes.join("409/exe"),
    )
    .unwrap();

    assert_eq!(bus_helper_pids(&context, Some(slots::first())), vec![401, 404, 406, 408, 409]);
    assert_eq!(bus_helper_pids(&context, Some(slots::number(1))), vec![403]);
    assert_eq!(bus_helper_pids(&context, Some(slots::number(2))), Vec::<u32>::new());
}

#[test]
fn gpu_workers_require_verified_note_exe_or_cmdline_never_bare_comm() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let run0 = context.paths.run_folder(slots::first());
    let run1 = context.paths.run_folder(slots::number(1));
    let notes0 = context.paths.notes_folder(slots::first());
    fs::create_dir_all(&notes0).unwrap();

    let nvfwd0 = run0.join("nvfwd.sock").display().to_string();
    let virgl0 = run0.join("virgl.sock").display().to_string();
    let nvfwd1 = run1.join("nvfwd.sock").display().to_string();

    // 501: verified via app-owned `<notes>/nvfwd.pid` `(pid, start_time)` -> ACCEPTED.
    fake_process(
        &context,
        501,
        &["/usr/libexec/guesthouse/guesthouse-nvfwd-worker", "--sock", &nvfwd0],
        &[],
        "",
    );
    fs::write(notes0.join(NVFWD_PID_FILE), "501 501\n").unwrap();

    // 502: verified via app-owned `<notes>/virgl.pid` `(pid, start_time)` -> ACCEPTED.
    fake_process(
        &context,
        502,
        &["/usr/libexec/guesthouse/guesthouse-virgl-worker", "--sock", &virgl0],
        &[],
        "",
    );
    fs::write(notes0.join(VIRGL_PID_FILE), "502 502\n").unwrap();

    // 503: custom argv[0] WITH kernel-verified `/proc/503/exe -> .../guesthouse-nvfwd-worker` -> ACCEPTED.
    fake_process(&context, 503, &["/custom/nvfwd", "--sock", &nvfwd0], &[], "");
    std::os::unix::fs::symlink(
        "/usr/libexec/guesthouse/guesthouse-nvfwd-worker",
        context.processes.join("503/exe"),
    )
    .unwrap();

    // 504: custom argv[0] WITH kernel-verified `/proc/504/exe -> .../guesthouse-virgl-worker` -> ACCEPTED.
    fake_process(&context, 504, &["/custom/virgl", "--sock", &virgl0], &[], "");
    std::os::unix::fs::symlink(
        "/usr/libexec/guesthouse/guesthouse-virgl-worker",
        context.processes.join("504/exe"),
    )
    .unwrap();

    // 505: spoofed argv[0] == `guesthouse-nvfwd-worker` whose `/proc/505/exe` is `/usr/bin/sleep` -> REJECTED.
    fake_process(
        &context,
        505,
        &["/usr/libexec/guesthouse/guesthouse-nvfwd-worker", "--sock", &nvfwd0],
        &[],
        "",
    );
    std::os::unix::fs::symlink("/usr/bin/sleep", context.processes.join("505/exe")).unwrap();

    // 506: spoofed argv[0] == `guesthouse-virgl-worker` whose `/proc/506/exe` is `/usr/bin/python3` -> REJECTED.
    fake_process(
        &context,
        506,
        &["/usr/libexec/guesthouse/guesthouse-virgl-worker", "--sock", &virgl0],
        &[],
        "",
    );
    std::os::unix::fs::symlink("/usr/bin/python3", context.processes.join("506/exe")).unwrap();

    // 507: bare truncated `comm == "guesthouse-nvfw"` with unrelated argv[0] -> REJECTED.
    fake_process(&context, 507, &["/usr/bin/sleep", "--sock", &nvfwd0], &[], "");
    fs::write(context.processes.join("507/comm"), "guesthouse-nvfw\n").unwrap();

    // 508: bare truncated `comm == "guesthouse-virg"` with unrelated argv[0] -> REJECTED.
    fake_process(&context, 508, &["/usr/bin/sleep", "--sock", &virgl0], &[], "");
    fs::write(context.processes.join("508/comm"), "guesthouse-virg\n").unwrap();

    // 509: slot 1 `guesthouse-nvfwd-worker` must NOT match slot 0 (`.../run/` vs `.../run-1/`).
    fake_process(
        &context,
        509,
        &["/usr/libexec/guesthouse/guesthouse-nvfwd-worker", "--sock", &nvfwd1],
        &[],
        "",
    );

    assert_eq!(bus_helper_pids(&context, Some(slots::first())), vec![501, 502, 503, 504]);
    assert_eq!(bus_helper_pids(&context, Some(slots::number(1))), vec![509]);

    // Recycled PID in `nvfwd.pid` (start_time mismatch) is REJECTED.
    let notes1 = context.paths.notes_folder(slots::number(1));
    fs::create_dir_all(&notes1).unwrap();
    fake_process(&context, 510, &["/usr/bin/unrelated"], &[], "");
    fs::write(notes1.join(NVFWD_PID_FILE), "510 999999\n").unwrap();
    // Symlinked `virgl.pid` note is REJECTED by O_NOFOLLOW.
    let spoof_note = scratch.write("spoof-virgl.pid", "510 510\n");
    std::os::unix::fs::symlink(&spoof_note, notes1.join(VIRGL_PID_FILE)).unwrap();
    assert_eq!(bus_helper_pids(&context, Some(slots::number(1))), vec![509]);
}

/// `other` runs in slot 1 with `lent`'s disk as its extra one. Neither is saved, as where another library has them.
#[test]
fn a_vm_is_only_the_machines_whose_disk_it_starts_from() {
    use crate::duplicate::{DISK_IN_USE, removal_problem};
    use crate::machine::{ExtraDisk, Kind};
    use crate::tasks::{State, status};
    use crate::vm_args::{Boot, VmPlan};

    let scratch = Scratch::new();
    let mut context = scratch_context(&scratch);
    context.cpus = crate::host::stand_in::fake_cpus(&scratch, "cpus", &[32768; 16]);
    let slot = slots::number(1);
    let machine = |id: &str| Machine {
        kind: Kind::Plain,
        ..Machine::new(id, id, &format!("/m/{id}.raw"), &format!("/m/{id}.fd"))
    };
    let lent = machine("lent");
    let other = Machine { extra_disks: vec![ExtraDisk::attached(lent.disk.clone())], ..machine("other") };

    let plan = VmPlan::new(&context, &other, Boot::Plain { iso: String::new() }, slot, 0);
    let mut qemu = vec![context.paths.qemu.display().to_string()];
    qemu.extend(plan.qemu_arguments());
    let socket = context.paths.run_folder(slot).join(VMM_CONTROL_SOCKET).display().to_string();
    let native = |main: [&str; 2]| {
        [
            "/usr/libexec/guesthouse/guesthouse-vmm",
            "--vmm-sock",
            &socket,
            main[0],
            main[1],
            "--disk",
            &lent.disk,
        ]
        .map(str::to_owned)
        .to_vec()
    };
    let spec = r#"{"path":"/m/other.raw","controller":"nvme","cow":"auto","flush":"none","scratch_fd":7}"#;
    for words in [qemu, native(["--disk", &other.disk]), native(["--disk-spec", spec])] {
        let words: Vec<&str> = words.iter().map(String::as_str).collect();
        fake_process(&context, 70, &words, &[], "");
        assert_eq!(running_machine(&context, &other).map(|(_, vm)| vm.seen.pid), Some(70), "{words:?}");
        assert!(running_machine(&context, &lent).is_none(), "{words:?}");
        assert_eq!(status(&context, &other).state, State::Running, "{words:?}");
        assert_eq!(status(&context, &lent).state, State::Off, "{words:?}");

        // It is off, and its disk is still not free to be deleted, switched to the other backend or started from.
        assert_eq!(removal_problem(&context, &lent).unwrap().0, DISK_IN_USE);
        assert_eq!(crate::backend_switch::check_off(&context, &lent).unwrap_err().0, DISK_IN_USE);
        let problems = crate::start_checks::start_problems(&context, &lent).unwrap();
        assert!(problems.iter().any(|problem| problem.contains("This machine is running.")), "{problems:?}");
    }
}

#[test]
fn leftovers_detects_lingering_native_helpers_for_all_machine_kinds() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let slot0 = slots::first();
    let slot1 = slots::number(1);
    let run0 = context.paths.run_folder(slot0);
    let run1 = context.paths.run_folder(slot1);
    let notes0 = context.paths.notes_folder(slot0);
    fs::create_dir_all(&notes0).unwrap();

    // No GPU-PV daemon, no /dev/shm files, no VMM: empty slot has no leftovers.
    assert_eq!(leftovers(&context, Some(slot0)), None);
    assert!(all_leftovers(&context).is_empty());

    // A lingering native net helper (e.g. start task killed mid-start) is reported as a leftover.
    let net0 = run0.join("bus-net.sock").display().to_string();
    fake_process(
        &context,
        601,
        &["/usr/libexec/guesthouse/guesthouse-bus-helper", "net-helper", "--socket", &net0],
        &[],
        "",
    );
    fs::write(notes0.join(BUS_NET_PID_FILE), "601 601\n").unwrap();

    let first_token = leftovers(&context, Some(slot0)).expect("lingering helper must be a leftover");
    assert_eq!(all_leftovers(&context), BTreeMap::from([(0, first_token)]));
    assert_eq!(leftovers(&context, Some(slot1)), None, "slot 0 helper must not affect slot 1");

    // Replacing the helper with a new process (different pid/start_time) changes the leftover token.
    fs::remove_dir_all(context.processes.join("601")).unwrap();
    let virgl0 = run0.join("virgl.sock").display().to_string();
    fake_process(
        &context,
        602,
        &["/usr/libexec/guesthouse/guesthouse-virgl-worker", "--sock", &virgl0],
        &[],
        "",
    );
    fs::write(notes0.join(VIRGL_PID_FILE), "602 602\n").unwrap();
    let second_token = leftovers(&context, Some(slot0)).expect("virgl-worker must be a leftover");
    assert_ne!(first_token, second_token);

    // While a VMM runs in slot 0, helpers in slot 0 are NOT leftovers.
    let vmm_sock0 = run0.join(VMM_CONTROL_SOCKET).display().to_string();
    fake_process(
        &context,
        603,
        &[
            "/usr/libexec/guesthouse/guesthouse-vmm",
            "--run-dir",
            run0.to_str().unwrap(),
            "--vmm-sock",
            &vmm_sock0,
        ],
        &[],
        "",
    );
    assert_eq!(leftovers(&context, Some(slot0)), None);
    assert!(all_leftovers(&context).is_empty());
    fs::remove_dir_all(context.processes.join("603")).unwrap();

    // Unnoted swtpm serving slot 1's run folder is detected only in slot 1 (never slot 0).
    let swtpm_ctrl1 = format!("type=unixio,path={}/tpm/tpm.sock", run1.display());
    fake_process(&context, 604, &["/usr/bin/swtpm", "socket", "--tpm2", "--ctrl", &swtpm_ctrl1], &[], "");
    assert_eq!(bus_helper_pids(&context, Some(slot1)), vec![604]);
    assert!(leftovers(&context, Some(slot1)).is_some());
    assert!(!bus_helper_pids(&context, Some(slot0)).contains(&604));
}

#[test]
fn leftover_helpers_do_not_exhaust_free_slots_without_open_app() {
    let scratch = Scratch::new();
    let mut context = scratch_context(&scratch);

    for n in 0..4u8 {
        let run = context.run_folder(Some(slots::number(n)));
        fake_process(
            &context,
            700 + u32::from(n),
            &["/x/guesthouse-bus-helper", "net-helper", "--socket", &format!("{}/net.sock", run.display())],
            &[],
            "",
        );
        assert_eq!(
            crate::tasks::free_slot(&context),
            Some(slots::first()),
            "cut-start helpers in slot {n} must not block free_slot"
        );
    }

    context.slot = slots::number(2);
    assert_eq!(
        crate::tasks::free_slot(&context),
        Some(slots::number(2)),
        "fixed slot with leftover helper must remain reusable by the next start"
    );
}

#[test]
fn reading_a_slot_pid_or_socket_file_does_not_count_as_a_running_vm() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let slot = slots::first();
    context.make_run_folder(Some(slot)).unwrap();
    let run = context.run_folder(Some(slot));

    let vmm_pid = run.join(crate::native_vmm::VMM_PID_FILE).display().to_string();
    let qemu_pid_file = run.join(crate::vm_args::PID_FILE).display().to_string();
    let vmm_sock = run.join(VMM_CONTROL_SOCKET).display().to_string();
    let qmp_unix = format!("unix:{}/qmp.sock,server=on,wait=off", run.display());

    // Inspection tools mentioning slot runtime paths without VM flags must never look like a VM.
    fake_process(&context, 801, &["/usr/bin/tail", "-f", &vmm_pid], &[], "");
    fake_process(&context, 802, &["/usr/bin/less", &qemu_pid_file], &[], "");
    fake_process(&context, 803, &["/usr/bin/stat", &vmm_sock], &[], "");
    assert!(!any_vm_in_slot(&context, Some(slot)), "readers of pid/socket paths must not count as a VM");
    assert_eq!(crate::tasks::free_slot(&context), Some(slot));

    // Real VM CLI flag pairs must still be detected regardless of executable path.
    let real_cases: [&[&str]; 5] = [
        &["/other/qemu", "-qmp", &qmp_unix],
        &["/other/qemu", "-pidfile", &qemu_pid_file],
        &["/other/vmm", "--vmm-sock", &vmm_sock],
        &["/other/vmm", "--pid-file", &vmm_pid],
        &["/other/vmm", "--run-dir", run.to_str().unwrap()],
    ];
    for (idx, words) in real_cases.into_iter().enumerate() {
        let pid = 810 + idx as u32;
        fake_process(&context, pid, words, &[], "");
        assert!(any_vm_in_slot(&context, Some(slot)), "paired VM flag should match: {words:?}");
        fs::remove_dir_all(context.processes.join(pid.to_string())).unwrap();
    }
}

/// Another machine's disk can be an extra one of this VM's.
#[test]
fn a_vm_is_the_machine_s_whose_own_disk_it_starts_from() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let folder = context.paths.run_folder(slots::first());
    let machine = |id: &str| Machine::new(id, id, &format!("/m/{id}.raw"), "/v");
    let (own, extra) = (machine("own"), machine("extra"));
    let run = folder.display().to_string();
    let spec = r#"{"path":"/m/own.raw","controller":"nvme","cow":"auto","flush":"none","scratch_fd":7}"#;
    let native = |main: [&'static str; 2]| {
        [vec!["guesthouse-vmm", "--run-dir"], vec![&run], main.to_vec(), vec!["--disk", "/m/extra.raw"]]
            .concat()
    };
    for words in [native(["--disk", "/m/own.raw"]), native(["--disk-spec", spec])] {
        assert!(words_run_machine_in_folder(&words, &folder, &own));
        assert!(!words_run_machine_in_folder(&words, &folder, &extra));
    }
    // QEMU has each disk as a node, and only the names of those for extra ones say so.
    let node = |name: &str, id: &str| {
        serde_json::json!({"driver": "raw", "node-name": name, "file": {"driver": "file", "filename": format!("/m/{id}.raw")}})
            .to_string()
    };
    let qmp = format!("unix:{run}/qmp.sock,server=on");
    let (first, second) = (node("system", "own"), node("extra1", "extra"));
    let qemu = ["qemu", "-qmp", &qmp, "-blockdev", &first, "-blockdev", &second];
    // The note of the slot can be an earlier VM's, and hides neither.
    for noted in [None, Some("own"), Some("extra"), Some("earlier"), Some("")] {
        if let Some(noted) = noted {
            crate::run_files::plant_note(&folder, crate::vm_host::MACHINE_NOTE, noted);
        }
        assert!(words_run_machine_in_folder(&qemu, &folder, &own), "{noted:?}");
        assert!(!words_run_machine_in_folder(&qemu, &folder, &extra), "{noted:?}");
        assert!(words_run_machine_in_folder(&native(["--disk", "/m/own.raw"]), &folder, &own), "{noted:?}");
    }
    // As a QEMU of another build may have it.
    assert!(words_run_machine_in_folder(
        &["qemu", "-qmp", &qmp, "file=/m/own.raw,format=raw"],
        &folder,
        &own
    ));
}
