//! The desktop app: a library of machines, their settings, first-run setup and the viewer's shell.
//!
//! Everything here is GTK. What the app does is in `guesthouse-app-core`, and anything slow goes to a
//! thread through [`common::in_background`] or to a task, so nothing can hold up the window.

pub use guesthouse_screen::{common, gpu_reset, rows, theme};

pub mod about;
pub mod application;
pub mod disk_place_row;
pub mod driver_row;
pub mod import;
pub mod installer;
pub mod log_dialog;
pub mod login;
pub mod new_machine;
pub mod notify;
pub mod preferences;
#[cfg(feature = "preview")]
pub mod preview;
pub mod recipe_dialog;
pub mod report_dialog;
pub mod settings;
pub mod tray;
#[path = "../../screen/src/viewer/mod.rs"]
pub mod viewer;
pub mod window;
pub mod wizard;
