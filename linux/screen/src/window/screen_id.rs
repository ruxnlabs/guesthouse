//! The launcher entry of the screen's application id (`WINDOW_APP_ID`), which every screen's window
//! has, whatever its machine, so the desktop sees one application. A task bar finds a window's name
//! and icon by that entry, and GNOME keeps one answer for all screens by it, as to a screen that asks
//! to keep the desktop's shortcuts. It is hidden from menus, written next to the app's other entries,
//! as the app windows viewer writes its programs'. It starts the app, as the screen's program needs a
//! machine. GTK gives the window the application's id itself, on Wayland and X11. Its name and icon
//! are the screens' own, so a dock tells the screens from the app; the icon is named for the id, and
//! is installed with the app's (`linux/app/data/icons`) and built in (`icons`).

use guesthouse_app_core::app_windows::launcher::GUI_PROGRAM;
use guesthouse_app_core::context::Context;
use guesthouse_app_core::screen::WINDOW_APP_ID;
use std::fs;

const ENTRY_EXTENSION: &str = ".desktop";

fn entry_text(program: &str) -> String {
    format!(
        "[Desktop Entry]\nType=Application\nName=Guesthouse Screen\nComment=A machine's screen\n\
         Exec={program}\nIcon={WINDOW_APP_ID}\nTerminal=false\nNoDisplay=true\n"
    )
}

/// Writes the screen's launcher entry, unless it's there as it should be.
pub fn write_entry(context: &Context) {
    let folder = context.paths.applications();
    let path = folder.join(format!("{WINDOW_APP_ID}{ENTRY_EXTENSION}"));
    let text = entry_text(&context.paths.binary(GUI_PROGRAM).display().to_string());
    if fs::read_to_string(&path).ok().as_deref() != Some(text.as_str()) {
        // Without it the task bar shows no icon for the screen, which is all that's lost.
        let _ = fs::create_dir_all(&folder).and_then(|()| fs::write(&path, text));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_screens_id_is_the_apps_and_its_entry_is_hidden() {
        assert!(WINDOW_APP_ID.starts_with(crate::icons::APP_ID));
        let text = entry_text("/opt/guesthouse/guesthouse");
        assert!(text.contains(&format!("Icon={WINDOW_APP_ID}\n")) && text.contains("NoDisplay=true\n"));
        assert!(text.contains("Name=Guesthouse Screen\n"));
        assert!(text.contains("Exec=/opt/guesthouse/guesthouse\n"));
    }
}
