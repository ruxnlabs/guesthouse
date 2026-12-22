//! Settings, a page with sheets over it.

use super::{act, app_with, machines};
use guesthouse_app_core::testing::Scratch;
use guesthouse_ui::areas::dialogs::{DialogsAction, Key};
use guesthouse_ui::{TabId, UiAction};

#[test]
fn a_machine_or_a_tab_chosen_leaves_settings() {
    let scratch = Scratch::new();
    let mut app = app_with(&scratch, machines(&scratch));
    act(&mut app, UiAction::OpenSettings);
    let model = act(&mut app, UiAction::SelectMachine("ubuntu".into()));
    assert!(!model.settings.open);
    act(&mut app, UiAction::OpenSettings);
    let model = act(&mut app, UiAction::SelectTab(TabId::Storage));
    assert!(!model.settings.open);
    assert_eq!(model.shown_tab(), TabId::Storage);
}

/// Every sheet and question opens over Settings, and closing it leaves Settings to be closed next.
#[test]
fn a_sheet_over_settings_closes_first() {
    let scratch = Scratch::new();
    let over: [(&str, UiAction); 5] = [
        ("the palette", UiAction::OpenPalette),
        ("New Machine", UiAction::OpenNewMachine),
        ("Send Report", UiAction::OpenReport),
        ("About", UiAction::Dialogs(DialogsAction::OpenAbout)),
        ("the shortcuts", UiAction::Dialogs(DialogsAction::Key(Key::Shortcuts))),
    ];
    for (sheet, open) in over {
        let mut app = app_with(&scratch, machines(&scratch));
        act(&mut app, UiAction::OpenSettings);
        let shows = |model: &guesthouse_ui::AppModel| {
            model.palette.open || model.areas.dialogs.open.is_some() || model.areas.new_machine.is_open()
        };
        let model = act(&mut app, open);
        assert!(shows(&model) && model.settings.open, "{sheet} opens over Settings");
        let model = act(&mut app, UiAction::CloseModal);
        assert!(!shows(&model) && model.settings.open, "{sheet} closes, and Settings stays");
        let model = act(&mut app, UiAction::CloseModal);
        assert!(!model.settings.open, "then Settings closes");
    }
}

#[test]
fn a_question_over_settings_closes_first() {
    let scratch = Scratch::new();
    let mut app = app_with(&scratch, machines(&scratch));
    act(&mut app, UiAction::OpenSettings);
    app.question = Some(crate::app::Question::ForceOff("w11".into()));
    let model = act(&mut app, UiAction::CloseModal);
    assert!(model.dialog.is_none() && model.settings.open);
    assert!(!act(&mut app, UiAction::CloseModal).settings.open);
}

/// The ··· menu's Delete, asked in the Machine card, which is on a machine's page.
#[test]
fn delete_asked_leaves_settings_for_the_card_that_asks() {
    let scratch = Scratch::new();
    let mut app = app_with(&scratch, machines(&scratch));
    act(&mut app, UiAction::OpenSettings);
    let model = act(&mut app, UiAction::AskDeleteMachine("w11".into()));
    assert!(!model.settings.open);
    assert_eq!(model.shown_tab(), TabId::Advanced);
}
