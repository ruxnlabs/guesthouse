//! The window's own state as the app keeps it: the machine bar, Settings as a page with sheets over
//! it, and the command palette's way between pages.

use super::*;
use guesthouse_ui::{AppModel, PaletteShows, ServiceView, TabId, TextFieldId, UiAction};

fn two() -> Vec<Machine> {
    vec![
        Machine { name: "win11".into(), state: State::Running, ..machine() },
        Machine { name: "ubuntu".into(), system: System::Linux, ..machine() },
    ]
}

/// Does `actions` as the window sends them, and says what the window is told then.
fn after(main: &mut Main, actions: impl IntoIterator<Item = UiAction>) -> AppModel {
    for action in actions {
        main.update(Message::Ui(action));
    }
    view_model::build(main)
}

fn said(model: &AppModel) -> Option<&str> {
    model.toast.as_ref().map(|toast| toast.message.as_str())
}

const HIDDEN: &str = "Bar hidden. Switch machines from the title bar.";
const ON: &str = "The bar is on. It shows on each machine's page.";

#[test]
fn hiding_the_machine_bar_is_said_and_kept() {
    let mut main = test_main(two());
    assert!(view_model::build(&main).machine_bar, "it shows until it's hidden");
    let model = after(&mut main, [UiAction::ToggleMachineBar]);
    assert!(!model.machine_bar);
    assert_eq!(said(&model), Some(HIDDEN));
    assert!(!main.preferences.machine_bar, "it's kept with the app's other choices");
    // Back on a machine's page, where it's seen to appear, nothing is said, and what was said goes.
    let model = after(&mut main, [UiAction::ToggleMachineBar]);
    assert!(model.machine_bar);
    assert_eq!(said(&model), None);
}

#[test]
fn a_bar_that_comes_on_out_of_sight_is_said() {
    let mut main = test_main(two());
    after(&mut main, [UiAction::ToggleMachineBar, UiAction::OpenSettings]);
    let model = after(&mut main, [UiAction::ToggleMachineBar]);
    assert!(model.machine_bar && model.settings.open);
    assert_eq!(said(&model), Some(ON));
    // All Machines has no bar either.
    let mut main = test_main(two());
    after(&mut main, [UiAction::ToggleMachineBar, UiAction::OpenPalette]);
    let model = after(&mut main, [UiAction::PaletteRunKey("all".into()), UiAction::ToggleMachineBar]);
    assert_eq!(said(&model), Some(ON));
    // Another message isn't taken away by the bar.
    let mut main = test_main(two());
    main.preferences.machine_bar = false;
    main.tell("Copied.", false);
    assert_eq!(said(&after(&mut main, [UiAction::ToggleMachineBar])), Some("Copied."));
}

#[test]
fn closing_closes_the_open_sheet_and_settings_only_when_none_is_over_it() {
    for sheet in [UiAction::OpenNewMachine, UiAction::OpenReport, UiAction::OpenPalette] {
        let mut main = test_main(two());
        let model = after(&mut main, [UiAction::OpenSettings, sheet.clone()]);
        assert!(model.settings.open, "{sheet:?} opens over Settings");
        assert!(model.new_machine.open || model.report.open || model.palette.open);
        let model = after(&mut main, [UiAction::CloseModal]);
        assert!(model.settings.open, "{sheet:?} closes and leaves it");
        assert!(!model.new_machine.open && !model.report.open && !model.palette.open);
        let model = after(&mut main, [UiAction::CloseModal]);
        assert!(!model.settings.open);
        assert_eq!(main.page, Page::Machine);
        after(&mut main, [UiAction::CloseModal]);
        assert_eq!(main.page, Page::Machine, "a machine's page has nothing to close to");
    }
}

#[test]
fn a_question_is_answered_with_no_and_what_is_under_it_stays() {
    let mut main = test_main(two());
    after(&mut main, [UiAction::OpenSettings]);
    main.install_ask = true;
    let model = after(&mut main, [UiAction::CloseModal]);
    assert!(model.dialog.is_none() && model.settings.open);
    // The same over New Machine, which keeps what was filled in.
    after(&mut main, [UiAction::OpenNewMachine]);
    main.deleting = Some("ubuntu".into());
    let model = after(&mut main, [UiAction::CloseModal]);
    assert!(model.dialog.is_none() && model.new_machine.open);
}

#[test]
fn a_machine_or_a_tab_closes_settings() {
    let mut main = test_main(two());
    let model = after(&mut main, [UiAction::OpenSettings, UiAction::SelectMachine("ubuntu".into())]);
    assert!(!model.settings.open);
    assert_eq!(model.selected_machine.as_deref(), Some("ubuntu"));
    let model = after(&mut main, [UiAction::OpenSettings, UiAction::SelectTab(TabId::Storage)]);
    assert!(!model.settings.open);
    assert_eq!((model.active_tab, main.page), (TabId::Storage, Page::Machine));
    // The machine's own again, and one that went in the meantime.
    for name in ["ubuntu", "gone"] {
        let model = after(&mut main, [UiAction::OpenSettings, UiAction::SelectMachine(name.into())]);
        assert!(!model.settings.open, "{name}");
        assert_eq!(model.selected_machine.as_deref(), Some("ubuntu"));
    }
}

#[test]
fn settings_closes_to_a_machine_that_came_while_it_was_open() {
    let mut main = test_main(Vec::new());
    after(&mut main, [UiAction::OpenSettings]);
    let Ok(status) = main.seen.clone() else { panic!("the service answers") };
    main.take_status(Ok(crate::bridge::Status { machines: two(), ..status }));
    assert!(view_model::build(&main).settings.open, "it isn't closed by that");
    after(&mut main, [UiAction::CloseModal]);
    assert_eq!(main.page, Page::Machine);
}

#[test]
fn settings_shows_where_a_machine_cannot() {
    // An update is what puts a service of another version right, so Settings has to be reached.
    let mut main = test_main(two());
    main.take_status(Err("The service can't be reached.".into()));
    assert!(matches!(view_model::build(&main).service, ServiceView::ServiceAway { .. }));
    let model = after(&mut main, [UiAction::OpenSettings]);
    assert!(model.settings.open && model.service == ServiceView::Ready);
    let model = after(&mut main, [UiAction::CloseModal]);
    assert!(matches!(model.service, ServiceView::ServiceAway { .. }));
    // A machine with no owner has a page of its own kind, which Settings and All Machines leave.
    let unowned = Machine { needs_owner: true, ..machine() };
    let mut main = test_main(vec![unowned]);
    assert!(matches!(view_model::build(&main).service, ServiceView::NeedsOwner { .. }));
    assert_eq!(after(&mut main, [UiAction::OpenSettings]).service, ServiceView::Ready);
    after(&mut main, [UiAction::CloseModal, UiAction::OpenPalette]);
    assert_eq!(after(&mut main, [UiAction::PaletteRunKey("all".into())]).service, ServiceView::Ready);
    let model = after(&mut main, [UiAction::SelectMachine("win".into())]);
    assert!(matches!(model.service, ServiceView::NeedsOwner { .. }), "and its page is there again");
}

#[test]
fn each_palette_entry_tells_the_window_which_page_it_shows() {
    let mut main = test_main(two());
    let model = after(&mut main, [UiAction::OpenPalette]);
    let shows = |key: &str| model.palette.entries.iter().find(|entry| entry.key == key).map(|e| e.shows);
    assert_eq!(shows("go:ubuntu"), Some(PaletteShows::Page));
    assert_eq!(shows("settings"), Some(PaletteShows::Page));
    assert_eq!(shows("all"), Some(PaletteShows::AllMachines));
    assert_eq!(shows("bar"), Some(PaletteShows::Nothing));
}

#[test]
fn the_palette_goes_to_all_machines_from_settings() {
    // The window closes Settings on its way there, and says so before it says what was run.
    for run in [UiAction::PaletteRunKey("all".into()), UiAction::PaletteRunSelected] {
        let mut main = test_main(two());
        after(&mut main, [UiAction::OpenSettings, UiAction::OpenPalette]);
        let at = main.palette_found().0.iter().position(|entry| entry.key == "all").unwrap();
        main.palette.as_mut().unwrap().at = at;
        let model = after(&mut main, [UiAction::CloseModal, run]);
        assert!(!model.settings.open && !model.palette.open);
        assert!(main.all_machines);
        assert_eq!(said(&model), None);
    }
}

#[test]
fn an_entry_runs_once_and_only_with_the_palette_open() {
    let mut main = test_main(two());
    let twice = [UiAction::OpenPalette, UiAction::PaletteRunKey("bar".into())];
    after(&mut main, twice);
    let model = after(&mut main, [UiAction::PaletteRunKey("bar".into())]);
    assert!(!model.machine_bar, "the second press of a double click does nothing");
    // Nor does Enter once the palette over Settings was closed on any other entry.
    after(&mut main, [UiAction::OpenSettings, UiAction::OpenPalette]);
    let at = main.palette_found().0.iter().position(|entry| entry.key == "bar").unwrap();
    main.palette.as_mut().unwrap().at = at;
    let model = after(&mut main, [UiAction::CloseModal, UiAction::PaletteRunSelected]);
    assert!(!model.machine_bar && model.settings.open);
}

#[test]
fn the_palette_hides_and_shows_the_bar() {
    let mut main = test_main(two());
    let title = |model: &AppModel| {
        model.palette.entries.iter().find(|entry| entry.key == "bar").map(|entry| entry.title.clone())
    };
    let model = after(&mut main, [UiAction::OpenPalette]);
    assert_eq!(title(&model).as_deref(), Some("Hide Machine Bar"));
    after(&mut main, [UiAction::PaletteRunKey("bar".into())]);
    let model = after(&mut main, [UiAction::OpenPalette]);
    assert!(!model.machine_bar);
    assert_eq!(title(&model).as_deref(), Some("Show Machine Bar"));
}

#[test]
fn a_machines_facts_are_its_kept_settings() {
    let mut main = test_main(two());
    main.handle_ui_action(UiAction::SelectMachine("ubuntu".into()));
    // A change that isn't saved is on its own page, and not yet what the machine has.
    let model = after(&mut main, [UiAction::HardwareDeltaCpu(4), UiAction::HardwareDeltaMemory(8)]);
    let shown = model.machines.iter().find(|machine| machine.name == "ubuntu").unwrap();
    assert!(shown.hardware.dirty);
    let specs = &shown.specs;
    assert_eq!((specs.processor.as_str(), specs.memory.as_str()), ("4 cores", "8 GB"));
    assert_eq!((specs.disk.as_str(), specs.network.as_str()), ("Up to 128 GB", "Shared"));
    assert_eq!(specs.graphics, "GeForce RTX 5090");
    assert!(model.machines.iter().all(|machine| machine.memory.is_none()), "the app reads no figure of it");
}

#[test]
fn a_preset_and_a_picked_color_take_effect_and_are_kept() {
    let mut main = test_main(two());
    for (id, preset) in
        [("light", CustomThemeColors::light_preset()), ("dark", CustomThemeColors::dark_preset())]
    {
        let model = after(&mut main, [UiAction::ApplyCustomThemePreset(id.into())]);
        assert_eq!(model.custom_theme, preset, "{id}");
        assert_eq!(main.preferences.custom_theme, preset, "{id}");
    }
    let picked = |field, value: &str| UiAction::TextChanged { field, value: value.into() };
    let model = after(
        &mut main,
        [
            picked(TextFieldId::CustomBgColor, "#102030"),
            picked(TextFieldId::CustomSurfaceColor, "#203040"),
            picked(TextFieldId::CustomTextColor, "#f0f0f0"),
            picked(TextFieldId::CustomAccentColor, "#ff5500"),
        ],
    );
    let expected = CustomThemeColors {
        bg: "#102030".into(),
        surface: "#203040".into(),
        text: "#f0f0f0".into(),
        accent: "#ff5500".into(),
    };
    assert_eq!(model.custom_theme, expected);
    assert_eq!(main.preferences.custom_theme, expected);
}

#[test]
fn a_half_typed_color_is_shown_and_not_kept() {
    let mut main = test_main(two());
    let dark = CustomThemeColors::dark_preset();
    after(&mut main, [UiAction::OpenSettings, UiAction::ApplyCustomThemePreset("dark".into())]);
    let typed =
        |value: &str| UiAction::TextChanged { field: TextFieldId::CustomBgColor, value: value.into() };
    let model = after(&mut main, [typed("#10")]);
    assert_eq!(model.custom_theme.bg, "#10", "the field has what's typed");
    assert_eq!(main.preferences.custom_theme, dark, "and the next start the last color it was");
    // Another color is kept, and takes nothing half typed with it.
    let accent = UiAction::TextChanged { field: TextFieldId::CustomAccentColor, value: "#ff5500".into() };
    after(&mut main, [accent]);
    let kept = CustomThemeColors { accent: "#ff5500".into(), ..dark.clone() };
    assert_eq!(main.preferences.custom_theme, kept);
    // The preset it already was puts the field right too, and so does coming back to Settings.
    let model = after(&mut main, [typed("#10"), UiAction::ApplyCustomThemePreset("dark".into())]);
    assert_eq!(model.custom_theme, dark);
    let model = after(&mut main, [typed(""), UiAction::CloseModal, UiAction::OpenSettings]);
    assert_eq!(model.custom_theme, dark);
}

#[test]
fn a_message_goes_by_itself_and_takes_no_later_one_with_it() {
    let mut main = test_main(two());
    main.tell("win11 is deleted.", false);
    let model = view_model::build(&main);
    assert_eq!(said(&model), Some("win11 is deleted."));
    assert_eq!(model.news, None, "it's said once, and not on the page as well");
    let first = main.news_id;
    main.tell("Copied.", false);
    main.update(Message::NewsDone(first));
    assert_eq!(said(&view_model::build(&main)), Some("Copied."), "the first one's time isn't this one's");
    main.update(Message::NewsDone(main.news_id));
    assert_eq!(said(&view_model::build(&main)), None);
}

#[test]
fn putting_a_message_away_leaves_the_restart_line() {
    let mut main = test_main(two());
    if let Ok(status) = &mut main.seen {
        status.bridging.hyper_v = HyperV::RestartPending;
    }
    main.tell("Copied.", false);
    let model = after(&mut main, [UiAction::DismissToast]);
    assert_eq!(said(&model), None);
    assert!(model.machines.iter().all(|machine| machine.needs_restart_banner.is_some()));
}

#[test]
fn a_machines_own_button_is_about_that_machine() {
    // All Machines has a button on each card, whichever machine is selected. Neither machine is a
    // Windows one, whose devices the app would start asking the service about.
    let machines =
        ["one", "two"].map(|name| Machine { name: name.into(), system: System::Linux, ..machine() });
    let mut main = test_main(machines.into());
    let (jobs, asked) = std::sync::mpsc::channel();
    main.jobs = jobs;
    main.live = true;
    assert_eq!(main.selected.as_deref(), Some("one"));
    let two = || "two".to_owned();
    after(
        &mut main,
        [
            UiAction::StartMachine(two()),
            UiAction::OpenScreen(two()),
            UiAction::StopMachine(two()),
            UiAction::CancelInstall(two()),
        ],
    );
    let asked: Vec<Job> = asked.try_iter().collect();
    assert_eq!(asked, [Job::Start(two()), Job::View(two()), Job::Stop(two()), Job::Stop(two())]);
    assert_eq!(main.selected.as_deref(), Some("one"), "it stays where it is");
}

#[test]
fn a_report_starts_about_the_machine_whose_page_shows() {
    let mut main = test_main(two());
    let model = after(&mut main, [UiAction::OpenReport]);
    assert_eq!(model.report.machines[model.report.machine_index], "win11");
    // From All Machines or Settings it's about none, until one is chosen.
    let all = [UiAction::OpenPalette, UiAction::PaletteRunKey("all".into())];
    for from in [all.to_vec(), vec![UiAction::OpenSettings]] {
        let mut main = test_main(two());
        after(&mut main, from);
        assert_eq!(after(&mut main, [UiAction::OpenReport]).report.machine_index, 0);
    }
}

#[test]
fn all_machines_is_left_when_the_selected_machine_goes() {
    let mut main = test_main(two());
    after(&mut main, [UiAction::OpenPalette, UiAction::PaletteRunKey("all".into())]);
    let Ok(status) = main.seen.clone() else { panic!("the service answers") };
    main.take_status(Ok(status.clone()));
    assert!(main.all_machines, "the same machines change nothing");
    let left = two().into_iter().filter(|machine| machine.name == "ubuntu").collect();
    main.take_status(Ok(crate::bridge::Status { machines: left, ..status.clone() }));
    assert_eq!(main.selected.as_deref(), Some("ubuntu"));
    assert!(!main.all_machines, "the window shows the machine that's selected instead");
    main.take_status(Ok(crate::bridge::Status { machines: Vec::new(), ..status }));
    assert_eq!((main.selected.as_deref(), main.page), (None, Page::Welcome));
}
