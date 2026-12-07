//! What the Storage area shows for one machine (the disk, extra disks, host drives, snapshots, copies, import), from what the app knows of it. Its actions
//! are `actions/storage.rs`; the window's side is `shared/ui/src/areas/storage.rs`.

use crate::app::{App, Entry};
use guesthouse_ui::areas::storage::StorageArea;

pub fn fill(_app: &App, _entry: &Entry, _area: &mut StorageArea) {}
