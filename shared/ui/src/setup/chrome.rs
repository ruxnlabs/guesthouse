//! The installer window's own titlebar.

use crate::theme::Palette;
use gpui::{
    CursorStyle, Div, FontWeight, InteractiveElement, ParentElement, SharedString, Styled, WindowControlArea,
    div, px,
};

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
