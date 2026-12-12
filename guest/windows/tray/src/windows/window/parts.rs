//! The window's small parts: chips, cards, tiles, buttons and copyable values.

use gpui::{
    AnyElement, App, ClickEvent, Div, ElementId, FontWeight, InteractiveElement, IntoElement, MouseButton,
    ParentElement, Rgba, SharedString, Stateful, Styled, Window, div, px,
};
use guesthouse_ui::Palette;
use guesthouse_ui::components::{BtnKind, clickable_btn, pill_badge};

use crate::facts::{Facts, Label, Tone};
use crate::verdict::{self, Row};
use crate::windows::act;

/// A tone's colours: its words', and its background's.
pub(super) fn tone_colours(tone: Tone, p: &Palette) -> (Rgba, Rgba) {
    match tone {
        Tone::Good => (p.green, p.green_bg),
        Tone::Warning => (p.amber, p.amber_bg),
        Tone::Bad => (p.red, p.red_bg),
        Tone::Unknown | Tone::Off => (p.subtext, p.surface1),
    }
}

/// A chip: a dot and words in a tone's colours.
pub(super) fn chip(label: &Label, p: &Palette) -> AnyElement {
    let (fg, bg) = tone_colours(label.tone, p);
    pill_badge(&label.text, fg, bg, true).flex_shrink_0().into_any_element()
}

pub(super) fn label(text: impl Into<String>, tone: Tone) -> Label {
    Label { text: text.into(), tone }
}

/// A white card on the page.
pub(super) fn panel(p: &Palette) -> Div {
    div().bg(p.card_bg).border_1().border_color(p.border).rounded(px(12.0))
}

pub(super) fn small(text: impl Into<String>, p: &Palette) -> Div {
    div().text_size(px(11.0)).text_color(p.subtext).child(text.into())
}

/// A button that Tab reaches and Enter or Space presses, ringed in the accent when reached so.
pub(super) fn button(
    id: impl Into<SharedString>,
    label: &str,
    kind: BtnKind,
    enabled: bool,
    p: &Palette,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> Stateful<Div> {
    let ring = p.accent;
    let button = clickable_btn(id, label, kind, enabled, p, on_click);
    if enabled {
        button.tab_index(0).focus_visible(move |style| style.border_2().border_color(ring))
    } else {
        button
    }
}

/// A value that a right-click copies, as shown.
pub(super) fn copyable(id: impl Into<ElementId>, text: String, inner: Div) -> Stateful<Div> {
    inner.id(id).on_mouse_down(MouseButton::Right, move |_, _, _| {
        act::copy_text(&text);
    })
}

/// A value's line in a tile: bold, copyable.
pub(super) fn value_line(id: impl Into<ElementId>, text: String, size: f32) -> Stateful<Div> {
    copyable(id, text.clone(), div().text_size(px(size)).font_weight(FontWeight::SEMIBOLD).child(text))
}

/// A tile's colours and chip: a problem in its tone, a feature the host has off in calm grey.
pub(super) fn row_look(
    state: &Label,
    advice: Option<&verdict::Advice>,
    p: &Palette,
) -> (Option<(Rgba, Rgba)>, Option<Label>) {
    match advice {
        Some(_) if state.tone == Tone::Off => (None, Some(label("Off on the host", Tone::Off))),
        Some(advice) => {
            (Some(problem_colours(state.tone, p)), Some(label(advice.fixer().text(), state.tone)))
        }
        None => (None, None),
    }
}

/// A tile's colours for a problem of `tone`: its background and border.
pub(super) fn problem_colours(tone: Tone, p: &Palette) -> (Rgba, Rgba) {
    let (fg, bg) = tone_colours(tone, p);
    (bg, Rgba { a: 0.45, ..fg })
}

/// One of the four tiles: a small label, a value and a chip; a problem's tile is in its tone, with
/// why and where it is fixed under it.
pub(super) fn status_tile(
    facts: &Facts,
    row: Row,
    value: String,
    good: Label,
    detail: Option<String>,
    marked: bool,
    p: &Palette,
) -> AnyElement {
    let state = verdict::row_label(facts, row);
    let advice = verdict::advice(facts, row);
    let mut tile = div().p(px(14.0)).rounded(px(12.0)).border_1().flex().flex_col().gap(px(8.0)).min_w_0();
    let (colours, problem_chip) = row_look(&state, advice.as_ref(), p);
    let (chip_label, under) = match (&advice, problem_chip) {
        (Some(advice), Some(chip)) => (chip, Some(advice.line())),
        _ if state.tone == Tone::Unknown => (label("Not known yet", Tone::Unknown), detail),
        _ => (good, detail),
    };
    tile = match colours {
        Some((bg, border)) => tile.bg(bg).border_color(border),
        None => tile.bg(p.card_bg).border_color(p.border),
    };
    if marked {
        tile = tile.border_2().border_color(p.accent);
    }
    tile.child(
        div()
            .text_size(px(11.0))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(p.muted)
            .child(row_title(row).to_uppercase()),
    )
    .child(value_line(SharedString::from(format!("value-{row:?}")), value, 15.0))
    .child(div().flex().child(chip(&chip_label, p)))
    .children(under.map(|text| small(text, p)))
    .into_any_element()
}

pub(super) fn row_title(row: Row) -> &'static str {
    match row {
        Row::Controller => "Serial link",
        Row::Service => "Agent service",
        other => other.name(),
    }
}

/// A fact on a well: a small label, a value and a line under it.
pub(super) fn fact_tile(title: &str, value: String, detail: String, p: &Palette) -> AnyElement {
    div()
        .bg(p.well_bg)
        .rounded(px(8.0))
        .p(px(10.0))
        .min_w_0()
        .child(div().text_size(px(11.0)).text_color(p.muted).child(title.to_owned()))
        .child(value_line(SharedString::from(format!("fact-{title}")), value, 13.0).mt(px(2.0)))
        .child(small(detail, p))
        .into_any_element()
}

/// A card with a title and a chip on its right, over its body.
pub(super) fn titled_card(title: &str, status: &Label, body: Vec<AnyElement>, p: &Palette) -> AnyElement {
    panel(p)
        .p(px(16.0))
        .min_w_0()
        .flex()
        .flex_col()
        .gap(px(12.0))
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .child(div().text_size(px(14.0)).font_weight(FontWeight::BOLD).child(title.to_owned()))
                .child(chip(status, p)),
        )
        .children(body)
        .into_any_element()
}

/// A card's chip: how many of its rows to look at, or the card's own state.
pub(super) fn card_status(facts: &Facts, rows: &[Row], fine: Label) -> Label {
    let wrong: Vec<Label> = rows
        .iter()
        .filter(|row| verdict::advice(facts, **row).is_some())
        .map(|row| verdict::row_label(facts, *row))
        .collect();
    match wrong.len() {
        0 => fine,
        n => {
            let tone = if wrong.iter().any(|l| l.tone == Tone::Bad) { Tone::Bad } else { Tone::Warning };
            label(format!("{n} to look at"), tone)
        }
    }
}
