//! The window keeping in step with the look: how the library is arranged, how big its cards are, and
//! whether the window has a bar of its own (`theme::bar`).

use super::Window;
use super::library_page::Arrangement;
use crate::theme::bar::{has_bar, mark_bare, window_is_tiled};
use crate::theme::{self, Drawn};
use adw::prelude::*;
use gtk::gdk;

fn arrangement(drawn: Drawn) -> Arrangement {
    match drawn {
        Drawn::System => Arrangement::Rail,
        Drawn::Tide | Drawn::Kde => Arrangement::Sidebar,
    }
}

/// Whether a layout of the window's buttons, like `icon:minimize,close`, shows the app's icon.
fn shows_icon(layout: &str) -> bool {
    layout.split([':', ',']).any(|button| button.trim() == "icon")
}

/// Whether the cards are lines of a sidebar in the look that draws the app now.
pub fn compact_cards() -> bool {
    arrangement(theme::drawn()) == Arrangement::Sidebar
}

impl Window {
    /// Whether the compositor has the window tiled just now.
    pub fn is_tiled(&self) -> bool {
        window_is_tiled(&self.0.window)
    }

    /// Whether the window has a bar of its own just now, for the pages in it.
    pub fn has_bar(&self) -> bool {
        has_bar(theme::drawn(), self.is_tiled(), theme::desktop_tiles())
    }

    /// Puts the library and its cards in the arrangement the look has, and the bar where it goes.
    pub(super) fn follow_look(&self) {
        let arrangement = arrangement(theme::drawn());
        self.0.library.arrange(arrangement);
        for card in self.0.cards.borrow().values() {
            card.set_compact(arrangement == Arrangement::Sidebar);
        }
        let bar = self.has_bar();
        self.0.library.set_bar_shown(bar);
        mark_bare(&self.0.window, bar);
        let layout = gtk::Settings::default().and_then(|settings| settings.gtk_decoration_layout());
        self.0.library.set_brand_icon_shown(!layout.is_some_and(|layout| shows_icon(&layout)));
    }

    /// Follows the look from now on, as the preferences change it and the compositor tiles the window.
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_icon_in_the_buttons_is_seen() {
        assert!(shows_icon("icon:minimize,maximize,close"));
        assert!(!shows_icon(":minimize,maximize,close"));
        assert!(!shows_icon("appmenu:close"));
    }
}
