// SPDX-License-Identifier: GPL-2.0-or-later
//! Internal app event-loop messages.

use std::collections::HashMap;
use std::path::PathBuf;

use guesthouse_core::install::state::InstallInfo;
use guesthouse_core::security::SecurityStatus;
use guesthouse_core::telemetry::TelemetrySnapshot;
use guesthouse_ui::UiAction;

use crate::agent::AgentEvent;
use crate::app::updates::UpdateOffer;
use crate::args::SecondLaunchAsk;

/// Cached per-machine driver status computed off the UI/event thread.
#[derive(Debug, Clone)]
pub struct CachedDriverInfo {
    pub is_current: bool,
    pub subtitle: String,
}

/// Every event handled sequentially on the `App` main thread.
pub enum AppMsg {
    Ui(UiAction),
    Agent(AgentEvent),
    SecondLaunch(SecondLaunchAsk),
    MenuBar {
        kind: String,
        id: String,
    },
    Tick,
    Telemetry(TelemetrySnapshot),
    DriverInfo(HashMap<String, CachedDriverInfo>),
    SecurityInfo(HashMap<String, SecurityStatus>),
    Thumbnails(Vec<(String, Vec<u8>)>),
    UpdateChecked(Result<Option<UpdateOffer>, String>),
    UpdateDownloaded(Result<PathBuf, String>),
    QuitAfterFired,
    JobFinished {
        label: String,
        machine: Option<String>,
        install_info: Option<Box<InstallInfo>>,
        result: Result<Option<String>, String>,
    },
}
