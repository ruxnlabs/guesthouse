//! The Display area's actions: what its controls ask, what is typed in its fields, the files chosen
//! for it, and its jobs' answers. Its view-model is `view_model/display.rs`; the window's side is
//! `shared/ui/src/areas/display.rs`. `linux/app/README.md` says how to add to it.

use crate::app::App;
use guesthouse_app_core::machine::SCREENS;
use guesthouse_ui::areas::display::{DisplayAction, DisplayField};
use std::path::PathBuf;

/// What the area keeps between messages, in `App::areas.display`.
#[derive(Debug, Default)]
pub struct DisplayState {}

/// Its jobs' answers, as `Message::Display`.
pub enum DisplayMsg {}

/// What a chooser it opened was for (`App::choose_paths`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PathFor {}

pub fn act(app: &mut App, action: DisplayAction) {
    match action {
        DisplayAction::ChooseScreenSize(n) => {
            let (Some(size), Some(id)) =
                (SCREENS.get(n), app.current().map(|entry| entry.machine.id.clone()))
            else {
                return;
            };
            app.change_machine(&id, "screen size", move |machine| machine.screen = (*size).to_owned());
        }
    }
}

pub fn typed(_app: &mut App, field: DisplayField, _value: String) {
    match field {}
}

pub fn chosen(_app: &mut App, what: PathFor, _paths: Vec<PathBuf>) {
    match what {}
}

pub fn took(_app: &mut App, msg: DisplayMsg) {
    match msg {}
}
