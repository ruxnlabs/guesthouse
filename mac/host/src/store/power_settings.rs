// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Per-machine idle auto-pause and Battery / Travel Mode settings stored in `machine.json`.

use super::update_settings_json;
use serde::{Deserialize, Serialize};
use std::path::Path;

pub const DEFAULT_IDLE_MINUTES: u32 = 30;
pub const MIN_IDLE_MINUTES: u32 = 5;
pub const MAX_IDLE_MINUTES: u32 = 1440;
/// Default idle timeout when Battery / Travel Mode is active on battery or Low Power Mode.
pub const DEFAULT_TRAVEL_IDLE_MINUTES: u32 = 10;
/// Display refresh cap (Hz) enforced while Battery / Travel Mode is active.
pub const TRAVEL_REFRESH_HZ: u16 = 60;

/// What the agent's idle watcher does once a machine has been idle for `idle_minutes`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IdleAction {
    #[default]
    Off,
    Pause,
    Shutdown,
}

impl IdleAction {
    pub const ALL: [Self; 3] = [Self::Off, Self::Pause, Self::Shutdown];

    pub fn name(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Pause => "pause",
            Self::Shutdown => "shutdown",
        }
    }

    pub fn parse(text: &str) -> Result<Self, String> {
        match text.trim().to_ascii_lowercase().as_str() {
            "off" | "none" => Ok(Self::Off),
            "pause" => Ok(Self::Pause),
            "shutdown" | "shut-down" => Ok(Self::Shutdown),
            _ => Err("idle-action expects off, pause, or shutdown.".into()),
        }
    }
}

pub(super) fn default_idle_minutes() -> u32 {
    DEFAULT_IDLE_MINUTES
}

pub(super) fn default_travel_idle_minutes() -> u32 {
    DEFAULT_TRAVEL_IDLE_MINUTES
}

pub fn clamp_idle_minutes(minutes: u32) -> u32 {
    minutes.clamp(MIN_IDLE_MINUTES, MAX_IDLE_MINUTES)
}

/// Saves the idle auto-pause/shutdown action in `machine.json` (read live by the agent).
pub fn set_idle_action(machines: &Path, id: &str, action: IdleAction) -> Result<(), String> {
    update_settings_json(machines, id, |settings| {
        settings["idle_action"] = action.name().into();
        Ok(())
    })
}

/// Saves the idle timeout in minutes (`5..=1440`) in `machine.json`.
pub fn set_idle_minutes(machines: &Path, id: &str, minutes: u32) -> Result<(), String> {
    if !(MIN_IDLE_MINUTES..=MAX_IDLE_MINUTES).contains(&minutes) {
        return Err(format!("idle-minutes must be from {MIN_IDLE_MINUTES} to {MAX_IDLE_MINUTES}."));
    }
    update_settings_json(machines, id, |settings| {
        settings["idle_minutes"] = minutes.into();
        Ok(())
    })
}

/// Enables or disables Battery / Travel Mode (60 Hz cap + idle auto-pause on battery/Low Power Mode).
pub fn set_travel_mode(machines: &Path, id: &str, on: bool) -> Result<(), String> {
    update_settings_json(machines, id, |settings| {
        settings["travel_mode"] = on.into();
        Ok(())
    })
}

/// Saves the Battery / Travel Mode idle timeout in minutes (`5..=1440`) in `machine.json`.
pub fn set_travel_idle_minutes(machines: &Path, id: &str, minutes: u32) -> Result<(), String> {
    if !(MIN_IDLE_MINUTES..=MAX_IDLE_MINUTES).contains(&minutes) {
        return Err(format!("travel-idle-minutes must be from {MIN_IDLE_MINUTES} to {MAX_IDLE_MINUTES}."));
    }
    update_settings_json(machines, id, |settings| {
        settings["travel_idle_minutes"] = minutes.into();
        Ok(())
    })
}
