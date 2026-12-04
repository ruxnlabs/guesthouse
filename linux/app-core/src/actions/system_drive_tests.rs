//! A start puts nothing of the VM's driver in a Windows on a drive of this PC, which the PC also
//! starts with a driver of its own, and refuses one that can hibernate.

use super::tests::{
    machine, placing_task, plain_task_context, sent_list, with_driver_files, with_vm_running,
};
use super::{Task, boot, hibernation, place_files_for_maker};
use crate::agent::stand_in::ScriptedAgent;
use crate::context::Context;
use crate::gpu_maker::GpuMaker;
use crate::log::read_log;
use crate::machine::Drive;
use crate::settings::driver_folder;
use crate::testing::Scratch;
use crate::vm_host::stand_in::RecordingHost;
use std::fs;
use std::sync::Arc;

const NVIDIAS: &str = "System32\tnvapi64.dll\tnvapi64.dll\n";
const PROFILES: &str = "the profile store";
const TRANSFORMS: &str = "the media transforms";
const DISPLAY_NAME: &str = "the display's name";

fn on_drive() -> Option<Drive> {
    Some(Drive { id: "nvme-Disk_1".into() })
}

/// NVIDIA's driver with each of the scripts a start sends for it, so a step that is left out is left
/// out by the start and not for want of its script.
fn with_nvidia_scripts(scratch: &Scratch, context: &Context) {
    with_driver_files(scratch, context);
    scratch.write("program/guest/nv-profiles.ps1", PROFILES);
    scratch.write("program/guest/nv-media-foundation.ps1", TRANSFORMS);
    scratch.write("program/guest/display-name.ps1", DISPLAY_NAME);
}

fn asked(agent: &ScriptedAgent) -> Vec<String> {
    agent.requests.lock().unwrap().iter().map(|request| request.2.clone()).collect()
}

fn drive_task<'a>(context: &'a Context, host: &'a RecordingHost) -> Task<'a> {
    let mut task = placing_task(context, host);
    task.machine.system_drive = on_drive();
    task.machine.nvapi_wrapper_off = true;
    task
}

#[test]
fn a_windows_on_a_drive_has_nvidias_files_compared_and_nothing_placed() {
    let scratch = Scratch::new();
    let mut context = plain_task_context(&scratch);
    with_nvidia_scripts(&scratch, &context);
    let inf = crate::setup::guest_files::stand_in::FILES_INF.replace("one.dll", "nvapi64.dll");
    fs::write(driver_folder(&context).join("nv_dispi.inf"), inf).unwrap();
    let agent = Arc::new(ScriptedAgent::answering(&["kept the name\r\n", "", "differ 0\r\n"]));
    context.agent = agent.clone();
    let host = RecordingHost::default();
    let mut task = drive_task(&context, &host);
    place_files_for_maker(&mut task).unwrap();
    assert_eq!(task.error, "");
    let asked = asked(&agent);
    assert_eq!(asked.len(), 3, "the display's name, the list and the comparison: {asked:?}");
    assert!(asked[0].contains(DISPLAY_NAME));
    let list = sent_list(&asked[1]);
    assert!(list.contains(NVIDIAS) && list.contains("two.dll"), "NVIDIA's own NVAPI is compared too: {list}");
    assert!(asked[2].ends_with(r"'C:\ProgramData\Guesthouse\nv-files.txt' -Compare"), "{}", asked[2]);
    for request in &asked {
        assert!(!request.contains(PROFILES) && !request.contains(TRANSFORMS), "{request}");
        assert!(!request.contains("-Check") && !request.contains("Copy-Item"), "{request}");
    }
}

#[test]
fn files_that_differ_are_said_with_the_drivers_version_and_left_as_they_are() {
    let scratch = Scratch::new();
    let mut context = plain_task_context(&scratch);
    with_nvidia_scripts(&scratch, &context);
    let inf = format!(
        "{}{}",
        crate::setup::inf::stand_in::FAKE_INF,
        crate::setup::guest_files::stand_in::FILES_INF
    );
    fs::write(driver_folder(&context).join("nv_dispi.inf"), inf).unwrap();
    let differ = "differs System32\\nvcuda.dll: version 32.0.15.9186, the driver's is 32.0.16.1742\r\n\
                  differs SysWOW64\\nvcuda.dll: missing\r\ndiffer 2\r\n";
    let agent = Arc::new(ScriptedAgent::answering(&["FAILED the name\r\n", "", differ]));
    context.agent = agent.clone();
    let host = RecordingHost::default();
    let mut task = drive_task(&context, &host);
    place_files_for_maker(&mut task).unwrap();
    assert!(task.error.starts_with("Windows could not be given the display's name for NVIDIA's driver. The log says why. 2 of NVIDIA's files in the Windows on the drive aren't as in NVIDIA's driver 617.42"), "{}", task.error);
    assert!(task.error.contains("install NVIDIA's driver 617.42 there"), "{}", task.error);
    assert!(read_log(&context).contains(r"differs System32\nvcuda.dll: version 32.0.15.9186"));
    assert_eq!(asked(&agent).len(), 3, "nothing is placed after the comparison");
}

#[test]
fn a_guest_that_doesnt_say_how_its_files_compare_is_only_logged() {
    let scratch = Scratch::new();
    let mut context = plain_task_context(&scratch);
    with_nvidia_scripts(&scratch, &context);
    let agent = Arc::new(ScriptedAgent::answering(&["kept the name\r\n", "", ""]));
    context.agent = agent.clone();
    let host = RecordingHost::default();
    let mut task = drive_task(&context, &host);
    place_files_for_maker(&mut task).unwrap();
    assert_eq!(task.error, "");
    assert!(read_log(&context).contains("driver files: the guest didn't say how they compare"));
}

/// The same start for a machine on its disk image places the files and the store, and registers the
/// transforms, as before.
#[test]
fn a_machine_on_its_image_still_has_nvidias_files_placed() {
    let scratch = Scratch::new();
    let mut context = plain_task_context(&scratch);
    with_nvidia_scripts(&scratch, &context);
    let agent = Arc::new(ScriptedAgent::answering(&["", "to place 0\r\n", "nvapi kept\r\n"]));
    context.agent = agent.clone();
    let host = RecordingHost::default();
    let mut task = placing_task(&context, &host);
    task.machine.nvapi_wrapper_off = true;
    place_files_for_maker(&mut task).unwrap();
    let asked = asked(&agent);
    assert!(asked[1].ends_with(r"'C:\ProgramData\Guesthouse\nv-files.txt' -Check"), "{}", asked[1]);
    assert!(asked[2].contains("Copy-Item -LiteralPath $s"), "NVIDIA's NVAPI is put back: {}", asked[2]);
    assert!(asked[3].contains(PROFILES), "{}", asked[3]);
    assert!(asked[4].contains(TRANSFORMS), "{}", asked[4]);
    assert!(asked[5].contains(DISPLAY_NAME), "{}", asked[5]);
}

#[test]
fn with_the_wrapper_on_a_windows_on_a_drive_still_gets_it() {
    let scratch = Scratch::new();
    let mut context = plain_task_context(&scratch);
    with_nvidia_scripts(&scratch, &context);
    scratch.write("program/guest/nvapi64.dll", "wrapper");
    let inf = crate::setup::guest_files::stand_in::FILES_INF.replace("one.dll", "nvapi64.dll");
    fs::write(driver_folder(&context).join("nv_dispi.inf"), inf).unwrap();
    let agent =
        Arc::new(ScriptedAgent::answering(&["nvapi kept\r\n", "kept the name\r\n", "", "differ 0\r\n"]));
    context.agent = agent.clone();
    let host = RecordingHost::default();
    let mut task = drive_task(&context, &host);
    task.machine.nvapi_wrapper_off = false;
    place_files_for_maker(&mut task).unwrap();
    let asked = asked(&agent);
    assert!(asked[0].contains("Get-FileHash") && asked[0].contains(r"System32\nvapi64.dll"), "{}", asked[0]);
    assert!(!sent_list(&asked[2]).contains(NVIDIAS), "the wrapper isn't compared with NVIDIA's");
}

#[test]
fn with_the_wrapper_off_a_windows_on_a_drive_is_not_asked_to_change_its_nvapi() {
    let scratch = Scratch::new();
    let mut context = plain_task_context(&scratch);
    with_nvidia_scripts(&scratch, &context);
    scratch.write("program/guest/nvapi64.dll", "wrapper");
    let agent = Arc::new(ScriptedAgent::answering(&["kept the name\r\n", "", "differ 0\r\n"]));
    context.agent = agent.clone();
    let host = RecordingHost::default();
    let mut task = drive_task(&context, &host);
    place_files_for_maker(&mut task).unwrap();
    assert!(
        asked(&agent).iter().all(|request| !request.contains("nvapi")),
        "nothing is moved aside or put back"
    );
}

#[test]
fn an_intel_windows_on_a_drive_gets_only_the_vms_device_key() {
    let scratch = Scratch::new();
    let mut context = plain_task_context(&scratch);
    // Intel's driver with its list of loaders, which an image machine would be given.
    crate::setup::intel::stand_in::lay_out_driver(&scratch, "intel-driver");
    scratch.write("intel-driver/system-files.txt", "System32\tvulkan-1-64.dll\tvulkan-1.dll\n");
    crate::setup::intel::write_intel_setup(&context, &scratch.path("intel-driver"), "32.0.101.9175").unwrap();
    scratch.write("program/guest/nv-files.ps1", "copies files");
    let agent = Arc::new(ScriptedAgent::answering(&["device key set\r\n"]));
    context.agent = agent.clone();
    let host = RecordingHost::default();
    let mut intel = machine(&context);
    intel.use_windows_card(GpuMaker::Intel, "0000:00:02.0");
    intel.system_drive = on_drive();
    crate::agent::make_token(&context, &intel).unwrap();
    let mut task = Task::new(&context, &host, "start", intel);
    place_files_for_maker(&mut task).unwrap();
    let asked = asked(&agent);
    assert_eq!(asked.len(), 1, "no list of system files is sent: {asked:?}");
    assert!(asked[0].contains("Intel adapter"));
    assert!(!task.said.lock().unwrap().iter().any(|step| step.contains("driver's files")));
}

fn booting_task<'a>(context: &'a Context, host: &'a RecordingHost) -> Task<'a> {
    let mut vm = machine(context);
    vm.system_drive = on_drive();
    crate::agent::make_token(context, &vm).unwrap();
    fs::create_dir_all(context.run_folder(None)).unwrap();
    with_vm_running(context);
    Task::new(context, host, "start", vm)
}

#[test]
fn a_windows_on_a_drive_with_fast_startup_is_refused_and_shut_down_before_anything_else() {
    let scratch = Scratch::new();
    let mut context = plain_task_context(&scratch);
    scratch.write("program/guest/guest-rights.ps1", "$account = '@USER@'\nkeep the folder");
    scratch.write("program/guest/logon-secret.ps1", "move the password");
    let agent = Arc::new(ScriptedAgent::answering(&["hibernation 1 fast startup 1\r\n"]));
    context.agent = agent.clone();
    let host = RecordingHost::default();
    let mut task = booting_task(&context, &host);
    let refused = boot(&mut task).unwrap_err();
    assert!(refused.0.starts_with("Fast Startup is on in the Windows on the drive"), "{}", refused.0);
    assert!(refused.0.contains("powercfg /h off"), "{}", refused.0);
    assert_eq!(host.said(), ["start gpu", "stop 30"], "then stopped as any failed start is");
    let asked = asked(&agent);
    assert_eq!(asked.len(), 2, "only asked, then shut down: {asked:?}");
    assert!(asked[0].contains("HiberbootEnabled"));
    assert!(
        asked[1].starts_with("shutdown.exe /s /f /t 0"),
        "a full shutdown, not a hybrid one: {}",
        asked[1]
    );
    assert!(!asked[1].contains("/hybrid"));
    assert!(read_log(&context).contains("hibernation: hibernation 1 fast startup 1"));
}

#[test]
fn hibernation_alone_is_refused_and_fast_startups_switch_alone_is_not() {
    let scratch = Scratch::new();
    let mut context = plain_task_context(&scratch);
    let host = RecordingHost::default();
    context.agent = Arc::new(ScriptedAgent::answering(&["hibernation 1 fast startup 0\r\n"]));
    let refused = hibernation::refuse_if_on(&mut drive_task(&context, &host)).unwrap_err();
    assert!(refused.0.starts_with("Hibernation is on in the Windows on the drive"), "{}", refused.0);
    // With hibernation off there is no Fast Startup, whatever its switch says.
    context.agent = Arc::new(ScriptedAgent::answering(&["hibernation 0 fast startup 1\r\n"]));
    let mut task = drive_task(&context, &host);
    hibernation::refuse_if_on(&mut task).unwrap();
    assert_eq!(task.error, "");
}

#[test]
fn a_guest_that_doesnt_say_whether_it_hibernates_is_noted_and_the_start_goes_on() {
    let scratch = Scratch::new();
    let mut context = plain_task_context(&scratch);
    context.agent = Arc::new(ScriptedAgent::answering(&[""]));
    let host = RecordingHost::default();
    let mut task = drive_task(&context, &host);
    hibernation::refuse_if_on(&mut task).unwrap();
    assert!(task.error.starts_with("Windows didn't say whether hibernation is on."), "{}", task.error);
    assert!(read_log(&context).contains("hibernation: the guest didn't say"));
}

#[test]
fn a_machine_on_its_image_is_not_asked_about_hibernation() {
    let scratch = Scratch::new();
    let mut context = plain_task_context(&scratch);
    let agent = Arc::new(ScriptedAgent::answering(&["hibernation 1 fast startup 1\r\n"]));
    context.agent = agent.clone();
    let host = RecordingHost::default();
    let mut task = placing_task(&context, &host);
    hibernation::refuse_if_on(&mut task).unwrap();
    assert!(agent.requests.lock().unwrap().is_empty());
}
