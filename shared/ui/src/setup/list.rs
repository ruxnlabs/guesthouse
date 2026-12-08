//! A card of rows, each with a step's badge, and the footer's buttons.

use crate::theme::Palette;
use gpui::{
    AnyElement, CursorStyle, Div, FontWeight, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, Window, div, px,
};

/// Where a step is.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum State {
    Waiting,
    Working,
    Done,
    Failed,
}

/// Rows in a rounded card, a line between each.
pub fn card(rows: Vec<Div>, p: &Palette) -> AnyElement {
    let mut list = div()
        .w_full()
        .rounded(px(10.0))
        .bg(p.card_bg)
        .border_1()
        .border_color(p.border)
        .flex()
        .flex_col()
        .overflow_hidden();

    for (i, r) in rows.into_iter().enumerate() {
        let wrapped = if i > 0 { r.border_t_1().border_color(p.border) } else { r };
        list = list.child(wrapped);
    }
    list.into_any_element()
}

/// A row of a card: a badge, a title, words under it, and something on the right.
pub fn row(
    badge_el: AnyElement,
    title: &str,
    words: Option<&str>,
    right: Option<AnyElement>,
    p: &Palette,
) -> Div {
    row_of(Some(badge_el), title, words, right, p)
}

/// A row as `row`'s, with no badge: a fact, say, which is no step.
pub fn plain_row(title: &str, words: Option<&str>, right: Option<AnyElement>, p: &Palette) -> Div {
    row_of(None, title, words, right, p)
}

fn row_of(
    badge_el: Option<AnyElement>,
    title: &str,
    words: Option<&str>,
    right: Option<AnyElement>,
    p: &Palette,
) -> Div {
    let mut text_col = div().flex_1().min_w_0().flex().flex_col().gap(px(2.0)).child(
        div()
            .text_size(px(13.0))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(p.text)
            .child(title.to_string()),
    );
    if let Some(words) = words.filter(|w| !w.is_empty()) {
        text_col = text_col.child(div().text_size(px(12.0)).text_color(p.subtext).child(words.to_string()));
    }

    let mut r = div()
        .w_full()
        .px(px(14.0))
        .py(px(11.0))
        .flex()
        .items_center()
        .gap(px(12.0))
        .children(badge_el.map(|badge_el| div().flex_shrink_0().child(badge_el)))
        .child(text_col);
    if let Some(right) = right {
        r = r.child(div().flex_shrink_0().child(right));
    }
    r
}

/// A step's round badge: its number while it waits, then how it went.
pub fn badge(n: usize, state: State, p: &Palette) -> AnyElement {
    let (border, bg, fg, label): (_, _, _, String) = match state {
        State::Waiting => (p.border_strong, p.surface0, p.subtext, n.to_string()),
        State::Working => (p.amber, p.amber_bg, p.amber, "…".into()),
        State::Done => (p.green, p.green_bg, p.green, "✓".into()),
        State::Failed => (p.red, p.red_bg, p.red, "×".into()),
    };
    div()
        .w(px(24.0))
        .h(px(24.0))
        .rounded_full()
        .bg(bg)
        .border_1()
        .border_color(border)
        .flex()
        .items_center()
        .justify_center()
        .text_size(px(11.5))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(fg)
        .child(label)
        .into_any_element()
}

/// A footer button, in the accent when it is the page's main one; a disabled one ignores presses.
pub fn button(
    id: &'static str,
    text: &str,
    accent: bool,
    enabled: bool,
    p: &Palette,
    on_press: impl Fn(&gpui::ClickEvent, &mut Window, &mut gpui::App) + 'static,
) -> AnyElement {
    let (bg, fg, border) = match (accent, enabled) {
        (_, false) => (p.surface0, p.muted, p.border),
        (true, true) => (p.accent, p.on_accent, p.accent),
        (false, true) => (p.surface0, p.text, p.border_strong),
    };
    let mut btn = div()
        .id(SharedString::from(id))
        .min_w(px(96.0))
        .h(px(32.0))
        .px(px(14.0))
        .rounded(px(7.0))
        .bg(bg)
        .border_1()
        .border_color(border)
        .flex()
        .items_center()
        .justify_center()
        .text_size(px(12.5))
        .font_weight(FontWeight::MEDIUM)
        .text_color(fg)
        .child(text.to_string());
    if enabled {
        btn = btn.cursor(CursorStyle::PointingHand).hover(|s| s.opacity(0.88)).on_click(on_press);
    }
    btn.into_any_element()
}
