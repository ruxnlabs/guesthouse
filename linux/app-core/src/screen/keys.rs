//! The screen's keys, which a front end names in its settings and its list of shortcuts, and the
//! preference that says where the desktop's own shortcuts go.

use crate::settings::Fields;
use serde_json::Value;

pub const FULLSCREEN_KEYS: &str = "Ctrl+Alt+Return";
/// One key: it captures the mouse, and pressed again it lets go.
pub const CAPTURE_KEYS: &str = "Ctrl+Alt+M";
pub const OVERLAY_KEYS: &str = "Ctrl+Alt+P";
/// The preference that keeps the desktop's shortcuts from a screen that only has the focus. They go
/// to the guest with the focus unless it says so.
pub const SHORTCUTS_ON_FOCUS: &str = "shortcuts_on_focus";

/// A shortcut as a list of them shows it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Shortcut {
    pub title: &'static str,
    /// As GTK writes an accelerator, which also says how to draw the keys.
    pub accelerator: &'static str,
}

/// The screen's shortcuts, in the order a list shows them.
pub const SHORTCUTS: [Shortcut; 4] = [
    Shortcut { title: "Give Back the Keyboard and Leave Fullscreen", accelerator: "<Control><Alt>g" },
    Shortcut { title: "Fullscreen", accelerator: "<Control><Alt>Return" },
    Shortcut { title: "Capture the Mouse", accelerator: "<Control><Alt>m" },
    Shortcut { title: "Performance Overlay", accelerator: "<Control><Alt>p" },
];

/// Whether the desktop's shortcuts go to the guest while its screen only has the focus.
pub fn shortcuts_on_focus(prefs: &Fields) -> bool {
    prefs.get(SHORTCUTS_ON_FOCUS) != Some(&Value::Bool(false))
}
