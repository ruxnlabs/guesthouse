use super::*;
use crate::log::write_log;
use crate::processes::stand_in::fake_process;
use crate::tasks::{TaskRecord, write_task};
use crate::testing::{Scratch, scratch_context};
use std::fs;
use std::io::Write;

fn words(text: &str) -> Vec<String> {
    text.split_whitespace().map(str::to_owned).collect()
}

fn make(context: &Context, id: &str, name: &str, kind: Kind) -> Machine {
    let machine = Machine { kind, ..Machine::new(id, name, &format!("/d/{id}"), "/v") };
    fs::create_dir_all(machine.folder(context)).unwrap();
    machine.save(context).unwrap();
    machine
}

fn running(context: &Context, machine: &Machine, pid: u32) {
    let qemu = context.paths.qemu.display().to_string();
    let monitor = format!("unix:{}/qmp.sock,server=on", context.run_folder(None).display());
    let disk = format!("file={},format=qcow2", machine.disk);
    fake_process(context, pid, &[&qemu, "-qmp", &monitor, &disk], &[], "");
}

/// For a test that watches its task as a real process in `/proc`. Who holds each slot's memory is
/// still looked for in the scratch folder, so the PC's own VMs leave every slot to the test.
fn watching_real_tasks(context: &mut Context) {
    context.processes = "/proc".into();
}

/// Waits for a task that was started with `--no-wait`, as the next one is refused while it runs.
fn wait_for_the_task(context: &Context) {
    let end = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while crate::tasks::task_alive(context, &crate::tasks::read_task(context, None)) {
        assert!(std::time::Instant::now() < end, "the task did not end");
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

fn said(context: &Context, command: &str) -> (String, std::result::Result<(), Problem>) {
    let mut out = Vec::new();
    let result = run(context, &words(command), &mut out);
    (String::from_utf8(out).unwrap(), result)
}

fn said_io(context: &Context, command: &str) -> (String, String, std::result::Result<(), Problem>) {
    let mut out = Vec::new();
    let mut err = Vec::new();
    let result = run_io(context, &words(command), &mut out, &mut err).map(|code| assert_eq!(code, 0));
    (String::from_utf8(out).unwrap(), String::from_utf8(err).unwrap(), result)
}

fn said_args(context: &Context, arguments: &[&str]) -> (String, String, std::result::Result<(), Problem>) {
    let args: Vec<String> = arguments.iter().map(|word| (*word).to_owned()).collect();
    let mut out = Vec::new();
    let mut err = Vec::new();
    let result = run_io(context, &args, &mut out, &mut err).map(|code| assert_eq!(code, 0));
    (String::from_utf8(out).unwrap(), String::from_utf8(err).unwrap(), result)
}

fn usage_of(command: &str) -> String {
    let scratch = Scratch::new();
    match said(&scratch_context(&scratch), command).1 {
        Err(Problem::Usage(text)) => text,
        other => panic!("{command:?} gave {other:?}"),
    }
}

#[test]
fn the_words_typed_are_checked_before_anything_is_touched() {
    assert_eq!(usage_of(""), USAGE);
    assert!(usage_of("frobnicate").starts_with("guesthouse-vm: there is no command called frobnicate."));
    assert!(usage_of("start").contains("start needs a machine."));
    assert!(usage_of("stop a b").contains("stop takes only a machine."));
    assert!(usage_of("list a").contains("list takes no words, only options."));
    assert!(usage_of("stop a --no-wait").contains("stop has no option --no-wait."));
    assert!(usage_of("start a --wait").contains("start has no option --wait."));
}

#[test]
fn help_is_not_a_mistake() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let expected = format!("{}\n", usage());
    for word in ["--help", "-h", "help"] {
        let (out, result) = said(&context, word);
        assert_eq!((out, result), (expected.clone(), Ok(())));
    }
}

#[test]
fn usage_lists_every_setting_supported_by_set_and_no_others() {
    use std::collections::BTreeSet;
    let marker = "set MACHINE SETTING VALUE  ";
    let start = USAGE.find(marker).expect("set line in USAGE") + marker.len();
    let mut keys = Vec::new();
    for line in USAGE[start..].lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("ram takes ") {
            break;
        }
        for part in trimmed.split(',') {
            let word = part.trim();
            if !word.is_empty() {
                keys.push(word);
            }
        }
    }
    let listed: BTreeSet<&str> = keys.iter().copied().collect();
    assert_eq!(listed.len(), keys.len(), "duplicate key in USAGE: {keys:?}");
    let supported: BTreeSet<&str> = change::SETTINGS.iter().copied().collect();
    assert_eq!(listed, supported);
}

#[test]
fn usage_explains_the_backend_choice_for_a_guided_ubuntu_install() {
    assert!(USAGE.contains("Ubuntu Server installs and starts on the chosen backend"));
    assert!(USAGE.contains("QEMU uses BIOS, native uses UEFI"));
    let lower = USAGE.to_lowercase();
    assert!(!lower.contains("desktop iso") && !lower.contains("as a plain vm"), "{USAGE}");
}

#[cfg(target_arch = "x86_64")]
#[test]
fn usage_reflects_qcow2_opt_in_for_help_empty_args_and_mistakes() {
    const OPT_IN: &str = "Native qcow2 needs an isolated qemu-storage-daemon.";
    const DEFAULT_LINE: &str = "Required for qcow2 to native.";
    if std::env::var("GUESTHOUSE_VMM_QCOW2").as_deref() == Ok("1") {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let (help_out, help_res) = said(&context, "help");
        assert_eq!(help_res, Ok(()));
        for text in [help_out, usage_of(""), usage_of("frobnicate")] {
            assert!(text.contains(OPT_IN) && !text.contains(DEFAULT_LINE), "{text}");
        }
        return;
    }
    assert!(USAGE.contains(DEFAULT_LINE) && !USAGE.contains(OPT_IN));
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", std::thread::current().name().unwrap()])
        .env("GUESTHOUSE_VMM_QCOW2", "1")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success() && stdout.contains("1 passed"), "{stdout}");
}

#[test]
fn a_machine_is_found_by_its_id_or_its_name_in_any_case() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    for (id, name) in [("work", "Office PC"), ("lab", "Lab"), ("lab-2", "LAB")] {
        make(&context, id, name, Kind::Plain);
    }
    assert_eq!(find(&context, "work").unwrap().name, "Office PC");
    assert_eq!(find(&context, "office pc").unwrap().id, "work");
    assert_eq!(find(&context, "lab").unwrap().id, "lab", "an id beats a name that reads the same");
    assert_eq!(find(&context, "lab-2").unwrap().name, "LAB");
}

#[test]
fn a_name_that_fits_two_machines_lists_them() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    make(&context, "one", "Lab", Kind::Plain);
    make(&context, "two", "LAB", Kind::Plain);
    let refusal = find(&context, "lab").unwrap_err().0;
    assert_eq!(refusal, "lab could be any of one (Lab), two (LAB). Use the id.");
}

#[test]
fn an_unknown_name_lists_the_machines() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    assert_eq!(find(&context, "x").unwrap_err().0, "There are no machines yet. They are made in the app.");
    make(&context, "work", "Office PC", Kind::Windows);
    make(&context, "lab", "Lab", Kind::Plain);
    assert_eq!(
        find(&context, "x").unwrap_err().0,
        "There is no machine called x. The machines are lab (Lab), work (Office PC)."
    );
}

#[test]
fn the_list_has_a_line_for_each_machine_in_columns() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let work = make(&context, "work", "Office PC", Kind::Plain);
    make(&context, "lab", "Lab", Kind::Linux);
    running(&context, &work, 40);
    let (out, result) = said(&context, "list");
    assert_eq!(result, Ok(()));
    assert_eq!(out, "Lab        lab   linux  Off\nOffice PC  work  plain  Running\n");
}

#[test]
fn nothing_written_moves_the_cursor_or_writes_to_the_clipboard() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let work = make(&context, "work", "Office PC", Kind::Plain);
    let file = context.paths.log_file();
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(file, "12:00:00 from a guest \x1b]52;c;QUJD\x07 and \x1b[2J\n").unwrap();
    let (out, result) = said(&context, &format!("log {}", work.id));
    assert_eq!(result, Ok(()));
    assert!(out.contains("from a guest <1b>]52;c;QUJD<07> and <1b>[2J\n"), "{out:?}");
    assert!(!out.contains('\x1b') && !out.contains('\x07'));
}

#[test]
fn an_empty_library_says_so() {
    let scratch = Scratch::new();
    let (out, result) = said(&scratch_context(&scratch), "list");
    assert_eq!((out.as_str(), result), ("There are no machines yet. They are made in the app.\n", Ok(())));
}

#[test]
fn a_file_that_cannot_be_read_is_named_after_the_list() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    make(&context, "lab", "Lab", Kind::Plain);
    scratch.write("home/.local/share/guesthouse/machines/broken/machine.json", "{");
    let (out, _) = said(&context, "list");
    let lines: Vec<&str> = out.lines().collect();
    assert_eq!(lines.len(), 2, "{out}");
    assert!(lines[0].starts_with("Lab  lab  plain  Off") && lines[1].starts_with("Could not read "));
}

#[test]
fn status_shows_the_state_and_what_is_wrong() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let machine = make(&context, "work", "Office PC", Kind::Plain);
    let record = TaskRecord {
        action: "start".into(),
        machine: "work".into(),
        error: "It broke.".into(),
        ..Default::default()
    };
    write_task(&context, None, &record).unwrap();
    let (out, _) = said(&context, "status work");
    assert_eq!(out, "Name:  Office PC\nId:    work\nKind:  plain\nState: Off\nIt broke.\n");
    running(&context, &machine, 40);
    let mut out = Vec::new();
    run(&context, &["status".to_owned(), "OFFICE PC".to_owned()], &mut out).unwrap();
    let out = String::from_utf8(out).unwrap();
    assert!(out.contains("State: Running\nSlot:  0\n"), "{out}");
}

#[test]
fn status_says_when_a_machine_held_to_an_interface_had_its_network_cut() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let machine = make(&context, "work", "Office PC", Kind::Plain);
    let qemu = context.paths.qemu.display().to_string();
    let monitor = format!("unix:{}/qmp.sock,server=on", context.run_folder(None).display());
    let disk = format!("file={},format=qcow2", machine.disk);
    let words = [&qemu, "-qmp", &monitor, &disk, "-nic", "socket,model=e1000e,fd=11"];
    fake_process(&context, 40, &words, &[], "");
    let run_folder = context.run_folder(None);
    let notes = context.notes_folder(None);
    std::fs::create_dir_all(&run_folder).unwrap();
    std::fs::create_dir_all(&notes).unwrap();
    std::fs::write(notes.join("network-cut"), "wg0 went away\n").unwrap();
    let (out, _) = said(&context, "status work");
    assert!(!out.contains("network is cut"), "a file an earlier machine left: {out}");
    Machine { only_through: "wg0".into(), ..machine }.save(&context).unwrap();
    let (out, _) = said(&context, "status work");
    assert!(out.contains("State: Running") && out.contains("Its network is cut"), "{out}");
    std::fs::remove_file(notes.join("network-cut")).unwrap();
    assert!(!said(&context, "status work").0.contains("network is cut"));
    // The run folder is the jailed programs' to write in, so a file there says nothing.
    std::fs::write(run_folder.join("network-cut"), "forged\n").unwrap();
    assert!(!said(&context, "status work").0.contains("network is cut"));
}

#[test]
fn status_shows_native_network_mode_and_only_through_cut() {
    use crate::native_vmm::{BUS_NET_PID_FILE, NET_HELPER_SOCKET};
    use crate::vmm_backend::VmmBackend;
    use guesthouse_jail::launch::{CUT_FILE, start_time};

    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let mut machine = make(&context, "nat", "Native VM", Kind::Plain);
    machine.vmm_backend = VmmBackend::Native;
    machine.only_through = "wg0".into();
    machine.save(&context).unwrap();

    let run_folder = context.run_folder(None);
    let notes = context.notes_folder(None);
    std::fs::create_dir_all(&run_folder).unwrap();
    std::fs::create_dir_all(&notes).unwrap();

    let vmm_sock = run_folder.join(crate::vmm_control::VMM_CONTROL_SOCKET).display().to_string();
    let net_sock = run_folder.join(NET_HELPER_SOCKET).display().to_string();
    fake_process(
        &context,
        50,
        &[
            "/bin/guesthouse-vmm",
            "--vmm-sock",
            &vmm_sock,
            "--disk",
            &machine.disk,
            "--net-helper-sock",
            &net_sock,
        ],
        &[],
        "",
    );
    fake_process(
        &context,
        51,
        &["/bin/guesthouse-bus-helper", "net-helper", "--socket", &net_sock, "--only-through", "wg0"],
        &[],
        "",
    );
    let stat = std::fs::read_to_string(context.processes.join("51/stat")).unwrap();
    let started = start_time(&stat).unwrap();
    std::fs::write(notes.join(BUS_NET_PID_FILE), format!("51 {started}\n")).unwrap();

    // Empty pre-created network-cut file means the interface is still up -> shows native NAT.
    std::fs::write(notes.join(CUT_FILE), "").unwrap();
    let (out, _) = said(&context, "status nat");
    assert!(out.contains("Running now with native NAT."), "{out}");
    assert!(!out.contains("network is cut"), "{out}");

    // Once net-helper writes a cut notice to its pre-opened descriptor, status reports Cut.
    std::fs::write(notes.join(CUT_FILE), "wg0 went away\n").unwrap();
    let (out, _) = said(&context, "status nat");
    assert!(out.contains("Its network is cut"), "{out}");
}

#[test]
fn every_step_is_said_even_one_that_comes_and_goes_between_two_looks() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    make(&context, "work", "Office PC", Kind::Plain);
    write_log(&context, "start from an earlier task").unwrap();
    let mut steps = Steps::from_end(&context, "start");
    let mut looks = 0;
    let mut out = Vec::new();
    follow(&context, &mut steps, &mut out, || {
        let lines: &[&str] = match looks {
            0 => &["start Checking the machine"],
            // Two steps and the end of a task, all in the time between two looks.
            1 => &[
                "start Starting the VM",
                "stop Shutting down",
                "app: a problem",
                "start Waiting for the desktop",
            ],
            _ => &["start finished"],
        };
        for line in lines {
            write_log(&context, line).unwrap();
        }
        looks += 1;
        looks == 3
    })
    .unwrap();
    let said = "Checking the machine
Starting the VM
Waiting for the desktop
";
    assert_eq!(String::from_utf8(out).unwrap(), said);
}

#[test]
fn a_step_still_being_written_waits_for_the_next_look() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let mut steps = Steps::from_end(&context, "start");
    let mut log = crate::log::open_for_appending(&context).unwrap();
    write!(log, "10:00:00 start Starting the V").unwrap();
    assert!(steps.new_steps().is_empty());
    writeln!(log, "M").unwrap();
    assert_eq!(steps.new_steps(), ["Starting the VM"]);
    assert!(steps.new_steps().is_empty());
}

#[test]
fn a_machine_already_in_the_wanted_state_is_left_alone() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let machine = make(&context, "work", "Office PC", Kind::Plain);
    assert_eq!(said(&context, "stop work"), ("Office PC is already off.\n".to_owned(), Ok(())));
    assert_eq!(said(&context, "off work").0, "Office PC is already off.\n");
    running(&context, &machine, 40);
    assert_eq!(said(&context, "start work"), ("Office PC is already running.\n".to_owned(), Ok(())));
}

#[test]
fn a_machine_that_is_busy_is_not_started_or_asked_to_stop() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    make(&context, "work", "Office PC", Kind::Plain);
    fake_process(&context, 79, &["guesthouse-task", "start", "work"], &[], "");
    let record = TaskRecord { action: "start".into(), machine: "work".into(), pid: 79, ..Default::default() };
    write_task(&context, None, &record).unwrap();
    assert_eq!(said(&context, "start work").1, Err(Problem::Failed(Failure::new("Office PC is starting."))));
    assert_eq!(
        said(&context, "stop work").1,
        Err(Problem::Failed(Failure::new("Office PC is starting. off turns it off now.")))
    );
}

#[test]
fn an_install_that_did_not_finish_is_left_to_the_app() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let machine = Machine { installing: true, ..make(&context, "work", "Office PC", Kind::Windows) };
    machine.save(&context).unwrap();
    let refusal = said(&context, "start work").1.unwrap_err().to_string();
    assert_eq!(refusal, "The install of Office PC did not finish. Start Over in the app runs it again.");
}

/// A task that is really a process, to go through `launch` as the app does. It says what went wrong a
/// moment after `launch` has written its own record, which would otherwise be the last word.
#[test]
fn a_task_that_fails_ends_the_command_with_its_error() {
    let scratch = Scratch::new();
    let mut context = scratch_context(&scratch);
    watching_real_tasks(&mut context);
    make(&context, "work", "Office PC", Kind::Plain);
    context.make_run_folder(None).unwrap();
    let file = crate::tasks::task_path(&context, None);
    let record = TaskRecord {
        action: "start".into(),
        machine: "work".into(),
        error: "It broke.".into(),
        ..Default::default()
    };
    scratch.write("record.json", serde_json::to_string(&record).unwrap());
    let script = format!(
        "#!/bin/sh\nsleep 1\necho '10:00:00 start Starting the VM'\ncat '{}' > '{}'\n",
        scratch.path("record.json").display(),
        file.display()
    );
    scratch.program("program/guesthouse-task", &script);
    let (out, result) = said(&context, "start work");
    assert_eq!(result, Err(Problem::Failed(Failure::new("It broke."))));
    assert_eq!(out, "Starting the VM\n");
}

#[test]
fn turning_a_machine_off_fails_if_its_gpu_daemon_stays_and_a_mere_note_is_no_failure() {
    const STAYS: &str = "The daemon has not ended.";
    for failed in [true, false] {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let machine = make(&context, "work", "Office PC", Kind::Windows);
        context.make_run_folder(None).unwrap();
        running(&context, &machine, 40);
        let daemon = context.paths.binary(crate::daemon::DAEMON_PROGRAM).display().to_string();
        let runtime = context.paths.runtime.display().to_string();
        fake_process(&context, 50, &[&daemon, &runtime], &["GUESTHOUSE_SLOT=0"], "");
        let record = TaskRecord {
            action: "force".into(),
            machine: "work".into(),
            error: STAYS.into(),
            failed,
            ..Default::default()
        };
        let ended = scratch.write("record.json", serde_json::to_string(&record).unwrap());
        let file = crate::tasks::task_path(&context, None);
        let script = format!(
            "#!/bin/sh\nrm -r '{}'\nflock '{}' cat '{}' > '{}.end' && mv '{}.end' '{}'\n",
            context.processes.join("40").display(),
            runtime,
            ended.display(),
            file.display(),
            file.display(),
            file.display()
        );
        scratch.program("program/guesthouse-task", &script);
        let refused = || Err(Problem::Failed(Failure::new(STAYS)));
        if !failed {
            let (out, result) = said(&context, "off work");
            assert_eq!(
                (out.as_str(), result),
                ("Note: The daemon has not ended.\nOffice PC is off.\n", Ok(()))
            );
            // A guest that shut down by itself leaves its daemon too, until somebody looks.
            assert_eq!(said(&context, "off work").1, Ok(()));
            continue;
        }
        assert_eq!(said(&context, "off work").1, refused());
        assert_eq!(said(&context, "off work").1, refused(), "it is still there");
        fs::remove_dir_all(context.processes.join("50")).unwrap();
        assert_eq!(said(&context, "off work"), ("Office PC is already off.\n".to_owned(), Ok(())));
    }
}

/// An older task of the machine left its words in a lower slot, where all went well.
#[test]
fn how_a_task_ended_is_told_by_its_own_slot() {
    const STAYS: &str = "The daemon has not ended.";
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let machine = make(&context, "work", "Office PC", Kind::Windows);
    let second = crate::slots::number(1);
    context.make_run_folder(None).unwrap();
    context.make_run_folder(Some(second)).unwrap();
    let old = TaskRecord { action: "stop".into(), machine: "work".into(), ..Default::default() };
    write_task(&context, None, &old).unwrap();
    let qemu = context.paths.qemu.display().to_string();
    let monitor = format!("unix:{}/qmp.sock,server=on", context.run_folder(Some(second)).display());
    let disk = format!("file={},format=qcow2", machine.disk);
    fake_process(&context, 40, &[&qemu, "-qmp", &monitor, &disk], &[], "");
    let daemon = context.paths.binary(crate::daemon::DAEMON_PROGRAM).display().to_string();
    let runtime = context.paths.runtime.display().to_string();
    fake_process(&context, 50, &[&daemon, &runtime], &["GUESTHOUSE_SLOT=1"], "");
    let record = TaskRecord { error: STAYS.into(), failed: true, ..old };
    let ended = scratch.write("record.json", serde_json::to_string(&record).unwrap());
    let file = crate::tasks::task_path(&context, Some(second));
    let script = format!(
        "#!/bin/sh\nrm -r '{}'\nflock '{}' cat '{}' > '{}.end' && mv '{}.end' '{}'\n",
        context.processes.join("40").display(),
        runtime,
        ended.display(),
        file.display(),
        file.display(),
        file.display()
    );
    scratch.program("program/guesthouse-task", &script);
    let refused = || Err(Problem::Failed(Failure::new(STAYS)));
    assert_eq!(said(&context, "off work").1, refused());
    assert_eq!(said(&context, "off work").1, refused(), "it is still there");
    // A task at work counts before any words left in a lower slot.
    fs::remove_dir_all(context.processes.join("50")).unwrap();
    fake_process(&context, 60, &["guesthouse-task"], &[], "");
    let started = crate::tasks::start_of(&context, 60);
    let at_work = TaskRecord { action: "start".into(), pid: 60, started, failed: false, ..record };
    write_task(&context, Some(second), &at_work).unwrap();
    assert!(crate::tasks::status(&context, &machine).busy);
}

#[test]
fn no_wait_returns_once_the_task_is_launched() {
    let scratch = Scratch::new();
    let mut context = scratch_context(&scratch);
    watching_real_tasks(&mut context);
    make(&context, "work", "Office PC", Kind::Plain);
    scratch.program("program/guesthouse-task", "#!/bin/sh\nexit 0\n");
    let (out, result) = said(&context, "start work --no-wait");
    assert_eq!(result, Ok(()));
    assert_eq!(out, "Starting Office PC. status shows how far it is.\n");
}

#[test]
fn the_log_command_says_where_the_log_is_and_shows_its_end() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    make(&context, "work", "Office PC", Kind::Plain);
    let log = context.paths.log_file().display().to_string();
    assert_eq!(said(&context, "log work").0, format!("Log: {log}\nThe log is empty.\n"));
    for number in 0..LOG_LINES + 5 {
        crate::log::write_log(&context, &format!("line {number}")).unwrap();
    }
    let (out, _) = said(&context, "log work");
    let lines: Vec<&str> = out.lines().collect();
    assert_eq!(lines[0], format!("Log: {log}"));
    assert_eq!(lines.len(), 3 + LOG_LINES);
    assert!(lines[3].ends_with("line 5") && lines.last().unwrap().ends_with("line 44"), "{out}");
}

mod apps_page_tests;
mod copies_tests;
mod cp_tests;
mod dead_socket_tests;
mod drive_tests;
mod exec_io_tests;
mod exec_lens_tests;
mod exec_stdin_tests;
mod exec_tests;
mod host_ram_tests;
mod idle_tests;
mod json_tests;
mod launcher_tests;
mod lease_tests;
mod making_tests;
mod mcp_agent_copy_tests;
mod mcp_agent_dir_copy_tests;
mod mcp_agent_lens_tests;
mod mcp_agent_tests;
mod mcp_screen_tests;
mod mcp_settings_tests;
mod mcp_tries_tests;
mod modes_tests;
mod native_settings_tests;
mod open_tests;
mod pause_tests;
mod plugins_tests;
mod recipes_tests;
mod set_json_tests;
mod settings_tests;
mod share_tests;
mod snapshots_tests;
mod standalone_tests;
mod wait_tests;
mod windows_tests;
