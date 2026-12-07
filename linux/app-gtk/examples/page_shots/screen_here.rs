//! A machine's screen as `guesthouse-screen` shows it, in a window of its own: here in the walk's own
//! process, so that the walk can look at it as it does at the library.

use super::walk;
use adw::prelude::*;
use guesthouse_app_gtk::window::{MachineHandle, Window};
use guesthouse_screen::window::Window as ScreenWindow;

pub fn open(window: &Window, machine: &MachineHandle) -> ScreenWindow {
    let application = window.widget().application().and_downcast::<adw::Application>().unwrap();
    let screen = ScreenWindow::new(&application, window.context(), machine.borrow().clone(), None);
    screen.open();
    screen
}

/// The words the screen's window shows.
pub fn text(screen: &ScreenWindow) -> String {
    let mut found = Vec::new();
    walk(screen.widget().upcast_ref(), &mut found);
    found
        .into_iter()
        .filter_map(|widget| widget.downcast::<gtk::Label>().ok())
        .filter(|label| label.is_mapped())
        .map(|label| label.label().to_string())
        .collect::<Vec<_>>()
        .join("\n")
}
