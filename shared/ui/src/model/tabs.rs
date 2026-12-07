//! The tabs of a machine's page.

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
    pub const ALL: [TabId; 5] =
        [TabId::Overview, TabId::Sharing, TabId::Hardware, TabId::Network, TabId::Storage];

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
