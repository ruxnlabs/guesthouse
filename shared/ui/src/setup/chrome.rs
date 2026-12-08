//! The installer window's own titlebar, and the page under it.

use crate::theme::Palette;
use gpui::{
    AnyElement, CursorStyle, Div, FontWeight, InteractiveElement, IntoElement, ParentElement, SharedString,
    Stateful, StatefulInteractiveElement, Styled, WindowControlArea, div, px,
};

/// The whole window: the titlebar, the page's parts in a column that scrolls, and the buttons in a
/// footer along the bottom, on the right.
pub fn page(
    titlebar: impl IntoElement,
    parts: Vec<AnyElement>,
    buttons: Vec<AnyElement>,
    p: &Palette,
) -> Stateful<Div> {
    div()
        .id("setup-root")
        .w_full()
        .h_full()
        .bg(p.main_bg)
        .text_color(p.text)
        .flex()
        .flex_col()
        .child(titlebar)
        .child(
            div()
                .id("setup-body")
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .px(px(28.0))
                .pt(px(8.0))
                .pb(px(16.0))
                .flex()
                .flex_col()
                .gap(px(14.0))
                .children(parts),
        )
        .child(
            div()
                .flex_shrink_0()
                .px(px(28.0))
                .py(px(14.0))
                .border_t_1()
                .border_color(p.border)
                .bg(p.sidebar_bg)
                .flex()
                .items_center()
                .justify_end()
                .gap(px(8.0))
                .children(buttons),
        )
}

/// The installer's 42px titlebar: a dot in the accent and the title, which drag the window, and its
/// minimize and close buttons.
pub fn titlebar(title: &str, p: &Palette) -> Div {
    let caption_btn = |id: &'static str, glyph: &'static str, area: WindowControlArea, close: bool| {
        let hover_bg = if close { p.red } else { p.hover_bg };
        let hover_fg = if close { p.on_accent } else { p.text };
        div()
            .id(SharedString::from(id))
            .window_control_area(area)
            .w(px(38.0))
            .h_full()
            .flex()
            .items_center()
            .justify_center()
            .cursor(CursorStyle::PointingHand)
            .text_size(px(12.0))
            .text_color(p.subtext)
            .hover(move |s| s.bg(hover_bg).text_color(hover_fg))
            .child(glyph)
    };

    div()
        .h(px(42.0))
        .w_full()
        .flex_shrink_0()
        .bg(p.sidebar_bg)
        .border_b_1()
        .border_color(p.border)
        .pl(px(16.0))
        .flex()
        .items_center()
        .justify_between()
        .child(
            div()
                .flex_1()
                .h_full()
                .window_control_area(WindowControlArea::Drag)
                .flex()
                .items_center()
                .gap(px(8.0))
                .child(div().w(px(8.0)).h(px(8.0)).rounded_full().bg(p.accent))
                .child(
                    div()
                        .text_size(px(13.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(p.text)
                        .child(title.to_string()),
                ),
        )
        .child(
            div()
                .h_full()
                .flex()
                .items_center()
                .child(caption_btn("setup-min", "─", WindowControlArea::Min, false))
                .child(caption_btn("setup-close", "×", WindowControlArea::Close, true)),
        )
}
