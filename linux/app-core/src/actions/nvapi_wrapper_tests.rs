//! NVAPI's wrapper at a start: where it goes in the guest, when it is sent, and what goes back when
//! it is turned off.

use super::desktop::in_program;
use super::guest_files::place_nvapi_wrapper;
use super::guest_upload::stand_in::FilesGuest;
use super::tests::{placing_task, plain_task_context, sent_list, with_driver_files};
use super::*;
use crate::agent::stand_in::ScriptedAgent;
use crate::testing::Scratch;
use crate::vm_host::stand_in::RecordingHost;
use std::fs;
use std::sync::Arc;

#[test]
fn with_the_wrapper_nvidias_nvapi_is_left_out_of_the_list() {
    let scratch = Scratch::new();
    let mut context = plain_task_context(&scratch);
    with_driver_files(&scratch, &context);
    let inf = crate::setup::guest_files::stand_in::FILES_INF.replace("one.dll", "nvapi64.dll");
    fs::write(crate::settings::driver_folder(&context).join("nv_dispi.inf"), inf).unwrap();
    let agent = Arc::new(ScriptedAgent::answering(&["", "to place 0\r\n", "", "to place 0\r\n"]));
    context.agent = agent.clone();
    let host = RecordingHost::default();
    place_driver_files(&mut placing_task(&context, &host)).unwrap();
    let nvidias = "System32\tnvapi64.dll\tnvapi64.dll\n";
    assert!(sent_list(&agent.requests.lock().unwrap()[0].2).contains(nvidias), "no wrapper here yet");
    scratch.write("program/guest/nvapi64.dll", "wrapper");
    place_driver_files(&mut placing_task(&context, &host)).unwrap();
    let list = sent_list(&agent.requests.lock().unwrap()[2].2);
    assert!(!list.contains(nvidias) && list.contains("two.dll"));
}

#[test]
fn the_wrapper_goes_to_system32_when_the_guest_lacks_this_copy() {
    let scratch = Scratch::new();
    let mut context = plain_task_context(&scratch);
    scratch.write("program/guest/nvapi64.dll", "wrapper");
    let guest = Arc::new(FilesGuest::default());
    *guest.other_answer.lock().unwrap() = "nvapi needed\r\nnvapi placed\r\n".into();
    context.agent = guest.clone();
    let host = RecordingHost::default();
    let mut task = placing_task(&context, &host);
    place_nvapi_wrapper(&mut task).unwrap();
    assert_eq!(task.error, "");
    assert_eq!(guest.files.lock().unwrap().get(&in_program("nvapi64.dll")).unwrap(), b"wrapper");
    let requests = guest.requests.lock().unwrap();
    assert!(requests[0].contains("Get-FileHash"), "it asks first");
    assert!(requests.last().unwrap().contains("Copy-Item"));
}

#[test]
fn a_guest_with_this_copy_of_the_wrapper_gets_nothing_sent() {
    let scratch = Scratch::new();
    let mut context = plain_task_context(&scratch);
    scratch.write("program/guest/nvapi64.dll", "wrapper");
    let guest = Arc::new(FilesGuest::default());
    *guest.other_answer.lock().unwrap() = "nvapi kept\r\n".into();
    context.agent = guest.clone();
    let host = RecordingHost::default();
    place_nvapi_wrapper(&mut placing_task(&context, &host)).unwrap();
    assert_eq!(guest.requests.lock().unwrap().len(), 1);
}

#[test]
fn the_wrapper_the_tools_setup_installed_goes_to_system32_with_nothing_sent() {
    let scratch = Scratch::new();
    let mut context = plain_task_context(&scratch);
    scratch.write("program/guest/nvapi64.dll", "wrapper");
    let guest = Arc::new(FilesGuest::default());
    *guest.other_answer.lock().unwrap() = "nvapi staged\r\nnvapi placed\r\n".into();
    context.agent = guest.clone();
    let host = RecordingHost::default();
    let mut task = placing_task(&context, &host);
    place_nvapi_wrapper(&mut task).unwrap();
    assert_eq!(task.error, "");
    assert!(guest.files.lock().unwrap().is_empty(), "the wrapper isn't sent");
    let requests = guest.requests.lock().unwrap();
    assert!(requests[0].contains(r"'C:\Program Files\Guesthouse\nvapi64.dll'"), "{}", requests[0]);
    assert_eq!(requests.len(), 2);
    assert!(
        requests[1].contains("Copy-Item -LiteralPath 'C:\\Program Files\\Guesthouse\\nvapi64.dll'"),
        "{}",
        requests[1]
    );
}

#[test]
fn with_the_wrapper_turned_off_nvidias_nvapi_stays_in_the_list() {
    let scratch = Scratch::new();
    let mut context = plain_task_context(&scratch);
    with_driver_files(&scratch, &context);
    let inf = crate::setup::guest_files::stand_in::FILES_INF.replace("one.dll", "nvapi64.dll");
    fs::write(crate::settings::driver_folder(&context).join("nv_dispi.inf"), inf).unwrap();
    scratch.write("program/guest/nvapi64.dll", "wrapper");
    let agent = Arc::new(ScriptedAgent::answering(&["", "to place 0\r\n"]));
    context.agent = agent.clone();
    let host = RecordingHost::default();
    let mut task = placing_task(&context, &host);
    task.machine.nvapi_wrapper_off = true;
    place_driver_files(&mut task).unwrap();
    assert!(sent_list(&agent.requests.lock().unwrap()[0].2).contains("System32\tnvapi64.dll\tnvapi64.dll\n"));
}

#[test]
fn with_the_wrapper_turned_off_nvidias_goes_back_and_nothing_is_sent() {
    let scratch = Scratch::new();
    let mut context = plain_task_context(&scratch);
    scratch.write("program/guest/nvapi64.dll", "wrapper");
    let guest = Arc::new(FilesGuest::default());
    *guest.other_answer.lock().unwrap() = "nvapi restored\r\n".into();
    context.agent = guest.clone();
    let host = RecordingHost::default();
    let mut task = placing_task(&context, &host);
    task.machine.nvapi_wrapper_off = true;
    place_nvapi_wrapper(&mut task).unwrap();
    assert_eq!(task.error, "");
    assert!(guest.files.lock().unwrap().is_empty(), "the wrapper isn't sent");
    let requests = guest.requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert!(requests[0].contains("HostDriverStore") && requests[0].contains("Copy-Item"));
}

#[test]
fn nvidias_nvapi_that_does_not_go_back_is_said() {
    let scratch = Scratch::new();
    let mut context = plain_task_context(&scratch);
    let guest = Arc::new(FilesGuest::default());
    *guest.other_answer.lock().unwrap() = "FAILED nvapi: in use\r\n".into();
    context.agent = guest.clone();
    let host = RecordingHost::default();
    let mut task = placing_task(&context, &host);
    task.machine.nvapi_wrapper_off = true;
    place_nvapi_wrapper(&mut task).unwrap();
    assert!(task.error.contains("NVAPI wrapper may still be there"));
}

#[test]
fn with_no_wrapper_in_the_program_the_guest_is_not_asked_about_it() {
    let scratch = Scratch::new();
    let mut context = plain_task_context(&scratch);
    let guest = Arc::new(FilesGuest::default());
    context.agent = guest.clone();
    let host = RecordingHost::default();
    place_nvapi_wrapper(&mut placing_task(&context, &host)).unwrap();
    assert!(guest.requests.lock().unwrap().is_empty());
}

#[test]
fn with_no_card_known_the_guest_is_not_asked() {
    let scratch = Scratch::new();
    let mut context = plain_task_context(&scratch);
    let agent = Arc::new(ScriptedAgent::answering(&[]));
    context.agent = agent.clone();
    let host = RecordingHost::default();
    place_driver_files(&mut placing_task(&context, &host)).unwrap();
    assert!(agent.requests.lock().unwrap().is_empty());
}
