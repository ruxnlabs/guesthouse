//! The words that name the host: its system, how the app starts with it, how a local client reaches
//! a machine. Everything else the window says is the same on every host.

/// Wording that differs between hosts. `Default` is the Windows app's, word for word.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostText {
    /// The app's settings: the switch that starts the app with the person's session.
    pub autostart_title: String,
    pub autostart_note: String,
    /// Sharing: what the MCP switch lets a local client do, and through what.
    pub mcp_note: String,
    /// The app's settings: the row that copies the MCP config, and where a machine is let in.
    pub mcp_settings_title: String,
    pub mcp_settings_note: String,
    /// The page shown before the host's machines are known.
    pub connecting: String,
    /// The word at the sidebar's foot beside the service's dot; `None` shows no dot and no word.
    pub service_pill: Option<String>,
    /// New Machine: the disk location's label and what an empty one means.
    pub location_label: String,
    pub location_placeholder: String,
    /// New Machine, from a physical drive: the note above the drives, and the line under the drive
    /// the host's own system runs from.
    pub drive_note: String,
    pub system_drive_note: String,
    /// Settings, under Backdrop, where the desktop doesn't say it blurs behind windows. The window
    /// leaves it out where it does.
    pub backdrop_note: Option<String>,
}

impl HostText {
    /// The Windows app's words.
    pub fn windows() -> Self {
        Self {
            autostart_title: "Launch with Windows".into(),
            autostart_note: "Start Guesthouse automatically when signing in".into(),
            mcp_note: "Lets local MCP clients inspect and control this machine over the local named pipe.".into(),
            mcp_settings_title: "MCP server".into(),
            mcp_settings_note: "Copy configuration JSON for local MCP clients (enable per machine in Sharing).".into(),
            connecting: "Connecting to the Guesthouse background service...".into(),
            service_pill: Some("Service".into()),
            location_label: "Disk location (leave empty for service default)".into(),
            location_placeholder: "Service default folder".into(),
            drive_note: "Experimental: boots partitions on a physical drive in place (unmounted only). Run Guesthouse as administrator to start drive machines.".into(),
            system_drive_note: "Windows runs from this drive, so none of its partitions can be chosen.".into(),
            backdrop_note: None,
        }
    }

    /// The Linux app's words, as its GTK pages say them where they have the same row.
    pub fn linux() -> Self {
        Self {
            autostart_title: "Start at Login".into(),
            autostart_note: "And the machines set to start with this PC".into(),
            mcp_note: "Lets a local MCP client capture frames and send input to this machine".into(),
            mcp_settings_title: "ruxn-mcp Server".into(),
            mcp_settings_note: "Generates an mcpServers config snippet for AI clients such as Claude Desktop, Cursor, or Windsurf. Each VM still stays inaccessible until its Devices page has \"Allow MCP control\" turned on.".into(),
            connecting: "Reading the machines...".into(),
            service_pill: None,
            location_label: "Disk location (leave empty to keep it with the machine)".into(),
            location_placeholder: "With the machine".into(),
            drive_note: "Experimental: boots partitions on a physical drive in place (unmounted only)."
                .into(),
            system_drive_note: "This PC runs from this drive, so none of its partitions can be chosen."
                .into(),
            backdrop_note: Some(
                "Blur comes from the desktop. This one doesn't say it offers blur, so Frosted Glass and Subtle may show what's behind the window unblurred."
                    .into(),
            ),
        }
    }

    /// The Mac app's words.
    pub fn macos() -> Self {
        Self {
            autostart_title: "Start at Login".into(),
            autostart_note: "Start Guesthouse automatically when signing in, along with machines set to start with this Mac.".into(),
            mcp_note: "Lets a local MCP client capture frames and send input to this machine.".into(),
            mcp_settings_title: "ruxn-mcp Server".into(),
            mcp_settings_note: "Copy configuration JSON for local MCP clients (enable per machine in Sharing).".into(),
            connecting: "Connecting to the Guesthouse agent...".into(),
            service_pill: Some("Agent".into()),
            location_label: "Disk location (leave empty to keep it with the machine)".into(),
            location_placeholder: "With the machine".into(),
            drive_note: "Experimental: boots partitions on a physical drive in place (unmounted only).".into(),
            system_drive_note: "This Mac runs from this drive, so none of its partitions can be chosen.".into(),
            backdrop_note: None,
        }
    }
}

impl Default for HostText {
    fn default() -> Self {
        Self::windows()
    }
}
