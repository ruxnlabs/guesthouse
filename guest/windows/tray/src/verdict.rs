//! The app's verdict: one headline for the whole guest, and for every row that isn't right, why and
//! where it is fixed. The app is the guest's witness, not its control panel: most fixes are in
//! Guesthouse on the host, and it says so.

use crate::facts::{self, DeviceState, Facts, Label, ServiceState, Tone, Tools};

/// The rows that can be wrong.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Row {
    Service,
    Controller,
    SessionHelper,
    Tools,
    DisplayDriver,
    Share,
    Clipboard,
    Files,
    WindowSize,
    AppWindows,
}

impl Row {
    pub const ALL: [Row; 10] = [
        Row::Service,
        Row::Controller,
        Row::SessionHelper,
        Row::Tools,
        Row::DisplayDriver,
        Row::Share,
        Row::Clipboard,
        Row::Files,
        Row::WindowSize,
        Row::AppWindows,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Row::Service => "Agent service",
            Row::Controller => "Serial controller",
            Row::SessionHelper => "Session helper",
            Row::Tools => "Guesthouse Tools",
            Row::DisplayDriver => "Guesthouse display driver",
            Row::Share => "Shared folder",
            Row::Clipboard => "Clipboard",
            Row::Files => "Files",
            Row::WindowSize => "Window size",
            Row::AppWindows => "App windows",
        }
    }

    /// Where the host turns it on and off, in its own words, for the helpers it starts.
    pub fn host_setting(self) -> Option<&'static str> {
        match self {
            Row::Clipboard => Some("Network › Sharing › Clipboard"),
            Row::Files => Some("Network › Sharing › Drag Files"),
            Row::WindowSize => Some("Display › Viewer › Match the Window"),
            Row::Share => Some("Network › Sharing › Shared Folder"),
            _ => None,
        }
    }
}

/// Who puts a row right.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fixer {
    /// The person, in this Windows.
    Here,
    OnTheHost,
    /// Nobody: it is off by design or by choice.
    Nobody,
}

impl Fixer {
    pub fn text(self) -> &'static str {
        match self {
            Fixer::Here => "Fix here",
            Fixer::OnTheHost => "Fix on the host",
            Fixer::Nobody => "Nothing to fix",
        }
    }
}

/// Why a row is wrong, and where that is fixed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Advice {
    pub reason: String,
    pub fix: String,
}

impl Advice {
    /// Who fixes it, by where its fix is.
    pub fn fixer(&self) -> Fixer {
        if self.fix.is_empty() {
            Fixer::Nobody
        } else if self.fix.contains("on the host") || self.fix.contains("the host has it") {
            Fixer::OnTheHost
        } else {
            Fixer::Here
        }
    }
}

impl Advice {
    fn new(reason: &str, fix: &str) -> Advice {
        Advice { reason: reason.to_owned(), fix: fix.to_owned() }
    }

    /// Both, as one line under the row.
    pub fn line(&self) -> String {
        format!("{} {}", self.reason, self.fix)
    }
}

const ON_HOST_INSTALL: &str = "Install Guesthouse Tools again from Guesthouse on the host.";

/// No serial controller and no running agent: this Windows started outside a Guesthouse VM, as from
/// its drive on a PC.
pub fn outside_guesthouse(facts: &Facts) -> bool {
    facts.controller == Some(false) && facts.service != Some(ServiceState::Running)
}

/// Guesthouse's display adapter's state, when it is installed.
fn display_state(facts: &Facts) -> Option<DeviceState> {
    facts.adapters.as_ref()?.iter().find(|adapter| adapter.guesthouse).map(|adapter| adapter.state)
}

fn helper(facts: &Facts, running: fn(&facts::Helpers) -> bool) -> Option<bool> {
    facts.helpers.as_ref().map(running)
}

/// A row's state, as its pill shows it.
pub fn row_label(facts: &Facts, row: Row) -> Label {
    match row {
        Row::Service => facts::service_label(facts.service),
        Row::Controller => facts::controller_label(facts.controller),
        Row::SessionHelper => facts::running_label(facts.session_helper),
        Row::Tools => match (&facts.tools, facts.restart_pending) {
            (Some(Tools::Installed { .. }), Some(true)) => {
                Label { text: "Restart to finish".into(), tone: Tone::Warning }
            }
            (tools, _) => facts::tools_label(tools.as_ref()),
        },
        Row::DisplayDriver => facts::display_driver_label(facts.adapters.as_deref()),
        Row::Share => facts::share_label(facts.shares.as_deref()),
        Row::Clipboard | Row::Files | Row::WindowSize | Row::AppWindows => {
            match helper(facts, helper_of(row)) {
                Some(true) => Label { text: "Running".into(), tone: Tone::Good },
                // Not running is how the helpers are whenever the host's window is shut, or the
                // host has them off: grey, not amber.
                Some(false) => Label { text: "Off".into(), tone: Tone::Off },
                None => facts::running_label(None),
            }
        }
    }
}

/// Why a row is red or amber, and where to fix it; None for a row that is fine or unknown.
pub fn advice(facts: &Facts, row: Row) -> Option<Advice> {
    if outside_guesthouse(facts) && matches!(row, Row::Service | Row::Controller) {
        return Some(Advice::new(
            "There is no Guesthouse serial controller and no agent here: this Windows started outside a Guesthouse VM.",
            "Start it from Guesthouse on the host.",
        ));
    }
    match row {
        Row::Service => match facts.service? {
            ServiceState::Running => None,
            ServiceState::Missing => Some(Advice::new(
                "The Guesthouse service isn't installed, so the host can't reach this Windows.",
                "Install Guesthouse Tools from Guesthouse on the host.",
            )),
            ServiceState::Stopped | ServiceState::Paused => Some(Advice::new(
                "The Guesthouse service isn't running, so the host can't reach this Windows.",
                "Restart it with the button below, or restart Windows.",
            )),
            ServiceState::Starting | ServiceState::Stopping => Some(Advice::new(
                "The Guesthouse service is starting or stopping.",
                "Wait a few seconds. If it stays so, restart it with the button below.",
            )),
        },
        Row::Controller => (facts.controller == Some(false)).then(|| {
            Advice::new(
                "The VM's serial controller, the agent's line to the host, is gone or disabled.",
                "In Guesthouse on the host, shut this machine down and start it again.",
            )
        }),
        Row::SessionHelper => (facts.session_helper == Some(false)).then(|| {
            Advice::new(
                "The helper that lets the host reach this desktop isn't running, so the clipboard, files and window size don't work here.",
                "Sign out and in again. If it stays so, restart the Guesthouse service below.",
            )
        }),
        Row::Tools => match (&facts.tools, facts.restart_pending) {
            (Some(Tools::Missing), _) => Some(Advice::new(
                "Guesthouse Tools aren't listed in Settings > Apps.",
                "Install them from Guesthouse on the host.",
            )),
            (Some(Tools::Installed { .. }), Some(true)) => Some(Advice::new(
                "Guesthouse Tools were updated, and the update finishes when Windows restarts.",
                "Restart Windows.",
            )),
            _ => None,
        },
        Row::DisplayDriver => match (facts.adapters.as_ref(), display_state(facts)) {
            (None, _) => None,
            (Some(_), None) => Some(Advice::new(
                "Without Guesthouse's display driver this screen doesn't follow the host's window.",
                ON_HOST_INSTALL,
            )),
            (Some(_), Some(state)) => match state {
                DeviceState::Working | DeviceState::Unknown => None,
                DeviceState::NeedsRestart => Some(Advice::new(
                    "Guesthouse's display driver was updated and starts after a restart.",
                    "Restart Windows.",
                )),
                DeviceState::Disabled => Some(Advice::new(
                    "Guesthouse's display is disabled.",
                    "Enable it in Device Manager, under Display adapters.",
                )),
                DeviceState::Problem(code) => Some(Advice {
                    reason: format!("Windows stopped Guesthouse's display driver (code {code})."),
                    fix: format!("Restart Windows. If it stays so, {}", lower_first(ON_HOST_INSTALL)),
                }),
                DeviceState::NotStarted => Some(Advice::new(
                    "Guesthouse's display driver isn't started.",
                    "Restart Windows.",
                )),
            },
        },
        Row::Share => matches!(facts.shares.as_deref(), Some([])).then(|| {
            Advice::new(
                "No drive here is mapped to the host's shared folder.",
                "Turn on folder sharing for this machine in Guesthouse on the host (Network › Sharing › Shared Folder): it is mapped once the desktop is up.",
            )
        }),
        Row::AppWindows => (helper(facts, helper_of(row)) == Some(false)).then(|| {
            Advice::new("It runs while programs from this machine show as their own windows on the host.", "")
        }),
        Row::Clipboard | Row::Files | Row::WindowSize => {
            (helper(facts, helper_of(row)) == Some(false)).then(|| Advice {
                reason: "It runs while this machine's window is open in Guesthouse on the host.".to_owned(),
                fix: format!(
                    "If it is open, the host has it off: {}.",
                    row.host_setting().unwrap_or("its settings")
                ),
            })
        }
    }
}

fn helper_of(row: Row) -> fn(&facts::Helpers) -> bool {
    match row {
        Row::Clipboard => |h| h.clipboard,
        Row::Files => |h| h.files,
        Row::WindowSize => |h| h.window_size,
        _ => |h| h.app_windows,
    }
}

fn lower_first(text: &str) -> String {
    let mut chars = text.chars();
    chars.next().map(|c| c.to_lowercase().chain(chars).collect()).unwrap_or_default()
}

/// The one line at the top: "Host can reach this guest", or the most important thing wrong.
pub fn headline(facts: &Facts) -> Label {
    let bad = |text: &str| Label { text: text.into(), tone: Tone::Bad };
    let warning = |text: &str| Label { text: text.into(), tone: Tone::Warning };
    if outside_guesthouse(facts) {
        return bad("This Windows isn't running under Guesthouse");
    }
    match facts.service {
        Some(ServiceState::Missing) => return bad("Guesthouse Tools aren't installed"),
        _ if facts.controller == Some(false) => return bad("The connection to the host is gone"),
        Some(ServiceState::Stopped | ServiceState::Paused) => {
            return bad("The Guesthouse service isn't running");
        }
        Some(ServiceState::Starting | ServiceState::Stopping) => {
            return warning("The Guesthouse service is starting or stopping");
        }
        _ => {}
    }
    if facts.session_helper == Some(false) {
        return warning("The host can't reach this desktop");
    }
    match display_state(facts) {
        Some(DeviceState::NeedsRestart) => return warning("Restart Windows to start Guesthouse's display"),
        Some(DeviceState::Problem(_) | DeviceState::NotStarted | DeviceState::Disabled) => {
            return bad("Guesthouse's display isn't working");
        }
        _ => {}
    }
    if facts.restart_pending == Some(true) && matches!(facts.tools, Some(Tools::Installed { .. })) {
        return warning("Restart Windows to finish updating Guesthouse Tools");
    }
    match (facts.service, facts.controller) {
        (Some(ServiceState::Running), Some(true)) => {
            Label { text: "Host can reach this guest".into(), tone: Tone::Good }
        }
        _ => {
            Label { text: "Not known yet whether the host can reach this guest".into(), tone: Tone::Unknown }
        }
    }
}

/// Every row that is wrong, amber or red, in the window's order; rows that are only off aren't.
pub fn problems(facts: &Facts) -> Vec<(Row, Label, Advice)> {
    notes(facts).into_iter().filter(|(_, label, _)| matches!(label.tone, Tone::Bad | Tone::Warning)).collect()
}

/// Every row that isn't green, with what, why and who fixes it.
pub fn notes(facts: &Facts) -> Vec<(Row, Label, Advice)> {
    Row::ALL
        .into_iter()
        .filter_map(|row| advice(facts, row).map(|advice| (row, row_label(facts, row), advice)))
        .collect()
}

#[cfg(test)]
mod tests;
