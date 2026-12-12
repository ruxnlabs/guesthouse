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
    /// Whether files of Guesthouse's wait for Windows to restart to be replaced, as after an update
    /// of Guesthouse Tools.
    pub restart_pending: Option<bool>,
    /// The video encoders the GPU offers, which don't change while Windows runs.
    pub encoders: Option<Encoders>,
    /// NVIDIA's own driver version, as `566.94`, from its kernel driver's file: under GPU-PV the
    /// adapter's DriverVersion is Microsoft's paravirtual numbering instead.
    pub nvidia_driver: Option<String>,
}

/// Hardware video encoders: NVIDIA's own (NVENC), and Media Foundation's hardware ones.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Encoders {
    /// Whether `nvEncodeAPI64.dll` loads.
    pub nvenc: bool,
    /// How many hardware H.264 and HEVC encoders Media Foundation lists; None when it didn't say.
    pub h264: Option<u32>,
    pub hevc: Option<u32>,
}

/// A screen's advanced colour (HDR), as Windows reports it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hdr {
    Unsupported,
    Off,
    On,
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
    Installed {
        version: Option<String>,
        folder: Option<String>,
        /// When the host last changed a file of them: the newest write time of the files in their
        /// folder, as the host's setup writes a file only when its bytes change.
        updated: Option<Stamp>,
    },
    Missing,
}

/// A local date and time, to the minute.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stamp {
    pub year: u16,
    pub month: u16,
    pub day: u16,
    pub hour: u16,
    pub minute: u16,
}

/// Who keeps Guesthouse Tools current: the host, not anything in here.
pub const TOOLS_KEPT: &str = "Kept up to date by the host";

const MONTHS: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];

/// As `11 December 2026 at 14:05`.
pub fn stamp_text(stamp: &Stamp) -> String {
    let month = MONTHS.get(usize::from(stamp.month).wrapping_sub(1)).copied().unwrap_or("?");
    format!("{} {month} {} at {:02}:{:02}", stamp.day, stamp.year, stamp.hour, stamp.minute)
}

/// The line under the Tools' version: when they last changed, when that's known.
pub fn tools_updated_text(tools: Option<&Tools>) -> Option<String> {
    match tools {
        Some(Tools::Installed { updated: Some(stamp), .. }) => {
            Some(format!("Last updated {}", stamp_text(stamp)))
        }
        _ => None,
    }
}

/// A display adapter.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Adapter {
    /// The device's name. Not always telling: Guesthouse's display and others built on the same
    /// sample driver are all "RDPUDD Chained DD", the name NVIDIA's OpenGL and Vulkan look for.
    pub name: String,
    /// The driver's maker, as its INF says.
    pub manufacturer: Option<String>,
    /// As `ROOT\DISPLAY\0000`.
    pub instance_id: Option<String>,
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
    /// Installed or updated, and waiting for Windows to restart (problem code 14).
    NeedsRestart,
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
    /// The exact refresh rate, as a fraction, as 60000/1001.
    pub refresh: Option<(u32, u32)>,
    pub hdr: Option<Hdr>,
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
    pub app_windows: bool,
    pub idle_input: bool,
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
    /// Off, as the host or the person chose: calm grey, nothing to fix.
    Off,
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
        DeviceState::NeedsRestart => Label::new("Needs a restart", Tone::Warning),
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

/// Each adapter's title in a list: its device name, unless that says too little. Guesthouse's own
/// display is "Guesthouse display", and an adapter whose name another one shares is named by its
/// maker, "Display by remoteman". Two still alike get their instance IDs after them.
pub fn adapter_titles(adapters: &[Adapter]) -> Vec<String> {
    let shared = |adapter: &Adapter| {
        adapters.iter().filter(|other| other.name.eq_ignore_ascii_case(&adapter.name)).count() > 1
    };
    let mut titles: Vec<String> = adapters
        .iter()
        .map(|adapter| match &adapter.manufacturer {
            _ if adapter.guesthouse => "Guesthouse display".to_owned(),
            Some(maker) if shared(adapter) => format!("Display by {maker}"),
            _ => adapter.name.clone(),
        })
        .collect();
    let alike: Vec<bool> = titles
        .iter()
        .map(|title| titles.iter().filter(|other| other.eq_ignore_ascii_case(title)).count() > 1)
        .collect();
    for ((title, adapter), alike) in titles.iter_mut().zip(adapters).zip(alike) {
        if let (true, Some(id)) = (alike, &adapter.instance_id) {
            title.push_str(&format!(" ({id})"));
        }
    }
    titles
}

/// What an adapter's title leaves out: its device name, instance ID and driver version, as
/// `RDPUDD Chained DD · ROOT\DISPLAY\0000 · driver 22.29.30.515`.
pub fn adapter_details(adapter: &Adapter) -> String {
    let mut parts = vec![adapter.name.clone()];
    parts.extend(adapter.instance_id.clone());
    parts.extend(adapter.driver_version.as_ref().map(|version| format!("driver {version}")));
    parts.join(" · ")
}

/// A monitor's mode, as `2560 × 1440 at 60 Hz`.
/// How long ago, in the largest unit that fits: `4 s ago`, `3 min ago`, `2 h ago`, `5 days ago`.
pub fn ago_text(seconds: u64) -> String {
    match seconds {
        0..90 => format!("{seconds} s ago"),
        90..5400 => format!("{} min ago", seconds / 60),
        5400..172_800 => format!("{} h ago", seconds / 3600),
        _ => format!("{} days ago", seconds / 86_400),
    }
}

pub fn mode_text(monitor: &Monitor) -> String {
    let mut text = format!("{} × {}", monitor.width, monitor.height);
    if let Some(refresh) = refresh_text(monitor) {
        text.push_str(&format!(" at {refresh}"));
    }
    if let Some(hdr) = hdr_text(monitor) {
        text.push_str(&format!(", {hdr}"));
    }
    text
}

/// The refresh rate, as `59.94 Hz`; None for the hardware's default.
pub fn refresh_text(monitor: &Monitor) -> Option<String> {
    match monitor.refresh {
        Some((numerator, denominator)) if denominator > 0 && numerator > denominator => {
            Some(format!("{} Hz", hertz_text(numerator, denominator)))
        }
        // 0 and 1 mean the hardware's default.
        _ if monitor.hertz > 1 => Some(format!("{} Hz", monitor.hertz)),
        _ => None,
    }
}

/// `HDR on` or `HDR off`; None where the screen can't do it or Windows didn't say.
pub fn hdr_text(monitor: &Monitor) -> Option<&'static str> {
    match monitor.hdr {
        Some(Hdr::On) => Some("HDR on"),
        Some(Hdr::Off) => Some("HDR off"),
        Some(Hdr::Unsupported) | None => None,
    }
}

/// The screen a tile shows: the main one, else the first.
pub fn main_monitor(monitors: &[Monitor]) -> Option<&Monitor> {
    monitors.iter().find(|m| m.primary).or_else(|| monitors.first())
}

/// The card doing the rendering: NVIDIA's when there is one, else the first adapter that is neither
/// Guesthouse's own display, one sharing a name with it (remoteman's), nor Windows' basic one.
pub fn gpu_adapter(adapters: &[Adapter]) -> Option<&Adapter> {
    let ours: Vec<&str> = adapters.iter().filter(|a| a.guesthouse).map(|a| a.name.as_str()).collect();
    adapters.iter().find(|a| crate::parse::is_nvidia(&a.name, a.manufacturer.as_deref())).or_else(|| {
        adapters.iter().find(|a| {
            !a.guesthouse
                && !ours.contains(&a.name.as_str())
                && !a.name.to_ascii_lowercase().contains("microsoft basic")
        })
    })
}

/// The GPU's driver, as NVIDIA numbers it for its cards: `Driver 591.44`.
/// The GPU's driver, in NVIDIA's numbering where it is known (from its driver's file, `nvidia`, or
/// an adapter version in NVIDIA's form), else the adapter's version as Windows has it.
pub fn gpu_driver_text(adapter: &Adapter, nvidia: Option<&str>) -> Option<String> {
    if crate::parse::is_nvidia(&adapter.name, adapter.manufacturer.as_deref()) {
        let own = nvidia
            .map(str::to_owned)
            .or_else(|| adapter.driver_version.as_deref().and_then(crate::parse::nvidia_version));
        if let Some(own) = own {
            return Some(format!("NVIDIA driver {own}"));
        }
    }
    Some(format!("Driver {}", adapter.driver_version.as_deref()?))
}

/// The encoders tile: what there is, and the codecs in hardware, as (`NVENC`, `H.264 · HEVC`).
pub fn encoders_tile(encoders: Option<&Encoders>) -> (String, String) {
    let Some(encoders) = encoders else { return ("Unknown".to_owned(), String::new()) };
    let codecs: Vec<&str> = [("H.264", encoders.h264), ("HEVC", encoders.hevc)]
        .into_iter()
        .filter(|(_, count)| count.is_some_and(|n| n > 0))
        .map(|(name, _)| name)
        .collect();
    let value = match (encoders.nvenc, codecs.is_empty()) {
        (true, _) => "NVENC",
        (false, false) => "In hardware",
        (false, true) => "None in hardware",
    };
    let detail = if codecs.is_empty() { String::new() } else { codecs.join(" · ") };
    (value.to_owned(), detail)
}

/// A refresh rate to two places at most, as `59.94` or `60`.
fn hertz_text(numerator: u32, denominator: u32) -> String {
    let hundredths = (u64::from(numerator) * 100 + u64::from(denominator) / 2) / u64::from(denominator);
    let (whole, part) = (hundredths / 100, hundredths % 100);
    match part {
        0 => whole.to_string(),
        p if p % 10 == 0 => format!("{whole}.{}", p / 10),
        p => format!("{whole}.{p:02}"),
    }
}

/// The encoders, as `NVENC, H.264 and HEVC in hardware`.
pub fn encoders_text(encoders: Option<&Encoders>) -> String {
    let Some(encoders) = encoders else { return "Unknown".to_owned() };
    let mut have = Vec::new();
    if encoders.nvenc {
        have.push("NVENC".to_owned());
    }
    let codecs: Vec<&str> = [("H.264", encoders.h264), ("HEVC", encoders.hevc)]
        .into_iter()
        .filter(|(_, count)| count.is_some_and(|n| n > 0))
        .map(|(name, _)| name)
        .collect();
    if !codecs.is_empty() {
        have.push(format!("{} in hardware", codecs.join(" and ")));
    }
    match (have.is_empty(), encoders.h264.is_none() && encoders.hevc.is_none()) {
        (true, true) => "No NVENC; Media Foundation didn't say".to_owned(),
        (true, false) => "None".to_owned(),
        (false, _) => have.join(", "),
    }
}

impl Facts {
    /// The first drive mapped to the shared folder, for the button that opens it.
    pub fn share_drive(&self) -> Option<&str> {
        self.shares.as_ref()?.first().map(|share| share.drive.as_str())
    }
}

#[cfg(test)]
mod tests;
