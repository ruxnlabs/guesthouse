//! What a screen asks of the app: the machine's settings, a report, or just the app's window. Each is
//! a start of the app's program with an argument, which a running app takes as asked of it, as a
//! second start of the app always is.

use crate::app_windows::launcher::GUI_PROGRAM;
use crate::context::Context;
use crate::failure::{Failure, Result};
use std::process::{Command, Stdio};

/// `guesthouse --settings ID` opens the settings of the machine with that id.
pub const SETTINGS: &str = "--settings";
/// `guesthouse --report` opens the report dialog.
pub const REPORT: &str = "--report";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AppRequest {
    /// The app's window, in front.
    Window,
    Settings(String),
    Report,
}

impl AppRequest {
    pub fn arguments(&self) -> Vec<String> {
        match self {
            Self::Window => Vec::new(),
            Self::Settings(machine_id) => vec![SETTINGS.to_owned(), machine_id.clone()],
            Self::Report => vec![REPORT.to_owned()],
        }
    }

    /// The request in the app's arguments, its program's name left out. `None` if they ask for none of
    /// these, and what is wrong if they ask for one wrongly.
    pub fn from_arguments(arguments: &[String]) -> Option<std::result::Result<Self, String>> {
        let (first, rest) = arguments.split_first()?;
        match (first.as_str(), rest) {
            (SETTINGS, [machine_id]) if !machine_id.starts_with("--") => {
                Some(Ok(Self::Settings(machine_id.clone())))
            }
            (SETTINGS, _) => Some(Err(format!("Usage: {GUI_PROGRAM} {SETTINGS} MACHINE_ID"))),
            (REPORT, []) => Some(Ok(Self::Report)),
            (REPORT, _) => Some(Err(format!("Usage: {GUI_PROGRAM} {REPORT}"))),
            _ => None,
        }
    }
}

/// Asks the app for this, starting it if it isn't running. `activation_token` is the desktop's token
/// for the app's window to take the focus with, if the caller has one.
pub fn ask_app(context: &Context, request: &AppRequest, activation_token: Option<&str>) -> Result<()> {
    let mut command = Command::new(context.paths.binary(GUI_PROGRAM));
    command.args(request.arguments()).stdin(Stdio::null()).stdout(Stdio::null());
    if let Some(token) = activation_token {
        command.env("XDG_ACTIVATION_TOKEN", token).env("DESKTOP_STARTUP_ID", token);
    }
    let mut child =
        command.spawn().map_err(|error| Failure(format!("Guesthouse could not be asked: {error}.")))?;
    std::thread::spawn(move || child.wait());
    Ok(())
}
