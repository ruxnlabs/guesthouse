//! The screen's window keeping in step with the look, and with how the compositor holds the window:
//! whether it has a bar of its own (`theme::bar`).

use super::Window;
use crate::theme::{self, bar};
use adw::prelude::*;
use gtk::gdk;

impl Window {
    /// Whether the window has a bar of its own just now, for the screen in it.
    pub fn has_bar(&self) -> bool {
        bar::has_bar(theme::drawn(), bar::window_is_tiled(&self.0.window), theme::desktop_tiles())
    }

    fn follow_look(&self) {
        bar::mark_bare(&self.0.window, self.has_bar());
        let page = self.0.page.borrow().clone();
        if let Some(page) = page {
            page.follow_look();
        }
    }

    /// Follows the look from now on, as the compositor tiles the window.
    pub(super) fn watch_look(&self) {
        let this = self.clone();
        theme::connect_changed(move |_| this.follow_look());
        let this = self.clone();
        self.0.window.connect_realize(move |window| {
            let Some(toplevel) = window.surface().and_downcast::<gdk::Toplevel>() else { return };
            let tiled = this.clone();
            toplevel.connect_state_notify(move |_| tiled.follow_look());
        });
        self.follow_look();
    }
}
