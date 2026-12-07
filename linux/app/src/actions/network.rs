//! The Network area's actions (network, forwards, Remote Desktop and SSH, Remote View pairing, MCP, token, sharing): what its controls ask, what is typed in its fields, the
//! files chosen for it, and its jobs' answers. Its view-model is `view_model/network.rs`; the window's
//! side is `shared/ui/src/areas/network.rs`. `linux/app/README.md` says how to add to it.

use crate::app::App;
use guesthouse_ui::areas::network::{NetworkAction, NetworkField};
use std::path::PathBuf;

/// What the area keeps between messages, in `App::areas.network`.
#[derive(Debug, Default)]
pub struct NetworkState {}

/// Its jobs' answers, as `Message::Network`.
pub enum NetworkMsg {}

/// What a chooser it opened was for (`App::choose_paths`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PathFor {}

pub fn act(_app: &mut App, action: NetworkAction) {
    match action {}
}

pub fn typed(_app: &mut App, field: NetworkField, _value: String) {
    match field {}
}

pub fn chosen(_app: &mut App, what: PathFor, _paths: Vec<PathBuf>) {
    match what {}
}

pub fn took(_app: &mut App, msg: NetworkMsg) {
    match msg {}
}
