//! The shell: the window closed with and without the tray, a second start, buttons not ported yet.

use super::{act, app_with, machines};
use crate::app::{Message, Question};
use crate::instance::Asked;
use guesthouse_app_core::screen::app_request::AppRequest;
use guesthouse_app_core::testing::Scratch;
use guesthouse_ui::{TabId, UiAction};

#[test]
fn closing_the_window_without_a_tray_ends_the_app() {
    let scratch = Scratch::new();
    let mut app = app_with(&scratch, machines(&scratch));
    app.update(Message::WindowClosed);
    assert!(app.done);
}

#[test]
fn a_second_start_while_open_closes_the_window_and_opens_it_again() {
    let scratch = Scratch::new();
    let mut app = app_with(&scratch, machines(&scratch));
    app.update(Message::Asked(Asked { request: AppRequest::Window, token: None }));
    assert!(crate::view_model::build(&app).should_close);
    app.update(Message::WindowClosed);
    assert!(!app.done);
    assert!(app.window.asked);
    app.update(Message::WindowOpened);
    assert!(!crate::view_model::build(&app).should_close);
}

#[test]
fn settings_for_a_machine_opens_its_display_tab() {
    let scratch = Scratch::new();
    let mut app = app_with(&scratch, machines(&scratch));
    app.update(Message::Asked(Asked { request: AppRequest::Settings("ubuntu".into()), token: None }));
    let model = crate::view_model::build(&app);
    assert_eq!(model.selected_machine.as_deref(), Some("Ubuntu"));
    assert_eq!(model.shown_tab(), TabId::Display);
}

#[test]
fn new_machine_says_plainly_it_is_not_here_yet() {
    let scratch = Scratch::new();
    let mut app = app_with(&scratch, machines(&scratch));
    let model = act(&mut app, UiAction::OpenNewMachine);
    assert_eq!(app.question, Some(Question::NotHereYet("New Machine")));
    let dialog = model.dialog.expect("the dialog");
    assert!(dialog.title.contains("isn't in this build yet"));
    assert!(!model.new_machine.open);
    let model = act(&mut app, UiAction::CancelDialog);
    assert!(model.dialog.is_none());
}

#[test]
fn settings_opens_the_shared_sheet_with_linux_s_rows() {
    let scratch = Scratch::new();
    let mut app = app_with(&scratch, machines(&scratch));
    let model = act(&mut app, UiAction::OpenSettings);
    assert!(model.settings.open);
    assert!(!model.settings.installed);
    assert_eq!(model.host.autostart_title, "Start at Login");
}

#[test]
fn the_theme_is_remembered() {
    let scratch = Scratch::new();
    let mut app = app_with(&scratch, machines(&scratch));
    act(&mut app, UiAction::SetTheme(guesthouse_ui::ThemeFlavor::Light));
    let saved = crate::shell::prefs::look(&app.prefs());
    assert_eq!(saved.theme, guesthouse_ui::ThemeFlavor::Light);
}

#[test]
fn look_only_starts_nothing_by_itself_but_a_click_still_acts() {
    let scratch = Scratch::new();
    let mut app = app_with(&scratch, machines(&scratch));
    app.look_only = true;
    app.start();
    let asked = app.jobs.whats();
    assert_eq!(asked, ["read the store", "look for an update"], "no HDR note, no pairing closed");
    // A paused VM, seen twice, is resumed by a look; not in look-only.
    let paused = app.entry("w11").unwrap().machine.clone();
    app.watch.paused_before.insert("w11".into());
    let mut statuses = std::collections::BTreeMap::new();
    statuses.insert("w11".to_owned(), guesthouse_app_core::tasks::Status::default());
    app.update(Message::Looked(Box::new(crate::app::refresh::Report {
        statuses,
        paused: vec![paused],
        left: Default::default(),
        rebooted: Vec::new(),
        checked: true,
        saved: Vec::new(),
        vm_running: false,
        deleted: Vec::new(),
        open_windows: Default::default(),
        pictures: Default::default(),
        writes_at_look: app.writes,
    })));
    assert!(!app.jobs.whats().iter().any(|what| what.starts_with("resume")));
    act(&mut app, UiAction::Display(guesthouse_ui::areas::display::DisplayAction::ChooseScreenSize(1)));
    assert!(app.jobs.whats().contains(&"screen size w11".to_owned()));
}
