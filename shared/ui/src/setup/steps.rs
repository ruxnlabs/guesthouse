//! The list of steps: each numbered, with its caption or what it said last, and the word it ended with.

use super::list::{State, badge, card, row};
use crate::theme::Palette;
use gpui::{AnyElement, FontWeight, IntoElement, ParentElement, Styled, div, px};

/// How a step went so far.
pub struct Row {
    pub state: State,
    pub detail: Option<String>,
    pub word: Option<String>,
}

/// The steps, as their titles and captions, beside how each went.
pub fn steps_card<'a>(
    steps: impl IntoIterator<Item = (&'a str, &'a str)>,
    rows: &[Row],
    p: &Palette,
) -> AnyElement {
    let items = steps
        .into_iter()
        .zip(rows)
        .enumerate()
        .map(|(i, ((title, caption), r))| {
            let words = r.detail.clone().unwrap_or_else(|| caption.to_string());
            let word = r.word.as_deref().map(|w| {
                let color = match r.state {
                    State::Failed => p.red,
                    _ => p.green,
                };
                div()
                    .text_size(px(12.0))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(color)
                    .child(w.to_string())
                    .into_any_element()
            });
            row(badge(i + 1, r.state, p), title, Some(&words), word, p)
        })
        .collect();
    card(items, p)
}
