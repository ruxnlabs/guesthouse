//! A start leaves NVIDIA's NVAPI alone in a Windows on a drive of this PC, which the PC also starts.

use super::guest_files::{place_driver_files, place_nvapi_wrapper};
use super::guest_upload::stand_in::FilesGuest;
use super::tests::{placing_task, plain_task_context, sent_list, with_driver_files};
use crate::agent::stand_in::ScriptedAgent;
use crate::machine::Drive;
use crate::testing::Scratch;
use crate::vm_host::stand_in::RecordingHost;
use std::fs;
use std::sync::Arc;

const NVIDIAS: &str = "System32\tnvapi64.dll\tnvapi64.dll\n";

fn on_drive() -> Option<Drive> {
    Some(Drive { id: "nvme-Disk_1".into() })
}

#[test]
fn nvidias_nvapi_is_left_out_of_the_list_for_a_windows_on_a_drive() {
    let scratch = Scratch::new();
    let mut context = plain_task_context(&scratch);
    with_driver_files(&scratch, &context);
    let inf = crate::setup::guest_files::stand_in::FILES_INF.replace("one.dll", "nvapi64.dll");
    fs::write(crate::settings::driver_folder(&context).join("nv_dispi.inf"), inf).unwrap();
    let agent = Arc::new(ScriptedAgent::answering(&["", "to place 0\r\n"]));
    context.agent = agent.clone();
    let host = RecordingHost::default();
    let mut task = placing_task(&context, &host);
    task.machine.nvapi_wrapper_off = true;
    task.machine.system_drive = on_drive();
    place_driver_files(&mut task).unwrap();
    let list = sent_list(&agent.requests.lock().unwrap()[0].2);
    assert!(!list.contains(NVIDIAS) && list.contains("two.dll"), "{list}");
}

#[test]
fn with_the_wrapper_off_a_windows_on_a_drive_is_not_asked_to_change_its_nvapi() {
    let scratch = Scratch::new();
    let mut context = plain_task_context(&scratch);
    scratch.write("program/guest/nvapi64.dll", "wrapper");
    let guest = Arc::new(FilesGuest::default());
    context.agent = guest.clone();
    let host = RecordingHost::default();
    let mut task = placing_task(&context, &host);
    task.machine.nvapi_wrapper_off = true;
    task.machine.system_drive = on_drive();
    place_nvapi_wrapper(&mut task).unwrap();
    assert_eq!(task.error, "");
    assert!(guest.requests.lock().unwrap().is_empty(), "nothing is moved aside, deleted or put back");
}
