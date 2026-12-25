// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Tests for Osmose silent launch, Retina icon auto-sync, and document-open handoff.

use std::collections::HashMap;
use std::os::unix::fs::{MetadataExt, symlink};
use std::os::unix::net::UnixDatagram;
use std::sync::Arc;
use std::time::Duration;

use guesthouse_core::app_windows::{CONTROL, remember_icon, shortcut_id};
use guesthouse_core::share::folders::{Folders, Mode};
use guesthouse_ui::TabId;

use super::{make_test_app, write_test_machine};
use crate::actions::apps::shortcuts::{map_guest_files, sync_icons_now};
use crate::app::message::AppMsg;
use crate::args::{LaunchOptions, OsmoseOpen, SecondLaunchAsk};
use crate::instance;
use crate::shell::native::MockShell;

const RED_PNG_B64: &str = "iVBORw0KGgoAAAANSUhEUgAAAEAAAABACAYAAACqaXHeAAAAlElEQVR4nO3QMREAMBDDsPAn/YWhoR60+7zb7mfTAVoDdIDWAB2gNUAHaA3QAVoDdIDWAB2gNUAHaA3QAVoDdIDWAB2gNUAHaA3QAVoDdIDWAB2gNUAHaA3QAVoDdIDWAB2gNUAHaA3QAVoDdIDWAB2gNUAHaA3QAVoDdIDWAB2gNUAHaA3QAVoDdIDWAB2gNUAHaA9DiOHSbdjxEgAAAABJRU5ErkJggg==";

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

#[test]
fn osmose_open_round_trips_cli_and_instance_socket_and_rejects_malformed_payloads() {
    let tmp = tempfile::tempdir().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    let _guard = instance::claim(tmp.path(), tx).unwrap();

    let payload = OsmoseOpen {
        machine: shortcut_id("win11"),
        program: shortcut_id("notepad.exe"),
        files: vec!["/Users/test/Shared/report.txt".into()],
    };
    let json = serde_json::to_string(&payload).unwrap();
    let opts = LaunchOptions::parse_from(["--osmose-open", &json]).unwrap();
    assert_eq!(opts.pending_osmose(), Some(payload.clone()));
    let ask = opts.second_launch_ask();
    assert_eq!(ask, SecondLaunchAsk::OsmoseOpen(payload.clone()));
    assert!(instance::try_forward(tmp.path(), &ask).unwrap());
    assert_eq!(rx.recv_timeout(Duration::from_secs(2)).unwrap(), ask);

    // Reject empty files, bad ids, and control characters.
    for bad in [
        format!(r#"{{"machine":"{}","program":"{}","files":[]}}"#, shortcut_id("w"), shortcut_id("p")),
        r#"{"machine":"short","program":"short","files":["/tmp/a"]}"#.into(),
        format!(
            r#"{{"machine":"{}","program":"{}","files":["/tmp/bad\nline"]}}"#,
            shortcut_id("w"),
            shortcut_id("p")
        ),
    ] {
        assert!(LaunchOptions::parse_from(["--osmose-open", &bad]).is_err());
        assert_eq!(SecondLaunchAsk::decode(&format!("osmose-open:{bad}")), None);
    }
}

#[test]
fn osmose_open_maps_shared_and_mac_folders_refuses_escapes_and_launches_silently() {
    let tmp = tempfile::tempdir().unwrap();
    let support = tmp.path();
    write_test_machine(support, "win11", "Windows 11", "windows");
    enable_osmose_shortcut(support, "win11", "notepad.exe", "Notepad");

    let share = support.join("Shared");
    let sub = share.join("Projects");
    std::fs::create_dir_all(&sub).unwrap();
    let doc = sub.join("notes.txt");
    std::fs::write(&doc, "hello").unwrap();

    let outside = support.join("Outside");
    std::fs::create_dir_all(&outside).unwrap();
    let secret = outside.join("secret.txt");
    std::fs::write(&secret, "private").unwrap();
    let escape_link = share.join("escape.txt");
    symlink(&secret, &escape_link).unwrap();

    let shell = Arc::new(MockShell::new());
    let mut app = make_test_app(support, shell.clone());
    app.machines[0].state = "running".into();

    // Without shared folder or Mac Folders configured, mapping refuses cleanly.
    assert!(
        map_guest_files(&app.machines[0], &app.machines_dir(), None, &[doc.to_string_lossy().into()])
            .is_err()
    );

    // With shared_folder set, file inside maps to Z:\Projects\notes.txt; outside & symlink escape fail.
    Arc::get_mut(&mut app.machines[0].machine).unwrap().shared_folder =
        Some(share.to_string_lossy().into_owned());
    let mapped = map_guest_files(
        &app.machines[0],
        &app.machines_dir(),
        None,
        &[doc.to_string_lossy().into()],
    )
    .unwrap();
    assert_eq!(mapped, r#""Z:\Projects\notes.txt""#);
    assert!(
        map_guest_files(&app.machines[0], &app.machines_dir(), None, &[secret.to_string_lossy().into()])
            .is_err()
    );
    assert!(
        map_guest_files(&app.machines[0], &app.machines_dir(), None, &[escape_link.to_string_lossy().into()])
            .is_err()
    );
    // Reject filenames containing backslashes or quotes (prevents Windows CommandLineToArgvW quote escapes).
    let backslash_file = sub.join(r"bad\name.txt");
    std::fs::write(&backslash_file, "x").unwrap();
    assert!(
        map_guest_files(
            &app.machines[0],
            &app.machines_dir(),
            None,
            &[backslash_file.to_string_lossy().into()],
        )
        .is_err()
    );

    // End-to-end silent OsmoseOpen forwards open:notepad.exe\n"Z:\Projects\notes.txt" over apps.ctl.
    let run = support.join("Run/win11");
    std::fs::create_dir_all(&run).unwrap();
    let ctl = UnixDatagram::bind(run.join(CONTROL)).unwrap();
    ctl.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    app.handle_message(AppMsg::SecondLaunch(SecondLaunchAsk::OsmoseOpen(OsmoseOpen {
        machine: shortcut_id("win11"),
        program: shortcut_id("notepad.exe"),
        files: vec![doc.to_string_lossy().into()],
    })));
    assert_eq!(*shell.activations.lock().unwrap(), 0);
    let mut buf = [0u8; 512];
    let n = ctl.recv(&mut buf).unwrap();
    assert_eq!(std::str::from_utf8(&buf[..n]).unwrap(), "open:notepad.exe\n\"Z:\\Projects\\notes.txt\"");

    // Mac Folders mode maps enabled folders under <drive>:\<Name>\... and refuses hidden ones.
    let fake_home = support.join("FakeHome");
    std::fs::create_dir_all(fake_home.join("Documents")).unwrap();
    std::fs::create_dir_all(fake_home.join("Desktop")).unwrap();
    let home_doc = fake_home.join("Documents/spec.md");
    let hidden_doc = fake_home.join("Desktop/hidden.txt");
    std::fs::write(&home_doc, "spec").unwrap();
    std::fs::write(&hidden_doc, "hide").unwrap();
    let m = Arc::get_mut(&mut app.machines[0].machine).unwrap();
    m.shared_folder = None;
    m.share_drive = Some('M');
    m.mac_folders = Folders { enabled: true, modes: [Mode::Hidden, Mode::ReadOnly, Mode::Hidden] };
    assert_eq!(
        map_guest_files(
            &app.machines[0],
            &app.machines_dir(),
            Some(&fake_home),
            &[home_doc.to_string_lossy().into()],
        )
        .unwrap(),
        r#""M:\Documents\spec.md""#
    );
    assert!(
        map_guest_files(
            &app.machines[0],
            &app.machines_dir(),
            Some(&fake_home),
            &[hidden_doc.to_string_lossy().into()],
        )
        .is_err()
    );
}

#[test]
fn osmose_sync_icons_upgrades_installed_shortcut_when_window_icon_arrives() {
    let tmp = tempfile::tempdir().unwrap();
    let support = tmp.path().canonicalize().unwrap();
    write_test_machine(&support, "win11", "Windows 11", "windows");
    let machine_dir = support.join("Machines/win11");
    std::fs::write(machine_dir.join("app-windows"), "true").unwrap();

    let shell = Arc::new(MockShell::new());
    let mut app = make_test_app(&support, shell);
    let entry = app.machines[0].clone();

    // Install Notepad shortcut before any Windows icon exists in Run/win11.
    let run_dir = support.join("Run/win11");
    std::fs::create_dir_all(&run_dir).unwrap();
    crate::actions::apps::shortcuts::change(&mut app, &entry, "win11".into(), "notepad.exe".into(), true);
    // Drain background work synchronously by waiting for the receipt file to appear.
    let receipt_path = support.join(format!("osmose-{}.json", shortcut_id("win11")));
    for _ in 0..100 {
        if receipt_path.exists() {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(receipt_path.exists(), "shortcut receipt was not created");
    let before: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&receipt_path).unwrap()).unwrap();
    assert_eq!(before["programs"]["notepad.exe"]["has_icon"], false);

    // Cache a Windows icon and run sync_icons_now.
    remember_icon(&run_dir, 0, r"C:\Windows\System32\notepad.exe", "notepad.exe", "Notepad", RED_PNG_B64)
        .unwrap();
    let targets = HashMap::from([("notepad.exe".to_string(), "notepad.exe".to_string())]);
    let updated = sync_icons_now(&support, &support, "win11", &run_dir, &targets, false).unwrap();
    assert_eq!(updated, 1);

    let after: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&receipt_path).unwrap()).unwrap();
    assert_eq!(after["programs"]["notepad.exe"]["has_icon"], true);
    // Running sync again is a no-op once upgraded.
    assert_eq!(sync_icons_now(&support, &support, "win11", &run_dir, &targets, false).unwrap(), 0);
}
