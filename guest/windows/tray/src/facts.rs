//! What the window shows: facts about this guest, read as the signed-in user, and the words and tone
//! each is shown with. Plain values, so the labels are tested on any system; src/windows/gather.rs
//! reads them on Windows.
//!
//! A fact Windows didn't answer is `None` and shows as unknown: the app never fails for one.

/// Everything read in one look.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Facts {
    /// Windows' own name and build, as its registry says.
    pub system: Option<String>,
    pub service: Option<ServiceState>,
    /// Whether the VM's virtio-serial controller is present and enabled.
    pub controller: Option<bool>,
    /// Whether a `guesthouse-session-*.exe` runs in this session.
    pub session_helper: Option<bool>,
    pub tools: Option<Tools>,
    pub adapters: Option<Vec<Adapter>>,
    pub monitors: Option<Vec<Monitor>>,
    /// Drives mapped to the host's shared folder in this logon.
    pub shares: Option<Vec<Share>>,
    pub helpers: Option<Helpers>,
    pub logs: Vec<LogFile>,
}

/// The GuesthouseAgent service, as the service manager says.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ServiceState {
    Running,
    Starting,
    Stopping,
    Stopped,
    Paused,
    /// No service of that name.
    Missing,
}

/// Guesthouse Tools, from its entry in Settings > Apps.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Tools {
    Installed { version: Option<String>, folder: Option<String> },
    Missing,
}

/// A display adapter.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Adapter {
    pub name: String,
    pub driver_version: Option<String>,
    /// Guesthouse's own display driver: its hardware ID is `Root\GuesthouseDisplay`.
    pub guesthouse: bool,
    pub state: DeviceState,
}

/// How a device stands, from its node's status.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeviceState {
    Working,
    Disabled,
    /// Windows' problem code, as Device Manager shows it.
    Problem(u32),
    /// Present, with no problem, and not started.
    NotStarted,
    Unknown,
}

/// A screen attached to the desktop, and its current mode.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Monitor {
    /// The adapter's name for it, as `\\.\DISPLAY1`.
    pub device: String,
    /// The monitor's name, when Windows has one.
    pub name: Option<String>,
    pub width: u32,
    pub height: u32,
    pub hertz: u32,
    pub primary: bool,
}

/// A drive letter mapped to the host's shared folder.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Share {
    /// As `Z:`.
    pub drive: String,
    pub remote: String,
}

/// Which of the viewer's helpers run in this session.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Helpers {
    pub clipboard: bool,
    pub files: bool,
    pub window_size: bool,
}

/// One of the service's logs, and whether this user may read it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LogFile {
    pub name: &'static str,
    pub path: String,
    pub readable: bool,
}

/// The logs the window opens, in `C:\ProgramData\Guesthouse`: the agent's service's own, the
/// hand-over from the scheduled task to it, and the console's.
const LOGS: [(&str, &str); 3] = [
    ("agent-service.log", "agent-service.log"),
    ("handover.log", "handover.log"),
    ("console.log", r"cap\console.log"),
];

/// The logs in the service's data folder, each as `readable` finds it.
pub fn log_files(folder: &str, readable: impl Fn(&str) -> bool) -> Vec<LogFile> {
    let folder = folder.trim_end_matches('\\');
    LOGS.iter()
        .map(|(name, relative)| {
            let path = format!(r"{folder}\{relative}");
            LogFile { name, readable: readable(&path), path }
        })
        .collect()
}

/// How a fact is drawn: its colour.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tone {
    Good,
    Warning,
    Bad,
    Unknown,
}

/// The words beside a fact, and their tone.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Label {
    pub text: String,
    pub tone: Tone,
}

impl Label {
    fn new(text: impl Into<String>, tone: Tone) -> Label {
        Label { text: text.into(), tone }
    }

    fn unknown() -> Label {
        Label::new("Unknown", Tone::Unknown)
    }
}

pub fn service_label(state: Option<ServiceState>) -> Label {
    match state {
        Some(ServiceState::Running) => Label::new("Running", Tone::Good),
        Some(ServiceState::Starting) => Label::new("Starting", Tone::Warning),
        Some(ServiceState::Stopping) => Label::new("Stopping", Tone::Warning),
        Some(ServiceState::Stopped) => Label::new("Stopped", Tone::Bad),
        Some(ServiceState::Paused) => Label::new("Paused", Tone::Warning),
        Some(ServiceState::Missing) => Label::new("Not installed", Tone::Bad),
        None => Label::unknown(),
    }
}

pub fn controller_label(present: Option<bool>) -> Label {
    match present {
        Some(true) => Label::new("Present", Tone::Good),
        // Windows started from its drive without the VM, or the controller was disabled.
        Some(false) => Label::new("Not found", Tone::Bad),
        None => Label::unknown(),
    }
}

/// A helper process in this session: the session's helper, or one of the viewer's.
pub fn running_label(running: Option<bool>) -> Label {
    match running {
        Some(true) => Label::new("Running", Tone::Good),
        Some(false) => Label::new("Not running", Tone::Warning),
        None => Label::unknown(),
    }
}

pub fn tools_label(tools: Option<&Tools>) -> Label {
    match tools {
        Some(Tools::Installed { version: Some(version), .. }) => Label::new(version.clone(), Tone::Good),
        Some(Tools::Installed { version: None, .. }) => Label::new("Installed", Tone::Good),
        Some(Tools::Missing) => Label::new("Not installed", Tone::Warning),
        None => Label::unknown(),
    }
}

pub fn device_label(state: DeviceState) -> Label {
    match state {
        DeviceState::Working => Label::new("Working", Tone::Good),
        DeviceState::Disabled => Label::new("Disabled", Tone::Bad),
        DeviceState::Problem(code) => Label::new(format!("Problem (code {code})"), Tone::Bad),
        DeviceState::NotStarted => Label::new("Not started", Tone::Warning),
        DeviceState::Unknown => Label::unknown(),
    }
}

/// Guesthouse's display driver among the adapters: its own state when installed.
pub fn display_driver_label(adapters: Option<&[Adapter]>) -> Label {
    let Some(adapters) = adapters else {
        return Label::unknown();
    };
    match adapters.iter().find(|adapter| adapter.guesthouse) {
        Some(adapter) => device_label(adapter.state),
        None => Label::new("Not installed", Tone::Warning),
    }
}

pub fn share_label(shares: Option<&[Share]>) -> Label {
    match shares {
        Some([]) => Label::new("Not mapped", Tone::Warning),
        Some([one]) => Label::new(format!("Mapped as {}", one.drive), Tone::Good),
        Some(many) => {
            let drives: Vec<&str> = many.iter().map(|share| share.drive.as_str()).collect();
            Label::new(format!("Mapped as {}", drives.join(", ")), Tone::Good)
        }
        None => Label::unknown(),
    }
}

/// The heading's summary: whether the host can reach this guest at all.
pub fn connection_label(facts: &Facts) -> Label {
    match (facts.controller, facts.service) {
        (Some(false), _) => Label::new("Not in a Guesthouse VM", Tone::Bad),
        (_, Some(ServiceState::Missing)) => Label::new("Guesthouse Tools aren't installed", Tone::Bad),
        (Some(true), Some(ServiceState::Running)) => match facts.session_helper {
            Some(false) => Label::new("Connected, without this session", Tone::Warning),
            _ => Label::new("Connected to the host", Tone::Good),
        },
        (_, Some(ServiceState::Stopped)) => Label::new("The agent's service is stopped", Tone::Bad),
        (_, Some(_)) => Label::new("The agent's service is starting or stopping", Tone::Warning),
        _ => Label::unknown(),
    }
}

/// A monitor's mode, as `2560 × 1440 at 60 Hz`.
pub fn mode_text(monitor: &Monitor) -> String {
    let mut text = format!("{} × {}", monitor.width, monitor.height);
    if monitor.hertz > 1 {
        // 0 and 1 mean the hardware's default.
        text.push_str(&format!(" at {} Hz", monitor.hertz));
    }
    text
}

impl Facts {
    /// The first drive mapped to the shared folder, for the button that opens it.
    pub fn share_drive(&self) -> Option<&str> {
        self.shares.as_ref()?.first().map(|share| share.drive.as_str())
    }
}

#[cfg(test)]
mod tests;
