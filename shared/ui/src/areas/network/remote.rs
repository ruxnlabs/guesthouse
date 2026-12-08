//! The Remote View group's model (GTK `settings/remote_view.rs`): a Windows machine's screen for
//! other devices on the network. The host words it with `guesthouse_remote_view_core::wording`, the
//! same on every host; this says only what shows.

/// What the group shows.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RemoteViewVm {
    /// The group's description: that it is a preview, and who can reach the screen.
    pub description: String,
    /// The machine's switch, and the line under it.
    pub allowed: bool,
    pub headline: String,
    /// How to connect, while the machine runs and remoteman listens.
    pub connect: Option<ConnectVm>,
    /// Pairing, while viewing is allowed and hasn't failed.
    pub pairing: Option<PairingVm>,
    /// The devices that are paired, while viewing is allowed. Empty: none yet.
    pub devices: Option<Vec<DeviceVm>>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ConnectVm {
    /// "192.168.1.5:7300" and the name it is also found by, and what Copy Address copies.
    pub address: Option<(String, String)>,
    /// The port alone, when this PC's address isn't known.
    pub port: Option<String>,
    pub fingerprint: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PairingVm {
    /// A device asks to pair: its name, its code and the time left to answer.
    Waiting { title: String, detail: String },
    /// Pairing is open, closing in `left`; the steps on the device.
    Open { left: String, steps: String },
    /// Closed: how the last one ended. Pair a New Device works while remoteman listens.
    Closed { text: String, can_open: bool },
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DeviceVm {
    pub fingerprint: String,
    pub name: String,
    pub line: String,
    pub connected: bool,
    /// Its permissions show.
    pub expanded: bool,
    /// Remove was pressed once, and asks again with these words.
    pub confirming: Option<String>,
    pub permissions: Vec<PermissionVm>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PermissionVm {
    /// The permission's key, as the core knows it, and its label.
    pub what: String,
    pub label: String,
    pub on: bool,
}

/// What the group's controls ask, inside `NetworkAction::RemoteView`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RemoteViewAction {
    Allow(bool),
    OpenPairing,
    ClosePairing,
    Accept,
    Decline,
    /// Open or close a device's permissions, by its fingerprint.
    Expand(String),
    Permission {
        fingerprint: String,
        what: String,
        on: bool,
    },
    /// Remove pressed once: it asks again.
    AskRemove(String),
    CancelRemove,
    Remove(String),
    Disconnect(String),
}
