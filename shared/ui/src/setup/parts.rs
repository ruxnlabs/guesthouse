//! A page's words: its heading, a caption under a card, and a notice.

use crate::theme::Palette;
use gpui::{AnyElement, FontWeight, IntoElement, ParentElement, Styled, div, px};

#[derive(Clone, Copy)]
pub enum NoticeKind {
    Info,
    Warning,
    Error,
}

/// The page's title and the line under it.
pub fn heading(title: &str, line: &str, p: &Palette) -> AnyElement {
    div()
        .pt(px(4.0))
        .flex()
        .flex_col()
        .gap(px(4.0))
        .child(
            div()
                .text_size(px(22.0))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(p.text)
                .child(title.to_string()),
        )
        .child(div().text_size(px(13.0)).text_color(p.subtext).child(line.to_string()))
        .into_any_element()
}

/// Small muted words, under a card.
pub fn caption(text: &str, p: &Palette) -> AnyElement {
    div().text_size(px(12.0)).text_color(p.muted).child(text.to_string()).into_any_element()
}

/// A coloured box with an optional bold title over its message.
pub fn notice_banner(kind: NoticeKind, title: Option<&str>, message: &str, p: &Palette) -> AnyElement {
    let (bg, border, fg) = match kind {
        NoticeKind::Info => (p.accent_bg, p.accent, p.text),
        NoticeKind::Warning => (p.amber_bg, p.amber, p.amber),
        NoticeKind::Error => (p.red_bg, p.red, p.red),
    };
    let mut box_div = div()
        .w_full()
        .px(px(12.0))
        .py(px(10.0))
        .rounded(px(8.0))
        .bg(bg)
        .border_1()
        .border_color(border)
        .flex()
        .flex_col()
        .gap(px(2.0));
    if let Some(title) = title {
        box_div = box_div.child(
            div()
                .text_size(px(12.5))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(fg)
                .child(title.to_string()),
        );
    }
    box_div.child(div().text_size(px(12.0)).text_color(p.text).child(message.to_string())).into_any_element()
}
