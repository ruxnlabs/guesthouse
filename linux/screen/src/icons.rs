//! The app's name on the desktop and its own icons, which the screen and the app both show.

use std::fs;
use std::io;
use std::path::Path;

pub const APP_ID: &str = "io.github.xnixy.Guesthouse";
/// Built in, so the app has its icon however it was started. GTK only reads icons from a folder.
const ICONS: [(&str, &[u8]); 11] = [
    (
        "hicolor/scalable/apps/io.github.xnixy.Guesthouse.svg",
        include_bytes!("../../app/data/icons/hicolor/scalable/apps/io.github.xnixy.Guesthouse.svg"),
    ),
    // The screens' own, named for their application id (`WINDOW_APP_ID`), as their launcher entry is.
    (
        "hicolor/scalable/apps/io.github.xnixy.Guesthouse.Screen.svg",
        include_bytes!("../../app/data/icons/hicolor/scalable/apps/io.github.xnixy.Guesthouse.Screen.svg"),
    ),
    (
        "hicolor/symbolic/apps/io.github.xnixy.Guesthouse-symbolic.svg",
        include_bytes!("../../app/data/icons/hicolor/symbolic/apps/io.github.xnixy.Guesthouse-symbolic.svg"),
    ),
    (
        "hicolor/symbolic/apps/io.github.xnixy.Guesthouse-window-symbolic.svg",
        include_bytes!(
            "../../app/data/icons/hicolor/symbolic/apps/io.github.xnixy.Guesthouse-window-symbolic.svg"
        ),
    ),
    (
        "hicolor/symbolic/apps/io.github.xnixy.Guesthouse-terminal-symbolic.svg",
        include_bytes!(
            "../../app/data/icons/hicolor/symbolic/apps/io.github.xnixy.Guesthouse-terminal-symbolic.svg"
        ),
    ),
    (
        "hicolor/symbolic/apps/io.github.xnixy.Guesthouse-phone-symbolic.svg",
        include_bytes!(
            "../../app/data/icons/hicolor/symbolic/apps/io.github.xnixy.Guesthouse-phone-symbolic.svg"
        ),
    ),
    (
        "hicolor/symbolic/apps/io.github.xnixy.Guesthouse-display-symbolic.svg",
        include_bytes!(
            "../../app/data/icons/hicolor/symbolic/apps/io.github.xnixy.Guesthouse-display-symbolic.svg"
        ),
    ),
    (
        "hicolor/symbolic/apps/io.github.xnixy.Guesthouse-disc-symbolic.svg",
        include_bytes!(
            "../../app/data/icons/hicolor/symbolic/apps/io.github.xnixy.Guesthouse-disc-symbolic.svg"
        ),
    ),
    (
        "hicolor/symbolic/apps/io.github.xnixy.Guesthouse-import-symbolic.svg",
        include_bytes!(
            "../../app/data/icons/hicolor/symbolic/apps/io.github.xnixy.Guesthouse-import-symbolic.svg"
        ),
    ),
    (
        "hicolor/symbolic/apps/io.github.xnixy.Guesthouse-web-symbolic.svg",
        include_bytes!(
            "../../app/data/icons/hicolor/symbolic/apps/io.github.xnixy.Guesthouse-web-symbolic.svg"
        ),
    ),
    (
        "hicolor/symbolic/apps/io.github.xnixy.Guesthouse-app-symbolic.svg",
        include_bytes!(
            "../../app/data/icons/hicolor/symbolic/apps/io.github.xnixy.Guesthouse-app-symbolic.svg"
        ),
    ),
];

/// The app's own symbolic icons, so nothing the app draws depends on the user's icon theme.
pub mod own_icon {
    pub const WINDOW: &str = "io.github.xnixy.Guesthouse-window-symbolic";
    pub const TERMINAL: &str = "io.github.xnixy.Guesthouse-terminal-symbolic";
    pub const PHONE: &str = "io.github.xnixy.Guesthouse-phone-symbolic";
    pub const DISPLAY: &str = "io.github.xnixy.Guesthouse-display-symbolic";
    pub const DISC: &str = "io.github.xnixy.Guesthouse-disc-symbolic";
    pub const IMPORT: &str = "io.github.xnixy.Guesthouse-import-symbolic";
    pub const WEB: &str = "io.github.xnixy.Guesthouse-web-symbolic";
    pub const APP: &str = "io.github.xnixy.Guesthouse-app-symbolic";
}

fn write_icons(folder: &Path) -> io::Result<()> {
    for (name, data) in ICONS {
        let path = folder.join(name);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(path, data)?;
    }
    Ok(())
}

/// So the icon shows before anything has installed it: written to `icons`, and looked for there.
pub fn use_built_in_icons(icons: &Path) {
    use_built_in_icons_as(icons, APP_ID);
}

/// As `use_built_in_icons`, with `icon` for the windows' own, as a screen's is the screens' icon.
pub fn use_built_in_icons_as(icons: &Path, icon: &str) {
    if write_icons(icons).is_ok()
        && let Some(display) = gtk::gdk::Display::default()
    {
        gtk::IconTheme::for_display(&display).add_search_path(icons);
    }
    gtk::Window::set_default_icon_name(icon);
}
