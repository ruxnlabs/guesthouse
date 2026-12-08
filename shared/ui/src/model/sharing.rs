//! Remote View and MCP access for a machine.

/// Paired Remote View device and its per-capability permissions.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RemoteDeviceVm {
    pub fingerprint: String,
    pub name: String,
    pub line: String,
    /// `(what, label, enabled)` permission switches.
    pub permissions: Vec<(String, String, bool)>,
}

/// Remote View and MCP access settings for a machine.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SharingVm {
    pub rv_enabled: bool,
    pub rv_toggle_enabled: bool,
    pub rv_status: String,
    pub rv_pin_code: Option<String>,
    pub rv_pin_busy: bool,
    pub rv_device_name: Option<String>,
    pub rv_can_unpair: bool,
    pub rv_address: Option<String>,
    pub rv_fingerprint: Option<String>,
    pub rv_note: Option<String>,
    pub rv_viewer_note: Option<String>,
    pub rv_held_note: Option<String>,
    pub rv_pairing_open: bool,
    pub rv_can_open_pairing: bool,
    pub rv_pairing_status: Option<String>,
    pub rv_pending_device: Option<(String, String)>,
    pub rv_devices: Vec<RemoteDeviceVm>,
    pub mcp_enabled: bool,
    pub mcp_can_toggle: bool,
    pub mcp_status: String,
    pub mcp_config_snippet: String,
    pub mcp_clients: Vec<(String, bool)>,
}
