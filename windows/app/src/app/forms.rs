//! The New machine form and a machine's settings draft, as the person fills them in: what they
//! hold, what they start with, and the requests they make once every field can be sent. Their
//! pages are drawn by `crate::window::forms` and `crate::window::machine`.

use std::path::PathBuf;

use guesthouse_control::{
    Card, CardInfo, Desktop, DriveSource, Forward, HostDrive, Machine, MachineSettings, NetworkMode,
    NewMachine, Share, System, forwards_refusal, shares_refusal, user_problem, valid_name,
};

/// What a new machine is given unless the person changes it.
pub(super) const MEMORY_MB: f64 = 8192.0;
pub(super) const PROCESSORS: f64 = 4.0;
pub(super) const SIZE_GB: f64 = 128.0;

/// The editions the form offers, by the name DISM gives each. The first, empty, takes Pro if the
/// image has it and its first edition if not.
pub const EDITIONS: [&str; 6] = [
    "",
    "Windows 11 Pro",
    "Windows 11 Home",
    "Windows 11 Pro for Workstations",
    "Windows 11 Education",
    "Windows 11 Enterprise",
];

/// The desktops the form offers a Linux guest, as the form names them. The first is a server.
pub const DESKTOPS: [(&str, Option<Desktop>); 5] = [
    ("None, a server", None),
    ("GNOME", Some(Desktop::Gnome)),
    ("KDE Plasma", Some(Desktop::Plasma)),
    ("Sway", Some(Desktop::Sway)),
    ("Hyprland", Some(Desktop::Hyprland)),
];

/// The share a folder field and its read-only box say, once the field holds a path.
pub(super) fn share_of(folder: &str, read_only: bool) -> Option<Share> {
    let folder = folder.trim().trim_matches('"');
    (!folder.is_empty()).then(|| Share { folder: PathBuf::from(folder), read_only })
}

/// The new machine's form, as the person has filled it in so far.
#[derive(Clone, PartialEq)]
pub struct Form {
    pub name: String,
    pub image: String,
    pub memory_mb: Option<f64>,
    pub processors: Option<f64>,
    pub size_gb: Option<f64>,
    pub card: Card,
    /// The place in `EDITIONS` of the edition chosen.
    pub edition: usize,
    /// The place in `DESKTOPS` of the desktop chosen.
    pub desktop: usize,
    /// The guest's administrator. Empty is the service's default.
    pub user: String,
    pub tpm: bool,
    pub network: bool,
    /// The folder to share, as typed or picked. Empty shares none.
    pub share_folder: String,
    pub share_read_only: bool,
    /// The folder the machine's disks are kept in, as typed or picked. Empty is the service's own.
    pub location: String,
    /// Started from some of this PC's own partitions, with no image and no disk of its own.
    pub from_drive: bool,
    /// This PC's drives as the service listed them, or why it didn't; none while it's being asked.
    pub drives: Option<Result<Vec<HostDrive>, String>>,
    /// The drive the chosen partitions are on, and the partitions, by Windows' numbers.
    pub drive: Option<u32>,
    pub partitions: Vec<u32>,
    /// Whether the system on each drive's partitions can be set up, as the service checked it.
    pub drive_checks: super::drive_setup::DriveChecks,
}

impl Default for Form {
    fn default() -> Self {
        Form {
            name: String::new(),
            image: String::new(),
            memory_mb: Some(MEMORY_MB),
            processors: Some(PROCESSORS),
            size_gb: Some(SIZE_GB),
            card: Card::Default,
            edition: 0,
            desktop: 0,
            user: String::new(),
            tpm: true,
            network: true,
            share_folder: String::new(),
            share_read_only: false,
            location: String::new(),
            from_drive: false,
            drives: None,
            drive: None,
            partitions: Vec::new(),
            drive_checks: Default::default(),
        }
    }
}

impl Form {
    /// The machine to ask for, once every field holds something that can be sent. Whether the
    /// numbers suit this PC is the service's to say.
    pub fn machine(&self) -> Option<NewMachine> {
        if self.from_drive {
            return self.machine_from_drive();
        }
        let name = self.name.trim();
        let image = self.image.trim().trim_matches('"');
        let user = self.user.trim();
        if !valid_name(name) || image.is_empty() || user_problem(user).is_some() {
            return None;
        }
        Some(NewMachine {
            name: name.to_owned(),
            image: PathBuf::from(image),
            memory_mb: whole(self.memory_mb)?,
            processors: u32::try_from(whole(self.processors)?).ok()?,
            size_gb: whole(self.size_gb)?,
            card: self.card.clone(),
            edition: EDITIONS.get(self.edition).copied().unwrap_or_default().to_owned(),
            user: user.to_owned(),
            folder: Some(self.location.trim().trim_matches('"'))
                .filter(|folder| !folder.is_empty())
                .map(PathBuf::from),
            tpm: self.tpm,
            network: self.network,
            shares: share_of(&self.share_folder, self.share_read_only).into_iter().collect(),
            desktop: DESKTOPS.get(self.desktop).and_then(|(_, desktop)| *desktop),
            drive: None,
            distro: None,
        })
    }

    /// A machine started from the chosen partitions: a name, its size, its card and its network are
    /// all it's given, as the system it boots is on them.
    fn machine_from_drive(&self) -> Option<NewMachine> {
        let name = self.name.trim();
        let drive = self.drive?;
        if !valid_name(name) || self.partitions.is_empty() {
            return None;
        }
        Some(NewMachine {
            name: name.to_owned(),
            image: PathBuf::new(),
            memory_mb: whole(self.memory_mb)?,
            processors: u32::try_from(whole(self.processors)?).ok()?,
            size_gb: whole(self.size_gb)?,
            card: self.card.clone(),
            edition: String::new(),
            user: String::new(),
            folder: None,
            tpm: false,
            network: self.network,
            shares: Vec::new(),
            desktop: None,
            drive: Some(DriveSource { drive, partitions: self.partitions.clone() }),
            distro: None,
        })
    }

    /// Chooses partition `partition` of drive `drive`, or doesn't (`on`). Partitions are chosen from
    /// one drive: choosing one of another drive's starts the choice again.
    pub fn choose_partition(&mut self, drive: u32, partition: u32, on: bool) {
        if self.drive != Some(drive) {
            self.drive = Some(drive);
            self.partitions.clear();
        }
        self.partitions.retain(|chosen| *chosen != partition);
        if on {
            self.partitions.push(partition);
            self.partitions.sort_unstable();
        }
    }
}

/// What a machine is given at each boot, as its settings say now.
pub fn settings_of(machine: &Machine) -> MachineSettings {
    MachineSettings {
        memory_mb: machine.memory_mb,
        processors: machine.processors,
        card: machine.chosen_card.clone(),
        nvapi_wrapper: machine.nvapi_wrapper,
        tpm: machine.tpm,
        network: machine.network,
        shares: machine.shares.clone(),
        network_mode: machine.network_mode.clone(),
        forwards: machine.forwards.clone(),
        nested_virtualization: machine.nested_virtualization,
    }
}

/// The selected machine's settings as the person is changing them, before they're saved. It follows
/// the service while nothing has been changed, and goes back to what's saved once the machine starts,
/// as they can only be changed while it's off.
#[derive(Clone, PartialEq)]
pub struct Draft {
    pub machine: String,
    pub memory_mb: Option<f64>,
    pub processors: Option<f64>,
    pub card: Card,
    pub nvapi_wrapper: bool,
    pub tpm: bool,
    pub nested_virtualization: bool,
    pub network: bool,
    /// The folders to share, a row each, as the person is editing them.
    pub shares: Vec<ShareRow>,
    /// Whether the card is on the shared network or bridged onto an adapter of this PC's.
    pub network_mode: NetworkMode,
    /// The port forwards, a row each, as the person is editing them.
    pub forwards: Vec<ForwardRow>,
    /// The size the disk is to grow to, which is asked for on its own, with Grow, as it can't be
    /// undone.
    pub size_gb: Option<f64>,
    /// Asked for, and not answered yet.
    pub saving: bool,
    /// Why the service said no, until they're changed again.
    pub refused: Option<String>,
}

/// A shared folder as its field and its read-only box hold it: the field may be empty while it's
/// being typed.
#[derive(Clone, PartialEq, Debug, Default)]
pub struct ShareRow {
    pub folder: String,
    pub read_only: bool,
}

/// A port forward as its two boxes hold it: either may be empty while it's being typed.
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct ForwardRow {
    pub host: Option<f64>,
    pub guest: Option<f64>,
}

impl ForwardRow {
    /// A new row, with neither port given yet.
    pub(super) const NEW: ForwardRow = ForwardRow { host: None, guest: None };

    pub(super) fn of(forward: &Forward) -> ForwardRow {
        ForwardRow { host: Some(f64::from(forward.host_port)), guest: Some(f64::from(forward.guest_port)) }
    }

    /// The forward the boxes say, once each holds a port.
    fn forward(&self) -> Option<Forward> {
        let port = |value: Option<f64>| {
            let value = whole(value)?;
            u16::try_from(value).ok().filter(|port| *port != 0)
        };
        Some(Forward { host_port: port(self.host)?, guest_port: port(self.guest)? })
    }
}

impl Draft {
    pub(super) fn of(machine: &Machine) -> Draft {
        Draft {
            machine: machine.name.clone(),
            memory_mb: Some(machine.memory_mb as f64),
            processors: Some(machine.processors as f64),
            card: machine.chosen_card.clone(),
            nvapi_wrapper: machine.nvapi_wrapper,
            tpm: machine.tpm,
            nested_virtualization: machine.nested_virtualization,
            network: machine.network,
            shares: machine
                .shares
                .iter()
                .map(|share| ShareRow {
                    folder: share.folder.display().to_string(),
                    read_only: share.read_only,
                })
                .collect(),
            network_mode: machine.network_mode.clone(),
            forwards: machine.forwards.iter().map(ForwardRow::of).collect(),
            size_gb: machine.size_gb.map(|gb| gb as f64),
            saving: false,
            refused: None,
        }
    }

    /// The settings to ask for, once each number is one. Whether they suit this PC is the
    /// service's to say, as it is for a new machine.
    pub fn settings(&self) -> Option<MachineSettings> {
        Some(MachineSettings {
            memory_mb: whole(self.memory_mb)?,
            processors: u32::try_from(whole(self.processors)?).ok()?,
            card: self.card.clone(),
            nvapi_wrapper: self.nvapi_wrapper,
            tpm: self.tpm,
            network: self.network,
            shares: self.shares.iter().filter_map(|row| share_of(&row.folder, row.read_only)).collect(),
            network_mode: self.network_mode.clone(),
            forwards: self.forwards.iter().map(ForwardRow::forward).collect::<Option<Vec<_>>>()?,
            nested_virtualization: self.nested_virtualization,
        })
    }

    /// Why the forwards can't be saved as they are, if they can't, in the service's own words. A
    /// row with a port missing isn't one yet, and is said apart.
    pub fn forwards_problem(&self) -> Option<String> {
        let forwards: Vec<Forward> = self.forwards.iter().filter_map(ForwardRow::forward).collect();
        if forwards.len() < self.forwards.len() {
            return Some("Give each forward both ports, 1 to 65535.".to_owned());
        }
        forwards_refusal(&forwards)
    }

    /// Why the shared folders can't be saved as they are, if they can't, in the service's own
    /// words. A row with no folder yet is said apart.
    pub fn shares_problem(&self) -> Option<String> {
        let shares: Vec<Share> =
            self.shares.iter().filter_map(|row| share_of(&row.folder, row.read_only)).collect();
        if shares.len() < self.shares.len() {
            return Some("Give each shared folder a path, or remove it.".to_owned());
        }
        shares_refusal(&shares)
    }

    /// Why these can't be saved as they are, if they can't.
    pub fn problem(&self) -> Option<String> {
        self.forwards_problem().or_else(|| self.shares_problem())
    }

    /// Whether the person has changed something from what `machine`'s settings say.
    pub fn changed(&self, machine: &Machine) -> bool {
        // A shared folder's row with no path yet isn't in the settings, and is a change still.
        self.settings() != Some(settings_of(machine)) || self.shares.len() != machine.shares.len()
    }

    /// The size to grow `machine`'s disk to, if it's one it could grow to: larger than it is now,
    /// or any size when that isn't known, as the service says if it's too small.
    pub fn growth(&self, machine: &Machine) -> Option<u64> {
        let wanted = whole(self.size_gb)?;
        machine.size_gb.is_none_or(|now| wanted > now).then_some(wanted)
    }

    /// Whether a size to grow to has been typed that isn't the disk's now.
    pub(super) fn size_typed(&self, machine: &Machine) -> bool {
        self.size_gb != machine.size_gb.map(|gb| gb as f64)
    }
}

/// Whether a card is NVIDIA's, by the name Windows gives it. The default is the card that's the
/// default now, and none is no one's.
pub fn nvidia(card: &Card, cards: &[CardInfo]) -> bool {
    let name = match card {
        Card::Default => cards.iter().find(|card| card.default).map(|card| card.name.as_str()),
        Card::Named(name) => Some(name.as_str()),
        Card::None => None,
    };
    name.is_some_and(|name| name.to_ascii_lowercase().contains("nvidia"))
}

/// Whether a machine's settings offer the DLSS switch: a Windows guest with an NVIDIA card, as the
/// wrapper is NVAPI's, which only NVIDIA's Windows driver has.
pub fn offers_dlss(system: System, card: &Card, cards: &[CardInfo]) -> bool {
    system == System::Windows && nvidia(card, cards)
}

/// A number field's value as a whole number, once it's one that can be sent.
pub(super) fn whole(value: Option<f64>) -> Option<u64> {
    value.filter(|v| v.is_finite() && *v >= 1.0).map(|v| v.round() as u64)
}
