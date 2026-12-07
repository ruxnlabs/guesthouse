//! The Dialogs area's actions (the report, the log, About, Preferences, keyboard shortcuts, the main menu's entries): what its controls ask, what is typed in its fields, the
//! files chosen for it, and its jobs' answers. Its view-model is `view_model/dialogs.rs`; the window's
//! side is `shared/ui/src/areas/dialogs.rs`. `linux/app/README.md` says how to add to it.

use crate::app::App;
use guesthouse_ui::areas::dialogs::{DialogsAction, DialogsField};
use std::path::PathBuf;

/// What the area keeps between messages, in `App::areas.dialogs`.
#[derive(Debug, Default)]
pub struct DialogsState {}

/// Its jobs' answers, as `Message::Dialogs`.
pub enum DialogsMsg {}

/// What a chooser it opened was for (`App::choose_paths`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PathFor {}

pub fn act(_app: &mut App, action: DialogsAction) {
    match action {}
}

pub fn typed(_app: &mut App, field: DialogsField, _value: String) {
    match field {}
}

pub fn chosen(_app: &mut App, what: PathFor, _paths: Vec<PathBuf>) {
    match what {}
}

pub fn took(_app: &mut App, msg: DialogsMsg) {
    match msg {}
}
