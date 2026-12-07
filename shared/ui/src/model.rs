//! Pure view-model types and user action events exchanged between the host backend and GPUI.

use crate::text_input::TextFieldId;
use crate::theme::{AccentColor, BackdropMode, ThemeFlavor};

/// Top segmented tabs for a selected machine.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TabId {
    #[default]
    Overview,
    Sharing,
    Hardware,
    Network,
    Storage,
}

impl TabId {
    /// Ordered list shown in the titlebar segmented control.
    pub const ALL: [TabId; 5] = [
        TabId::Overview,
        TabId::Sharing,
        TabId::Hardware,
        TabId::Network,
        TabId::Storage,
    ];

    /// Display label in the titlebar tab strip.
    pub fn label(self) -> &'static str {
        match self {
            Self::Overview => "Overview",
            Self::Sharing => "Sharing",
            Self::Hardware => "Hardware",
            Self::Network => "Network",
            Self::Storage => "Storage",
        }
    }
}

/// Overall backend service connection state.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum ServiceView {
    /// Initial pipe connect in progress.
    #[default]
    Connecting,
    /// Elevation/owner setup required before machines can be started.
    NeedsOwner {
        note: String,
        action_label: String,
        busy: bool,
    },
    /// Service disconnected or unavailable.
    ServiceAway {
        reason: String,
        retry_label: String,
    },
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
        matches!(
            self,
            Self::Stopping | Self::Installing { .. } | Self::NeedsSetup { .. }
        )
    }
}

/// Complete view state for one virtual machine.
#[derive(Clone, Debug, Default)]
pub struct MachineVm {
    pub name: String,
    pub system_label: String,
    pub short_tag: String,
    pub status: MachineStatus,
    pub is_drive: bool,
    pub can_start: bool,
    pub can_stop: bool,
    pub stop_label: String,
    pub can_screen: bool,
    pub graphics_summary: String,
    pub graphics_detail: String,
    pub compute_summary: String,
    pub compute_detail: String,
    pub network_summary: String,
    pub network_detail: String,
    pub access_summary: String,
    pub access_detail: String,
    pub autostart: bool,
    pub needs_restart_banner: Option<String>,
    pub install_step: Option<String>,
    pub install_detail: Option<String>,
    pub can_cancel_install: bool,
    pub can_eject_installer: bool,
    pub can_reinstall: bool,
    pub can_delete: bool,
    pub can_assign_owner: bool,
    pub activity_lines: Vec<String>,
    pub sharing: SharingVm,
    pub hardware: HardwareDraftVm,
    pub network: NetworkDraftVm,
    pub storage: StorageVm,
}

/// Remote View and MCP access settings for a machine.
#[derive(Clone, Debug, Default)]
pub struct SharingVm {
    pub rv_enabled: bool,
    pub rv_toggle_enabled: bool,
    pub rv_status: String,
    pub rv_pin_code: Option<String>,
    pub rv_pin_busy: bool,
    pub rv_device_name: Option<String>,
    pub rv_can_unpair: bool,
    pub rv_address: Option<String>,
    pub rv_note: Option<String>,
    pub mcp_enabled: bool,
    pub mcp_can_toggle: bool,
    pub mcp_status: String,
    pub mcp_config_snippet: String,
    pub mcp_clients: Vec<(String, bool)>,
}

/// Editable compute, memory, disk, and GPU configuration for a machine.
#[derive(Clone, Debug, Default)]
pub struct HardwareDraftVm {
    pub memory_gb: u32,
    pub memory_min_gb: u32,
    pub memory_max_gb: u32,
    pub cpus: u32,
    pub cpus_min: u32,
    pub cpus_max: u32,
    pub disk_gb: u32,
    pub disk_min_gb: u32,
    pub disk_max_gb: u32,
    pub gpu_mode: String,
    pub gpu_modes: Vec<String>,
    pub gpu_name: String,
    pub dirty: bool,
    pub saving: bool,
    pub can_edit: bool,
    pub apply_hint: Option<String>,
}

/// Single port-forwarding rule in Network settings.
#[derive(Clone, Debug, Default)]
pub struct PortForwardVm {
    pub id: String,
    pub protocol: String,
    pub host_port: String,
    pub guest_port: String,
}

/// Network mode and port forwarding state for a machine.
#[derive(Clone, Debug, Default)]
pub struct NetworkDraftVm {
    pub selected_mode: String,
    pub modes: Vec<(String, String)>,
    pub forwards: Vec<PortForwardVm>,
    pub new_host_port: String,
    pub new_guest_port: String,
    pub new_protocol: String,
    pub hyper_v_needed: bool,
    pub hyper_v_note: Option<String>,
    pub hyper_v_busy: bool,
    pub dirty: bool,
    pub saving: bool,
    pub can_edit: bool,
}

/// Host folder shared with a guest.
#[derive(Clone, Debug, Default)]
pub struct SharedFolderVm {
    pub name: String,
    pub host_path: String,
    pub read_only: bool,
}

/// Machine disk snapshot metadata.
#[derive(Clone, Debug, Default)]
pub struct SnapshotVm {
    pub name: String,
    pub created_label: String,
    pub size_label: String,
}

/// Storage, shared folders, and snapshot state for a machine.
#[derive(Clone, Debug, Default)]
pub struct StorageVm {
    pub shares: Vec<SharedFolderVm>,
    pub snapshots: Vec<SnapshotVm>,
    pub snapshot_name_input: String,
    pub snapshot_busy: bool,
    pub can_snapshot: bool,
    pub can_rollback: bool,
    pub installer_iso: Option<String>,
    pub can_attach_installer: bool,
}

/// Selectable OS option in the New Machine dialog.
#[derive(Clone, Debug, Default)]
pub struct NewSystemOption {
    pub id: String,
    pub label: String,
    pub needs_installer: bool,
    pub hint: String,
}

/// Single partition on a physical host drive.
#[derive(Clone, Debug, Default)]
pub struct DrivePartitionVm {
    pub number: u32,
    pub label: String,
    pub mounted: bool,
    pub selected: bool,
}

/// Detected host physical drive available for Drive machines.
#[derive(Clone, Debug, Default)]
pub struct DriveOptionVm {
    pub drive: u32,
    pub label: String,
    pub is_windows_drive: bool,
    pub checked_note: Option<String>,
    pub partitions: Vec<DrivePartitionVm>,
}

/// New Machine modal state with full parity for Windows, Linux distros, ISOs, and drives.
#[derive(Clone, Debug, Default)]
pub struct NewMachineVm {
    pub open: bool,
    pub name: String,
    pub system_index: usize,
    pub systems: Vec<NewSystemOption>,
    pub is_windows: bool,
    pub is_linux: bool,
    pub drive_mode: bool,
    pub editions: Vec<String>,
    pub edition_index: usize,
    pub desktops: Vec<String>,
    pub desktop_index: usize,
    pub installer_path: String,
    pub user: String,
    pub location: String,
    pub memory_gb: u32,
    pub cpus: u32,
    pub disk_gb: u32,
    pub cards: Vec<String>,
    pub card_index: usize,
    pub tpm: bool,
    pub network: bool,
    pub share_folder: String,
    pub share_read_only: bool,
    pub drives_loading: bool,
    pub drives_error: Option<String>,
    pub drive_options: Vec<DriveOptionVm>,
    pub plan_lines: Vec<String>,
    pub missing_lines: Vec<String>,
    pub making_lines: Vec<String>,
    pub download_label: Option<String>,
    pub download_pct: Option<u8>,
    pub error: Option<String>,
    pub creating: bool,
}

/// Command palette entry shown in Ctrl+K search.
#[derive(Clone, Debug, Default)]
pub struct PaletteEntryVm {
    pub key: String,
    pub group: String,
    pub title: String,
    pub subtitle: String,
    pub shortcut: String,
    pub enabled: bool,
}

/// Command palette modal state.
#[derive(Clone, Debug, Default)]
pub struct PaletteVm {
    pub open: bool,
    pub query: String,
    pub selected: usize,
    pub entries: Vec<PaletteEntryVm>,
}

/// Settings modal state.
#[derive(Clone, Debug, Default)]
pub struct SettingsVm {
    pub open: bool,
    pub autostart: bool,
    pub when_out: String,
    pub when_out_options: Vec<(String, String)>,
    pub update_status: String,
    pub update_action: Option<String>,
    pub update_busy: bool,
    pub app_version: String,
}

/// Problem Report modal state.
#[derive(Clone, Debug, Default)]
pub struct ReportVm {
    pub open: bool,
    pub stage_label: String,
    pub note: String,
    pub logs_preview: String,
    pub busy: bool,
    pub done_message: Option<String>,
    pub error: Option<String>,
}

/// Specific confirmation dialog kind routed back to the backend.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DialogKind {
    DeleteMachine(String),
    RollbackSnapshot { machine: String, snapshot: String },
    DriveSetup { name: String, take_out: bool },
    UnpairRemoteView(String),
    ForceStop(String),
    RestartComputer,
}

/// Generic confirmation modal state.
#[derive(Clone, Debug)]
pub struct DialogVm {
    pub title: String,
    pub body: String,
    pub confirm_label: String,
    pub cancel_label: String,
    pub destructive: bool,
    pub confirm_enabled: bool,
    pub kind: DialogKind,
}

/// Dismissible status banner toast.
#[derive(Clone, Debug)]
pub struct ToastVm {
    pub message: String,
    pub is_error: bool,
}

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
    pub toast: Option<ToastVm>,
    pub new_machine: NewMachineVm,
    pub palette: PaletteVm,
    pub settings: SettingsVm,
    pub report: ReportVm,
    pub dialog: Option<DialogVm>,
    pub should_close: bool,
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

/// User actions emitted by `shared/ui` back to the platform backend.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UiAction {
    CloseWindow,
    MinimizeWindow,
    MaximizeOrRestoreWindow,
    ToggleSidebar,
    SelectMachine(String),
    SelectTab(TabId),
    StartMachine(String),
    StopMachine(String),
    OpenScreen(String),
    ToggleMoreMenu,
    CloseMoreMenu,
    OpenNewMachine,
    OpenSettings,
    OpenReport,
    OpenPalette,
    CloseModal,
    DismissToast,
    CopyText(String),
    BrowseInstallerIso,
    BrowseSharedFolder,
    SetTheme(ThemeFlavor),
    SetAccent(AccentColor),
    SetBackdrop(BackdropMode),
    ToggleAppAutostart,
    SetWhenOut(String),
    LookForUpdate,
    DownloadUpdate,
    ApplyUpdate,
    RunAssignOwner,
    RetryService,
    DismissNews,
    ToggleMachineAutostart(String),
    EjectInstaller(String),
    AskDeleteMachine(String),
    CancelInstall(String),
    ReinstallMachine(String),
    ToggleRemoteView(String),
    RequestRemotePin(String),
    UnpairRemoteView(String),
    ToggleMcp(String),
    HardwareDeltaMemory(i32),
    HardwareDeltaCpu(i32),
    HardwareDeltaDisk(i32),
    HardwareSelectGpuMode(String),
    SaveHardware,
    SelectNetworkMode(String),
    CycleForwardProtocol,
    AddPortForward,
    RemovePortForward(String),
    SaveNetwork,
    EnableHyperV,
    AddSharedFolder,
    RemoveSharedFolder(String),
    TakeSnapshot,
    RestoreSnapshot(String),
    DeleteSnapshot(String),
    SelectNewSystem(usize),
    SelectNewEdition(usize),
    SelectNewDesktop(usize),
    SelectNewCard(usize),
    ToggleNewTpm,
    ToggleNewNetwork,
    ToggleNewShareReadOnly,
    BrowseNewLocation,
    BrowseNewShareFolder,
    ToggleNewDrivePartition {
        drive: u32,
        partition: u32,
        selected: bool,
    },
    DeltaNewMemory(i32),
    DeltaNewCpu(i32),
    DeltaNewDisk(i32),
    SubmitNewMachine,
    PaletteMove(i32),
    PaletteRunKey(String),
    PaletteRunSelected,
    SubmitReport,
    ConfirmDialog,
    CancelDialog,
    TextChanged {
        field: TextFieldId,
        value: String,
    },
}
