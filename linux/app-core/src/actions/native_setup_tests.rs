//! A Windows machine made for a direct native install, from creation through the setup shutdown.

use super::*;
use crate::library::{Extras, create_with};
use crate::made_for_native::is_made_for_native;
use crate::testing::{opted_in_to_native_windows, with_native_backend};
use std::os::unix::fs::FileExt;

fn new_native(scratch: &Scratch) -> (Context, Machine) {
    let (context, new) = install_fixture(scratch);
    with_native_backend(scratch, &context);
    scratch.program("program/guesthouse-bus-helper", "#!/bin/sh\nexit 1\n");
    let extras = Extras { backend: Some(VmmBackend::Native), ..Extras::default() };
    let vm = create_with(&context, &new, &extras).unwrap();
    assert_eq!(load(&context, &vm.id).unwrap(), vm);
    assert!(vm.nvme && vm.tpm && vm.netvsp && vm.installing);
    assert!(!vm.virtio_net && !vm.virtio_disk);
    assert!(!is_made_for_native(&context, &vm));
    assert_eq!(vm.vmm_backend, VmmBackend::Native);
    assert!(vm.disk.ends_with("/disk.raw"));
    assert_eq!(fs::metadata(&vm.disk).unwrap().len(), 64 << 30);
    assert_eq!(fs::metadata(&vm.disk).unwrap().blocks(), 0);
    (context, vm)
}

#[test]
fn the_direct_switch_still_needs_a_native_machine_and_its_network_helper() {
    if !opted_in_to_native_windows() {
        return;
    }
    let scratch = Scratch::new();
    let (context, new) = install_fixture(&scratch);
    with_native_backend(&scratch, &context);
    let native = Extras { backend: Some(VmmBackend::Native), ..Extras::default() };
    let refused = create_with(&context, &new, &native).unwrap_err().0;
    assert!(refused.contains("guesthouse-bus-helper") && refused.contains("on QEMU instead"));
    assert!(!context.paths.machines.join("steps").exists());
    let vm = crate::library::create(&context, &new).unwrap();
    assert_eq!(vm.vmm_backend, VmmBackend::Qemu);
    assert!(!vm.netvsp && vm.disk.ends_with("/disk.qcow2"));
}

struct SetupHost<'a> {
    context: &'a Context,
    end: &'a str,
    inner: RecordingHost,
}

impl VmHost for SetupHost<'_> {
    fn start(&self, plan: &VmPlan, machine: &Machine) -> Result<()> {
        self.inner.start(plan, machine)?;
        assert!(matches!(plan.boot, Boot::Install { .. }));
        assert!(plan.nvme && plan.tpm.is_some() && !plan.virtio_disk);
        assert!(machine.netvsp && machine.installing);
        with_vm_running(self.context);
        let run = self.context.run_folder(None);
        fs::create_dir_all(&run)?;
        fs::write(run.join("serial.log"), "BdsDxe: starting Boot0002 CD\n")?;
        fs::write(run.join(crate::vm_args::OUTPUT_FILE), self.end)?;
        let disk = fs::OpenOptions::new().write(true).open(&plan.disk)?;
        disk.write_all_at(b"new Windows", 1 << 20)?;
        fs::create_dir_all(machine.tpm_folder(self.context))?;
        fs::write(machine.tpm_folder(self.context).join("state"), "new tpm")?;
        fs::write(&machine.vars, "new vars")?;
        Ok(())
    }

    fn stop(&self, machine: &Machine, seconds: u64) -> Result<Stopped> {
        fs::remove_dir_all(self.context.processes.join("40"))?;
        self.inner.stop(machine, seconds)
    }

    fn release(&self) -> Result<()> {
        self.inner.release()
    }
}

const OFF: &str = "guesthouse-vmm: VM stopped (guest power off)\n";

fn shutting_down(context: &mut Context) {
    context.agent =
        Arc::new(ShutdownGuest { process: context.processes.join("40"), asked: Mutex::default() });
}

#[test]
fn setup_finishes_on_the_same_native_disk_without_a_move_or_an_old_disk() {
    if !opted_in_to_native_windows() {
        return;
    }
    let scratch = Scratch::new();
    let (mut context, vm) = new_native(&scratch);
    context.ram_limit = Some(1);
    shutting_down(&mut context);
    let host = SetupHost { context: &context, end: OFF, inner: RecordingHost::default() };
    let mut task = Task::new(&context, &host, "install", vm.clone());
    install(&mut task).unwrap();
    let made = load(&context, &vm.id).unwrap();
    assert_eq!(made.vmm_backend, VmmBackend::Native);
    assert!(!made.installing && made.iso.is_empty() && made.netvsp && !made.virtio_net);
    assert_eq!(made.disk, vm.disk);
    let mut data = [0; 11];
    fs::File::open(&made.disk).unwrap().read_exact_at(&mut data, 1 << 20).unwrap();
    assert_eq!(&data, b"new Windows");
    assert!(!answer_disc_path(&context, &made).exists());
    assert!(made.token_file(&context).is_file() && made.tpm_folder(&context).is_dir());
    assert!(crate::old_disk::old_disk(&context, &made).is_none());
    assert_eq!(host.inner.said(), ["start plain"]);
    assert!(!task.error.contains("QEMU"), "{}", task.error);
}

#[test]
fn an_unfinished_native_setup_stops_and_resets_only_its_own_files_for_a_retry() {
    if !opted_in_to_native_windows() {
        return;
    }
    let scratch = Scratch::new();
    let (mut context, vm) = new_native(&scratch);
    fs::write(vm.password_file(&context), "chosen").unwrap();
    context.agent = Arc::new(ScriptedAgent::default());
    let host = SetupHost { context: &context, end: "", inner: RecordingHost::default() };
    let mut task = Task::new(&context, &host, "install", vm.clone());
    let error = install(&mut task).unwrap_err().0;
    assert!(error.contains("on QEMU instead") && error.contains("--backend qemu"), "{error}");
    assert!(error.contains("10 minutes") && !error.contains("still up"), "{error}");
    assert!(host.inner.said()[1].starts_with("stop "));
    assert!(task.pid().is_none());
    assert_eq!(load(&context, &vm.id).unwrap(), vm);
    assert_eq!(fs::read_to_string(vm.password_file(&context)).unwrap(), "chosen");
    assert!(!vm.token_file(&context).exists() && !answer_disc_path(&context, &vm).exists());
    assert!(!vm.tpm_folder(&context).exists());
    assert_eq!(fs::read(&vm.vars).unwrap(), fs::read(&context.paths.firmware.vars_secure).unwrap());
    assert_eq!(fs::metadata(&vm.disk).unwrap().blocks(), 0);
    assert_eq!(fs::metadata(&vm.disk).unwrap().len(), 64 << 30);

    context.ram_limit = Some(1);
    shutting_down(&mut context);
    let retry = SetupHost { context: &context, end: OFF, inner: RecordingHost::default() };
    let mut task = Task::new(&context, &retry, "install", load(&context, &vm.id).unwrap());
    install(&mut task).unwrap();
    assert!(!load(&context, &vm.id).unwrap().installing);
    assert_eq!(fs::read_to_string(vm.password_file(&context)).unwrap(), "chosen");
}

#[test]
fn even_an_immediate_crash_or_failed_last_save_keeps_a_verified_windows() {
    if !opted_in_to_native_windows() {
        return;
    }
    for (end, reason) in [
        ("", "without confirming"),
        (crate::stopped::tests::GAVE_UP, "not everything could be saved"),
        ("guesthouse-vmm: the guest restarts", "could not start it again"),
    ] {
        let scratch = Scratch::new();
        let (mut context, vm) = new_native(&scratch);
        shutting_down(&mut context);
        let host = SetupHost { context: &context, end, inner: RecordingHost::default() };
        let mut task = Task::new(&context, &host, "install", vm.clone());
        let why = install(&mut task).unwrap_err().0;
        let saved = load(&context, &vm.id).unwrap();
        assert!(!saved.installing && saved.iso.is_empty(), "{why}");
        assert!(why.contains(reason) && why.contains("Windows may not start"), "{why}");
        assert!(why.contains("delete this machine") && why.contains("install Windows again"), "{why}");
        assert!(saved.password_file(&context).exists() && saved.token_file(&context).exists());
        assert!(saved.tpm_folder(&context).join("state").is_file());
        assert!(!answer_disc_path(&context, &saved).exists());
        let mut data = [0; 11];
        fs::File::open(&saved.disk).unwrap().read_exact_at(&mut data, 1 << 20).unwrap();
        assert_eq!(&data, b"new Windows");
        assert_eq!(host.inner.said(), ["start plain"]);
    }
}

#[test]
fn a_failed_first_start_leaves_the_new_windows_installed_on_its_native_disk() {
    if !opted_in_to_native_windows() {
        return;
    }
    let scratch = Scratch::new();
    let (mut context, vm) = new_native(&scratch);
    shutting_down(&mut context);
    let host = SetupHost { context: &context, end: OFF, inner: RecordingHost::default() };
    let mut task = Task::new(&context, &host, "install", vm.clone());
    let error = install(&mut task).unwrap_err().0;
    assert!(error.contains("Windows is installed on the native backend"), "{error}");
    assert!(!error.contains("on QEMU instead"));
    let made = load(&context, &vm.id).unwrap();
    assert!(!made.installing && made.netvsp && made.token_file(&context).is_file());
    assert_eq!(made.disk, vm.disk);
    assert!(fs::metadata(&made.disk).unwrap().blocks() > 0);
    assert!(made.tpm_folder(&context).join("state").is_file());
}

#[test]
fn a_failure_before_setup_never_clears_the_machine_disk_or_leaves_a_password() {
    if !opted_in_to_native_windows() {
        return;
    }
    let scratch = Scratch::new();
    let (context, vm) = new_native(&scratch);
    let disk = fs::OpenOptions::new().write(true).open(&vm.disk).unwrap();
    disk.write_all_at(b"kept", 0).unwrap();
    fs::remove_dir_all(crate::settings::driver_folder(&context)).unwrap();
    let host = RecordingHost::default();
    let mut task = Task::new(&context, &host, "install", vm.clone());
    let error = install(&mut task).unwrap_err().0;
    assert!(error.contains("on QEMU instead"), "{error}");
    assert!(host.said().is_empty());
    assert!(!vm.token_file(&context).exists() && !vm.password_file(&context).exists());
    assert!(!answer_disc_path(&context, &vm).exists());
    assert!(!vm.folder(&context).join("answer-disc.new").exists());
    let mut data = [0; 4];
    fs::File::open(&vm.disk).unwrap().read_exact_at(&mut data, 0).unwrap();
    assert_eq!(&data, b"kept");
}

#[test]
fn looking_after_a_cut_short_native_setup_clears_only_the_secrets_it_made() {
    if !opted_in_to_native_windows() {
        return;
    }
    for next in ["status", "start", "install"] {
        let scratch = Scratch::new();
        let (context, vm) = new_native(&scratch);
        let host = RecordingHost::default();
        let password = vm.password_file(&context);
        if next == "start" {
            fs::write(&password, "chosen").unwrap();
        }
        let answer = answer_disc_path(&context, &vm);
        let token = vm.token_file(&context);
        let files = vm.folder(&context).join("answer-disc.new");
        let mut task = Task::new(&context, &host, next, vm.clone());
        let mut attempt = native_setup::Attempt::default();
        attempt.before_disc(&task).unwrap();
        make_answer_disc(&context, &vm).unwrap();
        fs::create_dir(&files).unwrap();
        fs::write(files.join("token.txt"), "not for anyone else").unwrap();
        crate::tasks::status(&context, &vm);
        assert!(answer.exists() && token.exists() && password.exists());
        // Force Off or the death of the task bypasses Attempt::failed.
        drop(attempt);
        crate::tasks::status_looking(&context, &vm, None, false);
        assert!(answer.exists() && token.exists() && password.exists());
        // The task may have died before its VM, or a stale view may still show
        // an install that has finished in the meantime.
        let qemu = context.paths.qemu.display().to_string();
        let socket = format!("unix:{}/qmp.sock,server=on", context.run_folder(None).display());
        crate::processes::stand_in::fake_process(&context, 40, &[&qemu, "-qmp", &socket, &vm.disk], &[], "");
        assert!(crate::processes::running_machine(&context, &vm).is_some());
        crate::tasks::status(&context, &vm);
        assert!(answer.exists() && token.exists() && password.exists());
        fs::remove_dir_all(context.processes.join("40")).unwrap();
        Machine { installing: false, ..vm.clone() }.save(&context).unwrap();
        crate::tasks::status(&context, &vm);
        assert!(answer.exists() && token.exists() && password.exists());
        vm.save(&context).unwrap();
        if next == "install" {
            fs::remove_file(&password).unwrap();
            fs::write(&password, "chosen").unwrap();
            fs::remove_file(&vm.iso).unwrap();
            assert!(install(&mut task).is_err());
        } else if next == "start" {
            let _ = crate::actions::start(&mut task);
        } else {
            crate::tasks::status(&context, &vm);
        }
        assert!(!answer.exists() && !token.exists() && !files.exists(), "{next}");
        if next == "status" {
            assert!(!password.exists());
        } else {
            assert_eq!(fs::read_to_string(password).unwrap(), "chosen");
        }
        assert!(load(&context, &vm.id).unwrap().installing);
    }
}

#[test]
fn a_damaged_setup_note_does_not_block_a_retry_or_take_any_credentials() {
    if !opted_in_to_native_windows() {
        return;
    }
    for broken in ["", "[[", "{}"] {
        let scratch = Scratch::new();
        let (mut context, vm) = new_native(&scratch);
        let note = vm.folder(&context).join("windows-setup.json");
        let files = vm.folder(&context).join(ANSWER_FILES);
        let answer = answer_disc_path(&context, &vm);
        fs::write(&note, broken).unwrap();
        fs::create_dir(&files).unwrap();
        fs::write(files.join("token.txt"), "old disc").unwrap();
        fs::write(&answer, "old disc").unwrap();
        let password = make_password(&context, &vm).unwrap();
        let token = make_token(&context, &vm).unwrap();
        let status = crate::tasks::status(&context, &vm);
        assert!(status.error.is_empty(), "{}", status.error);
        assert!(!note.exists() && !files.exists() && !answer.exists());
        assert!(vm.password_file(&context).exists() && vm.token_file(&context).exists());
        context.ram_limit = Some(1);
        shutting_down(&mut context);
        let host = SetupHost { context: &context, end: OFF, inner: RecordingHost::default() };
        let mut task = Task::new(&context, &host, "install", vm.clone());
        install(&mut task).unwrap();
        assert!(!load(&context, &vm.id).unwrap().installing);
        assert!(make_password(&context, &vm).unwrap() == password);
        assert!(make_token(&context, &vm).unwrap() == token);
    }
}

#[test]
fn a_cut_while_saving_the_setup_note_leaves_a_whole_note_or_none() {
    if !opted_in_to_native_windows() {
        return;
    }
    let scratch = Scratch::new();
    let (context, vm) = new_native(&scratch);
    let host = RecordingHost::default();
    let task = Task::new(&context, &host, "install", vm.clone());
    let note = vm.folder(&context).join("windows-setup.json");
    let mut cuts = 0;
    while crate::cut::run_cut_at(cuts, || native_setup::Attempt::default().before_disc(&task).unwrap())
        .is_none()
    {
        if note.exists() {
            let text = fs::read(&note).unwrap();
            assert!(serde_json::from_slice::<serde_json::Value>(&text).unwrap().is_array());
        }
        crate::own_files::remove_unfinished(&context, &vm).unwrap();
        crate::tasks::status(&context, &vm);
        assert!(!note.exists() && !vm.folder(&context).join(ANSWER_FILES).exists());
        assert!(!vm.token_file(&context).exists() && !vm.password_file(&context).exists());
        cuts += 1;
    }
    assert!(cuts > 0);
}

#[test]
fn losing_the_installer_at_the_shutdown_request_keeps_the_verified_windows_and_credentials() {
    if !opted_in_to_native_windows() {
        return;
    }
    struct Cut;
    impl crate::agent::GuestAgent for Cut {
        fn ask(&self, end: &crate::guest_end::GuestEnd, token: &str, script: &str, seconds: u64) -> String {
            if script == "Stop-Computer -Force" {
                std::panic::resume_unwind(Box::new(Cut));
            }
            InstalledGuest.ask(end, token, script, seconds)
        }
    }
    let scratch = Scratch::new();
    let (mut context, vm) = new_native(&scratch);
    context.agent = Arc::new(Cut);
    let host = SetupHost { context: &context, end: "", inner: RecordingHost::default() };
    let cut = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut task = Task::new(&context, &host, "install", vm.clone());
        install(&mut task)
    }));
    assert!(cut.unwrap_err().is::<Cut>());
    fs::remove_dir_all(context.processes.join("40")).unwrap();
    let made = load(&context, &vm.id).unwrap();
    crate::tasks::status(&context, &made);
    assert!(!made.installing && made.iso.is_empty());
    assert!(made.password_file(&context).is_file() && made.token_file(&context).is_file());
    assert!(!answer_disc_path(&context, &vm).exists());
    assert!(!vm.folder(&context).join("windows-setup.json").exists());
    let mut stale = Task::new(&context, &host, "install", made);
    assert!(install(&mut stale).is_err());
    assert_eq!(host.inner.said(), ["start plain"]);
    let mut data = [0; 11];
    fs::File::open(&vm.disk).unwrap().read_exact_at(&mut data, 1 << 20).unwrap();
    assert_eq!(&data, b"new Windows");
}

/// Windows has passed the app's checks and is installing updates during shutdown.
struct Updates {
    clock: FakeClock,
    asked_at: Mutex<Option<Duration>>,
    disk: PathBuf,
    process: PathBuf,
    power_off: Option<Duration>,
}

impl crate::agent::GuestAgent for Updates {
    fn ask(&self, end: &crate::guest_end::GuestEnd, token: &str, script: &str, seconds: u64) -> String {
        if script == "Stop-Computer -Force" {
            *self.asked_at.lock().unwrap() = Some(crate::clock::Clock::now(&self.clock));
        }
        InstalledGuest.ask(end, token, script, seconds)
    }
}

impl crate::clock::Clock for Updates {
    fn now(&self) -> Duration {
        self.clock.now()
    }

    fn sleep(&self, time: Duration) {
        self.clock.sleep(time);
        let Some(start) = *self.asked_at.lock().unwrap() else { return };
        let elapsed = self.now() - start;
        if self.power_off.is_some_and(|end| elapsed >= end) {
            let _ = fs::remove_dir_all(&self.process);
        } else {
            // Keep the same allocation while rewriting a sector.
            let disk = fs::OpenOptions::new().write(true).open(&self.disk).unwrap();
            disk.write_all_at(b"update", (1 << 20) + 32).unwrap();
            disk.set_modified(std::time::UNIX_EPOCH + elapsed).unwrap();
        }
    }
}

fn installing_updates(power_off: Option<Duration>) {
    let scratch = Scratch::new();
    let (mut context, vm) = new_native(&scratch);
    context.ram_limit = Some(1);
    let updates = Arc::new(Updates {
        clock: FakeClock::default(),
        asked_at: Mutex::default(),
        disk: PathBuf::from(&vm.disk),
        process: context.processes.join("40"),
        power_off,
    });
    context.clock = updates.clone();
    context.agent = updates.clone();
    let end = if power_off.is_some() { OFF } else { "" };
    let host = SetupHost { context: &context, end, inner: RecordingHost::default() };
    let mut task = Task::new(&context, &host, "install", vm.clone());
    let result = install(&mut task);
    let elapsed = task.now() - updates.asked_at.lock().unwrap().unwrap();
    if let Some(after) = power_off {
        result.unwrap();
        assert!(elapsed >= after && task.pid().is_none());
    } else {
        let why = result.unwrap_err().0;
        assert!(why.contains("disk was kept") && !why.contains("on QEMU instead"), "{why}");
        assert!(elapsed > Duration::from_secs(120) && elapsed <= Duration::from_secs(1800));
        assert!(task.pid().is_some(), "do not force a power cut during an update");
    }
    assert_eq!(host.inner.said(), ["start plain"]);
    let made = load(&context, &vm.id).unwrap();
    assert!(!made.installing && made.iso.is_empty(), "another install would wipe this guest");
    assert!(made.password_file(&context).is_file() && made.token_file(&context).is_file());
    assert!(made.tpm_folder(&context).join("state").is_file());
    assert!(!answer_disc_path(&context, &made).exists());
    let mut data = [0; 11];
    fs::File::open(&made.disk).unwrap().read_exact_at(&mut data, 1 << 20).unwrap();
    assert_eq!(&data, b"new Windows");
}

#[test]
fn the_native_shutdown_waits_for_windows_to_finish_updating() {
    if opted_in_to_native_windows() {
        installing_updates(Some(Duration::from_secs(240)));
    }
}

#[test]
fn even_an_update_that_never_ends_keeps_the_installed_windows() {
    if opted_in_to_native_windows() {
        installing_updates(None);
    }
}
