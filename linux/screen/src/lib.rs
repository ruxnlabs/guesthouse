//! A machine's screen in a window of its own, and its app windows. The GTK pieces the app shares
//! with it are here too, while the app is GTK.
//!
//! What the app does is in `guesthouse-app-core`, and anything slow goes to a thread through
//! [`common::in_background`] or to a task, so nothing can hold up the window.

pub mod common;
pub mod gpu_reset;
pub mod icons;
pub mod rows;
pub mod theme;
