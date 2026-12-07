//! Pure view-model types and user action events exchanged between the host backend and GPUI.

mod actions;
mod hardware;
mod host;
mod library;
mod modals;
mod network;
mod new_machine;
mod sharing;
mod storage;
mod tabs;
#[cfg(test)]
mod tests;

pub use actions::UiAction;
pub use hardware::HardwareDraftVm;
pub use host::HostText;
pub use library::{ConsoleVm, CredentialsVm, MachineStatus, MachineVm, ServiceView};
pub use modals::{DialogKind, DialogVm, PaletteEntryVm, PaletteVm, ReportVm, SettingsVm, ToastVm};
pub use network::{NetworkDraftVm, PortForwardVm};
pub use new_machine::{DriveOptionVm, DrivePartitionVm, NewMachineVm, NewSystemOption};
pub use sharing::{RemoteDeviceVm, SharingVm};
pub use storage::{SharedFolderVm, SnapshotVm, StorageVm};
pub use tabs::TabId;

use crate::theme::{AccentColor, BackdropMode, CustomThemeColors, ThemeFlavor};

/// Complete root snapshot pushed from the backend into the GPUI view.
#[derive(Clone, Debug, Default)]
pub struct AppModel {
    pub title_version: String,
    pub sidebar_open: bool,
    pub active_tab: TabId,
    pub selected_machine: Option<String>,
    pub service: ServiceView,
    pub machines: Vec<MachineVm>,
    pub news: Option<String>,
    pub more_menu_open: bool,
    pub theme: ThemeFlavor,
    pub accent: AccentColor,
    pub backdrop: BackdropMode,
    pub custom_theme: CustomThemeColors,
    pub toast: Option<ToastVm>,
    pub new_machine: NewMachineVm,
    pub palette: PaletteVm,
    pub settings: SettingsVm,
    pub report: ReportVm,
    pub dialog: Option<DialogVm>,
    pub should_close: bool,
    /// The words that name the host; `Default` is Windows'.
    pub host: HostText,
}

impl AppModel {
    /// Returns the currently selected machine, falling back to the first item if any.
    pub fn current_machine(&self) -> Option<&MachineVm> {
        self.selected_machine
            .as_deref()
            .and_then(|name| self.machines.iter().find(|m| m.name == name))
            .or_else(|| self.machines.first())
    }

    /// Count of actively running or starting machines.
    pub fn running_count(&self) -> usize {
        self.machines.iter().filter(|m| m.status.is_active()).count()
    }
}
