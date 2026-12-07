//! What the Devices area shows for one machine (USB, hardware, apps (app windows), recipe, jail, lean, Defender, macOS, Android, account, start at login, remove), from what the app knows of it. Its actions
//! are `actions/devices.rs`; the window's side is `shared/ui/src/areas/devices.rs`.

use crate::app::{App, Entry};
use guesthouse_ui::areas::devices::DevicesArea;

pub fn fill(_app: &App, _entry: &Entry, _area: &mut DevicesArea) {}
