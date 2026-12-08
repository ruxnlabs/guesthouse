//! The app's name on the desktop and its built-in icons.

use std::fs;
use std::io;
use std::path::Path;

pub const APP_ID: &str = "io.github.xnixy.Guesthouse";

const ICONS: [(&str, &[u8]); 2] = [
    (
        "hicolor/scalable/apps/io.github.xnixy.Guesthouse.svg",
        include_bytes!("../../app/data/icons/hicolor/scalable/apps/io.github.xnixy.Guesthouse.svg"),
    ),
    (
        "hicolor/scalable/apps/io.github.xnixy.Guesthouse.Screen.svg",
        include_bytes!("../../app/data/icons/hicolor/scalable/apps/io.github.xnixy.Guesthouse.Screen.svg"),
    ),
];

/// Writes the built-in icons into `folder` so docks and taskbars can find them.
pub fn write_icons(folder: &Path) -> io::Result<()> {
    for (name, data) in ICONS {
        let path = folder.join(name);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        if fs::read(&path).ok().as_deref() != Some(data) {
            fs::write(path, data)?;
        }
    }
    Ok(())
}
