//! The window's app id, which says it shows a machine's screen, so the compositor can tell the screen
//! from the library: a rule can keep glass and effects off a guest's screen, and give it a border of
//! its own, by this id. Every machine's screen has the same one, apart from the application's own id,
//! which is the machine's (`guesthouse_app_core::screen`).
//!
//! A task bar finds a window's name and icon by the launcher entry of its app id. So the screen's
//! has one too, hidden from menus, written next to the app's other entries, as the app windows viewer
//! writes its programs'. It starts the app, as the screen's program needs a machine.
//!
//! GDK sets the application's id each time the window is mapped, so the wanted one goes on after
//! that. Only Wayland lets a window have an id other than its application's; on X11 the window keeps
//! the application's.

use crate::icons::APP_ID;
use gdk_wayland::WaylandToplevel;
use gtk::prelude::*;
use guesthouse_app_core::app_windows::launcher::GUI_PROGRAM;
use guesthouse_app_core::context::Context;
use guesthouse_app_core::screen::WINDOW_APP_ID;
use std::fs;

const ENTRY_EXTENSION: &str = ".desktop";

fn entry_text(program: &str) -> String {
    format!(
        "[Desktop Entry]\nType=Application\nName=Guesthouse\nComment=A machine's screen\nExec={program}\n\
         Icon={APP_ID}\nTerminal=false\nNoDisplay=true\n"
    )
}

/// Writes the screen's launcher entry, unless it's there as it should be.
fn write_entry(context: &Context) {
    let folder = context.paths.applications();
    let path = folder.join(format!("{WINDOW_APP_ID}{ENTRY_EXTENSION}"));
    let text = entry_text(&context.paths.binary(GUI_PROGRAM).display().to_string());
    if fs::read_to_string(&path).ok().as_deref() != Some(text.as_str()) {
        // Without it the task bar shows no icon for the screen, which is all that's lost.
        let _ = fs::create_dir_all(&folder).and_then(|()| fs::write(&path, text));
    }
}

fn apply(surface: &gtk::gdk::Surface) {
    if surface.is_mapped()
        && let Some(top) = surface.downcast_ref::<WaylandToplevel>()
    {
        top.set_application_id(WINDOW_APP_ID);
    }
}

/// Keeps the screen's id on the window each time it's mapped. Called once, for the screen's window.
pub fn follow(context: &Context, window: &gtk::Window) {
    write_entry(context);
    let hook = |window: &gtk::Window| {
        if let Some(surface) = window.surface() {
            surface.connect_mapped_notify(apply);
        }
    };
    if window.is_realized() {
        hook(window);
    } else {
        window.connect_realize(hook);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_screens_id_is_the_apps_and_its_entry_is_hidden() {
        assert!(WINDOW_APP_ID.starts_with(APP_ID));
        let text = entry_text("/opt/guesthouse/guesthouse");
        assert!(text.contains(&format!("Icon={APP_ID}\n")) && text.contains("NoDisplay=true\n"));
        assert!(text.contains("Exec=/opt/guesthouse/guesthouse\n"));
    }
}
