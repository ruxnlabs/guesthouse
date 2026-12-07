//! The Storage area's actions (the disk, extra disks, host drives, snapshots, copies, import): what its controls ask, what is typed in its fields, the
//! files chosen for it, and its jobs' answers. Its view-model is `view_model/storage.rs`; the window's
//! side is `shared/ui/src/areas/storage.rs`. `linux/app/README.md` says how to add to it.

use crate::app::App;
use guesthouse_ui::areas::storage::{StorageAction, StorageField};
use std::path::PathBuf;

/// What the area keeps between messages, in `App::areas.storage`.
#[derive(Debug, Default)]
pub struct StorageState {}

/// Its jobs' answers, as `Message::Storage`.
pub enum StorageMsg {}

/// What a chooser it opened was for (`App::choose_paths`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PathFor {}

pub fn act(_app: &mut App, action: StorageAction) {
    match action {}
}

pub fn typed(_app: &mut App, field: StorageField, _value: String) {
    match field {}
}

pub fn chosen(_app: &mut App, what: PathFor, _paths: Vec<PathBuf>) {
    match what {}
}

pub fn took(_app: &mut App, msg: StorageMsg) {
    match msg {}
}
