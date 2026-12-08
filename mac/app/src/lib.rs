// SPDX-License-Identifier: GPL-2.0-or-later
//! Library modules for `guesthouse-app-mac` so unit & integration tests exercise the real app.
#![cfg(target_os = "macos")]

pub mod actions;
pub mod agent;
pub mod app;
pub mod args;
pub mod instance;
pub mod shell;
pub mod view_model;

#[cfg(test)]
mod tests;
