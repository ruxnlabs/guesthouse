//! A machine's screen in a window of its own (`guesthouse-screen NAME`), and its app windows
//! (`guesthouse-screen --app-windows NAME`, `--app NAME PROGRAM`). The GTK pieces the app shares with
//! it are here too, while the app is GTK. What the app asks of a screen, and learns about it, is
//! `guesthouse_app_core::screen`, with no toolkit in it.
//!
//! What the screen does is in `guesthouse-app-core`, and anything slow goes to a thread through
//! [`common::in_background`] or to a task, so nothing can hold up the window.

pub mod application;
pub mod common;
pub mod gdk_flags;
pub mod gpu_reset;
pub mod icons;
pub mod rows;
pub mod theme;
pub mod viewer;
pub mod window;
