// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Tests for Osmose silent launch, Retina icons, and document-open handoff.

use std::os::unix::fs::MetadataExt;
use std::sync::Arc;

use guesthouse_core::app_windows::shortcut_id;
use guesthouse_ui::TabId;

use super::{make_test_app, write_test_machine};
use crate::app::message::AppMsg;
use crate::args::SecondLaunchAsk;
use crate::shell::native::MockShell;

fn enable_osmose_shortcut(support: &std::path::Path, machine_id: &str, program_key: &str, name: &str) {
    let machine_dir = support.join("Machines").join(machine_id);
    std::fs::write(machine_dir.join("app-windows"), "true").unwrap();
    let inode = machine_dir.symlink_metadata().unwrap().ino();
    let list_path = support.join(format!("osmose-{}.json", shortcut_id(machine_id)));
    std::fs::write(
        list_path,
        serde_json::json!({
            "machine": machine_id,
            "inode": inode,
            "programs": {
                program_key: {
                    "name": name,
                    "number": 1,
                    "inode": 1,
                    "device": 1
                }
            }
        })
        .to_string(),
    )
    .unwrap();
}

#[test]
fn osmose_second_launch_resumes_paused_machine_silently_without_foregrounding_app() {
    let tmp = tempfile::tempdir().unwrap();
    write_test_machine(tmp.path(), "win11", "Windows 11", "windows");
    enable_osmose_shortcut(tmp.path(), "win11", "notepad.exe", "Notepad");
    let run = tmp.path().join("Run/win11");
    std::fs::create_dir_all(&run).unwrap();
    std::fs::write(run.join("apps.sock"), "").unwrap();

    let shell = Arc::new(MockShell::new());
    let mut app = make_test_app(tmp.path(), shell.clone());
    app.machines[0].state = "paused".into();

    app.handle_message(AppMsg::SecondLaunch(SecondLaunchAsk::Osmose(
        shortcut_id("win11"),
        shortcut_id("notepad.exe"),
    )));

    assert_eq!(*shell.activations.lock().unwrap(), 0);
    let sent: Vec<serde_json::Value> =
        app.agent.sent.lock().unwrap().iter().map(|line| serde_json::from_str(line).unwrap()).collect();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0]["op"], "continue");
    assert_eq!(sent[0]["machine"], "win11");
}

#[test]
fn osmose_second_launch_error_activates_app_and_shows_toast() {
    let tmp = tempfile::tempdir().unwrap();
    write_test_machine(tmp.path(), "win11", "Windows 11", "windows");
    // Osmose is NOT enabled on win11.

    let shell = Arc::new(MockShell::new());
    let mut app = make_test_app(tmp.path(), shell.clone());

    app.handle_message(AppMsg::SecondLaunch(SecondLaunchAsk::Osmose(
        shortcut_id("win11"),
        shortcut_id("notepad.exe"),
    )));

    assert_eq!(*shell.activations.lock().unwrap(), 1);
    assert_eq!(app.tab, TabId::Apps);
    assert!(app.toast.as_ref().is_some_and(|t| t.1 && t.0.contains("Osmose is turned off")));
}

#[test]
fn non_osmose_second_launch_still_activates_app() {
    let tmp = tempfile::tempdir().unwrap();
    write_test_machine(tmp.path(), "win11", "Windows 11", "windows");

    let shell = Arc::new(MockShell::new());
    let mut app = make_test_app(tmp.path(), shell.clone());

    app.handle_message(AppMsg::SecondLaunch(SecondLaunchAsk::Focus));
    assert_eq!(*shell.activations.lock().unwrap(), 1);
}
