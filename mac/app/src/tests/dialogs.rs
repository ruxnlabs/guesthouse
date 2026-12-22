// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! What the sheets say and do: the keyboard shortcuts and the palette's hints of them, and About.
//! And the snapshots' order, which Overview counts on.

use std::sync::Arc;

use guesthouse_ui::areas::dialogs::{DialogsAction, DialogsSheet};
use guesthouse_ui::{TabId, UiAction};

use super::window::{send, two_machines};
use super::{make_test_app, write_test_machine};
use crate::app::App;
use crate::shell::native::MockShell;

/// Every row of the Keyboard Shortcuts sheet: what the keys do, then the keys.
fn shortcuts(app: &mut App) -> Vec<(String, String)> {
    send(app, UiAction::Dialogs(DialogsAction::OpenShortcuts));
    let open = app.build_model().areas.dialogs.open;
    let Some(DialogsSheet::Shortcuts(keys)) = open else { panic!("the sheet is open") };
    send(app, UiAction::CloseModal);
    keys.groups.into_iter().flat_map(|(_, rows)| rows).collect()
}

/// The keys beside the palette's entry `key`.
fn hint(app: &mut App, key: &str) -> String {
    send(app, UiAction::OpenPalette);
    let entries = app.build_model().palette.entries;
    send(app, UiAction::CloseModal);
    entries.into_iter().find(|entry| entry.key == key).unwrap_or_else(|| panic!("no {key}")).shortcut
}

#[test]
fn the_shortcuts_are_what_they_do_then_the_keys_and_the_tabs_are_counted() {
    let tmp = tempfile::tempdir().unwrap();
    let mut app = two_machines(tmp.path());
    let rows = |tabs: &str| {
        [
            ("Command Palette", "Cmd+K"),
            ("New Machine", "Cmd+N"),
            ("Settings", "Cmd+,"),
            ("Keyboard Shortcuts", "Cmd+?"),
            ("Start Selected Machine", "Cmd+Return"),
            ("Open Screen Viewer", "Cmd+Shift+O"),
            ("Switch Machine Tab", tabs),
        ]
        .map(|(title, keys)| (title.to_owned(), keys.to_owned()))
        .to_vec()
    };
    assert_eq!(shortcuts(&mut app), rows("Cmd+1 to Cmd+8"));
    // A Linux machine has no Osmose tab.
    send(&mut app, UiAction::SelectMachine("work".into()));
    assert_eq!(shortcuts(&mut app), rows("Cmd+1 to Cmd+7"));
}

#[test]
fn without_a_machine_only_the_windows_own_shortcuts_are_listed() {
    let tmp = tempfile::tempdir().unwrap();
    let mut app = make_test_app(tmp.path(), Arc::new(MockShell::new()));
    let keys: Vec<String> = shortcuts(&mut app).into_iter().map(|(_, keys)| keys).collect();
    assert_eq!(keys, ["Cmd+K", "Cmd+N", "Cmd+,", "Cmd+?"]);
}

#[test]
fn the_palette_hints_only_at_keys_that_work() {
    use guesthouse_core::install::plan::{Guest, Plan};
    use guesthouse_core::install::state::{InstallInfo, Source};
    let tmp = tempfile::tempdir().unwrap();
    let mut app = two_machines(tmp.path());
    let model = app.build_model();
    for (nth, tab) in model.tabs().iter().enumerate() {
        assert_eq!(hint(&mut app, &format!("tab:{}", tab.label())), format!("Cmd+{}", nth + 1));
    }
    app.machines[0].state = "running".into();
    assert_eq!(hint(&mut app, "toggle:win"), "", "Cmd+Shift+Q is the Mac's own Log Out");

    // While it installs, its page is in place of the tabs.
    app.machines[0].install =
        Some(InstallInfo::new("win", &Plan::for_guest(Guest::Windows), Source::Download));
    assert!(app.build_model().machines[0].install_view.is_some());
    assert_eq!(hint(&mut app, &format!("tab:{}", TabId::Storage.label())), "");
}

#[test]
fn about_has_the_macs_own_icon_drawn_for_the_size_it_is_shown_at() {
    let tmp = tempfile::tempdir().unwrap();
    let mut app = make_test_app(tmp.path(), Arc::new(MockShell::new()));
    send(&mut app, UiAction::Dialogs(DialogsAction::OpenAbout));
    let open = app.build_model().areas.dialogs.open;
    let Some(DialogsSheet::About(about)) = open else { panic!("the sheet is open") };
    let svg = std::str::from_utf8(about.icon_svg.expect("an icon")).unwrap();
    assert!(svg.starts_with("<svg ") && svg.contains(r#"width="128" height="128" viewBox="0 0 400 400""#));
}

#[test]
fn the_newest_snapshot_is_the_first_row() {
    let tmp = tempfile::tempdir().unwrap();
    write_test_machine(tmp.path(), "work", "Work", "linux");
    let kept = tmp.path().join("Machines/work/Snapshots");
    std::fs::create_dir_all(&kept).unwrap();
    let taken =
        |id: u64, name: &str, taken: u64| serde_json::json!({ "id": id, "name": name, "taken": taken });
    let index = [taken(1, "Second", 2_000), taken(2, "First", 1_000), taken(3, "Third", 3_000)];
    std::fs::write(kept.join("index.json"), serde_json::json!({ "snapshots": index }).to_string()).unwrap();
    let app = make_test_app(tmp.path(), Arc::new(MockShell::new()));
    let snaps = app.build_model().machines[0].areas.storage.snapshots.clone().unwrap().snapshots.unwrap();
    let names: Vec<&str> = snaps.iter().map(|snap| snap.name.as_str()).collect();
    assert_eq!(names, ["Third", "Second", "First"]);
}
