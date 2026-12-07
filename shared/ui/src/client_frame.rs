//! Linux window frame drawn by the app: a shadow and resize edges around the window, the titlebar's
//! move and maximize, and its caption buttons. Wayland compositors such as GNOME's draw no frame for
//! a window, and GPUI's `WindowControlArea` is a Windows hit test that does nothing here, so the
//! window does it all itself, as GPUI's `window_shadow` example does.

use crate::model::UiAction;
use crate::theme::Palette;
use gpui::{
    Bounds, CursorStyle, Decorations, Div, HitboxBehavior, Hsla, InteractiveElement, IntoElement,
    MouseButton, ParentElement, Pixels, Point, ResizeEdge, Size, StatefulInteractiveElement, Styled, Window,
    canvas, div, point, px,
};

/// Width of the shadow around a floating window, which is also where a drag resizes it.
const INSET: f32 = 10.0;
const TITLEBAR_HEIGHT: f32 = 44.0;

/// How the view's actions reach it from an element's handler.
type WindowEmit = Box<dyn Fn(UiAction, &mut Window, &mut gpui::App)>;

/// Makes a titlebar area move the window on a drag, maximize it on a double click, and open the
/// compositor's window menu on a right click.
pub fn drag_to_move(area: Div) -> Div {
    area.on_mouse_down(MouseButton::Left, |event, window, _| {
        if event.click_count >= 2 {
            window.zoom_window();
        } else {
            window.start_window_move();
        }
    })
    .on_mouse_down(MouseButton::Right, |event, window, _| window.show_window_menu(event.position))
}

/// Minimize, maximize and close, each sending the action the window's own buttons send.
pub fn caption_buttons(p: &Palette, emit_clone: impl Fn() -> WindowEmit + Copy) -> Div {
    div()
        .flex()
        .items_center()
        .ml(px(6.0))
        .child(caption_button("win-min", "—", UiAction::MinimizeWindow, false, p, emit_clone()))
        .child(caption_button("win-max", "□", UiAction::MaximizeOrRestoreWindow, false, p, emit_clone()))
        .child(caption_button("win-close", "×", UiAction::CloseWindow, true, p, emit_clone()))
}

fn caption_button(
    id: &'static str,
    label: &'static str,
    action: UiAction,
    is_close: bool,
    p: &Palette,
    emit: WindowEmit,
) -> impl IntoElement {
    let hover_bg = if is_close { p.red } else { p.hover_bg };
    let hover_fg = if is_close { p.on_accent } else { p.text };

    div()
        .id(id)
        .w(px(36.0))
        .h(px(TITLEBAR_HEIGHT - 1.0))
        .flex()
        .items_center()
        .justify_center()
        .cursor(CursorStyle::PointingHand)
        .text_size(px(12.0))
        .text_color(p.subtext)
        .hover(move |s| s.bg(hover_bg).text_color(hover_fg))
        .on_click(move |_, w, cx| emit(action.clone(), w, cx))
        .child(label)
}

/// Puts the window's content inside the frame. With server decorations (an X11 session without a
/// compositor) the content is the whole window, as on Windows.
pub fn framed(content: Div, p: &Palette, window: &mut Window) -> Div {
    let Decorations::Client { tiling } = window.window_decorations() else {
        return content;
    };
    let inset = px(INSET);
    window.set_client_inset(inset);
    let border = p.border;
    let floating = !tiling.is_tiled();

    let mut outer = div().size_full().on_mouse_move(|_, window, _| window.refresh());
    if !tiling.top {
        outer = outer.pt(inset);
    }
    if !tiling.bottom {
        outer = outer.pb(inset);
    }
    if !tiling.left {
        outer = outer.pl(inset);
    }
    if !tiling.right {
        outer = outer.pr(inset);
    }
    if floating {
        outer = outer.child(resize_edges(inset)).on_mouse_down(MouseButton::Left, move |event, window, _| {
            let size = window.window_bounds().get_bounds().size;
            if let Some(edge) = resize_edge(event.position, inset, size) {
                window.start_window_resize(edge);
            }
        });
    }

    let mut inner = div()
        .size_full()
        .overflow_hidden()
        .cursor(CursorStyle::Arrow)
        .on_mouse_move(|_, _, cx| cx.stop_propagation())
        .child(content);
    if floating {
        inner = inner.border_1().border_color(border).shadow(vec![gpui::BoxShadow {
            color: Hsla { h: 0.0, s: 0.0, l: 0.0, a: 0.4 },
            blur_radius: inset / 2.0,
            spread_radius: px(0.0),
            offset: point(px(0.0), px(0.0)),
        }]);
    }
    outer.child(inner)
}

/// An invisible layer over the whole window that shows the resize cursor along its edges.
fn resize_edges(inset: Pixels) -> impl IntoElement {
    canvas(
        |_, window, _| {
            let size = window.window_bounds().get_bounds().size;
            window.insert_hitbox(Bounds::new(point(px(0.0), px(0.0)), size), HitboxBehavior::Normal)
        },
        move |_, hitbox, window, _| {
            let size = window.window_bounds().get_bounds().size;
            let Some(edge) = resize_edge(window.mouse_position(), inset, size) else {
                return;
            };
            let cursor = match edge {
                ResizeEdge::Top | ResizeEdge::Bottom => CursorStyle::ResizeUpDown,
                ResizeEdge::Left | ResizeEdge::Right => CursorStyle::ResizeLeftRight,
                ResizeEdge::TopLeft | ResizeEdge::BottomRight => CursorStyle::ResizeUpLeftDownRight,
                ResizeEdge::TopRight | ResizeEdge::BottomLeft => CursorStyle::ResizeUpRightDownLeft,
            };
            window.set_cursor_style(cursor, &hitbox);
        },
    )
    .size_full()
    .absolute()
}

/// Which edge or corner of the window a point in the shadow is on, if any.
fn resize_edge(pos: Point<Pixels>, inset: Pixels, size: Size<Pixels>) -> Option<ResizeEdge> {
    let top = pos.y < inset;
    let bottom = pos.y > size.height - inset;
    let left = pos.x < inset;
    let right = pos.x > size.width - inset;
    Some(match (top, bottom, left, right) {
        (true, _, true, _) => ResizeEdge::TopLeft,
        (true, _, _, true) => ResizeEdge::TopRight,
        (_, true, true, _) => ResizeEdge::BottomLeft,
        (_, true, _, true) => ResizeEdge::BottomRight,
        (true, _, _, _) => ResizeEdge::Top,
        (_, true, _, _) => ResizeEdge::Bottom,
        (_, _, true, _) => ResizeEdge::Left,
        (_, _, _, true) => ResizeEdge::Right,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::resize_edge;
    use gpui::{ResizeEdge, point, px, size};

    #[test]
    fn edges_and_corners_of_the_shadow() {
        let window = size(px(800.0), px(600.0));
        let inset = px(10.0);
        let at = |x: f32, y: f32| resize_edge(point(px(x), px(y)), inset, window);
        assert_eq!(at(2.0, 2.0), Some(ResizeEdge::TopLeft));
        assert_eq!(at(795.0, 3.0), Some(ResizeEdge::TopRight));
        assert_eq!(at(4.0, 596.0), Some(ResizeEdge::BottomLeft));
        assert_eq!(at(799.0, 599.0), Some(ResizeEdge::BottomRight));
        assert_eq!(at(400.0, 1.0), Some(ResizeEdge::Top));
        assert_eq!(at(400.0, 595.0), Some(ResizeEdge::Bottom));
        assert_eq!(at(5.0, 300.0), Some(ResizeEdge::Left));
        assert_eq!(at(792.0, 300.0), Some(ResizeEdge::Right));
        assert_eq!(at(400.0, 300.0), None);
    }
}
