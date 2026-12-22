//! The command palette: what it lists, the page each entry opens, and what running one does.

use super::{act, app_with, machines};
use crate::app::App;
use guesthouse_app_core::testing::Scratch;
use guesthouse_ui::{AppModel, PaletteEntryVm, PaletteShows, TabId, TextFieldId, UiAction};

fn entry<'a>(model: &'a AppModel, title: &str) -> &'a PaletteEntryVm {
    let found = model.palette.entries.iter().find(|entry| entry.title == title);
    found.unwrap_or_else(|| panic!("no {title} in the palette"))
}

/// Marks the entry named `title`, as the arrow keys do.
fn mark(app: &mut App, title: &str) {
    let model = crate::view_model::build(app);
    let at = model.palette.entries.iter().position(|entry| entry.title == title).expect(title);
    act(app, UiAction::PaletteMove(at as i32 - model.palette.selected as i32));
}

#[test]
fn each_entry_says_which_page_it_opens() {
    let scratch = Scratch::new();
    let mut app = app_with(&scratch, machines(&scratch));
    let model = act(&mut app, UiAction::OpenPalette);
    for page in ["Windows 11", "Ubuntu", "Settings"] {
        assert_eq!(entry(&model, page).shows, PaletteShows::Page, "{page}");
    }
    assert_eq!(entry(&model, "All Machines").shows, PaletteShows::AllMachines);
    let pages = ["Windows 11", "Ubuntu", "Settings", "All Machines"];
    for other in model.palette.entries.iter().filter(|entry| !pages.contains(&entry.title.as_str())) {
        assert_eq!(other.shows, PaletteShows::Nothing, "{}", other.title);
    }
}

#[test]
fn a_machine_chosen_over_settings_shows_its_page() {
    let scratch = Scratch::new();
    let mut app = app_with(&scratch, machines(&scratch));
    act(&mut app, UiAction::OpenSettings);
    let model = act(&mut app, UiAction::OpenPalette);
    assert!(model.settings.open && model.palette.open, "the palette opens over Settings");
    let key = entry(&model, "Ubuntu").key.clone();
    let model = act(&mut app, UiAction::PaletteRunKey(key));
    assert!(!model.settings.open && !model.palette.open);
    assert_eq!(model.selected_machine.as_deref(), Some("ubuntu"));
}

/// The window shows All Machines by itself, and leaves Settings for it before it says what was run.
#[test]
fn all_machines_run_over_settings_leaves_it_and_chooses_no_machine() {
    let scratch = Scratch::new();
    let mut app = app_with(&scratch, machines(&scratch));
    act(&mut app, UiAction::SelectMachine("ubuntu".into()));
    act(&mut app, UiAction::OpenSettings);
    act(&mut app, UiAction::OpenPalette);
    mark(&mut app, "All Machines");
    act(&mut app, UiAction::CloseModal);
    let model = act(&mut app, UiAction::PaletteRunSelected);
    assert!(!model.settings.open && !model.palette.open);
    assert_eq!(model.selected_machine.as_deref(), Some("ubuntu"));

    // With a click it comes by its key.
    act(&mut app, UiAction::OpenSettings);
    let model = act(&mut app, UiAction::OpenPalette);
    let key = entry(&model, "All Machines").key.clone();
    act(&mut app, UiAction::CloseModal);
    let model = act(&mut app, UiAction::PaletteRunKey(key));
    assert!(!model.settings.open && !model.palette.open);
}

#[test]
fn a_closed_palette_runs_nothing() {
    let scratch = Scratch::new();
    let mut app = app_with(&scratch, machines(&scratch));
    act(&mut app, UiAction::SelectMachine("ubuntu".into()));
    act(&mut app, UiAction::PaletteRunSelected);
    act(&mut app, UiAction::OpenPalette);
    act(&mut app, UiAction::CloseModal);
    // Anything in between, and the palette that was closed is past.
    act(&mut app, UiAction::SelectTab(TabId::Storage));
    let model = act(&mut app, UiAction::PaletteRunSelected);
    assert_eq!(model.selected_machine.as_deref(), Some("ubuntu"));
    assert!(app.jobs.whats().is_empty(), "{:?}", app.jobs.whats());
}

#[test]
fn with_no_machine_there_is_no_page_of_them_to_open() {
    let scratch = Scratch::new();
    let mut app = app_with(&scratch, Vec::new());
    let model = act(&mut app, UiAction::OpenPalette);
    let titles: Vec<&str> = model.palette.entries.iter().map(|entry| entry.title.as_str()).collect();
    assert_eq!(titles, ["New Machine", "Settings", "Check for Updates"]);
    let model =
        act(&mut app, UiAction::TextChanged { field: TextFieldId::PaletteSearch, value: "sett".into() });
    assert_eq!(model.palette.entries.len(), 1);
    assert!(act(&mut app, UiAction::PaletteRunSelected).settings.open);
}

#[test]
fn the_machine_bar_is_turned_over_from_the_palette() {
    let scratch = Scratch::new();
    let mut app = app_with(&scratch, machines(&scratch));
    act(&mut app, UiAction::OpenPalette);
    mark(&mut app, "Hide Machine Bar");
    let model = act(&mut app, UiAction::PaletteRunSelected);
    assert!(!model.machine_bar && !model.palette.open);
    assert_eq!(model.toast.unwrap().message, "Bar hidden. Switch machines from the title bar.");
    act(&mut app, UiAction::OpenPalette);
    mark(&mut app, "Show Machine Bar");
    let model = act(&mut app, UiAction::PaletteRunSelected);
    assert!(model.machine_bar && model.toast.is_none(), "back, and no longer said to be hidden");
}
