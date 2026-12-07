//! The New Machine area's actions (New Machine and the first run): what its controls ask, what is typed in its fields, the
//! files chosen for it, and its jobs' answers. Its view-model is `view_model/new_machine.rs`; the window's
//! side is `shared/ui/src/areas/new_machine.rs`. `linux/app/README.md` says how to add to it.

use crate::app::App;
use guesthouse_ui::areas::new_machine::{NewMachineAction, NewMachineField};
use std::path::PathBuf;

/// What the area keeps between messages, in `App::areas.new_machine`.
#[derive(Debug, Default)]
pub struct NewMachineState {}

/// Its jobs' answers, as `Message::NewMachine`.
pub enum NewMachineMsg {}

/// What a chooser it opened was for (`App::choose_paths`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PathFor {}

pub fn act(_app: &mut App, action: NewMachineAction) {
    match action {}
}

pub fn typed(_app: &mut App, field: NewMachineField, _value: String) {
    match field {}
}

pub fn chosen(_app: &mut App, what: PathFor, _paths: Vec<PathBuf>) {
    match what {}
}

pub fn took(_app: &mut App, msg: NewMachineMsg) {
    match msg {}
}
