//! The service, the machine list and a machine's Overview: what every host shows.

use super::{HardwareDraftVm, NetworkDraftVm, SharingVm, StorageVm};
use crate::areas::MachineAreas;
use std::sync::Arc;

/// Overall backend service connection state.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum ServiceView {
    /// Initial pipe connect in progress.
    #[default]
    Connecting,
    /// Elevation/owner setup required before machines can be started.
    NeedsOwner { note: String, action_label: String, busy: bool },
    /// Service disconnected or unavailable.
    ServiceAway { reason: String, retry_label: String },
    /// Connected to the service.
    Ready,
}

/// Lifecycle state shown on sidebar pills and hero cards.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum MachineStatus {
    #[default]
    Off,
    Starting,
    Running,
    Stopping,
    Installing {
        percent: Option<u8>,
        label: String,
    },
    NeedsSetup {
        label: String,
    },
}

impl MachineStatus {
    /// Short status word rendered beside the status dot.
    pub fn label(&self) -> String {
        match self {
            Self::Off => "Off".into(),
            Self::Starting => "Starting".into(),
            Self::Running => "Running".into(),
            Self::Stopping => "Stopping".into(),
            Self::Installing { percent: Some(pct), .. } => format!("Installing · {pct}%"),
            Self::Installing { percent: None, label } => label.clone(),
            Self::NeedsSetup { label } => label.clone(),
        }
    }

    /// Whether the status indicator should be styled green.
    pub fn is_active(&self) -> bool {
        matches!(self, Self::Running | Self::Starting)
    }

    /// Whether the status indicator should be styled amber.
    pub fn is_busy_or_warning(&self) -> bool {
        matches!(self, Self::Stopping | Self::Installing { .. } | Self::NeedsSetup { .. })
    }
}

/// Embedded Win32 RDP console window status for a machine. A host without one leaves
/// `MachineVm::console` empty, and Overview shows no Console row.
#[derive(Clone, Debug, Default)]
pub struct ConsoleVm {
    pub open: bool,
    pub can_open: bool,
    pub status: String,
    pub ended: bool,
    pub about: String,
}

/// Guest sign-in credentials displayed on Overview when requested.
#[derive(Clone, Default)]
pub struct CredentialsVm {
    pub user: String,
    pub password: String,
}

/// The password is left out, so no print of the model shows it.
impl std::fmt::Debug for CredentialsVm {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CredentialsVm").field("user", &self.user).field("password", &"hidden").finish()
    }
}

/// Complete view state for one virtual machine.
#[derive(Clone, Debug, Default)]
pub struct MachineVm {
    /// What the host knows the machine by, which two machines never share. The window selects and
    /// acts on a machine by `key()`, never by its name, which is only shown. The Windows app leaves
    /// it empty, and its names stand in.
    pub id: String,
    pub name: String,
    pub system_label: String,
    pub short_tag: String,
    pub is_windows: bool,
    pub status: MachineStatus,
    pub is_drive: bool,
    pub can_start: bool,
    pub can_stop: bool,
    pub stop_label: String,
    pub can_screen: bool,
    pub can_rdp: bool,
    /// What the Remote Desktop row says. Empty with `can_rdp` false, the row is left out: a host
    /// with no Remote Desktop to open (the Linux app, as GTK's had none) shows nothing of it.
    pub rdp_note: String,
    pub ssh_lines: Vec<(String, String)>,
    pub credentials: Option<CredentialsVm>,
    /// The machine has no account the app made (a plain VM on Linux): Overview has no "User and
    /// password" row. The Windows app leaves it false.
    pub no_account: bool,
    pub console: Option<ConsoleVm>,
    pub graphics_summary: String,
    pub graphics_detail: String,
    pub preview_image: Option<Arc<gpui::Image>>,
    pub preview_age: Option<String>,
    pub compute_summary: String,
    pub compute_detail: String,
    pub network_summary: String,
    pub network_detail: String,
    pub access_summary: String,
    pub access_detail: String,
    pub needs_restart_banner: Option<String>,
    pub install_step: Option<String>,
    pub install_detail: Option<String>,
    pub can_cancel_install: bool,
    pub can_delete: bool,
    pub can_assign_owner: bool,
    pub activity_lines: Vec<String>,
    pub log_problem_count: usize,
    pub can_watch_again: bool,
    pub sharing: SharingVm,
    pub hardware: HardwareDraftVm,
    pub network: NetworkDraftVm,
    pub storage: StorageVm,
    /// What the areas show for this machine; `Default` shows nothing.
    pub areas: MachineAreas,
}

impl MachineVm {
    /// The machine's id, or its name where the host gives no id (the Windows app): what
    /// `AppModel::selected_machine` holds and what the window's machine actions carry.
    pub fn key(&self) -> &str {
        if self.id.is_empty() { &self.name } else { &self.id }
    }
}
