//! Whether a window has a bar of its own, which the app's window and the screen's both follow.
//!
//! Tide drops the bar when the compositor tiles the window, or always on a compositor that tiles,
//! as that places, moves and closes windows itself. The compositor says a window is tiled by
//! marking all four of its edges as against something. A window snapped to half the screen on a
//! floating desktop is against three, and keeps its bar.

use super::Drawn;
use gtk::gdk;
use gtk::prelude::*;

/// The edges a tiled window is against: all four.
const TILED: gdk::ToplevelState = gdk::ToplevelState::TOP_TILED
    .union(gdk::ToplevelState::BOTTOM_TILED)
    .union(gdk::ToplevelState::LEFT_TILED)
    .union(gdk::ToplevelState::RIGHT_TILED);

/// The window's class while it has no bar of its own.
pub const BARE: &str = "bare";

pub fn is_tiled(state: gdk::ToplevelState) -> bool {
    state.contains(TILED)
}

/// Whether the compositor has this window tiled just now.
pub fn window_is_tiled(window: &impl IsA<gtk::Native>) -> bool {
    window.surface().and_downcast::<gdk::Toplevel>().is_some_and(|toplevel| is_tiled(toplevel.state()))
}

/// Whether a window in this look, tiled or not, has a bar of its own.
pub fn has_bar(drawn: Drawn, tiled: bool, desktop_tiles: bool) -> bool {
    drawn != Drawn::Tide || !(tiled || desktop_tiles)
}

/// Without a bar the compositor places the window, and draws its edge: Tide's style leaves the
/// window's own corners and shadow out by [`BARE`].
pub fn mark_bare(window: &impl IsA<gtk::Widget>, bar: bool) {
    if bar {
        window.remove_css_class(BARE);
    } else {
        window.add_css_class(BARE);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_all_four_edges_are_tiled() {
        assert!(is_tiled(TILED));
        assert!(is_tiled(TILED | gdk::ToplevelState::FOCUSED));
        let half =
            gdk::ToplevelState::TOP_TILED | gdk::ToplevelState::BOTTOM_TILED | gdk::ToplevelState::LEFT_TILED;
        assert!(!is_tiled(half));
    }

    #[test]
    fn tide_drops_the_bar_when_the_compositor_places_the_window() {
        assert!(!has_bar(Drawn::Tide, true, false));
        assert!(!has_bar(Drawn::Tide, false, true));
        assert!(has_bar(Drawn::Tide, false, false));
        assert!(has_bar(Drawn::Kde, true, true));
        assert!(has_bar(Drawn::System, true, true));
    }
}
