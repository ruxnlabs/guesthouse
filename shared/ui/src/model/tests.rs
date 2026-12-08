//! The model's own rules: which machine a page shows, what counts as running, the words a state
//! shows, and the tabs in their order.

use super::*;

fn machine(name: &str, status: MachineStatus) -> MachineVm {
    MachineVm { name: name.to_owned(), status, ..MachineVm::default() }
}

#[test]
fn the_chosen_machine_or_else_the_first() {
    let mut model = AppModel {
        machines: vec![machine("a", MachineStatus::Off), machine("b", MachineStatus::Running)],
        ..AppModel::default()
    };
    assert_eq!(model.current_machine().map(|m| m.name.as_str()), Some("a"));
    model.selected_machine = Some("b".to_owned());
    assert_eq!(model.current_machine().map(|m| m.name.as_str()), Some("b"));
    model.selected_machine = Some("gone".to_owned());
    assert_eq!(model.current_machine().map(|m| m.name.as_str()), Some("a"));
    model.machines.clear();
    assert!(model.current_machine().is_none());
}

#[test]
fn running_counts_starting_and_running_only() {
    let model = AppModel {
        machines: vec![
            machine("a", MachineStatus::Running),
            machine("b", MachineStatus::Starting),
            machine("c", MachineStatus::Stopping),
            machine("d", MachineStatus::Off),
            machine("e", MachineStatus::Installing { percent: Some(3), label: String::new() }),
        ],
        ..AppModel::default()
    };
    assert_eq!(model.running_count(), 2);
}

#[test]
fn status_words() {
    assert_eq!(MachineStatus::Off.label(), "Off");
    assert_eq!(
        MachineStatus::Installing { percent: Some(41), label: "x".into() }.label(),
        "Installing · 41%"
    );
    assert_eq!(MachineStatus::Installing { percent: None, label: "Copying".into() }.label(), "Copying");
    assert_eq!(MachineStatus::NeedsSetup { label: "Needs attention".into() }.label(), "Needs attention");
    assert!(MachineStatus::Starting.is_active());
    assert!(MachineStatus::Stopping.is_busy_or_warning());
    assert!(!MachineStatus::Off.is_busy_or_warning());
}

#[test]
fn windows_tabs_in_their_order() {
    let labels: Vec<&str> = TabId::ALL.iter().map(|t| t.label()).collect();
    assert_eq!(labels, ["Overview", "Sharing", "Hardware", "Network", "Storage"]);
    assert_eq!(AppModel::default().active_tab, TabId::Overview);
}

#[test]
fn a_host_that_says_nothing_gets_the_windows_words() {
    let host = AppModel::default().host;
    assert_eq!(host, HostText::windows());
    assert_eq!(host.autostart_title, "Launch with Windows");
    assert_eq!(host.service_pill.as_deref(), Some("Service"));
    assert_eq!(HostText::linux().service_pill, None);
}

#[test]
fn a_host_lists_its_tabs_and_an_unlisted_one_falls_back_to_the_first() {
    let mut model = AppModel { active_tab: TabId::Display, ..AppModel::default() };
    assert_eq!(model.tabs(), TabId::ALL);
    assert_eq!(model.shown_tab(), TabId::Overview);
    model.tabs = Some(vec![TabId::Overview, TabId::Display, TabId::Storage]);
    assert_eq!(model.shown_tab(), TabId::Display);
    model.active_tab = TabId::Hardware;
    assert_eq!(model.shown_tab(), TabId::Overview);
    model.tabs = Some(Vec::new());
    assert_eq!(model.shown_tab(), TabId::Overview);
}

#[test]
fn the_areas_show_nothing_until_a_host_fills_them() {
    use crate::areas::display::{DisplayAction, ScreenSizeVm};
    let m = MachineVm::default();
    assert_eq!(m.areas.display.screen, None);
    let mut filled = m.clone();
    filled.areas.display.screen =
        Some(ScreenSizeVm { sizes: vec!["1920x1080".into()], chosen: 0, can_edit: true });
    assert_ne!(filled.areas, m.areas);
    // An area's action reaches the host inside UiAction, as itself.
    let action = UiAction::Display(DisplayAction::ChooseScreenSize(2));
    assert!(matches!(action, UiAction::Display(DisplayAction::ChooseScreenSize(2))));
}

#[test]
fn machines_are_chosen_by_key_and_a_shared_name_chooses_neither() {
    let vm = |id: &str, name: &str| MachineVm { id: id.into(), name: name.into(), ..MachineVm::default() };
    let mut model =
        AppModel { machines: vec![vm("a", "Windows"), vm("b", "Windows")], ..AppModel::default() };
    model.selected_machine = Some("b".into());
    assert_eq!(model.current_machine().map(|m| m.id.as_str()), Some("b"));
    model.current_machine_mut().unwrap().can_start = true;
    assert!(model.machines[1].can_start && !model.machines[0].can_start);
    // A host without ids (the Windows app) chooses by name, as before.
    let windows = AppModel {
        machines: vec![vm("", "win11"), vm("", "build")],
        selected_machine: Some("build".into()),
        ..AppModel::default()
    };
    assert_eq!(windows.current_machine().map(MachineVm::key), Some("build"));
}

#[test]
fn app_model_equality_matches_unchanged_snapshots_and_detects_edits() {
    let icon = crate::png_image(vec![1, 2, 3, 4]);
    let base = AppModel {
        selected_machine: Some("a".into()),
        machines: vec![MachineVm {
            id: "a".into(),
            name: "Windows".into(),
            preview_image: Some(icon.clone()),
            activity_lines: vec!["Running".into()],
            ..MachineVm::default()
        }],
        ..AppModel::default()
    };
    let same = base.clone();
    assert_eq!(base, same);

    let mut changed = base.clone();
    changed.machines[0].activity_lines.push("Done".into());
    assert_ne!(base, changed);

    let mut tab_changed = base.clone();
    tab_changed.active_tab = TabId::Apps;
    assert_ne!(base, tab_changed);
}
