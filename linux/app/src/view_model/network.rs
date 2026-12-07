//! What the Network area shows for one machine (network, forwards, Remote Desktop and SSH, Remote View pairing, MCP, token, sharing), from what the app knows of it. Its actions
//! are `actions/network.rs`; the window's side is `shared/ui/src/areas/network.rs`.

use crate::app::{App, Entry};
use guesthouse_ui::areas::network::NetworkArea;

pub fn fill(_app: &App, _entry: &Entry, _area: &mut NetworkArea) {}
