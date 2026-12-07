//! The window's own minimize, maximize and close buttons, in the app's style: compact rounded hover
//! shapes inset from the window's edge, thin-line glyphs, close in the danger colour on hover. The
//! drawing is the same on every OS. What differs stays outside: which buttons there are and on which
//! side (`ButtonLayout`), and how a press reaches the window (the `hook` the titlebar passes: click
//! handlers on Linux, `WindowControlArea` hit-test regions on Windows, so Snap Layouts still work).

use crate::theme::Palette;
use gpui::{
    Bounds, Div, InteractiveElement, ParentElement, PathBuilder, Pixels, Rgba, Stateful, Styled, Window,
    canvas, div, fill, point, px,
};

/// One of the window's buttons.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WindowButton {
    Minimize,
    Maximize,
    Close,
}

/// Which buttons the window has on each side of its titlebar, in their order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ButtonLayout {
    pub left: Vec<WindowButton>,
    pub right: Vec<WindowButton>,
}

impl Default for ButtonLayout {
    /// Minimize, maximize and close on the right: Windows', and where a desktop says nothing.
    fn default() -> Self {
        Self {
            left: Vec::new(),
            right: vec![WindowButton::Minimize, WindowButton::Maximize, WindowButton::Close],
        }
    }
}

impl ButtonLayout {
    /// A desktop's layout as GNOME and GTK write it, `"appmenu:minimize,maximize,close"`: the left
    /// side before the colon, the right after. Names other than the three buttons are skipped.
    pub fn parse(layout: &str) -> Self {
        let (left, right) = layout.split_once(':').unwrap_or((layout, ""));
        let side = |names: &str| {
            names
                .split(',')
                .filter_map(|name| match name.trim() {
                    "minimize" => Some(WindowButton::Minimize),
                    "maximize" => Some(WindowButton::Maximize),
                    "close" => Some(WindowButton::Close),
                    _ => None,
                })
                .collect()
        };
        Self { left: side(left), right: side(right) }
    }
}

const BUTTON_W: f32 = 32.0;
const BUTTON_H: f32 = 28.0;
/// Glyphs are drawn in a box this wide, centred in the button.
const GLYPH: f32 = 10.0;

/// The buttons in `buttons`' order, each made pressable by `hook` (which gets the button and its
/// element). `maximized` draws restore in place of maximize.
pub fn window_buttons(
    buttons: &[WindowButton],
    maximized: bool,
    p: &Palette,
    hook: &dyn Fn(WindowButton, Stateful<Div>) -> Stateful<Div>,
) -> Div {
    let mut row = div().flex().flex_shrink_0().items_center().gap(px(4.0));
    for &button in buttons {
        row = row.child(hook(button, window_button(button, maximized, p)));
    }
    row
}

fn window_button(button: WindowButton, maximized: bool, p: &Palette) -> Stateful<Div> {
    let id = match button {
        WindowButton::Minimize => "win-min",
        WindowButton::Maximize => "win-max",
        WindowButton::Close => "win-close",
    };
    let close = button == WindowButton::Close;
    let (rest_fg, hover_fg, hover_bg) =
        if close { (p.subtext, p.on_accent, p.red) } else { (p.subtext, p.text, p.hover_bg) };
    div()
        .id(id)
        .w(px(BUTTON_W))
        .h(px(BUTTON_H))
        .flex_shrink_0()
        // The hover style is what makes the window draw again when the pointer comes and goes.
        .hover(|s| s.opacity(1.0))
        .child(
            canvas(
                |_, _, _| {},
                move |bounds, _, window, _| {
                    let hovered = bounds.contains(&window.mouse_position());
                    if hovered {
                        window.paint_quad(fill(bounds, hover_bg).corner_radii(px(7.0)));
                    }
                    paint_glyph(button, maximized, bounds, if hovered { hover_fg } else { rest_fg }, window);
                },
            )
            .size_full(),
        )
}

/// The glyph's thin lines, inside a `GLYPH`-wide box at the centre of `bounds`.
fn paint_glyph(
    button: WindowButton,
    maximized: bool,
    bounds: Bounds<Pixels>,
    color: Rgba,
    window: &mut Window,
) {
    let c = bounds.center();
    let h = px(GLYPH / 2.0);
    let (l, r, t, b) = (c.x - h, c.x + h, c.y - h, c.y + h);
    let stroke = px(1.0);
    let mut path = PathBuilder::stroke(stroke);
    match button {
        WindowButton::Minimize => {
            path.move_to(point(l, c.y));
            path.line_to(point(r, c.y));
        }
        WindowButton::Maximize if !maximized => {
            window.paint_quad(outline(Bounds::from_corners(point(l, t), point(r, b)), color, stroke));
            return;
        }
        WindowButton::Maximize => {
            // Restore: a smaller square in front, the corner of one behind it.
            let o = px(2.5);
            window.paint_quad(outline(Bounds::from_corners(point(l, t + o), point(r - o, b)), color, stroke));
            path.move_to(point(l + o, t + o));
            path.line_to(point(l + o, t));
            path.line_to(point(r, t));
            path.line_to(point(r, b - o));
            path.line_to(point(r - o, b - o));
        }
        WindowButton::Close => {
            path.move_to(point(l, t));
            path.line_to(point(r, b));
            path.move_to(point(r, t));
            path.line_to(point(l, b));
        }
    }
    if let Ok(path) = path.build() {
        window.paint_path(path, color);
    }
}

fn outline(bounds: Bounds<Pixels>, color: Rgba, width: Pixels) -> gpui::PaintQuad {
    gpui::quad(bounds, px(1.5), gpui::transparent_black(), width, color, gpui::BorderStyle::Solid)
}

#[cfg(test)]
mod tests {
    use super::*;
    use WindowButton::*;

    #[test]
    fn desktop_layouts() {
        assert_eq!(ButtonLayout::parse("appmenu:close"), ButtonLayout { left: vec![], right: vec![Close] });
        assert_eq!(
            ButtonLayout::parse("close,minimize,maximize:"),
            ButtonLayout { left: vec![Close, Minimize, Maximize], right: vec![] }
        );
        assert_eq!(
            ButtonLayout::parse("icon:minimize,maximize,close"),
            ButtonLayout { left: vec![], right: vec![Minimize, Maximize, Close] }
        );
        assert_eq!(ButtonLayout::parse(""), ButtonLayout { left: vec![], right: vec![] });
        assert_eq!(ButtonLayout::default().right, vec![Minimize, Maximize, Close]);
    }
}
