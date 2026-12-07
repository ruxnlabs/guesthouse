//! The Devices area's actions (USB, hardware, apps (app windows), recipe, jail, lean, Defender, macOS, Android, account, start at login, remove): what its controls ask, what is typed in its fields, the
//! files chosen for it, and its jobs' answers. Its view-model is `view_model/devices.rs`; the window's
//! side is `shared/ui/src/areas/devices.rs`. `linux/app/README.md` says how to add to it.

use crate::app::App;
use guesthouse_ui::areas::devices::{DevicesAction, DevicesField};
use std::path::PathBuf;

/// What the area keeps between messages, in `App::areas.devices`.
#[derive(Debug, Default)]
pub struct DevicesState {}

/// Its jobs' answers, as `Message::Devices`.
pub enum DevicesMsg {}

/// What a chooser it opened was for (`App::choose_paths`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PathFor {}

pub fn act(_app: &mut App, action: DevicesAction) {
    match action {}
}

pub fn typed(_app: &mut App, field: DevicesField, _value: String) {
    match field {}
}

pub fn chosen(_app: &mut App, what: PathFor, _paths: Vec<PathBuf>) {
    match what {}
}

pub fn took(_app: &mut App, msg: DevicesMsg) {
    match msg {}
}
