//! Installing Windows: the answer disc, the wait for setup, and the check of what it made.

use super::complete_host_driver;
use super::desktop::{BOOT_LINE, SERIAL_FILE, count, wait_for_desktop};
use super::display;
use super::identity::set_up_identity;
use super::native_after_install;
use super::recipe;
use super::{KEY_POLL, Task, guest_tools, plan_for, start_if_there_is_room, virtio_serial};
use crate::agent::{QUICK_SECONDS, guest_script, make_password, make_token};
use crate::context::Context;
use crate::disk_image::disk_size_gib;
use crate::disk_image::format::DiskFormat;
use crate::failure::{Failure, Result};
use crate::gpu_maker::GpuMaker;
use crate::guest_driver_store;
use crate::iso::{self, iso_maker};
use crate::lean;
use crate::library::make_disk;
use crate::log::write_log;
use crate::machine::{Kind, Machine};
use crate::monitor::Command as Qmp;
use crate::remote_access::{INSTALLER_ON_DISC, Service, disc_scripts, read_access};
use crate::setup::guest_driver::guest_driver;
use crate::start_checks::start_problems;
use crate::vm_args::Boot;
use crate::vm_host::{last_words, send_key};
use crate::vmm_backend::{VmmBackend, runs_native};
use crate::writable_copy::copy_writable;
use crate::zones;
use guesthouse_answers_core::linux_host::windows_guest::{self, PASSWORD_MARK, USER_MARK};
use serde_json::json;
use std::fs;
use std::io::Read;
use std::num::NonZeroU32;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

#[path = "native_setup.rs"]
mod native_setup;
pub(crate) use native_setup::clear_interrupted_setup;

/// With Guesthouse Tools' setup, which installs the agent, its service and the rest, and the program by
/// itself ([`guest_tools::PROGRAM`]), which a guest whose setup failed runs as the agent from a task,
/// so the install can still say why.
pub(super) const INSTALL_FILES: [&str; 3] = ["autounattend.xml", "SetupComplete.cmd", "setup.ps1"];
const SYSTEM_FILES_SCRIPT: &str = "nv-files.ps1";
/// The shared install steps set how long a disk can stay quiet and how often to look.
use guesthouse_install_steps_core::linux_host::windows_guest::{
    self as steps, ALL_THERE, BOOT_PROMPT_SECONDS, CHECK_SCRIPT_SECONDS, FINISHED, FIRMWARE_WAIT,
    INSTALL_HOURS, INSTALL_STOP_SECONDS, QuietDisk, SETUP_POLL, SETUP_SCRIPT_SECONDS, SHORT_POLL,
    STUCK_SCREEN,
};
use guesthouse_install_steps_core::linux_host::{NOT_IN_FOLDER, disc_missing};
/// The steps of an install, read off the firmware's lines, as every host can share them.
pub use guesthouse_serial_words_core::linux_host::{INSTALL_STEPS, install_step};
/// The agent's file and the time zone both go through these.
const ANSWER_DISC: &str = "answer.iso";
const ANSWER_FILES: &str = "answer-disc.new";
const ANSWER_LABEL: &str = "GPUPV_SETUP";
const SETMODE_FILE: &str = "setmode.ps1";
/// What only SYSTEM and administrators may change in the guest: setup runs it from the disc, and every
/// start sends it again.
pub(super) const RIGHTS_SCRIPT: &str = "guest-rights.ps1";
/// The sign-in step every Windows guest shares, which goes before the rights script.
pub(super) const LOGON_SECRET_SCRIPT: &str = "logon-secret.ps1";
const TOKEN_ON_DISC: &str = "token.txt";
/// On the disc of a machine whose display driver stays out, for setup.ps1 to tell Guesthouse Tools' setup.
pub(super) const DISPLAY_DRIVER_OFF: &str = "display-driver-off";

/// How long the guest gets to put its folder's rights right. A guest made before the rights were set
/// has every file in the folder looked at once.
const RIGHTS_SECONDS: u64 = 60;
/// The most of what it says that goes into the log.
const RIGHTS_SAID_MOST: usize = 400;

/// What a start sends for the guest's folder and setup finds on its disc: the password's move first.
const FOLDER_SCRIPTS: [&str; 2] = [LOGON_SECRET_SCRIPT, RIGHTS_SCRIPT];

/// Puts the guest's folder back to SYSTEM and administrators alone, at every start, before anything
/// else is sent: setup does it in a guest made since, and this does it in one made before. A sign-in
/// migrates any registry auto-logon password to an LSA secret and updates sign-in task ACLs.
/// Output is logged without aborting startup on errors. In a Windows on a drive of this PC only the
/// folders are looked after, and its sign-in isn't Guesthouse's to touch.
pub(super) fn keep_guest_folder(task: &Task) {
    let on_drive = task.machine.starts_from_drive();
    let names = if on_drive { &[RIGHTS_SCRIPT][..] } else { &FOLDER_SCRIPTS[..] };
    let scripts: Result<Vec<String>> = names.iter().map(|name| guest_script(task.context, name)).collect();
    let said = match scripts {
        Ok(scripts) => {
            let script = super::on_drive::told(&task.machine, scripts.join("\n"));
            task.ask_guest(&script, RIGHTS_SECONDS)
        }
        Err(missing) => missing.0,
    };
    let said: String =
        said.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(RIGHTS_SAID_MOST).collect();
    let _ = write_log(task.context, &format!("guest rights: {said}"));
}

/// The answer file for a host in this IANA zone, making this account. The template says UTC. The
/// edition is the disc's own when it was read, and Pro when it wasn't, as it always was. Its key
/// tells Setup the edition so it doesn't stop to ask.
pub fn answer_file(
    context: &Context,
    zone: &str,
    user: &str,
    password: &str,
    edition: Option<&str>,
) -> Result<String> {
    answer_file_with_language(context, zone, user, password, edition, Some("en-US"))
}

pub fn answer_file_with_language(
    context: &Context,
    zone: &str,
    user: &str,
    password: &str,
    edition: Option<&str>,
    ui_language: Option<&str>,
) -> Result<String> {
    let name = zones::windows_zone(zone);
    let template = guest_script(context, "autounattend.xml")?;
    Ok(windows_guest::fill_with_language(&template, &name, user, password, edition, ui_language))
}

/// Keep the same partition layout, local administrator, automatic sign-in and SetupComplete script.
/// Server also wants a password for its built-in Administrator. Give it a separate random password,
/// never the password used to sign in. Media requiring a product key are outside this experiment.
fn server_answer(
    template: &str,
    zone_name: &str,
    user: &str,
    password: &str,
    index: NonZeroU32,
    ui_language: Option<&str>,
) -> Result<String> {
    const BY_NAME: &str = "<Key>/IMAGE/NAME</Key><Value>@EDITION@</Value>";
    const BY_INDEX: &str = "<Key>/IMAGE/INDEX</Key><Value>@EDITION@</Value>";
    const ACCOUNTS: &str = "<UserAccounts>";
    if [BY_NAME, "/IMAGE/", ACCOUNTS, "@PRODUCT_KEY@"].iter().any(|mark| template.matches(*mark).count() != 1)
        || template.contains("<ProductKey")
    {
        return Err(Failure::new("This answer template cannot select a Windows Server image by index."));
    }
    let admin = format!(
        "{ACCOUNTS}<AdministratorPassword><Value>{}Aa1!</Value>\
         <PlainText>true</PlainText></AdministratorPassword>",
        crate::random::random_hex::<16>()
    );
    let template = template.replace(BY_NAME, BY_INDEX).replace(ACCOUNTS, &admin);
    // A numeric selector can never match a Windows 11 edition in the product key table.
    Ok(windows_guest::fill_with_language(
        &template,
        zone_name,
        user,
        password,
        Some(&index.to_string()),
        ui_language,
    ))
}

/// The edition and Setup UI language of the disc this machine installs from, when the disc can be
/// read and carries a supported Windows edition.
fn disc_info(machine: &Machine) -> (Option<String>, Option<String>) {
    let Ok(iso) = iso::read_iso(&machine.iso) else { return (None, None) };
    if iso.kind == Kind::Windows { (Some(iso.edition), iso.ui_language) } else { (None, None) }
}

/// A guest script that names the account, with this machine's name in it.
pub(super) fn account_script(task: &Task, name: &str) -> Result<String> {
    Ok(guest_script(task.context, name)?.replace(USER_MARK, task.machine.account()))
}

/// An account with the template's own text for a password is one nobody chose, so no disc gets made.
fn password_is_filled(answers: String) -> Result<String> {
    if answers.contains(PASSWORD_MARK) {
        return Err(Failure::new(steps::NO_PASSWORD));
    }
    Ok(answers)
}

pub fn answer_disc_path(context: &Context, machine: &Machine) -> PathBuf {
    machine.folder(context).join(ANSWER_DISC)
}

/// Everything Windows setup needs from here: the answer file, what it runs, and the driver's files.
/// It holds the agent's token, so it's for this user only, and it goes once the install is done.
pub fn make_answer_disc(context: &Context, machine: &Machine) -> Result<()> {
    let files = machine.folder(context).join(ANSWER_FILES);
    let _ = fs::remove_dir_all(&files);
    fs::create_dir_all(&files)?;
    fs::set_permissions(&files, fs::Permissions::from_mode(0o700))?;
    let built = fill_answer_disc(context, machine, &files);
    let _ = fs::remove_dir_all(&files);
    built
}

/// Why there is no install disc without Guesthouse Tools' setup and the program in it: a release always
/// has them, and a build of the repo has them once the script that packs the setup has run.
fn no_tools(context: &Context, setup: &str) -> String {
    if context.paths.guest_files_in_program() {
        format!(
            "This Guesthouse has no {setup}, which installs its tools in Windows. Installing Guesthouse again brings it back."
        )
    } else {
        format!(
            "This build of the repo has no {setup}, which installs Guesthouse's tools in Windows. \
             guest/windows-tools/unsigned.sh guest/windows builds and packs it."
        )
    }
}

/// The copies are made writable: the program folder can be read-only, as in NixOS's store, and the
/// answer file is written over once it's filled in.
fn fill_answer_disc(context: &Context, machine: &Machine, files: &Path) -> Result<()> {
    for name in INSTALL_FILES {
        copy_writable(context.paths.guest_files().join(name), files.join(name))?;
    }
    copy_writable(context.paths.guest_files().join(SETMODE_FILE), files.join(SETMODE_FILE))?;
    // Setup runs Guesthouse Tools' setup, signed or not, and nothing in its place. It leaves the
    // display driver out where a start would.
    for name in [guest_tools::TOOLS_SETUP, guest_tools::PROGRAM] {
        let tool = context.paths.guest_files().join(name);
        if !tool.is_file() {
            return Err(Failure(no_tools(context, name)));
        }
        copy_writable(tool, files.join(name))?;
    }
    if display::keeps_driver_out(context, machine) {
        fs::write(files.join(DISPLAY_DRIVER_OFF), "")?;
    }
    for name in FOLDER_SCRIPTS {
        copy_writable(context.paths.guest_files().join(name), files.join(name))?;
    }
    if machine.windows_maker() == Some(GpuMaker::Intel) {
        // Setup places Intel's loaders in the system folders with the script that does it at a start.
        copy_writable(
            context.paths.guest_files().join(SYSTEM_FILES_SCRIPT),
            files.join(SYSTEM_FILES_SCRIPT),
        )?;
    }
    // Setup runs these at its end, for Remote Desktop and SSH as the machine was made.
    let access = read_access(context, machine);
    for (name, script) in disc_scripts(context, &access)? {
        fs::write(files.join(name), script)?;
    }
    if access.is_on(Service::Ssh) {
        copy_writable(context.paths.openssh_installer(), files.join(INSTALLER_ON_DISC))?;
    }
    // Setup puts it in, so the host's commands have their port from the first start on.
    if let Some(folder) = virtio_serial::driver_folder(context) {
        let on_disc = files.join(virtio_serial::ON_DISC);
        fs::create_dir_all(&on_disc)?;
        for name in virtio_serial::DRIVER_FILES {
            copy_writable(folder.join(name), on_disc.join(name))?;
        }
    }
    let zone = zones::host_zone(zones::HOST_ZONE_LINK);
    let mut answers = if let Some(server) = &machine.windows_server {
        // The ISO may have changed since 'new'. Never fall back to the default Windows 11 image.
        server.check_disc(&machine.iso)?;
        let password = fs::read_to_string(machine.password_file(context))?;
        if password.trim().is_empty() {
            return Err(Failure::new(steps::NO_PASSWORD));
        }
        server_answer(
            &guest_script(context, "autounattend.xml")?,
            &zones::windows_zone(&zone),
            machine.account(),
            password.trim(),
            server.index,
            iso::read_ui_language(&machine.iso).as_deref(),
        )?
    } else {
        let password = make_password(context, machine)?;
        let (edition, ui_language) = disc_info(machine);
        answer_file_with_language(
            context,
            &zone,
            machine.account(),
            &password,
            edition.as_deref(),
            ui_language.as_deref(),
        )?
    };
    // Only a lean machine's disc has these, and only its answer file the line that runs them.
    if lean::is_lean(context, machine) {
        copy_writable(context.paths.guest_files().join(lean::SCRIPT), files.join(lean::SCRIPT))?;
        fs::write(files.join(lean::DATA_ON_DISC), lean::guest_data())?;
        answers = lean::with_specialize_step(&answers)?;
    }
    fs::write(files.join("autounattend.xml"), password_is_filled(answers)?)?;
    fs::write(files.join(TOKEN_ON_DISC), make_token(context, machine)? + "\n")?;
    let driver = guest_driver(context, machine).map_err(Failure::new)?;
    let path = answer_disc_path(context, machine);
    // Made private first: the disc holds the token, and genisoimage keeps a file's mode.
    fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&path)?;
    let result = Command::new(iso_maker())
        .args(["-quiet", "-J", "-joliet-long", "-r", "-V", ANSWER_LABEL, "-graft-points", "-o"])
        .arg(&path)
        .arg(format!("/={}", files.display()))
        .arg(format!("{}/={}", driver.disc_folder, driver.folder.display()))
        .output()?;
    if !result.status.success() {
        let said = String::from_utf8_lossy(&result.stderr);
        let said = said.trim();
        let tail = said.char_indices().rev().nth(199).map_or(0, |found| found.0);
        return Err(Failure(format!("The install disc could not be made: {}", &said[tail..])));
    }
    Ok(())
}

fn serial_log(task: &Task) -> Vec<u8> {
    let mut log = Vec::new();
    if let Ok(file) = fs::File::open(task.run_file(SERIAL_FILE)) {
        let _ = file.take(crate::capped_log::SERIAL_MOST_BYTES).read_to_end(&mut log);
    }
    log
}

/// A Windows disc only boots if a key is pressed in its first seconds, and starting the same way
/// later would begin the install again. Setup's own screens must not get these keys.
fn pass_boot_prompt(task: &Task) {
    let end = task.now() + FIRMWARE_WAIT;
    while count(&serial_log(task), BOOT_LINE) == 0 && task.now() < end {
        task.sleep(SHORT_POLL);
    }
    let end = task.now() + Duration::from_secs(BOOT_PROMPT_SECONDS);
    while task.now() < end {
        send_key(task.context, "spc");
        task.sleep(KEY_POLL);
    }
}

fn setup_step(serial: &[u8], native: bool) -> &'static str {
    if !native {
        return install_step(serial);
    }
    // OVMF can start the disk by its device path before it calls it Windows Boot Manager.
    // The first successful boot is the CD. Later boots happen inside the same VMM.
    let from_disk = count(serial, BOOT_LINE).saturating_sub(1);
    INSTALL_STEPS[from_disk.min(INSTALL_STEPS.len() - 1)]
}

/// Waits for the agent, and then for the user account, which Windows makes late.
pub fn wait_for_setup(task: &mut Task) -> Result<()> {
    let finish = account_script(task, "finish.ps1")?;
    let end = task.now() + Duration::from_secs(INSTALL_HOURS * 3600);
    let mut step = "";
    let mut qcow2 = QuietDisk::new(task.now());
    let mut raw = native_setup::DiskWatch::new(task.now());
    let native = runs_native(&task.machine);
    while task.now() < end {
        if task.pid().is_none() || (native && task.context.run_state(None).as_deref() == Some("shutdown")) {
            return Err(Failure(steps::stopped_during(&last_words(task.context))));
        }
        let stuck = if native {
            raw.stuck(task.now(), &task.machine)
        } else {
            let blocks = fs::metadata(&task.machine.disk).map_or(0, |file| file.blocks());
            qcow2.stuck(task.now(), blocks).then(steps::stuck)
        };
        if let Some(why) = stuck {
            let file = task.run_file(STUCK_SCREEN);
            let command = Qmp::new("screendump", json!({"filename": file}));
            // A failed capture leaves an earlier picture at this path, so check the reply.
            let reply = task.context.ask_monitor(None, &command);
            if native && reply.is_some_and(|answer| answer.get("return").is_some()) {
                return Err(Failure(format!("{why} The last setup screen was saved in {}.", file.display())));
            }
            return Err(Failure(why));
        }
        let current = setup_step(&serial_log(task), native);
        if current != step {
            step = current;
            task.step(step);
        }
        if task.ask_guest(&finish, SETUP_SCRIPT_SECONDS).contains(FINISHED) {
            return Ok(());
        }
        task.sleep(SETUP_POLL);
    }
    Err(Failure(if native {
        format!("Windows setup did not finish in {INSTALL_HOURS} hours.")
    } else {
        steps::not_finished()
    }))
}

/// The version of NVIDIA's driver setup put in the guest's driver store, from the disc's own files, so
/// the first start doesn't give it the same again.
fn note_guest_driver(task: &Task) -> Result<()> {
    if task.machine.windows_maker() != Some(GpuMaker::Nvidia) {
        return Ok(());
    }
    let driver = guest_driver(task.context, &task.machine).map_err(Failure::new)?;
    match guest_driver_store::offered_version_in(&driver.folder) {
        Some(version) => guest_driver_store::record_version(task.context, &task.machine, &version),
        None => Ok(()),
    }
}

fn count_files(folder: &Path) -> usize {
    let Ok(entries) = fs::read_dir(folder) else { return 0 };
    entries.flatten().map(|entry| if entry.path().is_dir() { count_files(&entry.path()) } else { 1 }).sum()
}

/// Looks at the finished guest, so that anything missing is found here and not at first boot.
fn check_guest(task: &Task) -> Result<()> {
    task.step(steps::CHECKING);
    if let Some(server) = &task.machine.windows_server {
        let installed = task.ask_guest(
            r#"$os = Get-ItemProperty 'HKLM:\SOFTWARE\Microsoft\Windows NT\CurrentVersion'
               "$($os.CurrentBuild):$($os.InstallationType):$($os.EditionID)""#,
            CHECK_SCRIPT_SECONDS,
        );
        if !installed.trim().eq_ignore_ascii_case(&format!("26100:Server:{}", server.edition)) {
            return Err(Failure::new("The guest did not confirm the requested Windows Server edition."));
        }
    }
    let driver = guest_driver(task.context, &task.machine).map_err(Failure::new)?;
    let expected = count_files(&driver.folder);
    let check = account_script(task, "check.ps1")?;
    let script = format!("$expected = {expected}\n$store_folder = '{}'\n{check}", driver.store_folder);
    let answer = task.ask_guest(&script, CHECK_SCRIPT_SECONDS);
    if !answer.contains(ALL_THERE) {
        return Err(Failure(steps::missing_something(&answer)));
    }
    Ok(())
}

/// Takes a new machine from its ISO to the first boot with its GPU.
pub fn install(task: &mut Task) -> Result<()> {
    let vm = &task.machine;
    clear_interrupted_setup(task.context, vm)?;
    let direct = vm.netvsp && vm.vmm_backend == VmmBackend::Native;
    let mut attempt = native_setup::Attempt::default();
    if direct && (!vm.installing || !vm.nvme || vm.virtio_disk || vm.virtio_net) {
        let why = Failure::new(
            "A direct Windows install needs a new machine with NVMe and the Hyper-V network card.",
        );
        return Err(attempt.failed(task, why));
    }
    let tight = match install_windows(task, &mut attempt) {
        Ok(tight) => tight,
        Err(why) => return Err(if direct { attempt.failed(task, why) } else { why }),
    };
    // Its other settings can have been changed while Windows was installed.
    let installed = |machine: &mut Machine| {
        (machine.installing, machine.windows_server) = (false, None);
        machine.iso.clear();
        Ok(())
    };
    if direct {
        // Force Off can kill the task during shutdown, even before Windows replies.
        // The next action must already be a start, or it would erase this Windows.
        task.machine = attempt.finished(task.context, &task.machine, installed)?;
    } else {
        shut_down(task)?;
        fs::remove_file(answer_disc_path(task.context, &task.machine))?;
        task.machine.change(task.context, installed)?;
    }
    crate::throwaway::installed(task.context, &task.machine)?;
    if direct {
        shut_down(task)?;
    }
    if !task.context.second_instance() {
        if tight.as_deref() == Some(task.error.as_str()) {
            task.error.clear();
        }
        start_if_there_is_room(task, "Windows").map_err(|why| {
            if direct {
                Failure(format!(
                    "Windows is installed on the native backend. Its first start failed. {}",
                    why.0
                ))
            } else {
                native_after_install::first_start_failed(task, why)
            }
        })?;
    }
    if !direct {
        native_after_install::after_install(task);
    }
    // Last, and after all of it has succeeded: what a recipe's steps do can't undo the install.
    recipe::after_install(task);
    Ok(())
}

fn install_windows(task: &mut Task, attempt: &mut native_setup::Attempt) -> Result<Option<String>> {
    let context = task.context;
    if !task.machine.owns_files(context) {
        return Err(Failure::new(NOT_IN_FOLDER));
    }
    crate::native_limits::check_install(context, &task.machine)?;
    super::slot_cleanup::clear_leftover_helpers(context);
    let mut found: Vec<String> = start_problems(context, &task.machine)?;
    found.retain(|problem| !problem.contains("is missing"));
    if !Path::new(&task.machine.iso).exists() {
        found.push(disc_missing(&task.machine.iso));
    }
    if let Some(problem) = found.into_iter().next() {
        return Err(Failure(problem));
    }
    let tight = super::room::check_without_gpu(task)?;
    if let Some(note) = &tight {
        task.error = [task.error.as_str(), note.as_str()].join(" ").trim().to_owned();
    }
    let ran = (|| -> Result<()> {
        task.step(steps::PREPARING);
        recipe::reset(task);
        // The answer file counts on it, and all that was here goes anyway.
        task.machine.change(context, |machine| {
            machine.tpm = true;
            Ok(())
        })?;
        let size = disk_size_gib(&task.machine.disk, DiskFormat::of_main(&task.machine))?.ceil() as u32;
        complete_host_driver(task)?;
        if task.machine.netvsp && task.machine.vmm_backend == VmmBackend::Native {
            attempt.before_disc(task)?;
        }
        make_answer_disc(context, &task.machine)?;
        make_disk(context, &task.machine, size)?;
        attempt.disk_gib = Some(size);
        forget_previous_windows(task);
        task.step(steps::STARTING);
        let answer = answer_disc_path(context, &task.machine);
        let boot = Boot::Install { iso: task.machine.iso.clone(), answer };
        let plan = plan_for(context, &task.machine, boot);
        task.host.start(&plan, &task.machine)?;
        attempt.started = true;
        finish_setup(task)?;
        Ok(())
    })();
    if let Err(Failure(why)) = ran {
        let combined = match &tight {
            Some(note) if !why.contains(note.as_str()) => format!("{why} {note}"),
            _ => why,
        };
        return Err(Failure(combined));
    }
    Ok(tight)
}

fn forget_previous_windows(task: &Task) {
    let context = task.context;
    // What's written down about the Windows that was on the disk would be believed of the new one,
    // which then gets no package for its vendor number and no display driver.
    crate::gpu_identity::forget_state(context, &task.machine);
    crate::display::forget_state(context, &task.machine);
    crate::auto_snapshot::record::forget(context, &task.machine);
    let _ = fs::remove_file(guest_driver_store::record_file(context, &task.machine));
    crate::agent_link::remove_mark(context, &task.machine);
}

fn finish_setup(task: &mut Task) -> Result<()> {
    pass_boot_prompt(task);
    wait_for_setup(task)?;
    task.step(steps::WAITING_FOR_DESKTOP);
    if !wait_for_desktop(task) {
        return Err(Failure::new(steps::NO_DESKTOP));
    }
    check_guest(task)?;
    note_guest_driver(task)?;
    // While the install's own session is up, as SYSTEM, and before its shutdown makes the next start
    // the first that counts. It only ever adds a note.
    super::lean::after_install(task);
    super::scan_exclusions::after_install(task);
    // Here, so the first start is already on the card maker's vendor number and needs no second VM.
    set_up_identity(task);
    Ok(())
}

fn shut_down(task: &Task) -> Result<()> {
    task.step(steps::SHUTTING_DOWN);
    task.ask_guest("Stop-Computer -Force", QUICK_SECONDS);
    if runs_native(&task.machine) {
        return native_setup::wait_for_shutdown(task);
    }
    let end = task.now() + Duration::from_secs(INSTALL_STOP_SECONDS);
    while task.pid().is_some() && task.now() < end {
        task.sleep(KEY_POLL);
    }
    if task.pid().is_some() {
        return Err(Failure::new(steps::WOULD_NOT_SHUT_DOWN));
    }
    Ok(())
}

#[test]
fn server_setup_uses_an_index_without_a_client_key() {
    let template = windows_guest::TEMPLATE;
    let index = NonZeroU32::new(4).unwrap();
    let answers = server_answer(template, "UTC", "gpupv", "a&b", index, Some("en-US")).unwrap();
    assert!(answers.contains("<Key>/IMAGE/INDEX</Key><Value>4</Value>"));
    assert!(!answers.contains("/IMAGE/NAME") && !answers.contains("<ProductKey>"));
    assert_eq!(answers.matches("<Value>a&amp;b</Value>").count(), 2);
    assert!(answers.contains("<AdministratorPassword>"));
    assert!(
        server_answer(&template.replace("/IMAGE/NAME", "other"), "UTC", "gpupv", "x", index, None).is_err()
    );
    let ambiguous = format!("{template}<Key>/IMAGE/INDEX</Key><Value>1</Value>");
    assert!(server_answer(&ambiguous, "UTC", "gpupv", "x", index, None).is_err());
    let client = windows_guest::fill(template, "UTC", "gpupv", "a&b", None);
    assert!(client.contains("<Key>/IMAGE/NAME</Key><Value>Windows 11 Pro</Value>"));
    assert!(client.contains("<ProductKey>") && !client.contains("<AdministratorPassword>"));
}

#[test]
fn a_windows_install_keeps_the_tight_ram_note_when_memory_is_low() {
    let scratch = crate::testing::Scratch::new();
    let mut context = super::tests::plain_task_context(&scratch);
    context.ram_limit = None;
    context.install_room = Some(0);
    // 4 GiB machine with 4 GiB free (< 4 + 1 GiB) -> PlainRoom::Tight.
    context.meminfo =
        scratch.write("meminfo", "MemTotal: 16777216 kB\nMemAvailable: 4194304 kB\nSwapFree: 0 kB\n");
    fs::create_dir_all(crate::settings::driver_folder(&context)).unwrap();
    let iso = scratch.write("win.iso", "disc").display().to_string();
    let new = crate::library::NewMachine {
        name: "TightWin".into(),
        iso,
        kind: Kind::Windows,
        windows_disc: true,
        cores: 2,
        ram_gib: 4,
        disk_gib: 64,
        refresh_hz: None,
        user: String::new(),
        password: String::new(),
        amd_gpu: None,
        disk_place: String::new(),
        gpu_maker: None,
        access: crate::remote_access::Access::NEW,
    };
    let vm = crate::library::create(&context, &new).unwrap();
    let host = crate::vm_host::stand_in::RecordingHost::default();
    let mut task = Task::new(&context, &host, "install", vm.clone());
    // Stops after PREPARING when install files are absent; the tight RAM note must be kept both
    // during the task and in the failure reported through run_task.
    let err = install(&mut task).unwrap_err().0;
    assert!(
        task.error.contains("It has 4 GiB of RAM") && task.error.contains("free as it started"),
        "{}",
        task.error
    );
    assert!(err.contains("It has 4 GiB of RAM") && err.contains("free as it started"), "{err}");
    let recorded = crate::tasks::read_task(&context, None);
    assert_eq!(recorded.error, task.error);

    let via_runner = super::run_task(&context, &host, "install", &vm.id, &[]).unwrap_err().0;
    assert!(
        via_runner.contains("It has 4 GiB of RAM") && via_runner.contains("free as it started"),
        "{via_runner}"
    );
    let final_record = crate::tasks::read_task(&context, None);
    assert_eq!(final_record.error, via_runner);
}

#[cfg(test)]
#[path = "install_tests.rs"]
mod tests;
