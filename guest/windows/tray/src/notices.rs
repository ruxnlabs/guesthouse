//! The only three things the tray says by itself: the connection to the host lost for two minutes,
//! Guesthouse's display driver stopped or waiting for a restart, and Guesthouse Tools updated and
//! waiting for one. Each once per change of state; nothing when things are fine. Plain logic over
//! the facts read and the time, so it is tested on any system; src/windows/tray.rs shows them.

use crate::facts::{DeviceState, Facts, ServiceState, Tools};

/// How long the connection has to be gone before the tray says so: a service restart or an update
/// takes less.
pub const LOST_AFTER_SECONDS: u64 = 120;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Notice {
    ConnectionLost,
    DisplayDriver { needs_restart: bool },
    ToolsUpdated { version: String },
}

impl Notice {
    pub fn title(&self) -> &'static str {
        match self {
            Notice::ConnectionLost => "Guesthouse lost its connection to the host",
            Notice::DisplayDriver { needs_restart: true } => "Restart Windows for Guesthouse's display",
            Notice::DisplayDriver { needs_restart: false } => "Guesthouse's display stopped",
            Notice::ToolsUpdated { .. } => "Guesthouse Tools were updated",
        }
    }

    pub fn text(&self) -> String {
        match self {
            Notice::ConnectionLost => {
                "The host can't reach this Windows. Open Guesthouse in the notification area to see why.".to_owned()
            }
            Notice::DisplayDriver { needs_restart: true } => {
                "Its driver was updated and starts after a restart. Until then the screen doesn't follow the host's window.".to_owned()
            }
            Notice::DisplayDriver { needs_restart: false } => {
                "Windows stopped its driver. Restarting Windows usually brings it back.".to_owned()
            }
            Notice::ToolsUpdated { version } => {
                format!("Version {version} finishes installing when Windows restarts.")
            }
        }
    }

    /// Whether it is a warning rather than an error.
    pub fn is_warning(&self) -> bool {
        !matches!(self, Notice::ConnectionLost | Notice::DisplayDriver { needs_restart: false })
    }
}

/// What the tray remembers between looks.
#[derive(Clone, Debug, Default)]
pub struct Watch {
    /// The connection was seen working in this run: a Windows outside Guesthouse never was, and is
    /// never told it lost one.
    connected_once: bool,
    lost_since: Option<u64>,
    lost_told: bool,
    driver_bad: bool,
    tools_version: Option<String>,
    /// A version installed while the app ran, not yet told about.
    updated_to: Option<String>,
}

impl Watch {
    /// What to say after a look at `now`, in seconds from any start.
    pub fn look(&mut self, facts: &Facts, now: u64) -> Vec<Notice> {
        let mut out = Vec::new();

        let lost = facts.service.is_some_and(|state| state != ServiceState::Running)
            || facts.controller == Some(false);
        let connected = facts.service == Some(ServiceState::Running) && facts.controller != Some(false);
        if connected {
            self.connected_once = true;
            self.lost_since = None;
            self.lost_told = false;
        } else if lost && self.connected_once {
            let since = *self.lost_since.get_or_insert(now);
            if !self.lost_told && now.saturating_sub(since) >= LOST_AFTER_SECONDS {
                self.lost_told = true;
                out.push(Notice::ConnectionLost);
            }
        }

        let display = facts
            .adapters
            .as_ref()
            .map(|adapters| adapters.iter().find(|adapter| adapter.guesthouse).map(|adapter| adapter.state));
        let needs_restart = matches!(display, Some(Some(DeviceState::NeedsRestart)));
        let restart_needed = needs_restart || facts.restart_pending == Some(true);

        if let Some(Tools::Installed { version: Some(version), .. }) = &facts.tools {
            if self.tools_version.as_ref().is_some_and(|before| before != version) {
                self.updated_to = Some(version.clone());
            }
            self.tools_version = Some(version.clone());
        }
        let mut told_tools = false;
        if restart_needed && let Some(version) = self.updated_to.take() {
            told_tools = true;
            out.push(Notice::ToolsUpdated { version });
        }

        if let Some(display) = display {
            let bad = matches!(
                display,
                Some(DeviceState::Problem(_) | DeviceState::NotStarted | DeviceState::NeedsRestart)
            );
            // The update's own notice says the restart already.
            if bad && !self.driver_bad && !told_tools {
                out.push(Notice::DisplayDriver { needs_restart });
            }
            self.driver_bad = bad;
        }
        out
    }
}

#[cfg(test)]
mod tests;
