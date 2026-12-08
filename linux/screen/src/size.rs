//! Opening size and persistence for a machine's screen window, using `guesthouse_basics::window_state`.

use guesthouse_app_core::context::Context;
use guesthouse_app_core::screen::monitors::Monitor;
use guesthouse_app_core::settings::Fields;
use guesthouse_basics::window_state::{self, RectPx, SavedWindow};
use serde_json::Value;

const NO_MONITOR: RectPx = RectPx { left: 0, top: 0, right: 1400, bottom: 900 };
const OLD_WIDTH: &str = "screen_width";
const OLD_HEIGHT: &str = "screen_height";
const OLD_MAXIMIZED: &str = "screen_maximized";

/// How the window opens for this machine, and a log line describing the choice.
pub fn opening(
    context: &Context,
    machine_id: &str,
    prefs: &Fields,
    monitors: &[Monitor],
) -> (SavedWindow, String) {
    let own = window_state::read(&context.paths.config, machine_id);
    let old = old_size(prefs);
    let from = match (&own, &old) {
        (Some(_), _) => "its own last size, kept to",
        (None, Some(_)) => "the size every screen had before, kept to",
        (None, None) => "80% of",
    };
    let monitor = largest_monitor(monitors);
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

/// Saves the window's non-maximized size and maximized flag on close.
pub fn remember(
    context: &Context,
    machine_id: &str,
    size: (i32, i32),
    maximized: bool,
    opened: SavedWindow,
) -> std::io::Result<()> {
    let state = closing(opened, size, maximized);
    window_state::write(&context.paths.config, machine_id, state)
}

fn choose(own: Option<SavedWindow>, old: Option<SavedWindow>, work: RectPx) -> SavedWindow {
    match own.or(old) {
        Some(saved) => window_state::clamp_to_work(saved, work),
        None => window_state::default_window(work),
    }
}

fn closing(opened: SavedWindow, (width, height): (i32, i32), maximized: bool) -> SavedWindow {
    let side = |now: i32, before: u32| u32::try_from(now).ok().filter(|now| *now > 0).unwrap_or(before);
    SavedWindow { width: side(width, opened.width), height: side(height, opened.height), maximized, ..opened }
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

fn largest_monitor(monitors: &[Monitor]) -> Option<RectPx> {
    let m = monitors.iter().max_by_key(|m| i64::from(m.width) * i64::from(m.height))?;
    if m.width <= 0 || m.height <= 0 {
        return None;
    }
    Some(RectPx { left: m.x, top: m.y, right: m.x + m.width, bottom: m.y + m.height })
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
    fn closing_keeps_the_size_when_not_maximized() {
        let opened = choose(None, None, FHD);
        let closed = closing(opened, (1200, 750), true);
        assert_eq!((closed.width, closed.height, closed.maximized), (1200, 750, true));
        let closed = closing(opened, (0, -1), false);
        assert_eq!((closed.width, closed.height), (opened.width, opened.height));
    }
}
