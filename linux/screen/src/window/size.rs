//! How big the screen's window opens, per machine, by the Windows viewer's rules
//! (`guesthouse_basics::window_state`, a file `viewer-ID.window` in the app's settings folder). The
//! first open is 80% of the monitor; later opens take the size and maximized state the window had when
//! it last closed, kept to the monitor. Fullscreen is not remembered, as on Windows.
//!
//! Where the window opens is the compositor's: GTK 4 places no window, on Wayland or on X11, so the
//! place in the file is there for the file's shape and never used.
//!
//! The monitor: on Wayland a window learns its monitor only once it is shown, too late for its first
//! size, and GTK knows no work area (the desktop's bars) there. So the window is sized against the
//! largest connected monitor, whole.

use gtk::gdk;
use gtk::prelude::*;
use guesthouse_app_core::context::Context;
use guesthouse_app_core::settings::Fields;
use guesthouse_basics::window_state::{self, RectPx, SavedWindow};
use serde_json::Value;

/// With no monitor to go by: an area whose 80% is the size the window had before, 1120x720.
const NO_MONITOR: RectPx = RectPx { left: 0, top: 0, right: 1400, bottom: 900 };
/// The one size every machine's screen shared before each had its own, which a machine with no size
/// of its own starts from, so that a user's size is not lost.
const OLD_WIDTH: &str = "screen_width";
const OLD_HEIGHT: &str = "screen_height";
const OLD_MAXIMIZED: &str = "screen_maximized";

/// How the window opens for this machine, and that in words for the log.
pub fn opening(context: &Context, machine_id: &str, prefs: &Fields) -> (SavedWindow, String) {
    let own = window_state::read(&context.paths.config, machine_id);
    let old = old_size(prefs);
    let from = match (&own, &old) {
        (Some(_), _) => "its own last size, kept to",
        (None, Some(_)) => "the size every screen had before, kept to",
        (None, None) => "80% of",
    };
    let monitor = gdk::Display::default().and_then(|display| largest_monitor(&display));
    let work = monitor.unwrap_or(NO_MONITOR);
    let on = match monitor {
        Some(_) => format!("the largest monitor, {}x{}", work.width(), work.height()),
        None => "no monitor known".to_owned(),
    };
    let opened = choose(own, old, work);
    let maximized = if opened.maximized { ", maximized" } else { "" };
    let words =
        format!("screen: the window opens at {}x{}{maximized}: {from} {on}", opened.width, opened.height);
    (opened, words)
}

/// Saves how the window is as it closes. Its default size is its size when not maximized or
/// fullscreen (GTK keeps it so), which is what the next open takes.
pub fn remember(
    context: &Context,
    machine_id: &str,
    window: &gtk::Window,
    opened: SavedWindow,
) -> std::io::Result<()> {
    let state = closing(opened, window.default_size(), window.is_maximized());
    window_state::write(&context.paths.config, machine_id, state)
}

fn choose(own: Option<SavedWindow>, old: Option<SavedWindow>, work: RectPx) -> SavedWindow {
    match own.or(old) {
        Some(saved) => window_state::clamp_to_work(saved, work),
        None => window_state::default_window(work),
    }
}

fn closing(opened: SavedWindow, (width, height): (i32, i32), maximized: bool) -> SavedWindow {
    let size = |now: i32, before: u32| u32::try_from(now).ok().filter(|now| *now > 0).unwrap_or(before);
    SavedWindow { width: size(width, opened.width), height: size(height, opened.height), maximized, ..opened }
}

fn old_size(prefs: &Fields) -> Option<SavedWindow> {
    let number =
        |name: &str| prefs.get(name).and_then(Value::as_u64).and_then(|value| u32::try_from(value).ok());
    let maximized = prefs.get(OLD_MAXIMIZED) == Some(&Value::Bool(true));
    match (number(OLD_WIDTH), number(OLD_HEIGHT)) {
        (Some(width), Some(height)) => Some(SavedWindow { x: 0, y: 0, width, height, maximized }),
        _ if maximized => Some(SavedWindow { maximized, ..window_state::default_window(NO_MONITOR) }),
        _ => None,
    }
}

fn largest_monitor(display: &gdk::Display) -> Option<RectPx> {
    let monitors = display.monitors();
    let area = monitors
        .iter::<gdk::Monitor>()
        .flatten()
        .map(|monitor| monitor.geometry())
        .max_by_key(|area| i64::from(area.width()) * i64::from(area.height()))?;
    Some(RectPx {
        left: area.x(),
        top: area.y(),
        right: area.x() + area.width(),
        bottom: area.y() + area.height(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const FHD: RectPx = RectPx { left: 0, top: 0, right: 1920, bottom: 1080 };

    fn fields(value: Value) -> Fields {
        let Value::Object(fields) = value else { unreachable!() };
        fields
    }

    #[test]
    fn a_first_open_is_eighty_percent_of_the_monitor() {
        let opened = choose(None, None, FHD);
        assert_eq!((opened.width, opened.height, opened.maximized), (1536, 864, false));
    }

    #[test]
    fn no_monitor_opens_at_the_old_default() {
        let opened = choose(None, None, NO_MONITOR);
        assert_eq!((opened.width, opened.height), (1120, 720));
    }

    #[test]
    fn a_machine_s_own_size_comes_before_the_old_shared_one_and_stays_on_the_monitor() {
        let own = SavedWindow { x: 0, y: 0, width: 3000, height: 700, maximized: true };
        let old = SavedWindow { x: 0, y: 0, width: 800, height: 600, maximized: false };
        let opened = choose(Some(own), Some(old), FHD);
        assert_eq!((opened.width, opened.height, opened.maximized), (1920, 700, true));
        let opened = choose(None, Some(old), FHD);
        assert_eq!((opened.width, opened.height, opened.maximized), (800, 600, false));
    }

    #[test]
    fn the_old_shared_size_is_read() {
        let prefs = fields(json!({ "screen_width": 1300, "screen_height": 800, "screen_maximized": false }));
        let old = old_size(&prefs).map(|old| (old.width, old.height, old.maximized));
        assert_eq!(old, Some((1300, 800, false)));
        let maximized = old_size(&fields(json!({ "screen_maximized": true }))).map(|old| old.maximized);
        assert_eq!(maximized, Some(true));
        assert_eq!(old_size(&fields(json!({ "width": 1120, "height": 720 }))), None);
    }

    #[test]
    fn closing_keeps_the_size_when_not_maximized_and_the_open_size_when_gtk_has_none() {
        let opened = choose(None, None, FHD);
        let closed = closing(opened, (1200, 750), true);
        assert_eq!((closed.width, closed.height, closed.maximized), (1200, 750, true));
        let closed = closing(opened, (0, -1), false);
        assert_eq!((closed.width, closed.height), (opened.width, opened.height));
    }
}
