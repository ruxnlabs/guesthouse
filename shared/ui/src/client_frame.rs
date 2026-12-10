//! Linux window frame drawn by the app: a shadow and resize edges around the window, the titlebar's
//! move and maximize (its buttons are `window_buttons.rs`). Wayland compositors such as GNOME's draw
//! no frame for a window, and GPUI's `WindowControlArea` is a Windows hit test that does nothing here, so the
//! window does it all itself, as GPUI's `window_shadow` example does.

use crate::blur::{BlurRequest, Shape};
use crate::theme::Palette;
use gpui::{
    Bounds, CursorStyle, Decorations, Div, HitboxBehavior, Hsla, InteractiveElement, IntoElement,
    MouseButton, ParentElement, Pixels, Point, ResizeEdge, Size, Styled, Window, canvas, div, point, px,
};

/// Width of the shadow around a floating window, which is also where a drag resizes it.
pub(crate) const INSET: f32 = 20.0;
/// The floating window's corner radius, GNOME's for its own windows' top corners.
const RADIUS: f32 = 12.0;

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

/// Round corners for a floating window; square when maximized or tiled to an edge, or when the
/// compositor draws the frame.
pub fn corner_radius(window: &Window) -> Pixels {
    match window.window_decorations() {
        Decorations::Client { tiling } if !tiling.is_tiled() && !window.is_maximized() => px(RADIUS),
        _ => px(0.0),
    }
}

/// Puts the window's content inside the frame. With server decorations (an X11 session without a
/// compositor) the content is the whole window, as on Windows.
///
/// Also asks the compositor to blur behind the window when its backdrop is see-through (`blur.rs`).
pub fn framed(content: Div, p: &Palette, window: &mut Window, blur: &mut BlurRequest) -> Div {
    let see_through = p.main_bg.a < 1.0;
    let size = window.viewport_size();
    let Decorations::Client { tiling } = window.window_decorations() else {
        let whole = Bounds::new(point(px(0.0), px(0.0)), size);
        blur.update(window, see_through.then(|| Shape::new(whole, px(0.0))));
        return content;
    };
    let inset = px(INSET);
    let edge = |tiled: bool| if tiled { px(0.0) } else { inset };
    let inner = Bounds::new(
        point(edge(tiling.left), edge(tiling.top)),
        Size::new(
            size.width - edge(tiling.left) - edge(tiling.right),
            size.height - edge(tiling.top) - edge(tiling.bottom),
        ),
    );
    blur.update(window, see_through.then(|| Shape::new(inner, corner_radius(window))));
    window.set_client_inset(inset);
    let border = p.border;
    let floating = !tiling.is_tiled();
    let radius = corner_radius(window);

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
        inner = inner.rounded(radius).border_1().border_color(border);
        outer = outer.relative().children(shadow_pieces(size, inset, radius, window.is_window_active()));
    }
    outer.child(inner)
}

/// The window's shadow, only where it shows: around the frame. GPUI draws a shadow as a whole
/// blurred rectangle whose inside the element is meant to cover, and a see-through window doesn't
/// cover it: under all of the window it was black at up to 57%, so Frosted Glass and Subtle let
/// through half of what they should and looked close to Solid. So the same shadow is drawn in
/// pieces, each clipped to a side of the margin around the frame or to a row of what a round
/// corner leaves bare.
fn shadow_pieces(size: Size<Pixels>, inset: Pixels, radius: Pixels, active: bool) -> Vec<Div> {
    let (key_alpha, contact_alpha) = if active { (0.44, 0.24) } else { (0.26, 0.14) };
    let shadow = |alpha: f32, blur: f32, down: f32| gpui::BoxShadow {
        color: Hsla { h: 0.0, s: 0.0, l: 0.0, a: alpha },
        blur_radius: px(blur),
        spread_radius: px(0.0),
        offset: point(px(0.0), px(down)),
        inset: false,
    };
    // A soft key shadow that falls 4 px down, and a tight contact shadow 1 px down.
    let lowered = vec![shadow(key_alpha, 14.0, 4.0), shadow(contact_alpha, 3.0, 1.0)];
    // Above the frame there is only the fringe of those two, and GPUI draws nothing of a shadow
    // whose own rectangle (the lowered one) misses the clip. These two start at the frame's top
    // and were fitted to the same fringe: within half a level of 255 of it along the top.
    let above = vec![shadow(key_alpha * 0.764, 12.4, 0.0), shadow(contact_alpha * 0.725, 2.6, 0.0)];
    let frame = size - Size::new(inset + inset, inset + inset);
    let [top, bottom, left, right] = shadow_bands(size, inset);
    // A row of a top corner the key shadow's rectangle doesn't reach is drawn as the top is.
    let reached = |row: &Bounds<Pixels>| row.origin.y + row.size.height > inset + px(4.0);
    let rows = corner_rows(size, inset, radius)
        .into_iter()
        .map(|row| if reached(&row) { (row, lowered.clone()) } else { (row, above.clone()) });
    [(top, above.clone()), (bottom, lowered.clone()), (left, lowered.clone()), (right, lowered.clone())]
        .into_iter()
        .chain(rows)
        .map(|(band, shadows)| {
            let cast = div()
                .absolute()
                .left(inset - band.origin.x)
                .top(inset - band.origin.y)
                .w(frame.width)
                .h(frame.height)
                .rounded(radius)
                .shadow(shadows);
            div()
                .absolute()
                .left(band.origin.x)
                .top(band.origin.y)
                .w(band.size.width)
                .h(band.size.height)
                .overflow_hidden()
                .child(cast)
        })
        .collect()
}

/// The four sides of the margin around a floating window's frame, as top, bottom, left, right: left
/// and right down the whole height, top and bottom between them. Each reaches a pixel into the
/// frame, under its border: GPUI draws nothing of a shadow whose rectangle lies wholly outside what
/// it is clipped to.
fn shadow_bands(size: Size<Pixels>, inset: Pixels) -> [Bounds<Pixels>; 4] {
    let (w, h) = (size.width, size.height);
    let deep = inset + px(1.0);
    let band = |x: Pixels, y: Pixels, w: Pixels, h: Pixels| Bounds::new(point(x, y), Size::new(w, h));
    let across = w - deep - deep;
    [
        band(deep, px(0.0), across, deep),
        band(deep, h - deep, across, deep),
        band(px(0.0), px(0.0), deep, h),
        band(w - deep, px(0.0), deep, h),
    ]
}

/// What a round corner leaves bare of the frame's rectangle, row by row, less what `shadow_bands`
/// cover: each row runs from the frame's side to where the frame's fill is whole, so the border and
/// the fill's soft edge lie on shadow round the corner as they do along the straight sides.
fn corner_rows(size: Size<Pixels>, inset: Pixels, radius: Pixels) -> Vec<Bounds<Pixels>> {
    let (w, h, inset, r) =
        (f32::from(size.width), f32::from(size.height), f32::from(inset), f32::from(radius));
    let mut rows = Vec::new();
    // The first row and the first column of the frame are the bands'.
    for row in 1..r.ceil() as usize {
        // To where the frame's fill covers its pixels whole in this row: the arc a pixel inside
        // the corner's own (the border's width), taken at the row's outer edge.
        let (up, fill) = (r - row as f32, r - 1.0);
        let bare = (r - (fill * fill - up * up).max(0.0).sqrt()).ceil() - 1.0;
        if bare < 1.0 {
            break;
        }
        let row = row as f32;
        for y in [inset + row, h - inset - row - 1.0] {
            for x in [inset + 1.0, w - inset - 1.0 - bare] {
                rows.push(Bounds::new(point(px(x), px(y)), Size::new(px(bare), px(1.0))));
            }
        }
    }
    rows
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
    use super::{corner_rows, resize_edge, shadow_bands};
    use gpui::{Bounds, ResizeEdge, point, px, size};

    /// A shadow under a see-through window darkens it: Frosted Glass and Subtle then look Solid.
    #[test]
    fn the_shadow_is_drawn_around_the_frame_and_not_under_it() {
        let (window, inset) = (size(px(800.0), px(600.0)), px(20.0));
        let bands = shadow_bands(window, inset);
        let covered = |x: f32, y: f32| bands.iter().filter(|b| b.contains(&point(px(x), px(y)))).count();
        // All of the margin, each point once, so no part of the shadow is drawn twice.
        for (x, y) in
            [(0.5, 0.5), (400.0, 10.0), (10.0, 300.0), (790.0, 300.0), (400.0, 590.0), (799.5, 599.5)]
        {
            assert_eq!(covered(x, y), 1, "margin at {x},{y}");
        }
        // Nothing of the frame beyond the pixel under its border.
        let inside = Bounds::new(point(px(21.0), px(21.0)), size(px(758.0), px(558.0)));
        assert!(bands.iter().all(|band| !band.intersects(&inside)));
        for (x, y) in [(21.5, 21.5), (400.0, 300.0), (778.5, 578.5)] {
            assert_eq!(covered(x, y), 0, "frame at {x},{y}");
        }
    }

    #[test]
    fn a_round_corner_has_its_shadow_up_to_the_fill_only() {
        let (window, inset, radius) = (size(px(800.0), px(600.0)), 20.0_f32, 12.0_f32);
        let rows = corner_rows(window, px(inset), px(radius));
        assert!(!rows.is_empty() && rows.len().is_multiple_of(4));
        let bands = shadow_bands(window, px(inset));
        // The centres of the four corners' arcs.
        let centres = [(32.0, 32.0), (768.0, 32.0), (32.0, 568.0), (768.0, 568.0)];
        for row in &rows {
            assert!(bands.iter().all(|band| !band.intersects(row)), "{row:?} is drawn twice");
            let (left, top) = (f32::from(row.origin.x), f32::from(row.origin.y));
            assert!(
                left >= 20.0 && left + f32::from(row.size.width) <= 780.0 && (20.0..580.0).contains(&top)
            );
            // No pixel of a row lies wholly inside the frame's fill, whose arc is the border's
            // pixel inside the corner's: a shadow there would darken a see-through window.
            for pixel in 0..f32::from(row.size.width) as usize {
                let x = left + pixel as f32;
                let far = [(x, top), (x + 1.0, top), (x, top + 1.0), (x + 1.0, top + 1.0)]
                    .into_iter()
                    .map(|(px, py)| {
                        centres.iter().map(|(cx, cy)| (px - cx).hypot(py - cy)).fold(f32::MAX, f32::min)
                    })
                    .fold(0.0, f32::max);
                assert!(far >= radius - 1.0, "{row:?} has the pixel at {x} inside the fill");
            }
        }
        assert!(corner_rows(window, px(inset), px(0.0)).is_empty());
    }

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
