//! The viewer's bar, with no Windows in it: when it shows over the guest's picture, where its parts
//! are, and what a point in the window hits. The same rules as the Linux viewer's bar
//! (`linux/app-gtk/src/viewer/mod.rs`, `pill.rs`): a pill along the top edge with the machine's name, a
//! hint, fullscreen, More, and the window's own buttons. While it's kept (the per-machine setting)
//! it always shows; otherwise it comes when the pointer rests at the top edge and goes when the
//! pointer moves below it or leaves the window. In fullscreen it comes at once at the very top.

use std::path::Path;
use std::time::{Duration, Instant};

/// How near the window's top the pointer rests to call the bar, and for how long, in pixels at 96
/// DPI as all the bar's sizes. Wider than the Linux viewer's 6: here the window's top 4 pixels are
/// its resizing edge, so 6 left the bar a sliver (seen: it came only on the resizing edge).
pub const WINDOW_TOP_EDGE: i32 = 16;
pub const REST: Duration = Duration::from_millis(300);
/// In fullscreen the very top calls it at once.
pub const FULLSCREEN_TOP_EDGE: i32 = 2;
/// How long after the pointer leaves the window the bar goes.
pub const LEFT: Duration = Duration::from_millis(600);

/// The bar's sizes, in pixels at 96 DPI (the Linux viewer's CSS).
pub const MARGIN: f32 = 10.0;
pub const PADDING: f32 = 5.0;
pub const SPACING: f32 = 4.0;
pub const BUTTON: f32 = 36.0;
/// The hint keeps one width, so the buttons after it don't move under the pointer.
pub const HINT_CHARS: usize = 44;
/// How far in from the window's edge a press resizes, and how far along an edge counts as a corner.
pub const EDGE: i32 = 4;
pub const CORNER: i32 = 14;

/// What a point hits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Hit {
    /// The guest's picture: the pointer and its buttons go to the guest.
    Guest,
    /// The bar outside its buttons: dragging moves the window.
    Drag,
    Fullscreen,
    More,
    Minimize,
    Maximize,
    Close,
    /// A window edge or corner, for resizing.
    Edge(Edge),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Edge {
    Left,
    Right,
    Top,
    Bottom,
    TopLeft,
    TopRight,
    BottomLeft,
    BottomRight,
}

/// A rectangle in the window's client pixels.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Rect {
    pub left: f32,
    pub top: f32,
    pub right: f32,
    pub bottom: f32,
}

impl Rect {
    pub fn contains(&self, x: f32, y: f32) -> bool {
        x >= self.left && x < self.right && y >= self.top && y < self.bottom
    }

    pub fn width(&self) -> f32 {
        self.right - self.left
    }
}

/// Where the bar's parts are, for a window `width` pixels wide at `scale` (DPI / 96), with the
/// name and hint texts this wide (measured by the drawing side, in pixels).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Layout {
    pub pill: Rect,
    pub name: Rect,
    pub hint: Rect,
    pub separator: Rect,
    pub buttons: Vec<(Hit, Rect)>,
}

impl Layout {
    pub fn new(width: f32, scale: f32, name_width: f32, hint_width: f32) -> Self {
        let (margin, padding, spacing, button) =
            (MARGIN * scale, PADDING * scale, SPACING * scale, BUTTON * scale);
        let hits = [Hit::Fullscreen, Hit::More, Hit::Minimize, Hit::Maximize, Hit::Close];
        let separator_width = 1.0 * scale + 8.0 * scale;
        let inner = name_width
            + spacing
            + hint_width
            + spacing
            + separator_width
            + spacing
            + hits.len() as f32 * button
            + (hits.len() - 1) as f32 * spacing;
        let pill_width = (inner + 2.0 * padding).min(width - 2.0 * margin).max(0.0);
        let left = ((width - pill_width) / 2.0).round();
        let top = margin;
        let height = button + 2.0 * padding;
        let pill = Rect { left, top, right: left + pill_width, bottom: top + height };
        let row_top = top + padding;
        let row = |from: f32, to: f32| Rect { left: from, top: row_top, right: to, bottom: row_top + button };
        let mut at = left + padding;
        let name = row(at, at + name_width);
        at = name.right + spacing;
        let hint = row(at, at + hint_width);
        at = hint.right + spacing;
        let separator = row(at, at + separator_width);
        at = separator.right + spacing;
        let mut buttons = Vec::with_capacity(hits.len());
        for hit in hits {
            buttons.push((hit, row(at, at + button)));
            at += button + spacing;
        }
        Self { pill, name, hint, separator, buttons }
    }

    /// What the point hits on the bar, if it's on the bar.
    pub fn hit(&self, x: f32, y: f32) -> Option<Hit> {
        if !self.pill.contains(x, y) {
            return None;
        }
        Some(self.buttons.iter().find(|(_, rect)| rect.contains(x, y)).map_or(Hit::Drag, |(hit, _)| *hit))
    }

    pub fn bottom(&self) -> f32 {
        self.pill.bottom
    }
}

/// The window edge a point is on, for resizing a window `width` x `height` (not when maximized or
/// fullscreen, which the caller checks).
pub fn edge(x: i32, y: i32, width: i32, height: i32) -> Option<Edge> {
    let near = |point: i32, size: i32| (point < EDGE, point >= size - EDGE);
    let corner = |point: i32, size: i32| (point < CORNER, point >= size - CORNER);
    let (left, right) = near(x, width);
    let (top, bottom) = near(y, height);
    let (left_corner, right_corner) = corner(x, width);
    let (top_corner, bottom_corner) = corner(y, height);
    Some(match () {
        _ if (top && left_corner) || (left && top_corner) => Edge::TopLeft,
        _ if (top && right_corner) || (right && top_corner) => Edge::TopRight,
        _ if (bottom && left_corner) || (left && bottom_corner) => Edge::BottomLeft,
        _ if (bottom && right_corner) || (right && bottom_corner) => Edge::BottomRight,
        _ if left => Edge::Left,
        _ if right => Edge::Right,
        _ if top => Edge::Top,
        _ if bottom => Edge::Bottom,
        _ => return None,
    })
}

/// When the bar shows.
#[derive(Debug, Default)]
pub struct Bar {
    /// Shown now while the setting hides it (summoned).
    summoned: bool,
    /// Since when the pointer has rested at the top edge.
    resting_since: Option<Instant>,
    /// When the pointer left the window.
    left_at: Option<Instant>,
}

/// What decides the bar besides the pointer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Situation {
    /// The setting: the bar is kept.
    pub kept: bool,
    pub fullscreen: bool,
    /// The guest's picture has come. Until then the bar always shows.
    pub has_picture: bool,
    /// The More menu is open.
    pub menu_open: bool,
}

impl Bar {
    pub fn shown(&self, situation: Situation) -> bool {
        let hides = situation.fullscreen || !situation.kept;
        !hides || !situation.has_picture || situation.menu_open || self.summoned
    }

    /// The pointer is at `y` in the window; the bar, when shown, reaches down to `bar_bottom`, both
    /// in pixels at 96 DPI. True when the bar changed.
    pub fn pointer_at(&mut self, y: i32, bar_bottom: i32, situation: Situation, now: Instant) -> bool {
        let before = self.shown(situation);
        self.left_at = None;
        if self.summoned {
            if y > bar_bottom && !situation.menu_open {
                self.summoned = false;
            }
        } else if situation.fullscreen {
            if y <= FULLSCREEN_TOP_EDGE {
                self.summoned = true;
            }
        } else if y <= WINDOW_TOP_EDGE {
            self.resting_since.get_or_insert(now);
        } else {
            self.resting_since = None;
        }
        self.shown(situation) != before
    }

    pub fn pointer_left(&mut self, now: Instant) {
        self.resting_since = None;
        self.left_at.get_or_insert(now);
    }

    /// Time has passed: a rest long enough summons, a leave long enough dismisses (never in
    /// fullscreen). True when the bar changed.
    pub fn tick(&mut self, situation: Situation, now: Instant) -> bool {
        let before = self.shown(situation);
        if let Some(since) = self.resting_since
            && now.duration_since(since) >= REST
        {
            self.summoned = true;
            self.resting_since = None;
        }
        if let Some(left) = self.left_at
            && now.duration_since(left) >= LEFT
        {
            // In fullscreen the bar stays until the pointer is back; the timer is done either way,
            // or the loop would wake at once forever. While the menu is open the loop doesn't run.
            if situation.fullscreen {
                self.left_at = None;
            } else if !situation.menu_open {
                self.summoned = false;
                self.left_at = None;
            }
        }
        self.shown(situation) != before
    }

    /// When to tick next, if anything waits on time.
    pub fn next_tick(&self) -> Option<Instant> {
        let rest = self.resting_since.map(|since| since + REST);
        let leave = self.left_at.filter(|_| self.summoned).map(|left| left + LEFT);
        match (rest, leave) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    /// Shown now until the pointer moves below it or leaves (the setting just turned off under the
    /// pointer).
    pub fn summon(&mut self) {
        self.summoned = true;
    }

    /// The bar goes now (a click on the picture, fullscreen changing).
    pub fn dismiss(&mut self) {
        self.summoned = false;
        self.resting_since = None;
        self.left_at = None;
    }
}

/// The machine's setting, kept in `folder` (the viewer's, `%LOCALAPPDATA%\Guesthouse`) as
/// `viewer-NAME.bar`, which says `kept` or `hidden`. Hidden until the person keeps it.
pub fn read_kept(folder: &Path, name: &str) -> bool {
    std::fs::read_to_string(folder.join(setting_file(name))).is_ok_and(|said| said.trim() == "kept")
}

pub fn write_kept(folder: &Path, name: &str, kept: bool) -> std::io::Result<()> {
    std::fs::create_dir_all(folder)?;
    std::fs::write(
        folder.join(setting_file(name)),
        if kept {
            "kept
"
        } else {
            "hidden
"
        },
    )
}

fn setting_file(name: &str) -> String {
    let safe: String = name.chars().map(|c| if c.is_alphanumeric() || c == '-' { c } else { '_' }).collect();
    format!("viewer-{safe}.bar")
}

#[cfg(test)]
mod tests;
